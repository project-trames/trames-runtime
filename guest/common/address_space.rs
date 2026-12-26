// SPDX-License-Identifier: GPL-3.0-or-later
//! One hardware root per Linux mm. A short mapping reader covers table
//! installation. Actual user access is a revocable per-CPU registration.
//! No mapping reader or table loan crosses user entry or a scheduling point.
use super::{arch, session, Page, CPUS};
use alloc::{sync::Arc, vec::Vec};
#[path = "page_table.rs"]
mod page_table;
use page_table::{LeafOwner, LeafPin, Prepared, Retired, Table};
#[path = "residency.rs"]
mod residency;
use core::{
    ops::Range,
    sync::atomic::{
        AtomicBool, AtomicU64,
        Ordering::{Relaxed, Release},
    },
};
pub(super) use residency::Resident;
use residency::{Link, Pin};
use trames_memory::{
    Access, ExecutionState, HardwareAdmission, HardwareFault, HardwarePublication, HardwareStorage,
    HardwareUsers, HardwareWrites, MappingWithdrawal, MemoryError, Mm, PageWait, RootRead,
};
#[cfg(session_write_probe)]
use trames_shared::state::Slot;
use trames_shared::{access::Gate, sync::RwLock};

// Diagnostics check real concurrent hardware use independently of admission.
#[cfg(session_write_probe)]
struct Walkers {
    active: [bool; CPUS],
    count: usize,
    root: u64,
}
#[cfg(session_write_probe)]
impl Default for Walkers {
    fn default() -> Self {
        Self {
            active: [false; CPUS],
            count: 0,
            root: 0,
        }
    }
}

#[derive(Default)]
pub(crate) struct Space {
    tables: RwLock<Option<Tables>>,
    users: HardwareUsers<Retired, CPUS>,
    // Changes only under the mm writer or after all actors joined. TLB
    // generations on the physical root still cover in-place revocation.
    incarnation: AtomicU64,
    #[cfg(session_write_probe)]
    walkers: Slot<Walkers>,
}

fn busy(va: u64) -> impl FnOnce(Arc<dyn trames_shared::ResourceWait>) -> MemoryError {
    move |wait| PageWait::resource(wait).fault(va)
}

impl Space {
    fn retire_binding(&self) {
        let previous = self.incarnation.load(Relaxed);
        self.incarnation
            .store(previous.checked_add(1).unwrap(), Release);
    }

    // The original Session has returned all jobs of this mm.
    fn joined(&self, update: impl FnOnce(&mut Tables)) {
        assert!(!self.users.any_except(None));
        let mut slot = self.tables.try_write().expect("joined address space");
        if let Some(tables) = slot.as_mut() {
            assert!(!tables.admission.has_readers());
            update(tables);
        }
    }

    pub(super) fn publish_explicit(&self, mm: &Mm, pc: u64) -> Result<(), MemoryError> {
        // A concurrent editor must finish before we observe either the
        // binding set or its journal. Keep this permit local to publication.
        let read = mm.read_root().map_err(|wait| wait.fault(pc))?;
        let slot = self.tables.read_or_wait().map_err(busy(pc))?;
        let writes = &slot.as_ref().expect("active root").writes;
        #[cfg(session_write_probe)]
        {
            let (words, epochs) = writes.publication_sizes();
            let probe = &session::local().translations;
            probe.explicit.fetch_add(1, Relaxed);
            probe.words.fetch_add(words, Relaxed);
            probe.epochs.fetch_add(epochs, Relaxed);
        }
        writes.publish(read.mm())
    }

    pub(crate) fn fault(
        &self,
        task: &HardwareFault<'_>,
        va: u64,
        access: Access,
    ) -> Result<(), MemoryError> {
        if va >= arch::USER_END {
            return Err(MemoryError::InvalidRange);
        }
        let root = task.mm().read_root().map_err(|wait| wait.fault(va))?;
        self.install_fault(&root, task, va, access)
    }

    // A real permission exception on an already installed file leaf.
    // The mm reader excludes revocation. The table reader pins the PFN
    // and writer binding. Concurrent promotions only clear AP[2].
    #[cfg(target_arch = "aarch64")]
    pub(crate) fn write_protection(
        &self,
        task: &HardwareFault<'_>,
        va: u64,
    ) -> Result<(), MemoryError> {
        let root = task.mm().read_root().map_err(|wait| wait.fault(va))?;
        {
            let slot = self.tables.read_or_wait().map_err(busy(va))?;
            let pin = &slot.as_ref().expect("active root").root;
            let leaves = Table::root(pin).walk(va);
            if leaves.shift == 12 && arch::promote_shmem(leaves.slot(va), va, &pin.pending) {
                return Ok(());
            }
        }
        self.install_fault(&root, task, va, Access::Write)
    }

