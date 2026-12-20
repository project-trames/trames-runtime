// SPDX-License-Identifier: GPL-3.0-or-later
//! Worker-local rows, recycled only within their immutable snapshot generation.
use super::*;
/// View-only read address; never reused as a hardware-protected NativeOperand.
/// Coordinator Translation stays 24B; worker rows grow from 24B to 32B.
#[derive(Clone, Copy, Debug)]
pub(super) struct Entry {
    pub(super) tag: u64,
    pub(super) frame: usize,
    pub(super) cpu: usize,
    pub(super) read_data: usize,
}
impl Entry {
    pub(super) const RAW: usize = 1;
    pub(super) const WRITE_GRANT: usize = 2;
    pub(super) const VALID: u64 = crate::Translation::VALID;
    pub(super) const RESIDENT: u64 = crate::Translation::RESIDENT;
    pub(super) const READ_SHIFT: u32 = 6;
    pub(super) const CHECK_SHIFT: u32 = 8;
    pub(super) const SOFTWARE_READ: u64 = 1024;
    pub(super) const CANONICAL: u64 = 2048;
    // Coordinator BACKED bit is unused in worker hardware accessors.
    pub(super) const STRIPED: u64 = 8;
    pub(super) const EMPTY: Self = Self {
        tag: 0,
        frame: 0,
        cpu: 0,
        read_data: 0,
    };
    pub(super) fn new(
        base: u64,
        frame: &Frame,
        permissions: Permissions,
        backed: bool,
        cpu: usize,
    ) -> Self {
        // Both explicit slots and pinned anonymous frames have stable
        // addresses. Keep all bits, including EL1 high VAs and TBI tags.
        let old = crate::Translation::new(
            base,
            frame as *const Frame as usize,
            permissions,
            backed,
            cpu,
        );
        Self {
            tag: old.tag,
            frame: old.frame,
            cpu: old.cpu,
            read_data: 0,
        }
    }
    #[inline(always)]
    fn hardware(self) -> crate::Translation {
        crate::Translation {
            tag: self.tag,
            frame: self.frame,
            cpu: self.cpu & !3,
        }
    }
    #[inline(always)]
    pub(super) fn matches(self, base: u64, access: u64) -> bool {
        self.hardware().matches(base, access)
    }
    #[inline(always)]
    pub(super) fn access_bit(access: Access) -> u64 {
        crate::Translation::access_bit(access)
    }
    /// # Safety
    /// Original CPU alias bounds/region ownership, never read_data.
    #[inline(always)]
    pub(super) unsafe fn read<const N: usize>(self, offset: usize) -> Option<[u8; N]> {
        unsafe { self.hardware().read(offset) }
    }
    /// # Safety
    /// Original CPU alias writable bounds and exclusive region ownership.
    #[inline(always)]
    pub(super) unsafe fn write<const N: usize>(self, offset: usize, bytes: [u8; N]) -> bool {
        unsafe { self.hardware().write(offset, bytes) }
    }
    /// # Safety
    /// Checked read permission and one-page bounds in this live immutable View.
    /// Qualification pins the initialized private allocation for the epoch.
    #[inline(always)]
    pub(super) unsafe fn private_read<const N: usize>(
        self,
        mode: PrivateMode,
        offset: usize,
    ) -> Option<[u8; N]> {
        if self.tag & ((mode as u64) << Self::READ_SHIFT) == 0 {
            return None;
        }
        // No reference into guest RAM is constructed. Exclusive/immutable
        // admission supplies the original CPU ownership, not a new policy.
        Some(unsafe {
            core::ptr::read_unaligned(self.read_data.wrapping_add(offset) as *const [u8; N])
        })
    }
}
// JIT fastmem still executes checked software operands between native blocks.
// Only the translator asks for this cache over physically mapped storage.
const FASTMEM_TRANSLATION_SLOTS: usize = 64;

// Keep only the hot slice and one pointer in the execution context.
// All owner tracking and revocation state follows the software cache.
#[repr(C)]
pub(super) struct Operands {
    pub(super) entries: Box<[Cell<Translation>]>,
    pub(super) loans: Box<Loans>,
}

