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
const HARDWARE_TRANSLATION_SLOTS: usize = 64;

#[derive(Default)]
pub(super) struct Table {
    pub(super) entries: Box<[Cell<Translation>]>,
    owners: core::cell::RefCell<Vec<Option<Arc<Frame>>>>,
    dirty_entries: Box<[Cell<u64>]>,
    dirty_owners: Box<[Cell<u64>]>,
}
impl Table {
    fn new(slots: usize) -> Self {
        assert!(slots.is_power_of_two() && (64..=4096).contains(&slots));
        let words = slots >> 6;
        Self {
            entries: (0..slots).map(|_| Cell::new(Translation::EMPTY)).collect(),
            owners: core::cell::RefCell::new((0..slots).map(|_| None).collect()),
            dirty_entries: (0..words).map(|_| Cell::new(0)).collect(),
            dirty_owners: (0..words).map(|_| Cell::new(0)).collect(),
        }
    }
    #[inline(always)]
    fn slot_index(&self, base: u64) -> usize {
        ((base >> 12) ^ (base >> 22)) as usize & (self.entries.len() - 1)
    }
    #[inline(always)]
    pub(super) fn entry(&self, base: u64) -> &Cell<Translation> {
        let slot = self.slot_index(base);
        // SAFETY: every live View owns a nonempty power-of-two table. The only
        // empty placeholder is installed during Drop, after all access ends.
        unsafe { self.entries.get_unchecked(slot) }
    }
    #[inline(always)]
    fn mark_entry(&self, base: u64) {
        let slot = self.slot_index(base);
        let word = &self.dirty_entries[slot >> 6];
        word.set(word.get() | (1u64 << (slot & 63)));
    }
    pub(super) fn dirty_slots(&self) -> impl Iterator<Item = usize> + '_ {
        self.dirty_entries.iter().enumerate().flat_map(|(w, cell)| {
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
        let owners = self.owners.get_mut();
        for (w, cell) in self.dirty_owners.iter_mut().enumerate() {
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
        for (w, cell) in self.dirty_entries.iter_mut().enumerate() {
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
        let word = &self.dirty_owners[slot >> 6];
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
        core::mem::replace(&mut self.owners.borrow_mut()[slot], owner)
    }
}
pub(super) struct Retired {
    table: Table,
    epoch: u64,
    hardware: bool,
}
impl Snapshot {
    pub(super) fn invalidate_tlb_epoch(&mut self) {
        let epoch = self.tlb_epoch.get_mut();
        *epoch = epoch.wrapping_add(1);
        if *epoch == 0 {
            drop(self.tlbs.replace(Vec::new()));
        } else {
            // This Snapshot is uniquely joined. Spare rows cannot be read
            // before take_tlb sees the changed epoch and clears their tags.
            // Release their old exact owners now, before quota reclamation.
            let mut tables = self.tlbs.replace(Vec::new());
            for spare in &mut tables {
                spare.table.clear_owners();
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
    pub(super) fn take_tlb(&self) -> Table {
        if let Some(mut retired) = self.tlbs.with(Vec::pop) {
            if retired.epoch != self.tlb_epoch.load(Ordering::Relaxed) || retired.hardware {
                retired.table.clear();
            }
            return retired.table;
        }
        // Hardware views only touch software translations on syscall copies;
        // a 64-slot table fits in slab memory and clears in O(dirty).
        Table::new(if self.hardware {
            HARDWARE_TRANSLATION_SLOTS
        } else {
            2048
        })
    }
}
impl View {
    /// Pin a cold anonymous metadata borrow through this access scope. An
    /// immutable borrow can outlive a collision in its software TLB row.
    pub(super) fn pin_frame(&self, frame: Arc<Frame>) -> &Frame {
        let pointer = Arc::as_ptr(&frame);
        self.scoped_frames
            .borrow_mut()
            .entry(pointer as usize)
            .or_insert(frame);
        // SAFETY: heap allocation is owned by scoped_frames until the next
        // mutable boundary. No outstanding safe &Frame can cross that boundary.
        unsafe { &*pointer }
    }
    pub(super) fn install_translation(&self, mut entry: Translation) {
        let base = entry.tag & !(PAGE_SIZE - 1);
        let row = self.translations.entry(base);
        let old = row.get();
        if old.frame != entry.frame || old.tag & Translation::VALID == 0 {
            let owner = self.scoped_frames.borrow().get(&entry.frame).cloned();
            if let Some(previous) = self.translations.replace_owner(base, owner) {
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
        self.translations.mark_entry(base);
        row.set(entry);
    }
    pub(super) fn retire_tlb(&mut self) {
        let mut table = core::mem::take(&mut self.translations); // empty Box allocates nothing
        if self.hardware_mode {
            table.clear();
        }
        // Cache retention only. Active views are never limited by this size.
        // Grow outside the gate, swap an empty buffer on first use, and let
        // overflow rows (including physical owners) drop after publication.
        const CACHE: usize = 64;
        let mut retired = Some(Retired {
            table,
            epoch: self.cached_tlb_epoch,
            hardware: self.hardware_mode,
        });
        let mut prepared = Vec::new();
        loop {
            if self.snapshot.tlbs.with(|spare| {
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
        self.retire_raw_page(base);
        let row = self.translations.entry(base);
        if row.get().matches(base, Translation::VALID) {
            row.set(Translation::EMPTY);
            if let Some(owner) = self.translations.replace_owner(base, None) {
                self.pin_frame(owner);
            }
        }
    }
    pub(super) fn clear_tlb(&mut self) {
        self.interpreter_scope = None;
        self.retire_raw_writes();
        self.translations.clear();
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
        let table = Table::new(2048);
        let pointers: BTreeSet<_> = (0..2048)
            .map(|i| table.entry(0x1000_0000 + i * PAGE_SIZE) as *const _ as usize)
            .collect();
        assert_eq!(pointers.len(), 2048);
        let table = Table::new(1024);
        assert!(!core::ptr::eq(table.entry(0), table.entry(4 << 20)));
    }
    #[test]
    fn unchanged_snapshot_reuses_hot_rows_without_sharing_live_cells() {
        let (mut memory, mut registry, base) = source();
        let view = memory.parallel_view(&mut registry).unwrap();
        assert_eq!(view.read_array::<8>(base), Ok([0; 8]));
        let allocation = view.translations.entries.as_ptr();
        let tag = view.translations.entry(base).get().tag;
        let snapshot = view.snapshot.clone();
        let publication = view.publication.clone();
        let nodes = view.nodes.clone();
        drop(view);
        // Test the unchanged Snapshot's pool directly. An unrelated parallel
        // test can legitimately advance the process-wide backing revision,
        // making Memory::parallel_view refresh even this anonymous mapping.
        let view = View::new(snapshot, publication, nodes);
        assert_eq!(view.translations.entries.as_ptr(), allocation);
        assert_eq!(view.translations.entry(base).get().tag, tag);
        let clone = view.clone();
        assert_ne!(
            view.translations.entries.as_ptr(),
            clone.translations.entries.as_ptr()
        );
        clone.translations.entry(base).set(Translation::EMPTY);
        assert_eq!(view.translations.entry(base).get().tag, tag);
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
        let epoch = view.cached_tlb_epoch;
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
        assert_ne!(view.cached_tlb_epoch, epoch);
        assert_eq!(view.translations.entry(base).get().tag, 0);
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
        let epoch = view.cached_tlb_epoch;
        drop(view);
        memory.unmap(base, PAGE_SIZE).unwrap();
        memory.reclaim_unused();
        memory.map(base, PAGE_SIZE, Permissions::RW).unwrap();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        assert_ne!(view.cached_tlb_epoch, epoch);
        assert_eq!(view.read_array::<8>(base), Ok([0; 8]));
        view.write_array(base, [0x2a; 8]).unwrap();
        assert_eq!(view.read_array::<8>(base), Ok([0x2a; 8]));
    }
    #[test]
    fn hardware_mode_transitions_erase_software_alias_rows() {
        let (mut memory, mut registry, base) = source();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.read_array::<8>(base).unwrap();
        assert_ne!(view.translations.entry(base).get().tag, 0);
        view.enable_hardware();
        assert_eq!(view.translations.entry(base).get().tag, 0);
        assert!(view.clone().hardware_mode);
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
            "memory_p3_layout View={} Frame={} Table={} Snapshot={} Anonymous={} Store={}",
            core::mem::size_of::<View>(),
            core::mem::size_of::<Frame>(),
            core::mem::size_of::<Table>(),
            core::mem::size_of::<Snapshot>(),
            core::mem::size_of::<super::super::anonymous::Anonymous>(),
            core::mem::size_of::<crate::anonymous::Store>()
        );
    }
}
