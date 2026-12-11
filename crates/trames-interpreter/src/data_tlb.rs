// SPDX-License-Identifier: GPL-3.0-or-later
//! Worker-private software page loans; never executable or shared byte slices.
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
use trames_memory::{InterpreterPage, InterpreterScope};
const SLOTS: usize = 512;
const DECLINED_SLOTS: usize = 32;
const EMPTY: u64 = 1 << 57;
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug)]
struct Entry {
    tag: u64,
    pointer: *mut u8,
}
#[derive(Clone, Copy, Debug)]
struct ReadEntry {
    base: u64,
    reader: Option<trames_memory::InterpreterRead>,
}
impl ReadEntry {
    const EMPTY: Self = Self {
        base: EMPTY,
        reader: None,
    };
}
impl Entry {
    const EMPTY: Self = Self {
        tag: EMPTY,
        pointer: std::ptr::null_mut(),
    };
}
#[derive(Debug)]
pub(super) struct DataTlb {
    #[cfg(feature = "cache-stats")]
    stats: [Cell<u64>; 21],
    #[cfg(feature = "cache-stats")]
    shadow: Box<[Cell<u64>; SLOTS * 6]>,
    #[cfg(feature = "cache-stats")]
    ended: Box<[Cell<u64>; SLOTS * 2]>,
    rows: Box<[Cell<Entry>; SLOTS * 2]>,
    filled: RefCell<Vec<u16>>,
    written: RefCell<Vec<u16>>,
    reads: Box<[Cell<ReadEntry>; SLOTS]>,
    read_filled: RefCell<Vec<u16>>,
    writers: Box<[Cell<trames_memory::PageWriter>; SLOTS]>,
    stable: Cell<bool>,
    frozen: Cell<bool>,
    scope: Cell<Option<InterpreterScope>>,
    mapping_epoch: Cell<u64>,
    declined: [Cell<u64>; DECLINED_SLOTS * 2],
    #[cfg(test)]
    pub declines: Cell<usize>,
    #[cfg(test)]
    pub admissions: Cell<usize>,
    #[cfg(test)]
    pub cached_read_hits: Cell<usize>,
    #[cfg(test)]
    pub structure_hits: Cell<usize>,
    #[cfg(test)]
    pub ordered_hits: Cell<usize>,
    #[cfg(test)]
    pub load_branch_hits: Cell<usize>,
    #[cfg(test)]
    pub pair2_hits: Cell<usize>,
}
// Only derived rows are mutable. The slice loan clears them on unwind before
// execution may be resumed; no architectural state is protected by these cells.
impl std::panic::RefUnwindSafe for DataTlb {}
impl std::panic::UnwindSafe for DataTlb {}
impl Default for DataTlb {
    fn default() -> Self {
        Self {
            #[cfg(feature = "cache-stats")]
            stats: std::array::from_fn(|_| Cell::new(0)),
            #[cfg(feature = "cache-stats")]
            shadow: Box::new(std::array::from_fn(|_| Cell::new(EMPTY))),
            #[cfg(feature = "cache-stats")]
            ended: Box::new(std::array::from_fn(|_| Cell::new(EMPTY))),
            rows: Box::new(std::array::from_fn(|_| Cell::new(Entry::EMPTY))),
            filled: RefCell::new(Vec::with_capacity(SLOTS)),
            written: RefCell::new(Vec::with_capacity(SLOTS)),
            reads: Box::new(std::array::from_fn(|_| Cell::new(ReadEntry::EMPTY))),
            read_filled: RefCell::new(Vec::with_capacity(SLOTS)),
            writers: Box::new(std::array::from_fn(|_| {
                Cell::new(trames_memory::PageWriter::NONE)
            })),
            stable: Cell::new(false),
            frozen: Cell::new(false),
            scope: Cell::new(None),
            mapping_epoch: Cell::new(0),
            declined: std::array::from_fn(|_| Cell::new(EMPTY)),
            #[cfg(test)]
            declines: Cell::new(0),
            #[cfg(test)]
            admissions: Cell::new(0),
            #[cfg(test)]
            cached_read_hits: Cell::new(0),
            #[cfg(test)]
            structure_hits: Cell::new(0),
            #[cfg(test)]
            ordered_hits: Cell::new(0),
            #[cfg(test)]
            load_branch_hits: Cell::new(0),
            #[cfg(test)]
            pair2_hits: Cell::new(0),
        }
    }
}
impl DataTlb {
    /// Bounded CPU boundary. End all write grants while their provider is live;
    /// then invalidate only revoked rows before Memory can reclaim their owners.
    pub fn poll_mappings(&self, memory: &mut impl trames_memory::CpuMemory) {
        let Some(epoch) = memory.interpreter_mapping_epoch() else {
            return;
        };
        if epoch == self.mapping_epoch.get() {
            return;
        }
        self.end_writes();
        let epoch = memory.refresh_interpreter_mappings(self.mapping_epoch.get(), |ranges| {
            let Some(ranges) = ranges else {
                self.clear();
                return;
            };
            let affected = |base| ranges.iter().any(|range| range.contains(&base));
            self.filled.borrow_mut().retain(|&slot| {
                let row = &self.rows[slot as usize];
                if affected(row.get().tag) {
                    row.set(Entry::EMPTY);
                    false
                } else {
                    true
                }
            });
            self.read_filled.borrow_mut().retain(|&slot| {
                let row = &self.reads[slot as usize];
                if affected(row.get().base) {
                    row.set(ReadEntry::EMPTY);
                    false
                } else {
                    true
                }
            });
            self.clear_declined();
        });
        self.mapping_epoch.set(epoch);
        // A joined admission or journal gap also revokes provider-wide loans.
        let scope = memory.interpreter_scope();
        if self.frozen.get() && self.scope.get() != scope {
            self.clear();
            self.scope.set(scope);
        }
    }
    // Returned pointers may be used only inside the current Loan, whose entry
    // revalidates dormant read rows before dispatch. Outside a slice those rows
    // can contain dangling pointer values; clear/Drop never dereference them.
    #[inline(always)]
    pub fn lookup<const N: usize, const WRITE: bool>(&self, address: u64) -> Option<*mut u8> {
        self.lookup_span::<WRITE>(address, N)
    }
    #[inline(always)]
    pub fn lookup_span<const WRITE: bool>(&self, address: u64, bytes: usize) -> Option<*mut u8> {
        let clean = address & 0x00ff_ffff_ffff_ffff;
        let index = (((clean >> 12) ^ (clean >> 21)) as usize & (SLOTS - 1))
            + if WRITE { SLOTS } else { 0 };
        // SAFETY: the bounded mask and bank offset cover exactly these rows.
        let row = unsafe { self.rows.get_unchecked(index) }.get();
        #[cfg(feature = "cache-stats")]
        if row.tag != clean & !4095 {
            let bucket = if WRITE { 8 } else { 6 } + usize::from(row.tag != EMPTY);
            self.stats[bucket].set(self.stats[bucket].get() + 1);
            let shadow = Self::shadow_slot(clean, usize::from(WRITE));
            if self.shadow[shadow].get() == clean & !4095 {
                let bucket = 15 + usize::from(WRITE);
                self.stats[bucket].set(self.stats[bucket].get() + 1);
            }
            if WRITE && row.tag == EMPTY && self.ended[shadow - SLOTS * 2].get() == clean & !4095 {
                self.stats[18].set(self.stats[18].get() + 1);
            }
        }
        let delta = clean.wrapping_sub(row.tag);
        let check = if bytes == 1 {
            delta
        } else {
            (delta & 0x7fff_ffff_ffff_ffff).wrapping_add((bytes as u64).wrapping_sub(1))
        };
        #[cfg(feature = "cache-stats")]
        if check < 4096 {
            let bucket = 19 + usize::from(WRITE);
            self.stats[bucket].set(self.stats[bucket].get() + 1);
        }
        (check < 4096).then(|| row.pointer.wrapping_byte_add(clean as usize))
    }
    pub fn clear(&self) {
        #[cfg(feature = "cache-stats")]
        {
            self.stats[0].set(self.stats[0].get() + 1);
            self.stats[1].set(
                self.stats[1].get()
                    + self.filled.borrow().len() as u64
                    + self.read_filled.borrow().len() as u64,
            );
        }
        self.end_writes();
        #[cfg(feature = "cache-stats")]
        for cell in self.shadow.iter().chain(self.ended.iter()) {
            cell.set(EMPTY);
        }
        for slot in self.filled.borrow_mut().drain(..) {
            self.rows[slot as usize].set(Entry::EMPTY);
        }
        for slot in self.read_filled.borrow_mut().drain(..) {
            self.reads[slot as usize].set(ReadEntry::EMPTY);
        }
        self.stable.set(self.frozen.get());
        self.clear_declined();
    }
    fn clear_declined(&self) {
        for page in &self.declined {
            page.set(EMPTY);
        }
    }
    fn end_writes(&self) {
        #[cfg(feature = "cache-stats")]
        self.stats[1].set(self.stats[1].get() + self.written.borrow().len() as u64);
        #[cfg(feature = "cache-stats")]
        {
            self.stats[10].set(self.stats[10].get() + 1);
            self.stats[11].set(self.stats[11].get() + self.written.borrow().len() as u64);
        }
        #[cfg(feature = "cache-stats")]
        for row in &self.shadow[SLOTS * 2..SLOTS * 4] {
            row.set(EMPTY);
        }
        for slot in self.written.borrow_mut().drain(..) {
            #[cfg(feature = "cache-stats")]
            {
                let base = self.rows[slot as usize].get().tag;
                self.ended[Self::shadow_slot(base, 0)].set(base);
            }
            unsafe {
                self.writers[slot as usize - SLOTS]
                    .replace(trames_memory::PageWriter::NONE)
                    .end();
            }
            self.rows[slot as usize].set(Entry::EMPTY);
        }
    }
    #[inline(always)]
    fn declined_slot(address: u64, write: bool) -> usize {
        let clean = address & 0x00ff_ffff_ffff_ffff;
        (((clean >> 12) ^ (clean >> 21)) as usize & (DECLINED_SLOTS - 1))
            + if write { DECLINED_SLOTS } else { 0 }
    }
    #[inline(always)]
    pub fn declined(&self, address: u64, write: bool) -> bool {
        self.declined[Self::declined_slot(address, write)].get() == address & 0x00ff_ffff_ffff_f000
    }
    pub fn decline(&self, address: u64, write: bool) {
        // Cache export eligibility only within a frozen provider. Every actual
        // access still runs canonical permissions, EOF and region ownership.
        if self.stable.get() {
            #[cfg(test)]
            self.declines.set(self.declines.get() + 1);
            self.declined[Self::declined_slot(address, write)].set(address & 0x00ff_ffff_ffff_f000);
        }
    }
    pub fn before_checked(&self) {
        if !self.stable.get() {
            self.clear();
        }
    }
    #[inline(always)]
    fn read_slot(address: u64) -> usize {
        let clean = address & 0x00ff_ffff_ffff_ffff;
        (((clean >> 12) ^ (clean >> 21)) as usize) & (SLOTS - 1)
    }
    #[cfg(feature = "cache-stats")]
    fn shadow_slot(address: u64, bank: usize) -> usize {
        let clean = address & 0x00ff_ffff_ffff_ffff;
        (((clean >> 12) ^ (clean >> 21)) as usize & (SLOTS * 2 - 1)) + bank * SLOTS * 2
    }
    pub fn has_read(&self, address: u64) -> bool {
        self.reads[Self::read_slot(address)].get().base == address & 0x00ff_ffff_ffff_f000
    }
    pub fn admit_read(&self, address: u64, reader: trames_memory::InterpreterRead) {
        #[cfg(feature = "cache-stats")]
        {
            self.stats[4].set(self.stats[4].get() + 1);
            self.shadow[Self::shadow_slot(address, 2)].set(address & 0x00ff_ffff_ffff_f000);
        }
        let slot = Self::read_slot(address);
        if self.reads[slot].get().base == EMPTY {
            self.read_filled.borrow_mut().push(slot as u16);
        }
        self.reads[slot].set(ReadEntry {
            base: address & 0x00ff_ffff_ffff_f000,
            reader: Some(reader),
        });
    }
    #[inline]
    pub fn with_read<T>(
        &self,
        address: u64,
        bytes: usize,
        operation: impl FnOnce(*const u8) -> T,
    ) -> Option<T> {
        let row = self.reads[Self::read_slot(address)].get();
        let offset = (address & 0x00ff_ffff_ffff_ffff).wrapping_sub(row.base);
        if offset >= 4096 || bytes > 4096 - offset as usize {
            #[cfg(feature = "cache-stats")]
            {
                let bucket = 12 + usize::from(row.base != EMPTY);
                self.stats[bucket].set(self.stats[bucket].get() + 1);
                if self.shadow[Self::shadow_slot(address, 2)].get()
                    == address & 0x00ff_ffff_ffff_f000
                {
                    self.stats[17].set(self.stats[17].get() + 1);
                }
            }
            return None;
        }
        // SAFETY: scope-validated CPU Loan retains the Frame; the in-page
        // operation reads only this operand and never lets guest pointers escape.
        let read = unsafe {
            row.reader
                .unwrap_unchecked()
                .with_read(offset as usize, bytes, operation)
        };
        #[cfg(feature = "cache-stats")]
        {
            let bucket = if read.is_some() { 5 } else { 14 };
            self.stats[bucket].set(self.stats[bucket].get() + 1);
        }
        #[cfg(test)]
        if read.is_some() {
            self.cached_read_hits.set(self.cached_read_hits.get() + 1);
        }
        read
    }