    fn install_fault(
        &self,
        root: &RootRead<'_>,
        task: &HardwareFault<'_>,
        va: u64,
        access: Access,
    ) -> Result<(), MemoryError> {
        // Admission may allocate or return a provider wait. Never hold the
        // page-table loan across it. The mapping reader forbids concurrent
        // unmap, permission revocation and storage replacement.
        if access == Access::Write && va & 0x1ff000 == 0 {
            // SAFETY: this mapping reader spans admission and publication.
            // A losing install keeps the mm's ordinary charged subpages.
            if let Some(block) = unsafe { root.export_charged_block(va, Page::block) } {
                let held = self.tables.read_or_wait().map_err(busy(va))?;
                let pin = held.as_ref().expect("active root").root.clone();
                let shift = Table::root(&pin).walk(va).shift;
                drop(held);
                if shift >= 21 {
                    let mut prepared = Prepared::to_level(pin.clone(), shift, 21)?;
                    let _writer = self.tables.write_or_wait().map_err(busy(va))?;
                    let level = prepared.install_to(&pin, va, 21);
                    if level.shift == 21 && level.slot(va).load(Relaxed) == 0 {
                        let pa = block.physical_address();
                        let frame =
                            session::ram::descriptor(pa).ok_or(MemoryError::InvalidRange)?;
                        let owner: Arc<dyn trames_memory::HardwareStorage> = block;
                        // SAFETY: the first PFN holds the whole run until the
                        // same TLB retirement barrier as a normal leaf.
                        unsafe { frame.pin(|| LeafOwner::Storage { _owner: owner }) };
                        level.increment();
                        unsafe {
                            Tables::install(
                                level.slot(va).as_ptr(),
                                va,
                                arch::block_leaf(pa),
                                false,
                            )
                        };
                        return Ok(());
                    }
                }
            }
        }
        // SAFETY: the common mm holds the original file layout admission
        // and this same mapping reader protects every leaf until publication.
        if let Some(grant) = unsafe {
            root.resolve_shmem(
                task,
                va,
                access,
                arch::HARDWARE_DIRTY,
                trames_shared::SharedFile::fault_frames,
            )
        }? {
            let mut mapped = true;
            self.with_leaves(va, |leaves, writes, pin| {
                mapped = Tables::map_shmem(leaves, writes, pin, va & !4095, access, &grant);
                Ok(())
            })?;
            if mapped {
                return Ok(());
            }
            // A user instruction can refault, but uaccess and atomic callers
            // require a usable leaf on success. Drop the stale pins and the
            // table writer, then resolve just the requested page below.
        }
        let mut replaced = false;
        // SAFETY: a physical COW split has exclusive mm custody in
        // this callback. Withdraw even if the later PTE install must park.
        let grant = unsafe {
            root.resolve_fault(task, va, access, Page::export, Page::import, |base| {
                let mut slot = self.tables.try_write().expect("exclusive COW");
                replaced = slot.as_mut().expect("active root").clear_fork(base);
                #[cfg(session_write_probe)]
                session::local().cow_splits.fetch_add(1, Relaxed);
            })
        }?;
        Tables::validate(va, access, &grant.info)?;
        // Fault-around: speculatively collect up to 15 adjacent already-exported
        // pages within the same 2 MiB leaf table (64 KiB window) before acquiring
        // the exclusive page-table lock, cutting repeat/shared-lib #PF traps.
        const FAULT_AROUND: usize = 15;
        let mut extras: [Option<(u64, HardwareAdmission)>; FAULT_AROUND] =
            [const { None }; FAULT_AROUND];
        let base = va & !4095;
        let leaf_end = (base & !((1u64 << 21) - 1)) + (1u64 << 21);
        let prefault_access = if access == Access::Write {
            Access::Read
        } else {
            access
        };
        let next = base.saturating_add(4096);
        // A protection fault on a present COW leaf changes just that PTE.
        // Adjacent pages had their fault-around opportunity on first touch.
        // A backend without hardware dirty bits traps the first store
        // for publication. Read-only neighbors cannot amortize that trap.
        let publication_fault = access == Access::Write
            && !arch::HARDWARE_DIRTY
            && grant.write.as_ref().is_some_and(|w| w.needs_publication());
        let extra_count = if replaced || publication_fault || next >= leaf_end {
            0
        } else {
            let count = FAULT_AROUND.min(((leaf_end - next) / 4096) as usize);
            // SAFETY: this same mapping reader covers leaf publication.
            unsafe { root.resolve_neighbors(task, base, prefault_access, &mut extras[..count]) }
        };
        self.with_leaves(va, |leaves, writes, pin| {
            Tables::map_batch(
                leaves,
                writes,
                &pin.pending,
                va,
                grant,
                &mut extras[..extra_count],
            )
        })
    }