pub(super) struct Loans {
    // Travels with these exact rows even when the actor parks or retires.
    pub(super) epoch: u64,
    owners: core::cell::RefCell<Vec<Option<Arc<Frame>>>>,
    dirty_entries: Box<[Cell<u64>]>,
    dirty_owners: Box<[Cell<u64>]>,
    pub(super) aliases: mmu::Cache,
    pub(super) raw_writes: core::cell::RefCell<BTreeMap<u64, crate::PageWriter>>,
    pub(super) read_leases: core::cell::RefCell<BTreeMap<(u64, usize), Box<ReadLease>>>,
    pub(super) scope: Option<crate::InterpreterScope>,
}
/// Only a live software operand table can leave raw translations outstanding.
/// The actor begins before rows are borrowed and retires after the last loan.
/// A spare table or a hardware-only View has no software publication slot.
pub(super) struct ActiveOperands {
    pub(super) actor: mapping::Actor,
    rows: Operands,
}

impl ActiveOperands {
    pub(super) fn acquire(snapshot: &Snapshot) -> Self {
        // Publish before registration. The first reader cannot borrow an
        // anonymous frame until it has also entered the mm read side.
        let translations = snapshot.translations.get_or_publish(Default::default);
        let actor = translations.mapping.register(&translations.tlb_epoch);
        let mut rows = translations.take_operands(actor.epoch(), snapshot.hardware());
        rows.loans.epoch = actor.epoch();
        Self { actor, rows }
    }
}

impl core::ops::Deref for ActiveOperands {
    type Target = Operands;
    fn deref(&self) -> &Self::Target {
        &self.rows
    }
}
impl core::ops::DerefMut for ActiveOperands {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.rows
    }
}