    pub fn admit(&self, page: InterpreterPage) -> bool {
        #[cfg(test)]
        self.admissions.set(self.admissions.get() + 1);
        #[cfg(feature = "cache-stats")]
        {
            self.stats[2].set(self.stats[2].get() + 1);
            self.stats[3].set(self.stats[3].get() + u64::from(!page.stable));
        }
        // Frozen Views retain stable storage across checked accesses. A writable
        // zero page can materialize at a different address: refuse its byte loan
        // without revoking unrelated loans. A guarded reader may still qualify.
        // Mutable Memory providers still use their original short-lived loans.
        if self.frozen.get() && !page.stable {
            return false;
        }
        let slot = (((page.base >> 12) ^ (page.base >> 21)) as usize) & (SLOTS - 1);
        for (index, pointer) in [(slot, page.read.cast_mut()), (slot + SLOTS, page.write)] {
            if pointer.is_null() {
                continue;
            }
            #[cfg(feature = "cache-stats")]
            self.shadow[Self::shadow_slot(page.base, usize::from(index >= SLOTS))].set(page.base);
            if self.rows[index].get().tag == EMPTY {
                let filled = if index < SLOTS {
                    &self.filled
                } else {
                    &self.written
                };
                filled.borrow_mut().push(index as u16);
            }
            if index >= SLOTS {
                unsafe {
                    self.writers[index - SLOTS].replace(page.writer).end();
                    page.writer.begin();
                }
            }
            self.rows[index].set(Entry {
                tag: page.base,
                pointer: pointer.wrapping_byte_sub(page.base as usize),
            });
        }
        self.stable.set(page.stable);
        true
    }
    pub fn borrow(owner: &Rc<Self>, stable: bool, scope: Option<InterpreterScope>) -> Loan {
        let scope = scope.filter(|_| stable);
        if scope.is_none() || owner.scope.get() != scope {
            owner.clear();
        }
        owner.scope.set(scope);
        owner.frozen.set(stable);
        owner.stable.set(stable);
        Loan {
            owner: Rc::clone(owner),
        }
    }
}
pub(super) struct Loan {
    owner: Rc<DataTlb>,
}
impl Drop for Loan {
    fn drop(&mut self) {
        // Write observation must end while the View is live, on every exit.
        // Read rows own no callbacks or storage and remain inert until entry
        // proves that the same admitted provider lifetime is still borrowed.
        if self.owner.scope.get().is_some() && !std::thread::panicking() {
            self.owner.end_writes();
            self.owner.clear_declined();
        } else {
            self.owner.clear();
            self.owner.scope.set(None);
        }
        self.owner.frozen.set(false);
        self.owner.stable.set(false);
    }
}