    fn with_leaves(
        &self,
        va: u64,
        install: impl FnOnce(Table<'_>, &mut HardwareWrites, &Pin) -> Result<(), MemoryError>,
    ) -> Result<(), MemoryError> {
        let mut prepared;
        let mut slot = self.tables.write_or_wait().map_err(busy(va))?;
        let mut tables = slot.as_mut().expect("active root");
        let mut level = Table::root(&tables.root).walk(va);
        if level.block(va) {
            arch::refresh(va);
            return Ok(());
        }
        if level.shift != 12 {
            let shift = level.shift;
            let root = tables.root.clone();
            drop(slot);
            // The mapping reader excludes a root replacement. Another
            // installer may fill the missing path while we allocate.
            prepared = Prepared::new(root, shift)?;
            slot = self.tables.write_or_wait().map_err(busy(va))?;
            tables = slot.as_mut().expect("active root");
            level = prepared.install(&tables.root, va);
            if level.block(va) {
                arch::refresh(va);
                return Ok(());
            }
        }
        install(level, &mut tables.writes, &tables.root)
    }
}

// Each leaf only names authorized user RAM. Assembly reports the uncopied
// suffix at the faulting operand, with no Rust reference to the user's alias. The assembly
// handlers recognize only the faulting user-side instructions, never the
// kernel source or destination. No callback or wait occurs in a fixup.
unsafe extern "C" {
    fn trames_get_user(dst: *mut u8, user: u64, len: usize) -> usize;
    fn trames_put_user(user: u64, src: *const u8, len: usize) -> usize;
}
impl Space {
    // A restartable kernel store must not publish a prefix then park.
    // Check the real PTEs under one mapping permit. Only an absent leaf or
    // a write promotion needs the ordinary fault path. A fault may allocate
    // or yield, so release the table reader before servicing it.
    fn prepare_store(
        &self,
        root: &RootRead<'_>,
        task: &HardwareFault<'_>,
        mut at: u64,
        end: u64,
    ) -> Result<(), MemoryError> {
        while at < end {
            let held = self.tables.read_or_wait().map_err(busy(at))?;
            let table = Table::root(&held.as_ref().expect("active root").root);
            let leaves = table.walk(at);
            // Bound this shared table loan to the current 2 MiB span.
            let limit = end.min((at | ((1 << 21) - 1)) + 1);
            if leaves.block(at) {
                at = limit;
                continue;
            }
            if leaves.shift == 12 {
                while at < limit {
                    let pte = leaves.slot(at);
                    // SAFETY: this reader pins the aligned leaf until drop.
                    if pte.load(Relaxed) == 0 || !unsafe { Tables::writable(pte.as_ptr()) } {
                        break;
                    }
                    at = (at | 4095) + 1;
                }
            }
            drop(held);
            if at < limit {
                self.install_fault(root, task, at, Access::Write)?;
                at = (at | 4095) + 1;
            }
        }
        Ok(())
    }

