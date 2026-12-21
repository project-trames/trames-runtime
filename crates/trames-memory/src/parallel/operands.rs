// SPDX-License-Identifier: GPL-3.0-or-later
//! Protected CPU aliases and single-page operand accesses for software execution.
use super::*;

/// The interpreter alone projects pages into process CPU windows and
/// negotiates striped/raw shared access. JIT fallback only needs operands.
pub(super) struct Interpreter {
    pub(super) mmu: mmu::Frozen,
    pub(super) anonymous: anonymous::SoftwareFrames,
    pub(super) fast_reads: bool,
    pub(super) striped_tlb_epoch: AtomicU64,
    pub(super) striped_anonymous_epoch: AtomicU64,
    pub(super) prepared_raw: core::sync::atomic::AtomicBool,
}
impl Interpreter {
    pub(super) fn new(pool: &mmu::Pool, space: u64) -> Box<Self> {
        Box::new(Self {
            mmu: mmu::Frozen::default(),
            anonymous: anonymous::SoftwareFrames::new(pool, space),
            fast_reads: crate::acceleration::fast_paths(),
            striped_tlb_epoch: AtomicU64::new(u64::MAX),
            striped_anonymous_epoch: AtomicU64::new(u64::MAX),
            prepared_raw: core::sync::atomic::AtomicBool::new(false),
        })
    }
}

impl Snapshot {
    pub(super) fn hardware(&self) -> bool {
        self.interpreter.is_none()
    }
    pub(super) fn fast_reads(&self) -> bool {
        self.interpreter.as_ref().is_some_and(|i| i.fast_reads)
    }
    pub(super) fn refresh_mmu_all(&mut self) {
        if self.hardware() {
            return;
        }
        let source = self.anonymous.index().pages.clone();
        self.refresh_mmu(source.keys().copied());
    }
    pub(super) fn refresh_mmu(&mut self, changed: impl IntoIterator<Item = u64>) {
        let Some(interpreter) = &mut self.interpreter else {
            return;
        };
        let granule = interpreter.mmu.granule();
        if granule == 0 {
            return;
        }
        let groups: BTreeSet<_> = changed
            .into_iter()
            .map(|address| address & !(granule as u64 - 1))
            .collect();
        for base in groups {
            let mut permissions = None;
            let mut physical = Vec::new();
            for at in (base..base + granule as u64).step_by(PAGE_SIZE as usize) {
                let Some(frame) = self
                    .anonymous
                    .index()
                    .pages
                    .get(&at)
                    .and_then(|&id| self.frames.get(id))
                else {
                    break;
                };
                if frame.has_backing
                    || frame.error.is_some()
                    || permissions.is_some_and(|p| p != frame.permissions)
                {
                    break;
                }
                let storage = if let Some(bytes) = &frame.bytes.constant {
                    bytes.physical()
                } else {
                    frame.bytes.mutable().and_then(|bytes| bytes.physical())
                };
                let Some((mapping, offset)) = storage else {
                    break;
                };
                permissions = Some(frame.permissions);
                physical.push((mapping, offset, frame.root_frame));
            }
            interpreter.mmu.update(base, permissions, &physical);
        }
    }
}
impl translation::Operands {
    #[inline]
    fn resolve(
        &self,
        view: &View,
        address: u64,
        access: Access,
    ) -> Result<Translation, MemoryError> {
        let base = address & !(PAGE_SIZE - 1);
        let entry = self.entry(base).get();
        if entry.matches(base, Translation::VALID | Translation::access_bit(access)) {
            return Ok(entry);
        }
        Memory::end(address, 1)?;
        view.frame_slow(address, access)?;
        Ok(self.entry(base).get())
    }

    #[inline]
    pub(super) fn read<const N: usize>(
        &self,
        view: &View,
        address: u64,
        offset: usize,
    ) -> Result<[u8; N], MemoryError> {
        let mut entry = self.resolve(view, address, Access::Read)?;
        // The cached software address is distinct from the protected CPU
        // alias. Only original exclusive/read-only admission can use it.
        // SAFETY: checked readable row, one-page operand and this View's
        // exclusive/immutable admission; qualification pins its allocation.
        if let Some(bytes) = unsafe { entry.private_read::<N>(view.private_mode, offset) } {
            return Ok(bytes);
        }
        let checked = (view.private_mode as u64) << Translation::CHECK_SHIFT;
        // Admission is a single bit. Guarded mode requests no private bit.
        if checked & !entry.tag != 0 {
            entry = view.qualify_private_read(entry);
            // SAFETY: identical bounds/ownership after cold qualification.
            if let Some(bytes) = unsafe { entry.private_read::<N>(view.private_mode, offset) } {
                return Ok(bytes);
            }
        }
        if matches!(N, 1 | 2 | 4 | 8 | 16) {
            if let Some(bytes) = view.software_read_entry::<N>(entry, offset) {
                return Ok(bytes);
            }
        }
        view.read_operand_fragment(entry, address, offset)
    }