impl Operands {
    fn new(slots: usize) -> Self {
        assert!(slots.is_power_of_two() && (64..=4096).contains(&slots));
        let words = slots >> 6;
        Self {
            entries: (0..slots).map(|_| Cell::new(Translation::EMPTY)).collect(),
            loans: Box::new(Loans {
                epoch: 0,
                owners: core::cell::RefCell::new((0..slots).map(|_| None).collect()),
                dirty_entries: (0..words).map(|_| Cell::new(0)).collect(),
                dirty_owners: (0..words).map(|_| Cell::new(0)).collect(),
                aliases: mmu::Cache::default(),
                raw_writes: Default::default(),
                read_leases: Default::default(),
                scope: None,
            }),
        }
    }
    #[inline(always)]
    fn slot_index(&self, base: u64) -> usize {
        ((base >> 12) ^ (base >> 22)) as usize & (self.entries.len() - 1)
    }
    #[inline(always)]
    pub(super) fn entry(&self, base: u64) -> &Cell<Translation> {
        let slot = self.slot_index(base);
        // SAFETY: Operands::new is the only constructor. The nonempty
        // power-of-two length bounds slot_index, including after reuse.
        unsafe { self.entries.get_unchecked(slot) }
    }
    #[inline(always)]
    fn mark_entry(&self, base: u64) {
        let slot = self.slot_index(base);
        let word = &self.loans.dirty_entries[slot >> 6];
        word.set(word.get() | (1u64 << (slot & 63)));
    }
    pub(super) fn dirty_slots(&self) -> impl Iterator<Item = usize> + '_ {
        self.loans
            .dirty_entries
            .iter()
            .enumerate()
            .flat_map(|(w, cell)| {
                let mut bits = cell.get();
                core::iter::from_fn(move || {
                    if bits == 0 {
                        return None;
                    }
                    let bit = bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    Some((w << 6) | bit)
                })
            })
    }
    fn clear_owners(&mut self) {
        let owners = self.loans.owners.get_mut();
        for (w, cell) in self.loans.dirty_owners.iter_mut().enumerate() {
            let mut bits = *cell.get_mut();
            if bits == 0 {
                continue;
            }
            *cell.get_mut() = 0;
            let base = w << 6;
            while bits != 0 {
                let bit = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                owners[base | bit] = None;
            }
        }
    }
    fn clear(&mut self) {
        for (w, cell) in self.loans.dirty_entries.iter_mut().enumerate() {
            let mut bits = *cell.get_mut();
            if bits == 0 {
                continue;
            }
            *cell.get_mut() = 0;
            let base = w << 6;
            while bits != 0 {
                let bit = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                *self.entries[base | bit].get_mut() = Translation::EMPTY;
            }
        }
        self.clear_owners();
    }
    fn replace_owner(&self, base: u64, owner: Option<Arc<Frame>>) -> Option<Arc<Frame>> {
        let slot = self.slot_index(base);
        let word = &self.loans.dirty_owners[slot >> 6];
        let mask = 1u64 << (slot & 63);
        let bits = word.get();
        if owner.is_none() && (bits & mask) == 0 {
            return None;
        }
        if owner.is_some() {
            word.set(bits | mask);
        } else {
            word.set(bits & !mask);
        }
        core::mem::replace(&mut self.loans.owners.borrow_mut()[slot], owner)
    }
}
/// Shared only by the software users of a mapping, including JIT fallback.
/// A hardware-only mapping has no journal, wait object, epoch or spare rows.
#[derive(Default)]
pub(super) struct Translations {
    pub(super) tlb_epoch: AtomicU64,
    pub(super) mapping: mapping::Publication,
    pub(super) tlbs: trames_shared::state::Slot<Vec<Operands>>,
}
impl Snapshot {
    pub(super) fn translations(&self) -> &Translations {
        self.translations.get().expect("active operand table")
    }
    pub(super) fn invalidate_tlb_epoch(&mut self) {
        if let Some(translations) = self.translations.get_mut() {
            translations.invalidate();
        }
    }
}
impl Translations {
    fn invalidate(&mut self) {
        let epoch = self.tlb_epoch.get_mut();
        *epoch = epoch.wrapping_add(1);
        if *epoch == 0 {
            drop(self.tlbs.replace(Vec::new()));
        } else {
            // This Snapshot is uniquely joined. Spare rows cannot be read
            // before take_operands sees the changed epoch and clears their tags.
            // Release their old exact owners now, before quota reclamation.
            let mut tables = self.tlbs.replace(Vec::new());
            for spare in &mut tables {
                spare.clear_owners();
            }
            drop(self.tlbs.replace(tables));
        }
    }
    /// # Safety
    /// Only the original complete idle admission may update this epoch through
    /// shared Snapshot ownership. Matching active rows must be invalidated and
    /// every admitted View retagged before any byte actor can resume.
    pub(super) unsafe fn invalidate_admitted_tlb_epoch(&self) -> u64 {
        let epoch = self.tlb_epoch.load(Ordering::Relaxed).wrapping_add(1);
        // One cold load/store, not an ordinary-access counter/RMW or fence.
        self.tlb_epoch.store(epoch, Ordering::Relaxed);
        if epoch == 0 {
            drop(self.tlbs.replace(Vec::new()));
        }
        epoch
    }
    fn take_operands(&self, actor_epoch: u64, physical: bool) -> Operands {
        if let Some(mut retired) = self.tlbs.with(Vec::pop) {
            if retired.loans.epoch != actor_epoch
                || retired.loans.epoch != self.tlb_epoch.load(Ordering::Relaxed)
            {
                retired.clear();
            }
            retired.loans.aliases = mmu::Cache::default();
            return retired;
        }
        Operands::new(if physical {
            FASTMEM_TRANSLATION_SLOTS
        } else {
            2048
        })
    }
}
impl View {
    #[inline]
    pub(super) fn operands(&self) -> &Operands {
        self.operands.as_ref().expect("software operand access")
    }