#[cfg(feature = "cache-stats")]
impl Drop for DataTlb {
    fn drop(&mut self) {
        eprintln!(
            "interpreter-data-tlb clears={} cleared_rows={} admits={} unstable_admits={} read_admits={} cached_read_hits={} read_empty={} read_conflict={} write_empty={} write_conflict={} write_ends={} write_ended_rows={} reader_empty={} reader_conflict={} reader_denied={} read_double_saved={} write_double_saved={} reader_double_saved={} write_after_end={} raw_read_hits={} raw_write_hits={}",
            self.stats[0].get(),
            self.stats[1].get(),
            self.stats[2].get(),
            self.stats[3].get(),
            self.stats[4].get(),
            self.stats[5].get(),
            self.stats[6].get(),
            self.stats[7].get(),
            self.stats[8].get(),
            self.stats[9].get(),
            self.stats[10].get(),
            self.stats[11].get(),
            self.stats[12].get(),
            self.stats[13].get(),
            self.stats[14].get(),
            self.stats[15].get(),
            self.stats[16].get(),
            self.stats[17].get(),
            self.stats[18].get(),
            self.stats[19].get(),
            self.stats[20].get()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn concurrent_mapping_poll_preserves_unaffected_rows_and_guarded_reader_leases() {
        use trames_memory::{
            parallel::{AnonymousEdit, View},
            CpuMemory, Memory, Permissions,
        };
        let base = 0x1000_0000;
        let mut memory = Memory::default();
        memory.map(base, 2 * 1024 * 1024, Permissions::RW).unwrap();
        memory.prepare_interpreter_mappings().unwrap();
        let mut view = memory.parallel_view(&mut Default::default()).unwrap();
        let mut peer = view.clone();
        assert!(unsafe { View::try_private_epoch(&mut [&mut view, &mut peer]) });
        peer.park_mappings();
        view.write_array(base, [23; 8]).unwrap();
        view.write_array(base + 4096, [71; 8]).unwrap();
        let data = Rc::new(DataTlb::default());
        {
            let _loan = DataTlb::borrow(&data, true, view.interpreter_scope());
            for address in [base, base + 4096] {
                let reader = unsafe { view.interpreter_read(address) }.unwrap();
                data.admit_read(address, reader);
            }
        }
        view.park_mappings();
        memory
            .edit_anonymous_live(base, 4096, AnonymousEdit::Discard)
            .unwrap()
            .unwrap();
        // Exactly the worker ordering: first admit the View; dormant CPU rows
        // remain inert until poll/borrow below.
        view.refresh_mappings();
        data.poll_mappings(&mut view);
        let _loan = DataTlb::borrow(&data, true, view.interpreter_scope());
        assert!(!data.has_read(base));
        assert!(data.has_read(base + 4096));
        assert_eq!(
            data.with_read(base + 4096, 8, |pointer| unsafe {
                pointer.cast::<u64>().read_unaligned()
            }),
            Some(u64::from_le_bytes([71; 8]))
        );
        assert_eq!(view.read_array::<8>(base).unwrap(), [0; 8]);
        for _ in 0..9 {
            memory
                .edit_anonymous_live(base, 4096, AnonymousEdit::Discard)
                .unwrap()
                .unwrap();
        }
        data.poll_mappings(&mut view);
        assert!(
            !data.has_read(base + 4096),
            "history overflow must revoke every dormant pointer"
        );
    }
    #[test]
    fn retained_reads_end_write_observation_and_clear_on_unwind() {
        use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
        use trames_memory::{CpuMemory, Memory, Permissions};
        let mut memory = Memory::default();
        memory.map(0x2000, 4096, Permissions::RW).unwrap();
        let mut view = memory.parallel_view(&mut Default::default()).unwrap();
        assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut view]) });
        let scope = view.interpreter_scope();
        assert!(scope.is_some());
        let data = Rc::new(DataTlb::default());
        let active = AtomicU32::new(0);
        let version = AtomicU64::new(0);
        let mut bytes = [7u8; 4096];
        {
            let _loan = DataTlb::borrow(&data, true, scope);
            data.admit(InterpreterPage {
                base: 0x2000,
                read: bytes.as_ptr(),
                write: bytes.as_mut_ptr(),
                stable: true,
                writer: trames_memory::PageWriter {
                    active: &active,
                    version: &version,
                },
            });
            data.decline(0x3000, false);
            assert_eq!(active.load(Ordering::Relaxed), 1);
        }
        assert_eq!(active.load(Ordering::Relaxed), 0);
        assert_eq!(version.load(Ordering::Relaxed), 1);
        assert!(data.written.borrow().is_empty());
        assert!(!data.declined(0x3000, false));
        let result = std::panic::catch_unwind({
            let data = data.clone();
            move || {
                let _loan = DataTlb::borrow(&data, true, scope);
                assert!(data.lookup::<8, false>(0x2000).is_some());
                assert!(data.lookup::<8, true>(0x2000).is_none());
                assert_eq!(data.admissions.get(), 1);
                panic!("retained read unwind");
            }
        });
        assert!(result.is_err());
        assert!(data.filled.borrow().is_empty());
        assert!(data.scope.get().is_none());
    }
    #[test]
    fn colliding_adjacent_tags_and_empty_rows_never_admit_wrapped_ranges() {
        let data = DataTlb::default();
        assert!(data.lookup::<1, false>(0).is_none());
        let mut bytes = [0u8; 4096];
        for base in [0, 0x1ffff000, 0x20000000, 0x00ff_ffff_ffff_f000] {
            data.admit(InterpreterPage {
                base,
                read: bytes.as_ptr(),
                write: bytes.as_mut_ptr(),
                stable: true,
                writer: trames_memory::PageWriter::NONE,
            });
            assert_eq!(
                data.lookup::<8, true>(base + 4088),
                Some(bytes.as_mut_ptr().wrapping_add(4088))
            );
            assert!(data.lookup::<8, true>(base + 4089).is_none());
            assert!(data.lookup::<16, false>(base.wrapping_sub(1)).is_none());
            assert_eq!(
                data.lookup::<1, false>(base | 0xab00_0000_0000_0000),
                Some(bytes.as_mut_ptr())
            );
        }
        data.clear();
        assert!(data.filled.borrow().is_empty());
        assert!(data.lookup::<1, false>(0x20000000).is_none());
    }
    #[test]
    fn declined_exports_cache_no_access_result_and_end_with_the_slice() {
        let data = Rc::new(DataTlb::default());
        data.decline(0x2000, false);
        assert!(!data.declined(0x2000, false));
        {
            let _loan = DataTlb::borrow(&data, true, None);
            data.decline(0x2000, false);
            data.before_checked();
            assert!(data.declined(0xab00_0000_0000_2000, false));
            assert!(!data.declined(0x2000, true));
            assert!(!data.declined(0x3000, false));
            assert!(data.lookup::<8, false>(0x2000).is_none());
        }
        assert!(!data.declined(0x2000, false));
    }
    #[test]
    fn unstable_zero_does_not_revoke_other_frozen_loans() {
        let data = Rc::new(DataTlb::default());
        let _loan = DataTlb::borrow(&data, true, None);
        let bytes = [42u8; 4096];
        let zero = [0u8; 4096];
        data.admit(InterpreterPage {
            base: 0x2000,
            read: bytes.as_ptr(),
            write: std::ptr::null_mut(),
            stable: true,
            writer: trames_memory::PageWriter::NONE,
        });
        data.admit(InterpreterPage {
            base: 0x3000,
            read: zero.as_ptr(),
            write: std::ptr::null_mut(),
            stable: false,
            writer: trames_memory::PageWriter::NONE,
        });
        data.before_checked();
        assert!(data.lookup::<8, false>(0x2000).is_some());
        assert!(data.lookup::<8, false>(0x3000).is_none());
        for base in [0x4000, 0x5000] {
            data.decline(base, false);
        }
        for base in [0x4000, 0x5000] {
            assert!(data.declined(base, false));
            assert!(!data.declined(base, true));
        }
        // Full revocation still ends every loan but retains frozen eligibility.
        data.clear();
        assert!(data.lookup::<8, false>(0x2000).is_none());
        data.decline(0x6000, false);
        assert!(data.declined(0x6000, false));
    }
    #[test]
    fn loan_unwind_and_unstable_helpers_erase_every_borrowed_pointer() {
        let data = Rc::new(DataTlb::default());
        let mut bytes = [0u8; 4096];
        let page = InterpreterPage {
            base: 0x2000,
            read: bytes.as_ptr(),
            write: bytes.as_mut_ptr(),
            stable: false,
            writer: trames_memory::PageWriter::NONE,
        };
        data.admit(page);
        data.before_checked();
        assert!(data.lookup::<8, true>(0x2000).is_none());
        let result = std::panic::catch_unwind({
            let data = data.clone();
            move || {
                let _loan = DataTlb::borrow(&data, true, None);
                data.admit(InterpreterPage {
                    stable: true,
                    ..page
                });
                data.before_checked();
                assert!(data.lookup::<8, false>(0x2000).is_some());
                panic!("borrowed CPU slice unwind");
            }
        });
        assert!(result.is_err());
        assert!(data.lookup::<8, true>(0x2000).is_none());
        assert!(data.lookup::<8, false>(0x2000).is_none());
    }
}