    #[inline]
    pub(super) fn write<const N: usize>(
        &self,
        view: &View,
        address: u64,
        offset: usize,
        bytes: [u8; N],
    ) -> Result<(), MemoryError> {
        let mut entry = self.resolve(view, address, Access::Write)?;
        if entry.tag & Translation::CANONICAL == 0 && view.raw_enabled {
            let frame = view.snapshot.frame_token(entry.frame);
            if view.raw_frame(frame) {
                view.ensure_resident(frame, address)?;
                entry = view.qualify_software_read(self.entry(frame.base).get(), offset, N);
            }
        }
        if matches!(N, 1 | 2 | 4 | 8 | 16)
            && (view.software_write_entry(entry, offset, bytes)
                || entry.cpu != 0 && view.mmu_write_entry(entry, offset, bytes))
        {
            return Ok(());
        }
        let frame = view.snapshot.frame_token(entry.frame);
        if frame.backed || entry.tag & Translation::RESIDENT == 0 || !frame.charge.write_ready() {
            view.load_frame(frame, address)?;
            frame.charge.ensure_write()?;
            let mut ready = entry;
            ready.tag |= Translation::RESIDENT;
            view.install_translation(ready);
        }
        view.write_resident_fragment(frame, offset, &bytes, true)
    }
}

impl View {
    // Keep page-in, charge and fragment handling off a hot row hit.
    #[inline(never)]
    fn read_operand_fragment<const N: usize>(
        &self,
        entry: Translation,
        address: u64,
        offset: usize,
    ) -> Result<[u8; N], MemoryError> {
        if matches!(N, 1 | 2 | 4 | 8 | 16) {
            if let Some(bytes) = self.mmu_read_entry::<N>(entry, offset) {
                return Ok(bytes);
            }
        }
        let mut bytes = [0; N];
        let frame = self.snapshot.frame_token(entry.frame);
        self.load_frame(frame, address)?;
        if frame.backed {
            frame.charge.ensure()?;
        } else {
            frame.charge.read_anonymous()?;
        }
        self.read_fragment(frame, offset, &mut bytes)?;
        Ok(bytes)
    }

    #[inline]
    pub(super) fn operand_translation(
        &self,
        address: u64,
        access: Access,
    ) -> Result<Translation, MemoryError> {
        self.operands().resolve(self, address, access)
    }

    #[inline(always)]
    pub(super) fn mmu_read_entry<const N: usize>(
        &self,
        entry: Translation,
        offset: usize,
    ) -> Option<[u8; N]> {
        if entry.cpu == 0 {
            return None;
        }
        // SAFETY: only this immutable snapshot fills this view's TLB. The caller
        // proves one-page bounds; no mapping can change during a view's lifetime.
        let frame = self.snapshot.frame_token(entry.frame);
        let _guard = frame
            .bytes
            .mutable()
            .map(|_| self.request_guard(frame, offset, N, false))
            .transpose()
            .ok()?;
        // SAFETY: mutable physical bytes retain the exact same region guard;
        // constant frames cannot be mutated through any published view.
        unsafe { entry.read(offset) }
    }
    #[inline(never)]
    fn mmu_write_entry<const N: usize>(
        &self,
        entry: Translation,
        offset: usize,
        bytes: [u8; N],
    ) -> bool {
        if entry.tag
            & (Translation::access_bit(Access::Write)
                | Translation::access_bit(Access::Execute)
                | Translation::RESIDENT)
            != (Translation::access_bit(Access::Write) | Translation::RESIDENT)
        {
            return false;
        }
        // SAFETY: same retained immutable snapshot and page-contained operand.
        let frame = self.snapshot.frame_token(entry.frame);
        let Some(_) = frame.bytes.mutable() else {
            return false;
        };
        let Ok(mut guard) = self.request_guard(frame, offset, N, false) else {
            return false;
        };
        if !frame.charge.write_ready() {
            return false;
        }
        // SAFETY: same guarded physical bytes back the protected alias. A failed
        // store leaves them unchanged and the checked path supplies the errno.
        if unsafe { entry.write(offset, bytes) } {
            self.changed(frame, &mut guard, offset, N);
            true
        } else {
            false
        }
    }
    pub(crate) fn mmu_read<const N: usize>(&self, address: u64) -> Option<[u8; N]> {
        self.operands.as_ref()?;
        let address = address & 0x00ffffffffffffff;
        let offset = address as usize & (PAGE_SIZE as usize - 1);
        if !matches!(N, 1 | 2 | 4 | 8 | 16) || N > PAGE_SIZE as usize - offset {
            return None;
        }
        let entry = self.operand_translation(address, Access::Read).ok()?;
        self.mmu_read_entry(entry, offset)
    }
}

#[cfg(test)]
impl View {
    pub(crate) fn test_operand_cpu(&self, address: u64) -> usize {
        self.operand_translation(address, Access::Read).unwrap().cpu
    }
}