    /// Pin a cold anonymous metadata borrow through this access scope. An
    /// immutable borrow can outlive a collision in its software TLB row.
    pub(super) fn pin_frame(&self, frame: Arc<Frame>) -> &Frame {
        let pointer = Arc::as_ptr(&frame);
        self.scoped_frames
            .borrow_mut()
            .entry(Pin::Metadata(pointer as usize))
            .or_insert(frame);
        // SAFETY: heap allocation is owned by scoped_frames until the next
        // mutable boundary. No outstanding safe &Frame can cross that boundary.
        unsafe { &*pointer }
    }
    pub(super) fn install_translation(&self, mut entry: Translation) {
        let base = entry.tag & !(PAGE_SIZE - 1);
        let row = self.operands().entry(base);
        let old = row.get();
        if old.frame != entry.frame || old.tag & Translation::VALID == 0 {
            let owner = self
                .scoped_frames
                .borrow()
                .get(&Pin::Metadata(entry.frame))
                .cloned();
            if let Some(previous) = self.operands().replace_owner(base, owner) {
                self.pin_frame(previous);
            }
        }
        if old.cpu & Translation::WRITE_GRANT != 0 {
            if old.matches(base, Translation::VALID) {
                entry.cpu |= Translation::WRITE_GRANT;
            } else {
                self.retire_raw_page(old.tag & !(PAGE_SIZE - 1));
            }
        }
        self.operands().mark_entry(base);
        row.set(entry);
    }
    pub(super) fn retire_tlb(&mut self) {
        let Some(ActiveOperands {
            actor,
            rows: mut operands,
        }) = self.operands.take()
        else {
            return;
        };
        debug_assert!(operands.loans.raw_writes.get_mut().is_empty());
        operands.loans.scope = None;
        operands.loans.read_leases.get_mut().clear();
        if self.hardware_mode {
            operands.clear();
        }
        let translations = self.snapshot.translations();
        translations.mapping.unregister(&actor);
        // Cache retention only. Active views are never limited by this size.
        // Grow outside the gate, swap an empty buffer on first use, and let
        // overflow rows (including physical owners) drop after publication.
        const CACHE: usize = 64;
        let mut retired = Some(operands);
        let mut prepared = Vec::new();
        loop {
            if translations.tlbs.with(|spare| {
                if spare.capacity() == 0 {
                    if prepared.capacity() == 0 {
                        return false;
                    }
                    core::mem::swap(spare, &mut prepared);
                }
                if spare.len() < CACHE {
                    spare.push(retired.take().unwrap());
                }
                true
            }) {
                return;
            }
            prepared = Vec::with_capacity(CACHE);
        }
    }
    pub(super) fn clear_cached_page(&self, base: u64) {
        if self.operands.is_none() {
            return;
        }
        self.retire_raw_page(base);
        let row = self.operands().entry(base);
        if row.get().matches(base, Translation::VALID) {
            row.set(Translation::EMPTY);
            if let Some(owner) = self.operands().replace_owner(base, None) {
                self.pin_frame(owner);
            }
        }
    }
    pub(super) fn clear_tlb(&mut self) {
        self.retire_raw_writes();
        if let Some(operands) = &mut self.operands {
            operands.loans.scope = None;
            operands.clear();
            operands.loans.read_leases.get_mut().clear();
        }
        self.scoped_frames.get_mut().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn source() -> (Memory, Registry, u64) {
        let mut memory = Memory::default();
        let base = 0x1000_0000;
        memory.map(base, 32 * PAGE_SIZE, Permissions::RW).unwrap();
        (memory, Registry::default(), base)
    }
    #[test]
    fn table_covers_eight_mib_and_folds_four_mib_strides() {
        let table = Operands::new(2048);
        let pointers: BTreeSet<_> = (0..2048)
            .map(|i| table.entry(0x1000_0000 + i * PAGE_SIZE) as *const _ as usize)
            .collect();
        assert_eq!(pointers.len(), 2048);
        let table = Operands::new(1024);
        assert!(!core::ptr::eq(table.entry(0), table.entry(4 << 20)));
    }
    #[test]
    fn unchanged_snapshot_reuses_hot_rows_without_sharing_live_cells() {
        let (mut memory, mut registry, base) = source();
        let view = memory.parallel_view(&mut registry).unwrap();
        assert_eq!(view.read_array::<8>(base), Ok([0; 8]));
        let allocation = view.operands().entries.as_ptr();
        let tag = view.operands().entry(base).get().tag;
        let snapshot = view.snapshot.clone();
        let publication = view.publication.clone();
        let nodes = view.nodes.clone();
        drop(view);
        // Test the unchanged Snapshot's pool directly. An unrelated parallel
        // test can legitimately advance the process-wide backing revision,
        // making Memory::parallel_view refresh even this anonymous mapping.
        let view = View::new(&memory.owner.mm, snapshot, publication, nodes);
        assert_eq!(view.operands().entries.as_ptr(), allocation);
        assert_eq!(view.operands().entry(base).get().tag, tag);
        let clone = view.clone();
        assert_ne!(
            view.operands().entries.as_ptr(),
            clone.operands().entries.as_ptr()
        );
        clone.operands().entry(base).set(Translation::EMPTY);
        assert_eq!(view.operands().entry(base).get().tag, tag);
    }
    #[test]
    fn cached_rows_belong_to_the_registered_access_epoch() {
        let (mut memory, mut registry, base) = source();
        let view = memory.parallel_view(&mut registry).unwrap();
        let snapshot = view.snapshot.clone();
        let epoch = view.operands().loans.epoch;
        assert_eq!(view.read_array::<8>(base), Ok([0; 8]));
        assert_ne!(
            view.operands().entry(base).get().tag,
            Translation::EMPTY.tag
        );
        drop(view);
        // Simulate a publication between joining the domain and taking a
        // table from a newer reader. The snapshot's current epoch matches
        // the retired table, but the incoming actor has not observed it.
        let rows = snapshot
            .translations()
            .take_operands(epoch.wrapping_sub(1), false);
        assert_eq!(rows.entry(base).get().tag, Translation::EMPTY.tag);
    }
    #[test]
    fn inplace_permission_change_invalidates_a_recycled_table() {
        let (mut memory, mut registry, base) = source();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.write_array(base, [0x73; 8]).unwrap();
        drop(view);
        memory.commit_parallel().unwrap();
        let view = memory.parallel_view(&mut registry).unwrap();
        view.read_array::<8>(base).unwrap();
        let snapshot = Arc::as_ptr(&view.snapshot) as usize;
        let epoch = view.operands().loans.epoch;
        drop(view);
        memory
            .protect(base, 32 * PAGE_SIZE, Permissions::R)
            .unwrap();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        assert_eq!(
            Arc::as_ptr(&view.snapshot) as usize,
            snapshot,
            "exercise in-place refresh"
        );
        assert_ne!(view.operands().loans.epoch, epoch);
        assert_eq!(view.operands().entry(base).get().tag, 0);
        assert_eq!(view.read_array::<8>(base), Ok([0x73; 8]));
        assert_eq!(
            view.write_array(base, [0; 8]),
            Err(MemoryError::Permission {
                address: base,
                access: Access::Write
            })
        );
    }
    #[test]
    fn reclaimed_anonymous_rows_never_reuse_retired_frame_pointers() {
        let (mut memory, mut registry, base) = source();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.write_array(base, [0x91; 8]).unwrap();
        drop(view);
        memory.commit_parallel().unwrap();
        let view = memory.parallel_view(&mut registry).unwrap();
        view.read_array::<8>(base).unwrap();
        let epoch = view.operands().loans.epoch;
        drop(view);
        memory.unmap(base, PAGE_SIZE).unwrap();
        memory.reclaim_unused();
        memory.map(base, PAGE_SIZE, Permissions::RW).unwrap();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        assert_ne!(view.operands().loans.epoch, epoch);
        assert_eq!(view.read_array::<8>(base), Ok([0; 8]));
        view.write_array(base, [0x2a; 8]).unwrap();
        assert_eq!(view.read_array::<8>(base), Ok([0x2a; 8]));
    }
    #[test]
    fn hardware_access_never_checks_out_or_recycles_operand_tables() {
        for cow in [false, true] {
            let (mut memory, mut registry, base) = source();
            memory.prepare_hardware().unwrap();
            if cow {
                registry.use_hardware_cow();
            } else {
                registry.use_hardware();
            }
            let mut first = memory.parallel_view(&mut registry).unwrap();
            first.enable_hardware();
            let mut second = first.clone();
            let snapshot = first.snapshot.clone();
            assert!(first.operands.is_none() && second.operands.is_none());
            let cross = base + PAGE_SIZE - 2;
            first.write_array(base, [0xa5; 8]).unwrap();
            assert_eq!(second.read_array::<8>(base), Ok([0xa5; 8]));
            assert_eq!(second.native_read_array::<8>(base).unwrap(), [0xa5; 8]);
            second.write_array(cross, [0x31; 4]).unwrap();
            assert_eq!(first.read_array::<4>(cross), Ok([0x31; 4]));
            drop((first, second));
            assert!(snapshot.translations.get().is_none());
            assert!(snapshot.interpreter.is_none());
            assert!(!registry.shared.has_interpreter_pool());
            drop(snapshot);
            memory.commit_parallel().unwrap();
            assert_eq!(memory.read_array::<4>(cross), Ok([0x31; 4]));
        }
    }
    #[test]
    fn physical_actors_choose_operand_translation_independently() {
        let (mut memory, mut registry, base) = source();
        memory.prepare_hardware().unwrap();
        registry.use_hardware();
        let mut jit = memory.parallel_view(&mut registry).unwrap();
        assert!(!jit.hardware_mode && jit.operands.is_none());
        assert!(jit.snapshot.translations.get().is_none());
        jit.enable_fastmem();
        assert!(jit.snapshot.translations.get().is_some());
        assert!(jit.snapshot.interpreter.is_none());
        assert!(!registry.shared.has_interpreter_pool());
        let mut cpu = jit.clone();
        assert!(cpu.operands.is_some());
        cpu.enable_hardware();
        assert!(cpu.operands.is_none());
        jit.write_array(base, [31u8; 8]).unwrap();
        assert_eq!(cpu.read_array::<8>(base), Ok([31; 8]));
        let snapshot = cpu.snapshot.clone();
        drop(jit);
        assert_eq!(snapshot.translations().tlbs.with(|spare| spare.len()), 1);
        let mut peer = memory.parallel_view(&mut registry).unwrap();
        peer.enable_hardware();
        assert!(peer.operands.is_none());
        assert_eq!(snapshot.translations().tlbs.with(|spare| spare.len()), 1);
        peer.enable_fastmem();
        assert_eq!(snapshot.translations().tlbs.with(|spare| spare.len()), 0);
        assert_eq!(peer.operands().entry(base).get().tag, 0);
        cpu.write_array(base, [42u8; 8]).unwrap();
        assert_eq!(peer.read_array::<8>(base), Ok([42; 8]));
    }
    #[test]
    fn physical_scalar_crossing_a_protected_page_cannot_write_a_prefix() {
        let (mut memory, mut registry, base) = source();
        memory
            .protect(base + PAGE_SIZE, PAGE_SIZE, Permissions::R)
            .unwrap();
        memory.prepare_hardware().unwrap();
        registry.use_hardware();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        let start = base + PAGE_SIZE - 2;
        view.write_array(start, [1, 2]).unwrap();
        assert!(matches!(view.write_array(start, [3; 4]),
            Err(MemoryError::Permission { address, access: Access::Write })
                if address == base + PAGE_SIZE));
        assert_eq!(view.read_array::<4>(start), Ok([1, 2, 0, 0]));
        assert!(view.operands.is_none());
    }
    #[test]
    fn hardware_mode_transitions_erase_software_alias_rows() {
        let (mut memory, mut registry, base) = source();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.read_array::<8>(base).unwrap();
        assert_ne!(view.operands().entry(base).get().tag, 0);
        view.enable_hardware();
        assert!(view.operands.is_none());
        let peer = view.clone();
        assert!(peer.hardware_mode && peer.operands.is_none());
        assert_eq!(view.read_array::<8>(base), Ok([0; 8]));
    }
    #[test]
    fn concurrent_first_touch_keeps_one_insert_only_frame() {
        let (mut memory, mut registry, base) = source();
        let view = memory.parallel_view(&mut registry).unwrap();
        let barrier = std::sync::Barrier::new(4);
        let pointers = std::thread::scope(|scope| {
            let jobs: Vec<_> = (0..4)
                .map(|_| {
                    let view = view.clone();
                    let barrier = &barrier;
                    scope.spawn(move || {
                        barrier.wait();
                        assert_eq!(view.read_array::<8>(base), Ok([0; 8]));
                        view.frame(base, Access::Read).unwrap() as *const _ as usize
                    })
                })
                .collect();
            jobs.into_iter()
                .map(|job| job.join().unwrap())
                .collect::<BTreeSet<_>>()
        });
        assert_eq!(pointers.len(), 1);
    }
    #[test]
    fn repeated_private_write_exports_skip_only_unmonitored_dirty_publication() {
        let (mut memory, mut registry, base) = source();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.write_array(base, 0u64.to_le_bytes()).unwrap();
        // SAFETY: the single admitted View owns this VM until it is dropped.
        assert!(unsafe { View::try_private_epoch(&mut [&mut view]) });
        let page = unsafe { view.interpreter_page(base, true) }.unwrap();
        // SAFETY: current, bounded exclusive write export; loan ends here.
        unsafe {
            page.write.cast::<u64>().write_unaligned(11);
        }
        let before = view
            .frame(base, Access::Read)
            .unwrap()
            .bytes
            .instruction_revision();
        let page = unsafe { view.interpreter_page(base, true) }.unwrap();
        unsafe {
            page.write.cast::<u64>().write_unaligned(12);
        }
        let after = view
            .frame(base, Access::Read)
            .unwrap()
            .bytes
            .instruction_revision();
        assert_eq!(after, before);
        assert_eq!(view.read_array::<8>(base), Ok(12u64.to_le_bytes()));
        let (_, token, _) = view.with_exclusive_read(base, 8, false, |_| ()).unwrap();
        let before = view
            .frame(base, Access::Read)
            .unwrap()
            .bytes
            .instruction_revision();
        let page = unsafe { view.interpreter_page(base, true) }.unwrap();
        unsafe {
            page.write.cast::<u64>().write_unaligned(13);
        }
        let after = view
            .frame(base, Access::Read)
            .unwrap()
            .bytes
            .instruction_revision();
        assert_ne!(
            after, before,
            "an initialized exclusive monitor revokes the shortcut"
        );
        let (_, replacement, _) = view.with_exclusive_read(base, 8, false, |_| ()).unwrap();
        assert_ne!(replacement, token);
    }
    #[test]
    fn layout_receipt() {
        std::println!(
            "memory_p4_page_header bytes={} lazy_versions=true",
            core::mem::size_of::<page::MutablePage>()
        );
        std::println!(
            "frame_offsets bytes={} charge={} base={} root={} permissions={} private={} error={} write_error={}",
            core::mem::offset_of!(Frame, bytes),
            core::mem::offset_of!(Frame, charge),
            core::mem::offset_of!(Frame, base),
            core::mem::offset_of!(Frame, root_frame),
            core::mem::offset_of!(Frame, permissions),
            core::mem::offset_of!(Frame, private_access),
            core::mem::offset_of!(Frame, error),
            core::mem::offset_of!(Frame, write_error)
        );
        std::println!("memory_p3_flags slots=2048 reuse=true exports=true");
        std::println!(
            "memory_p3_layout View={} Frame={} Operands={} Loans={} Snapshot={} Anonymous={} Store={}",
            core::mem::size_of::<View>(),
            core::mem::size_of::<Frame>(),
            core::mem::size_of::<Operands>(),
            core::mem::size_of::<Loans>(),
            core::mem::size_of::<Snapshot>(),
            core::mem::size_of::<super::super::anonymous::Anonymous>(),
            core::mem::size_of::<crate::anonymous::Store>()
        );
    }
}
