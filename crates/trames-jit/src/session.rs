// SPDX-License-Identifier: GPL-3.0-or-later
//! Slice-scoped operand loans. Native code sees raw metadata, never Rust slices.
use super::{operand_slot, MixedFrame, OperandPage, OPERAND_PAGES};
use std::{
    cell::{Cell, RefCell, UnsafeCell},
    mem::MaybeUninit,
    rc::Rc,
};

pub(super) struct Session {
    pages: Box<UnsafeCell<[OperandPage; OPERAND_PAGES * 2]>>,
    shared: std::cell::OnceCell<UnsafeCell<Box<[super::SharedOperandPage]>>>,
    shared_filled: RefCell<Vec<u16>>,
    filled: RefCell<Vec<u16>>,
    writers: Box<[Cell<trames_memory::PageWriter>]>,
    spans: RefCell<Vec<Rc<super::pinned::region::SpanCache>>>,
    depth: Cell<u32>,
    frame: Box<UnsafeCell<MaybeUninit<MixedFrame<()>>>>,
    pinned: Box<UnsafeCell<MaybeUninit<super::pinned::Frame<()>>>>,
    #[cfg(debug_assertions)]
    frame_active: Cell<bool>,
}
impl Default for Session {
    fn default() -> Self {
        Self {
            pages: Box::new(UnsafeCell::new([OperandPage::EMPTY; OPERAND_PAGES * 2])),
            shared: Default::default(),
            shared_filled: RefCell::new(Vec::new()),
            filled: RefCell::new(Vec::with_capacity(OPERAND_PAGES * 2)),
            writers: (0..OPERAND_PAGES)
                .map(|_| Cell::new(trames_memory::PageWriter::NONE))
                .collect(),
            spans: RefCell::new(Vec::new()),
            depth: Cell::new(0),
            frame: Box::new(UnsafeCell::new(MaybeUninit::uninit())),
            pinned: Box::new(UnsafeCell::new(MaybeUninit::uninit())),
            #[cfg(debug_assertions)]
            frame_active: Cell::new(false),
        }
    }
}
impl Session {
    pub fn pages(&self) -> *mut OperandPage {
        self.pages.get().cast()
    }
    pub fn invalidate(&self) {
        if let Some(shared) = self.shared.get() {
            let pointer = unsafe { (*shared.get()).as_mut_ptr() };
            for slot in self.shared_filled.borrow_mut().drain(..) {
                unsafe {
                    let row = pointer.add(slot as usize);
                    row.read().finish();
                    row.write(super::SharedOperandPage::EMPTY);
                }
            }
        }
        for span in self.spans.borrow_mut().drain(..) {
            span.invalidate();
        }
        for slot in self.filled.borrow_mut().drain(..) {
            // SAFETY: indices come only from the bounded mask in admit; the
            // worker is outside native execution, or paused in its own helper.
            unsafe {
                if slot as usize >= OPERAND_PAGES {
                    self.writers[slot as usize - OPERAND_PAGES]
                        .replace(trames_memory::PageWriter::NONE)
                        .end();
                }
                self.pages().add(slot as usize).write(OperandPage::EMPTY);
            }
        }
    }
    pub fn shared_pages(&self, available: bool) -> *mut super::SharedOperandPage {
        if !available && self.shared.get().is_none() {
            return std::ptr::null_mut();
        }
        let storage = self.shared.get_or_init(|| {
            UnsafeCell::new(
                vec![super::SharedOperandPage::EMPTY; OPERAND_PAGES * 2].into_boxed_slice(),
            )
        });
        unsafe { (*storage.get()).as_mut_ptr() }
    }
    pub fn admit_shared(&self, page: trames_memory::SharedNativePage) {
        let slot = operand_slot(page.base);
        for (index, pointer, write) in [
            (slot, page.read, false),
            (slot + OPERAND_PAGES, page.write, true),
        ] {
            if pointer == 0 {
                continue;
            }
            unsafe {
                let row = self.shared_pages(true).add(index);
                if (*row).tag == super::SharedOperandPage::EMPTY.tag {
                    self.shared_filled.borrow_mut().push(index as u16);
                } else {
                    row.read().finish();
                }
                if write {
                    page.writer.begin();
                }
                row.write(super::SharedOperandPage {
                    tag: page.base,
                    bias: (pointer as u64).wrapping_sub(page.base),
                    held: page.held,
                    unmonitored: page.unmonitored,
                    version: if write {
                        page.version
                    } else {
                        std::ptr::null()
                    },
                    stripes: page.stripes,
                    padding: [
                        if write {
                            page.writer.active as usize as u64
                        } else {
                            0
                        },
                        0,
                    ],
                });
            }
        }
    }
    pub fn retain_span(&self, span: &Rc<super::pinned::region::SpanCache>) {
        if !span.registered.replace(true) {
            // Keep the metadata owner alive even if its region is evicted.
            // invalidate erases every bias before this borrowed slice ends.
            let mut spans = self.spans.borrow_mut();
            if spans.len() >= super::CACHE_LIMIT * 2 {
                // A very long slice can churn through more regions than the
                // bounded code cache. Retire evicted metadata in amortized
                // batches instead of retaining one allocation per old region.
                spans.retain(|slot| Rc::strong_count(slot) > 1);
            }
            spans.push(Rc::clone(span));
        }
    }
    pub fn admit(&self, page: impl Into<trames_memory::DirectPage>) {
        let page = page.into();
        let slot = operand_slot(page.base);
        // Stores/atomics share the write table. Only an equal R/W alias can
        // admit RMW there; write-only pages retain their canonical helper path.
        // Never manufacture read permission from write admission.
        for (index, pointer) in [
            (slot, page.read),
            (
                slot + OPERAND_PAGES,
                if page.read == page.write {
                    page.write
                } else {
                    0
                },
            ),
        ] {
            if pointer == 0 {
                continue;
            }
            // SAFETY: one thread owns this Session; emitted code is paused.
            unsafe {
                let row = self.pages().add(index);
                if (*row).tag == OperandPage::EMPTY.tag {
                    self.filled.borrow_mut().push(index as u16);
                }
                if index >= OPERAND_PAGES {
                    self.writers[index - OPERAND_PAGES]
                        .replace(page.writer)
                        .end();
                    page.writer.begin();
                }
                row.write(OperandPage {
                    tag: page.base,
                    bias: pointer.wrapping_sub(page.base as usize) as u64,
                });
            }
        }
    }
    /// The caller exclusively owns Cache execution, with no active native or
    /// suspended frame for this Session. Retries occur only after FrameLoan drop.
    /// Generic M changes only a thin pointer, never layout/drop behavior.
    pub unsafe fn frame<M>(session: &Rc<Self>, value: MixedFrame<M>) -> FrameLoan<M> {
        const {
            assert!(std::mem::size_of::<MixedFrame<M>>() == std::mem::size_of::<MixedFrame<()>>());
        }
        const {
            assert!(
                std::mem::align_of::<MixedFrame<M>>() == std::mem::align_of::<MixedFrame<()>>()
            );
        }
        #[cfg(debug_assertions)]
        debug_assert!(!session.frame_active.replace(true));
        let pointer = session.frame.get().cast::<MixedFrame<M>>();
        // SAFETY: exclusive worker execution, uninitialized slot and identical
        // representation; no Rust reference coexists with native accesses.
        unsafe {
            pointer.write(value);
        }
        FrameLoan {
            _session: Rc::clone(session),
            pointer,
        }
    }
    /// Same exclusive worker/frame contract as frame(). Every active frame
    /// uses exactly one of the two ABI slots; their debug lease is shared.
    pub unsafe fn pinned_frame<M>(
        session: &Rc<Self>,
        value: super::pinned::Frame<M>,
    ) -> PinnedLoan<M> {
        const {
            assert!(
                std::mem::size_of::<super::pinned::Frame<M>>()
                    == std::mem::size_of::<super::pinned::Frame<()>>()
            );
        }
        const {
            assert!(
                std::mem::align_of::<super::pinned::Frame<M>>()
                    == std::mem::align_of::<super::pinned::Frame<()>>()
            );
        }
        #[cfg(debug_assertions)]
        debug_assert!(!session.frame_active.replace(true));
        let pointer = session.pinned.get().cast::<super::pinned::Frame<M>>();
        unsafe {
            pointer.write(value);
        }
        PinnedLoan {
            _session: Rc::clone(session),
            pointer,
        }
    }
    pub fn borrow(session: &Rc<Self>) -> Borrow {
        session.invalidate();
        session.depth.set(session.depth.get() + 1);
        Borrow {
            session: Rc::clone(session),
        }
    }
    #[cfg(test)]
    pub fn active(&self) -> bool {
        self.depth.get() != 0
    }
}
pub(super) struct FrameLoan<M> {
    _session: Rc<Session>,
    pointer: *mut MixedFrame<M>,
}
impl<M> FrameLoan<M> {
    pub fn pointer(&self) -> *mut super::MemoryFrame<M> {
        self.pointer.cast()
    }
}
impl<M> Drop for FrameLoan<M> {
    fn drop(&mut self) {
        // Drop owned fault storage, including on unwind, then erase only the
        // borrowed CPU/provider pointers. No whole-frame or TLB memset occurs.
        // Projection writes into the now-uninitialized slot create no reference.
        unsafe {
            self.pointer.drop_in_place();
            std::ptr::addr_of_mut!((*self.pointer).memory.cpu).write(std::ptr::null_mut());
            std::ptr::addr_of_mut!((*self.pointer).memory.memory).write(std::ptr::null_mut());
            std::ptr::addr_of_mut!((*self.pointer).memory.registers).write(std::ptr::null_mut());
            std::ptr::addr_of_mut!((*self.pointer).memory.frame.link_pcs).write(std::ptr::null());
            std::ptr::addr_of_mut!((*self.pointer).memory.frame.epochs)
                .write([std::ptr::null(); 3]);
        }
        #[cfg(debug_assertions)]
        self._session.frame_active.set(false);
    }
}
pub(super) struct PinnedLoan<M> {
    _session: Rc<Session>,
    pointer: *mut super::pinned::Frame<M>,
}
impl<M> PinnedLoan<M> {
    pub fn pointer(&self) -> *mut super::pinned::Frame<M> {
        self.pointer
    }
}
impl<M> Drop for PinnedLoan<M> {
    fn drop(&mut self) {
        unsafe {
            self.pointer.drop_in_place();
            std::ptr::addr_of_mut!((*self.pointer).cpu).write(std::ptr::null_mut());
            std::ptr::addr_of_mut!((*self.pointer).memory).write(std::ptr::null_mut());
            std::ptr::addr_of_mut!((*self.pointer).registers).write(std::ptr::null_mut());
            std::ptr::addr_of_mut!((*self.pointer).vectors).write(std::ptr::null_mut());
            std::ptr::addr_of_mut!((*self.pointer).epochs).write([std::ptr::null(); 3]);
            std::ptr::addr_of_mut!((*self.pointer).links).write(std::ptr::null());
            std::ptr::addr_of_mut!((*self.pointer).operation).write(std::ptr::null());
            std::ptr::addr_of_mut!((*self.pointer).biases).write([0; 4]);
            std::ptr::addr_of_mut!((*self.pointer).span_bases).write([0; 4]);
            std::ptr::addr_of_mut!((*self.pointer).shared_address).write(0);
            std::ptr::addr_of_mut!((*self.pointer).shared_lock).write([0; 2]);
            std::ptr::addr_of_mut!((*self.pointer).span_plan).write(std::ptr::null());
            std::ptr::addr_of_mut!((*self.pointer).span_entry).write(0);
        }
        #[cfg(debug_assertions)]
        self._session.frame_active.set(false);
    }
}
pub(crate) struct Borrow {
    session: Rc<Session>,
}
impl Drop for Borrow {
    fn drop(&mut self) {
        // Also runs on unwind and nested invalidation retries. No guest pointer
        // or bias remains in an inactive session; there is no callback here.
        self.session.invalidate();
        self.session.depth.set(self.session.depth.get() - 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn page(base: u64) -> trames_memory::NativePage {
        // Metadata-only test values. Never interpreted as actual byte pointers.
        trames_memory::NativePage {
            writer: trames_memory::PageWriter::NONE,
            base,
            read: 0x80000 + base as usize,
            write: 0x80000 + base as usize,
        }
    }
    fn occupied(s: &Session) -> usize {
        unsafe { std::slice::from_raw_parts(s.pages(), OPERAND_PAGES * 2) }
            .iter()
            .filter(|row| row.tag != OperandPage::EMPTY.tag)
            .count()
    }
    #[test]
    fn collisions_are_recorded_once_and_invalidation_removes_every_alias() {
        let s = Rc::new(Session::default());
        let guard = Session::borrow(&s);
        let base = 0x1000;
        let other = (2..10000)
            .map(|p| p * 4096)
            .find(|&p| operand_slot(p) == operand_slot(base))
            .unwrap();
        s.admit(page(base));
        s.admit(page(other));
        assert_eq!(occupied(&s), 2);
        assert_eq!(s.filled.borrow().len(), 2);
        drop(guard);
        assert_eq!(occupied(&s), 0);
        assert!(!s.active());
        for row in unsafe { std::slice::from_raw_parts(s.pages(), OPERAND_PAGES * 2) } {
            assert_eq!(row.bias, 0);
        }
    }
    #[test]
    fn nested_retries_and_unwind_cannot_retain_old_loans() {
        let s = Rc::new(Session::default());
        let outer = Session::borrow(&s);
        s.admit(page(0x1000));
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _inner = Session::borrow(&s);
            assert_eq!(occupied(&s), 0);
            s.admit(page(0x2000));
            panic!("synthetic boundary unwind");
        }));
        assert!(s.active());
        assert_eq!(occupied(&s), 0);
        s.admit(page(0x3000));
        drop(outer);
        assert_eq!(occupied(&s), 0);
        assert!(!s.active());
    }
    #[test]
    fn permissions_never_turn_a_write_only_loan_into_read_or_rmw_admission() {
        let s = Session::default();
        let mut loan = page(0);
        loan.read = 0;
        s.admit(loan);
        assert_eq!(occupied(&s), 0);
        let mut loan = page(0);
        loan.write = 0;
        s.admit(loan);
        assert_eq!(occupied(&s), 1);
        assert_eq!(
            unsafe { (*s.pages().add(OPERAND_PAGES)).tag },
            OperandPage::EMPTY.tag
        );
        s.invalidate();
        s.admit(page(0));
        assert_eq!(occupied(&s), 2);
        assert_eq!(unsafe { (*s.pages()).bias }, 0x80000);
    }
    #[test]
    fn folded_tags_and_page_tail_ranges_cannot_wrap_into_false_hits() {
        let hit = |address: u64, tag: u64, size: u64| {
            let start = address.wrapping_sub(tag);
            let end = if size == 1 {
                start
            } else {
                (start & 0x7fff_ffff_ffff_ffff).wrapping_add(size - 1)
            };
            end >> 12 == 0
        };
        // Regression against the proposed adjacent-page non-collision proof:
        // a long VPN carry flips both halves of the folded index identically.
        let before = 0x1ffff000;
        let after = before + 4096;
        assert_eq!(operand_slot(before), operand_slot(after));
        assert_eq!((after - 1).wrapping_sub(after).wrapping_add(1) >> 12, 0);
        for size in [2, 4, 8, 16, 32, 64] {
            assert!(!hit(after - 1, after, size));
        }
        for base in [0, 0x1000, 0x1ff000, (1u64 << 56) - 4096] {
            for size in [1, 2, 4, 8, 16, 32, 64] {
                for offset in [0, 1, 4096 - size, 4095] {
                    let address = base + offset;
                    assert_eq!(hit(address, base, size), offset + size <= 4096);
                    assert!(!hit(address, OperandPage::EMPTY.tag, size));
                    for distance in 1..1024 {
                        for other in [
                            base.wrapping_sub(distance * 4096),
                            base.wrapping_add(distance * 4096),
                        ] {
                            if other < 1 << 56 && operand_slot(other) == operand_slot(base) {
                                assert!(!hit(address, other, size));
                            }
                        }
                    }
                }
            }
        }
    }
    #[test]
    fn masked_delta_matches_exact_bounds_for_every_native_width() {
        let check = |address: u64, tag: u64, size: u64| {
            let delta = address.wrapping_sub(tag);
            let guarded = if size == 1 {
                delta
            } else {
                (delta & 0x7fff_ffff_ffff_ffff).wrapping_add(size - 1)
            };
            // Independent, non-wrapping interval oracle. Also retain the old
            // two-endpoint proof as a cross-check while changing the lowering.
            let expected = address >= tag && address as u128 + size as u128 <= tag as u128 + 4096;
            assert_eq!(guarded >> 12 == 0, expected, "{address:x}/{tag:x}/{size}");
            assert_eq!(
                guarded >> 12 == 0,
                (delta | delta.wrapping_add(size - 1)) >> 12 == 0
            );
        };
        for tag in [0, 4096, 0x1ffff000, 0x20000000, (1u64 << 56) - 4096] {
            for offset in -64..=4160 {
                let address = tag as i128 + offset;
                if (0..1i128 << 56).contains(&address) {
                    for size in 1..=64 {
                        check(address as u64, tag, size);
                    }
                    check(address as u64, tag, 256);
                }
            }
        }
        for address in [0, 4095, 0x1fffffff, 0x20000000, (1 << 56) - 1] {
            for size in 1..=64 {
                check(address, OperandPage::EMPTY.tag, size);
            }
        }
    }
    #[test]
    fn persistent_frame_slot_is_reused_and_unwind_erases_borrowed_pointers() {
        use super::super::{Floating, Frame, MemoryFrame, NO_SLOT};
        let s = Rc::new(Session::default());
        let mut cpu = trames_interpreter::Cpu::new(0x1000, 0);
        let mut memory = trames_memory::Memory::default();
        let mut prior: *mut MemoryFrame<trames_memory::Memory> = std::ptr::null_mut();
        for unwind in [false, true, false] {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let cpu_pointer = std::ptr::from_mut(&mut cpu);
                let (registers, vectors) = cpu.native_register_pointers();
                let value = MixedFrame {
                    memory: MemoryFrame {
                        frame: Frame {
                            remaining: 64,
                            blocks: 0,
                            pc: 0x1000,
                            syscall: 0,
                            last_slot: NO_SLOT,
                            links: std::ptr::null(),
                            epochs: [std::ptr::null(); 3],
                            expected: [0; 3],
                            link_pcs: vectors.cast(),
                            sp: 0,
                            nzcv: 0,
                        },
                        helper: 0,
                        cpu: cpu_pointer,
                        memory: std::ptr::from_mut(&mut memory),
                        registers,
                        hits: 0,
                        pages: s.pages(),
                        session: Rc::as_ptr(&s),
                        stable: false,
                        checked: (0, 0, 0),
                        fault: Some((
                            trames_engine::CpuFault::Host("owned fault drop".into()),
                            false,
                        )),
                        stats: Default::default(),
                        fp_active: 0,
                        fp_resume: 0,
                    },
                    floating: Floating {
                        guest_control: 0,
                        guest_status: 0,
                        host_control: 0,
                        host_status: 0,
                    },
                };
                // SAFETY: no active/suspended native frame uses this test slot.
                let loan = unsafe { Session::frame(&s, value) };
                if prior.is_null() {
                    prior = loan.pointer();
                } else {
                    assert_eq!(prior, loan.pointer());
                }
                if unwind {
                    panic!("synthetic runner unwind");
                }
            }));
            assert_eq!(result.is_err(), unwind);
            unsafe {
                let pointer = s.frame.get().cast::<MixedFrame<trames_memory::Memory>>();
                assert!(std::ptr::addr_of!((*pointer).memory.cpu).read().is_null());
                assert!(std::ptr::addr_of!((*pointer).memory.memory)
                    .read()
                    .is_null());
                assert!(std::ptr::addr_of!((*pointer).memory.registers)
                    .read()
                    .is_null());
                assert!(std::ptr::addr_of!((*pointer).memory.frame.link_pcs)
                    .read()
                    .is_null());
            }
        }
    }
}