    fn transfer_current(
        &self,
        task: &HardwareFault<'_>,
        va: u64,
        len: usize,
        access: Access,
        mut transfer: impl FnMut(usize) -> usize,
    ) -> Result<bool, MemoryError> {
        if len == 0 {
            return Ok(true);
        }
        if va >= arch::USER_END || len as u64 > arch::USER_END - va {
            return Err(MemoryError::InvalidRange);
        }
        // Dispatch came from task.mm().state. Only the local CPU's
        // registration distinguishes this root from a remote address space.
        if !self.users.current(session::trames_guest_cpu()) {
            return Ok(false);
        }
        #[cfg(session_write_probe)]
        let copied = || {
            let stats = &session::local().translations;
            let bytes = if access == Access::Write {
                &stats.to_user
            } else {
                &stats.from_user
            };
            bytes.fetch_add(len, Relaxed);
        };
        if access == Access::Write && len > 4096 - (va as usize & 4095) {
            // A partial store cannot be replayed after a provider wait.
            let root = task.mm().read_root().map_err(|wait| wait.fault(va))?;
            self.prepare_store(&root, task, va, va + len as u64)?;
            let left = transfer(0);
            if left != 0 {
                return Err(MemoryError::Permission {
                    address: va + (len - left) as u64,
                    access,
                });
            }
        } else {
            // The exception fixup reports the suffix, so a miss on page N
            // never re-reads the preceding N-1 pages from a racing writer.
            let mut left = transfer(0);
            while left != 0 {
                let done = len - left;
                let address = va + done as u64;
                let root = task.mm().read_root().map_err(|wait| wait.fault(address))?;
                self.install_fault(&root, task, address, access)?;
                let next = transfer(done);
                if next == left {
                    return Err(MemoryError::Permission { address, access });
                }
                left = next;
            }
        }
        #[cfg(session_write_probe)]
        copied();
        Ok(true)
    }
}
impl ExecutionState for Space {
    fn read_current(
        &self,
        task: &HardwareFault<'_>,
        address: u64,
        bytes: &mut [u8],
    ) -> Result<bool, MemoryError> {
        self.transfer_current(task, address, bytes.len(), Access::Read, |done| {
            let rest = &mut bytes[done..];
            // SAFETY: only the user source may fault. The kernel slice
            // and the hardware copy cursor are live for this call only.
            unsafe { trames_get_user(rest.as_mut_ptr(), address + done as u64, rest.len()) }
        })
    }
    fn write_current(
        &self,
        task: &HardwareFault<'_>,
        address: u64,
        bytes: &[u8],
    ) -> Result<bool, MemoryError> {
        self.transfer_current(task, address, bytes.len(), Access::Write, |done| {
            let rest = &bytes[done..];
            // SAFETY: the kernel source has no user alias. Cross-page
            // writes still resolve every potentially sleeping fault first.
            unsafe { trames_put_user(address + done as u64, rest.as_ptr(), rest.len()) }
        })
    }
    fn atomic_current(
        &self,
        task: &HardwareFault<'_>,
        address: u64,
        len: usize,
        operation: trames_memory::AtomicOp,
    ) -> Result<Option<u128>, MemoryError> {
        // AArch64 exclusive instructions have no unprivileged LDTR form.
        // Use the pinned RAM of the real leaf on both boards. The table
        // loan serializes replacement and dirty harvest, not user writes.
        if !matches!(len, 1 | 2 | 4 | 8 | 16)
            || !address.is_multiple_of(len as u64)
            || address >= arch::USER_END
        {
            return Err(MemoryError::InvalidRange);
        }
        if (len == 16 && cfg!(target_arch = "x86_64"))
            || !self.users.current(session::trames_guest_cpu())
        {
            return Ok(None);
        }
        // A COW split must never encounter a reader of the outgoing leaf.
        let root = task.mm().read_root().map_err(|wait| wait.fault(address))?;
        let attempt = || -> Result<_, MemoryError> {
            let tables = self.tables.read_or_wait().map_err(busy(address))?;
            let level = Table::root(&tables.as_ref().expect("active root").root).walk(address);
            if level.shift != 12 && !level.block(address) {
                return Ok(None);
            }
            let entry = level.slot(address);
            let leaf = entry.load(Relaxed);
            if !level.block(address) && !arch::user_read_write(leaf) {
                return Ok(None);
            }
            let pa = arch::descriptor_pa(leaf, level.shift)
                + (address & ((1 << level.shift) - 1) & !4095);
            let offset = session::ram::offset(pa).expect("pinned RAM page");
            let ptr = (crate::DIRECT + offset + (address & 4095)) as *mut u8;
            // SAFETY: the aligned operand fits within this writable leaf.
            // No pointer outlives the table read or enters a continuation.
            let (old, written) = unsafe { operation.on_pinned_ram(ptr, len) };
            if written {
                arch::dirty_alias(entry);
            }
            Ok(Some(old))
        };
        if let Some(value) = attempt()? {
            return Ok(Some(value));
        }
        self.install_fault(&root, task, address, Access::Write)?;
        attempt()?.map(Some).ok_or(MemoryError::Permission {
            address,
            access: Access::Read,
        })
    }
    fn concurrent_mappings(&self) -> bool {
        true
    }
    fn sole_hardware_user(&self) -> bool {
        !self.users.revoke_parked(Some(session::trames_guest_cpu()))
    }

