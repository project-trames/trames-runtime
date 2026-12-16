// SPDX-License-Identifier: GPL-3.0-or-later
//! Dynamic translation owners. The boot owner uses its original grant.
//! Additional owners borrow aligned runs from the shared frame pool.
use super::*;
use crate::schedule::Slots;
use core::cell::RefCell;

pub(super) const TABLE: u64 = 4 * PAGE_SIZE;
pub(super) const SPARSE: u64 = TABLE + ENTRIES as u64 * 8;
pub(super) const MAP: u64 =
    SPARSE + (size_of::<sparse::Space>() as u64).next_multiple_of(PAGE_SIZE);
pub(super) const BYTES: usize = MAP as usize + size_of::<pages::Map>();

struct Directory(RefCell<Slots<u64>>);
// SAFETY: only the dynamic CPU accesses the directory, with IRQs masked.
// No borrow spans an allocation of frames, a switch or a mapping callback.
unsafe impl Sync for Directory {}
static RECORDS: Directory = Directory(RefCell::new(Slots::new([0; 16])));
pub(super) fn exists(id: usize) -> bool {
    id == 0 || RECORDS.0.borrow()[id] != 0
}
pub(super) fn base(id: usize) -> u64 {
    let pa = RECORDS.0.borrow()[id];
    assert_ne!(pa, 0);
    pa
}
pub(super) fn live() -> impl Iterator<Item = usize> {
    let n = RECORDS.0.borrow().len();
    (0..n).filter(|&id| exists(id))
}
pub(super) fn release(id: usize) {
    if id != 0 {
        let pa = core::mem::take(&mut RECORDS.0.borrow_mut()[id]);
        assert_ne!(pa, 0);
        frames::free_record(pa)
    }
}
pub(super) fn shutdown() {
    *RECORDS.0.borrow_mut() = Slots::new([0; 16]);
}

pub(crate) struct Reservation(usize);
impl Reservation {
    pub(crate) fn commit(self) {
        core::mem::forget(self)
    }
}
impl Drop for Reservation {
    fn drop(&mut self) {
        release(self.0)
    }
}
pub(crate) fn reserve_space(id: usize, borrowed: bool) -> Result<Reservation, u32> {
    RECORDS.0.borrow_mut().ensure(id, || 0)?;
    assert!(!exists(id));
    let pa = frames::record()?;
    RECORDS.0.borrow_mut()[id] = pa;
    let reservation = Reservation(id);
    // No scheduling or frame allocation between admission and fork.
    if !borrowed {
        let mut needed = sparse::table_pages(owner_id());
        if frames::have_pins() {
            needed += pages::fork_copies() + sparse::fork_copies();
        }
        if !frames::room(needed) {
            return Err(12);
        }
    }
    sparse::initialize(id);
    context::create(id);
    Ok(reservation)
}
