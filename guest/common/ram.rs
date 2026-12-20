// SPDX-License-Identifier: GPL-3.0-or-later
//! The Session board has a contiguous direct map and RAM offset space.
//! The fourth physical GiB belongs to devices. Authorization is checked
//! separately against the actual donated pages in the allocator.

extern crate alloc;

use self::alloc::sync::Arc;
use super::{AcqRel, Acquire, Arena, AtomicU64, Pool, Slots, COUNT, PAGE};
use core::mem::{align_of, size_of};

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
        debug_assert_eq!(self.count().load(super::Relaxed), 0);
        self.state().store(shift as u16, super::Release);
    }
    pub(crate) unsafe fn release_table(&self) {
        debug_assert!(self.table_shift().is_some());
        self.state().store(0, super::Release);
    }

    // The slab bitmap is never live in a whole page. Its first word is
    // zero initially and after the last slab slot is returned. Use the
    // other three words either for the table link or for one strong alias
    // owner. The page bit remains set through the final payload access.
    fn count(&self) -> &AtomicU64 {
        // SAFETY: the descriptor index is in bounds. Only borrow word 0:
        // the adjacent words may hold a pointer with its own provenance.
        unsafe { &*self.pool.slots.add(self.page).cast::<AtomicU64>() }
    }

    pub(crate) fn payload<T>(&self) -> *mut T {
        const {
            assert!(size_of::<T>() + size_of::<AtomicU64>() <= size_of::<Slots>());
            assert!(align_of::<T>() <= align_of::<Slots>());
        }
        // SAFETY: checked storage layout. Access still requires the
        // appropriate table writer or sole owner of the first/last pin.
        unsafe {
            self.pool
                .slots
                .add(self.page)
                .cast::<AtomicU64>()
                .add(1)
                .cast()
        }
    }

    // SAFETY: the supplied strong owner pins this ordinary whole page.
    // Use the same erased type for every alias and produce the owner
    // without failing, waiting or releasing its underlying allocation.
    #[inline]
    pub(crate) unsafe fn pin<T: ?Sized>(&self, owner: impl FnOnce() -> Arc<T>) {
        debug_assert_eq!(self.state().load(super::Relaxed), 0);
        // No peer waits for the first installer. It already owns a count
        // and keeps the page alive even if suspended before writing the
        // payload. Other pins only need this counter, not the pointer.
        // Acquire pairs with the previous last owner's release.
        let previous = self.count().fetch_add(1, Acquire);
        if previous == 0 {
            let ptr = Arc::into_raw(owner());
            // SAFETY: only the first pin writes and it cannot be the last
            // one released until after this store and publication.
            unsafe { self.payload::<*const T>().write(ptr) };
        }
    }

    // SAFETY: consumes one live pin, after the PTE and all possible stale
    // accesses have retired. Return the displaced Arc for out-of-lock drop.
    #[inline]
    pub(crate) unsafe fn unpin<T: ?Sized>(&self) -> Option<Arc<T>> {
        let count = self.count();
        let mut seen = count.load(Acquire);
        while seen > 1 {
            // A failed exchange implies another pin made progress. Do not
            // look at the payload before the first installer has finished.
            match count.compare_exchange(seen, seen - 1, AcqRel, Acquire) {
                Ok(_) => return None,
                Err(actual) => seen = actual,
            }
        }
        assert_eq!(seen, 1);
        // SAFETY: sole remaining pin. If it was not the first, its Acquire
        // observed the first pin's release. A new alias can join us, but
        // cannot replace the owner until our count has also been returned.
        let ptr = unsafe { self.payload::<*const T>().read() };
        // Copy the pointer BEFORE allowing zero. The next first pin may
        // replace the payload immediately. Only one caller takes the Arc.
        (count.fetch_sub(1, AcqRel) == 1).then(|| unsafe { Arc::from_raw(ptr) })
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