    fn invalidate_mappings(&self, ranges: &[Range<u64>]) -> Result<MappingWithdrawal, MemoryError> {
        // The mm writer excludes installation. Running peers can still
        // finish a store until the descriptor is broken and acknowledged.
        #[cfg(session_write_probe)]
        session::local().mapping_edits.fetch_add(1, Relaxed);
        let mut slot = self.tables.try_write().expect("exclusive mapping edit");
        let Some(tables) = slot.as_mut() else {
            return Ok(0.into());
        };
        assert!(!tables.admission.has_readers());
        let mut retired = Vec::new();
        let mut defer = false;
        let delayed = &mut defer;
        let held = &mut retired;
        let removed = tables.remove(ranges, true, move || {
            if arch::BROADCAST_REVOKE {
                return None;
            }
            // The issuer is in the kernel and can no longer use an old
            // user address. Force revalidation of its resident root without
            // making it a peer in its own acknowledgement barrier.
            let cpu = session::trames_guest_cpu();
            if self.users.current(cpu) {
                self.users.leave(cpu);
            }
            *delayed = self.users.revoke_parked(None);
            (*delayed).then_some(held)
        });
        for range in ranges {
            tables.writes.remove_range(range.clone());
        }
        let generation = tables.root.generation();
        drop(slot);
        if !removed {
            // A second edit may still depend on a prior translation.
            return Ok(MappingWithdrawal {
                generation: 0,
                wait: self.users.pending(),
            });
        }
        if !defer {
            return Ok(0.into());
        }
        let wait = self.users.withdraw(retired);
        Ok(MappingWithdrawal {
            generation: if wait.is_some() { generation } else { 0 },
            wait,
        })
    }

    fn complete_mapping_edit(&self, generation: u64) -> Result<(), MemoryError> {
        if generation != 0 {
            self.users.notify(super::mapping_ipi);
        }
        Ok(())
    }
    fn invalidate_instructions(&self) {
        arch::sync_code();
    }
    fn harvest_hardware_writes(&self, mark: &mut dyn FnMut(u64)) -> bool {
        let mut aliases = false;
        self.joined(|tables| {
            // A dormant root may still describe an older mapping generation.
            if tables.root.pending.swap(false, Relaxed) {
                aliases = tables.writes.has_write_aliases();
                tables.harvest(mark);
            }
        });
        aliases
    }
    fn reclaim_joined_translations(&self) -> bool {
        assert!(!self.users.any_except(None));
        let mut slot = self.tables.try_write().expect("joined address space");
        if let Some(tables) = slot.as_ref() {
            assert!(!tables.admission.has_readers());
            self.retire_binding();
        }
        let old = slot.take();
        drop(slot);
        if let Some(tables) = old {
            assert!(!tables.root.pending.load(Relaxed));
            drop(tables);
        }
        true
    }
    fn release_joined_mappings(&self, range: Range<u64>) {
        self.joined(|tables| {
            // Sleeping CPUs may not reenter for a long time. Return their
            // pins now, but leave version and publication validation intact.
            assert!(!tables.root.pending.load(Relaxed));
            tables.withdraw(core::iter::once(range.clone()));
        });
    }
}

pub(crate) struct Tables {
    root: Arc<Pin>,
    writes: HardwareWrites,
    admission: Arc<Gate<false>>,
    version: u64,
    publication: HardwarePublication,
}
impl Tables {
    fn new(read: &RootRead<'_>) -> Result<Self, MemoryError> {
        Ok(Self {
            root: Pin::new()?,
            writes: HardwareWrites::with_dirty_tracking(),
            admission: read.admission(),
            version: read.mm().hardware_generation(),
            publication: read.mm().hardware_publication(),
        })
    }
    fn harvest(&self, mark: &mut dyn FnMut(u64)) {
        use core::sync::atomic::AtomicU64;
        let mut changed = self.writes.harvest_shmem(|base, count| {
            let leaves = Table::root(&self.root).walk(base);
            debug_assert_eq!(leaves.shift, 12);
            let mut bits = 0u64;
            for i in 0..count {
                let slot = leaves.slot(base + (i as u64) * 4096);
                if arch::take_dirty(slot) == Some(true) {
                    bits |= 1 << i;
                }
            }
            #[cfg(session_write_probe)]
            {
                session::local().write_candidates.fetch_add(count, Relaxed);
                session::local()
                    .write_marks
                    .fetch_add(bits.count_ones() as usize, Relaxed);
            }
            bits
        });
        let mark = &mut |va| self.writes.record_dirty(va, mark);
        for (base, mask) in self.writes.tracked_chunks() {
            #[cfg(session_write_probe)]
            let mark = &mut {
                session::local().write_candidates.fetch_add(
                    mask.iter().map(|w| w.count_ones() as usize).sum(),
                    core::sync::atomic::Ordering::Relaxed,
                );
                |va| {
                    session::local()
                        .write_marks
                        .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                    mark(va)
                }
            };
            let leaves = Table::root(&self.root).walk(base);
            assert_eq!(leaves.shift, 12, "tracked writer has a retained leaf table");
            let page = leaves.page.pointer().cast::<AtomicU64>();
            changed |= trames_execution::memory::dirty::harvest_chunk(
                base,
                mask,
                |index| {
                    // SAFETY: aligned, pinned PTEs. No installer or user
                    // can run until changed permissions have been published.
                    arch::take_dirty(unsafe { &*page.add(index) })
                },
                mark,
            );
        }
        if changed {
            self.root.revoke();
        }
    }
    fn remove<'a>(
        &mut self,
        ranges: &[Range<u64>],
        live: bool,
        after_break: impl FnOnce() -> Option<&'a mut Vec<Retired>>,
    ) -> bool {
        let root = Table::root(&self.root);
        let mut changed = false;
        let writes = (live && self.writes.tracks_files()).then_some(&self.writes);
        root.clear(0, ranges, &mut changed, writes);
        if changed {
            self.root.revoke();
            let mut held = after_break();
            root.prune(0, ranges, &self.root, &mut held);
        }
        changed
    }
    fn withdraw(&mut self, ranges: impl IntoIterator<Item = Range<u64>>) {
        for range in ranges {
            if !range.is_empty() {
                self.writes.remove_range(range.clone());
                self.remove(core::slice::from_ref(&range), false, || None);
            }
        }
    }
    fn synchronize(&mut self, mm: &Mm) -> bool {
        let version = mm.hardware_generation();
        if self.version == version && mm.hardware_publication_matches(&self.publication) {
            return true;
        }
        // Same joined journal as Hosted. COW, replaced publication domains
        // and expired histories require dropping the entire detached root.
        let Some(ranges) = mm.hardware_sync_ranges(self.version, self.publication.identity().0)
        else {
            return false;
        };
        if !ranges.is_empty() {
            self.withdraw(ranges);
        }
        self.version = version;
        self.publication = mm.hardware_publication();
        true
    }
    // Only the faulting CPU can be attached. Keep all ancestor pages
    // intact as the root is live. Reclaim empty branches at the next join.
    fn clear_fork(&mut self, base: u64) -> bool {
        let leaves = Table::root(&self.root).walk(base);
        if leaves.shift != 12 && !leaves.block(base) {
            return false;
        }
        let slot = leaves.slot(base);
        let word = slot.load(Relaxed);
        if word != 0 {
            let old = LeafPin(arch::descriptor_pa(word, leaves.shift));
            // SAFETY: split holds exclusive mapping admission until return.
            unsafe { Self::install(slot.as_ptr(), base, 0, false) };
            leaves.decrement();
            // install(0) has invalidated the faulting CPU. An architecture
            // without broadcast must also retire dormant translations here.
            if !arch::BROADCAST_REVOKE {
                self.root.revoke();
            }
            self.writes.replace(base, None);
            drop(old);
        }
        word != 0
    }

