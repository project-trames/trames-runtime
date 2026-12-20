// SPDX-License-Identifier: GPL-3.0-or-later
//! The Session board has a contiguous direct map and RAM offset space.
//! The fourth physical GiB belongs to devices. Authorization is checked
//! separately against the actual donated pages in the allocator.

use super::{Acquire, Arena, Pool, COUNT, PAGE};

pub(crate) const LOW: u64 = 3 << 30;
const GAP: u64 = 1 << 30;

#[inline]
pub(crate) fn physical(offset: u64) -> u64 {
    if offset < LOW {
        offset
    } else {
        offset + GAP
    }
}

#[inline]
pub(crate) fn offset(pa: u64) -> Option<u64> {
    if pa < LOW {
        Some(pa)
    } else if pa >= LOW + GAP {
        Some(pa - GAP)
    } else {
        None
    }
}

/// A descriptor borrows the grant, not the current contents of its page.
/// Only an allocation owner or a protected, present PTE may use the payload.
pub(crate) struct Frame<'a> {
    pub(super) pool: &'a Pool,
    pub(super) page: usize,
}

// A slab always carries at least one class tag above COUNT. The low,
// otherwise unused states classify held whole pages. The allocation bitmap
// remains the only authority for obtaining or releasing a frame.
impl Frame<'_> {
    fn state(&self) -> &super::AtomicU16 {
        &self.pool.group(self.page / super::WORD).state[self.page % super::WORD]
    }

    pub(crate) fn table_shift(&self) -> Option<u32> {
        match self.state().load(Acquire) {
            shift @ (12 | 21 | 30 | 39) => Some(u32::from(shift)),
            _ => None,
        }
    }

    // SAFETY: the caller is the exclusive owner of a new whole page, or
    // the last owner of a fully detached table. An inactive CPU may keep a
    // table cached: that table stays typed until its final owner releases it.
    pub(crate) unsafe fn claim_table(&self, shift: u32) {
        assert!(matches!(shift, 12 | 21 | 30 | 39));
        debug_assert_eq!(self.state().load(super::Relaxed), 0);
        self.state().store(shift as u16, super::Release);
    }
    pub(crate) unsafe fn release_table(&self) {
        debug_assert!(self.table_shift().is_some());
        self.state().store(0, super::Release);
    }

    pub(crate) fn direct(&self) -> usize {
        self.pool.base + self.page * PAGE
    }
}

impl Arena {
    pub(super) fn frame_at(&self, direct: usize) -> Option<Frame<'_>> {
        if !direct.is_multiple_of(PAGE) {
            return None;
        }
        let pool = self.index.get(direct)?;
        let page = (direct - pool.base) / PAGE;
        if page < pool.prefix && page >= pool.returned.load(Acquire) {
            return None;
        }
        let group = pool.group(page / super::WORD);
        let bit = page % super::WORD;
        if group.pages.load(Acquire) & (1 << bit) == 0 || group.state[bit].load(Acquire) > COUNT {
            return None;
        }
        Some(Frame { pool, page })
    }

    pub(super) fn frame_by_pa(&self, base: usize, pa: u64) -> Option<Frame<'_>> {
        self.frame_at(base.checked_add(usize::try_from(offset(pa)?).ok()?)?)
    }
}

#[cfg(session_boot)]
pub(crate) fn descriptor(pa: u64) -> Option<Frame<'static>> {
    super::HEAP.frame_by_pa(crate::DIRECT as usize, pa)
}