    // Validate the primary access before reserving or linking any
    // missing levels. A speculative neighbor may be skipped independently.
    fn validate(
        va: u64,
        access: Access,
        info: &trames_memory::HardwarePageInfo,
    ) -> Result<(), MemoryError> {
        let p = info.permissions;
        if (!p.read && !p.execute) || (access == Access::Write && !info.writable) {
            return Err(MemoryError::Permission {
                address: va,
                access,
            });
        }
        Ok(())
    }

    fn map_shmem(
        leaves: Table<'_>,
        writes: &mut HardwareWrites,
        pin: &Pin,
        base: u64,
        access: Access,
        grant: &trames_memory::shmem::ShmemAdmission<trames_shared::ResidentFrames>,
    ) -> bool {
        // The table writer also serializes withdrawal. Check before any
        // writer registration, pin or leaf change, including on read faults.
        if !grant.is_current() {
            return false;
        }
        // The old binding cannot cross a leaf table. Only a real dirty
        // PTE for this same offset AND physical lane can seed its alias.
        let prior = if grant.writable {
            let previous = writes.prior_shmem(base, grant).and_then(|at| {
                let table = Table::root(pin).walk(at);
                (table.shift == 12).then_some((table, at))
            });
            writes.bind_shmem(base, grant);
            if !arch::HARDWARE_DIRTY && access == Access::Write {
                pin.pending.store(true, Relaxed);
            }
            previous
        } else {
            None
        };
        for (i, frame) in grant.frames.as_slice().iter().enumerate() {
            let va = base + i as u64 * 4096;
            let slot = leaves.slot(va);
            let old = slot.load(Relaxed);
            let pa = frame.physical_address();
            let written = (!arch::HARDWARE_DIRTY && i == 0 && access == Access::Write)
                || prior.is_some_and(|(table, at)| {
                    let leaf = table.slot(at + i as u64 * 4096).load(Relaxed);
                    arch::removed_dirty(leaf) == Some(true) && arch::descriptor_pa(leaf, 12) == pa
                });
            if old == 0 {
                let pfn = session::ram::descriptor(pa).expect("resident file frame");
                // SAFETY: the grant pins this lane of the physical run.
                unsafe {
                    pfn.pin(|| LeafOwner::Shmem {
                        _frame: frame.clone(),
                    })
                };
                leaves.increment();
            } else {
                assert_eq!(arch::descriptor_pa(old, 12), pa);
                // Never downgrade another CPU's concurrent promotion.
                if !grant.writable
                    || (!arch::HARDWARE_DIRTY && !written)
                    || unsafe { Self::writable(slot.as_ptr()) }
                {
                    if i == 0 {
                        arch::refresh(va);
                    }
                    continue;
                }
            }
            // SAFETY: the PFN and any writer membership precede the PTE.
            unsafe {
                Self::install(
                    slot.as_ptr(),
                    va,
                    Self::shmem_leaf(pa, grant.writable, written),
                    false,
                )
            };
        }
        true
    }

    fn map_in_leaves(
        leaves: Table<'_>,
        writes: &mut HardwareWrites,
        pending: &AtomicBool,
        va: u64,
        grant: HardwareAdmission,
        skip_mapped: bool,
    ) -> Result<(), MemoryError> {
        let p = grant.info.permissions;
        let slot = leaves.slot(va);
        let old = slot.load(Relaxed);
        let pa = grant.owner.physical_address();
        if old != 0 {
            if skip_mapped {
                return Ok(());
            }
            // No address replacement is legal under concurrent mapping
            // readers. Only a write promotion may change a live descriptor.
            // In particular, a late read fault cannot undo a peer's store.
            assert_eq!(arch::descriptor_pa(old, 12), pa);
            // SAFETY: the leaf table is pinned and writers are serialized.
            if !grant.info.writable || unsafe { Self::writable(slot.as_ptr()) } {
                arch::refresh(va);
                return Ok(());
            }
        }
        let leaf = Self::leaf(pa, p.read, grant.info.writable, p.execute);
        let frame = if old == 0 {
            let frame = session::ram::descriptor(pa).ok_or(MemoryError::InvalidRange)?;
            assert!(frame.table_shift().is_none());
            Some(frame)
        } else {
            None
        };
        if !arch::HARDWARE_DIRTY && grant.write.as_ref().is_some_and(|w| w.needs_publication()) {
            pending.store(true, Relaxed);
        }
        writes.replace(va & !4095, grant.write);
        if let Some(frame) = frame {
            // SAFETY: the grant pins this page. Each new PTE contributes
            // one pin. Promotions retain the original pin.
            unsafe {
                frame.pin(|| LeafOwner::Storage {
                    _owner: grant.owner,
                })
            };
            leaves.increment();
        }
        // SAFETY: physical pin and writer membership precede permission.
        unsafe { Self::install(slot.as_ptr(), va, leaf, p.execute) };
        Ok(())
    }

    fn map_batch(
        leaves: Table<'_>,
        writes: &mut HardwareWrites,
        pending: &AtomicBool,
        va: u64,
        grant: HardwareAdmission,
        extras: &mut [Option<(u64, HardwareAdmission)>],
    ) -> Result<(), MemoryError> {
        Self::map_in_leaves(leaves, writes, pending, va, grant, false)?;
        for item in extras.iter_mut() {
            if let Some((next, extra)) = item.take() {
                let _ = Self::map_in_leaves(leaves, writes, pending, next, extra, true);
            }
        }
        Ok(())
    }
}

impl Drop for Tables {
    fn drop(&mut self) {
        // Dormant CPUs hold only the physical root, never the mm. Leave the
        // supervisor half intact and break the user half before returning
        // any subordinate storage, including on failed full revalidation.
        self.remove(&[0..arch::USER_END], false, || None);
    }
}

/// A CPU registration covers use of this mm, never a mapping reader or a
/// task snapshot. A synchronous syscall can retain it, but crossing a
/// withdrawal requires leaving the slot and revalidating the resident root.
pub(super) struct Active {
    space: Arc<Space>,
    cpu: usize,
}

impl Drop for Active {
    fn drop(&mut self) {
        let cpu = self.cpu;
        debug_assert_eq!(cpu, session::trames_guest_cpu());
        #[cfg(session_write_probe)]
        self.space.walkers.with(|w| {
            assert!(core::mem::replace(&mut w.active[cpu], false));
            w.count -= 1;
        });
        self.space.users.park(cpu);
    }
}

impl Active {
    pub(super) fn space(&self) -> &Space {
        &self.space
    }

    pub(super) fn matches(&self, mm: &Mm, resident: &Resident) -> bool {
        self.space.users.current(self.cpu)
            && mm.uses_execution_state(self.space.as_ref())
            && resident.matches(mm)
    }

    pub(super) fn install(mm: &Mm, pc: u64, resident: &mut Resident) -> Result<Self, MemoryError> {
        let space = mm
            .execution_state::<Space>()
            .ok_or(MemoryError::InvalidRange)?;
        let cpu = session::trames_guest_cpu();
        // The original task reference protects this mm against joined
        // replacement. The per-CPU CAS excludes live withdrawal without
        // acquiring a shared installation reader or examining page tables.
        // Dormant registrations can outlive a switch to another root.
        // Never announce this CPU as a live user of that old translation.
        if resident.installed(&space) && space.users.resume(cpu) {
            if resident.resume(&space, mm) {
                #[cfg(session_write_probe)]
                session::local().translations.resumes.fetch_add(1, Relaxed);
                Self::running(mm, &space, resident, cpu);
                return Ok(Self { space, cpu });
            }
            space.users.leave(cpu);
        }
        let result = {
            let read = mm.read_root().map_err(|wait| wait.fault(pc))?;
            Self::admit(&read, &space, pc, resident, cpu)
        };
        if let Err(error) = result {
            // A root change can need older users to relinquish this mm.
            // Neither the installation reader nor the table loan is held.
            space.users.notify(super::mapping_ipi);
            return Err(error);
        }
        Ok(Self { space, cpu })
    }

    fn admit(
        read: &RootRead<'_>,
        space: &Arc<Space>,
        pc: u64,
        resident: &mut Resident,
        cpu: usize,
    ) -> Result<(), MemoryError> {
        if !resident.resume(space, read.mm()) {
            #[cfg(session_write_probe)]
            session::local().translations.indexes.fetch_add(1, Relaxed);
            Self::install_tables(read, pc, space, resident)?;
        }
        space.users.enter(cpu);
        Self::running(read.mm(), space, resident, cpu);
        Ok(())
    }
    fn running(mm: &Mm, space: &Space, resident: &Resident, cpu: usize) {
        #[cfg(not(session_write_probe))]
        let _ = (space, cpu);
        let pin = resident.pin();
        #[cfg(session_write_probe)]
        {
            let root = pin.page.physical_address();
            space.walkers.with(|w| {
                if w.count == 0 {
                    w.root = root;
                } else {
                    assert_eq!(w.root, root, "concurrent walkers must share a root");
                    session::local().shared_roots.fetch_add(1, Relaxed);
                }
                assert!(!core::mem::replace(&mut w.active[cpu], true));
                w.count += 1;
            });
            session::local().installs.fetch_add(1, Relaxed);
        }
        // Only a joined commit can clear these flags. The permission
        // acquired above lasts until finish_execution or an explicit detach.
        if arch::HARDWARE_DIRTY && !pin.pending.load(Relaxed) {
            pin.pending.store(true, Relaxed);
        }
        mm.mark_private_writes();
    }

    fn install_tables(
        read: &RootRead<'_>,
        pc: u64,
        space: &Arc<Space>,
        resident: &mut Resident,
    ) -> Result<(), MemoryError> {
        let current = |tables: &Tables| {
            tables.version == read.mm().hardware_generation()
                && read.mm().hardware_publication_matches(&tables.publication)
        };
        let slot = space.tables.read_or_wait().map_err(busy(pc))?;
        if let Some(tables) = slot.as_ref().filter(|t| current(t)) {
            resident.enter(tables, space);
            return Ok(());
        }
        drop(slot);
        let mut slot = space.tables.write_or_wait().map_err(busy(pc))?;
        if let Some(tables) = slot.as_mut() {
            if !current(tables) {
                // Atomic promotion excludes all other installers of the mm.
                // Retire the cache token before touching an old binding,
                // including failure to allocate its replacement.
                let kept = read
                    .replace_root(|| {
                        if let Some(wait) = space.users.withdraw(Vec::new()) {
                            return Err(wait);
                        }
                        space.retire_binding();
                        Ok(tables.synchronize(read.mm()))
                    })
                    .and_then(core::convert::identity)
                    .map_err(|wait| {
                        #[cfg(session_write_probe)]
                        session::local().translations.drains.fetch_add(1, Relaxed);
                        wait.fault(pc)
                    })?;
                if !kept {
                    *slot = None;
                }
            }
        }
        if slot.is_none() {
            *slot = Some(Tables::new(read)?);
        }
        resident.enter(slot.as_ref().unwrap(), space);
        Ok(())
    }
}

#[cfg(session_scatter_probe)]
#[path = "user_table_probe.rs"]
mod user_table_probe;
#[cfg(session_scatter_probe)]
pub(crate) use user_table_probe::probe_user_tables;
