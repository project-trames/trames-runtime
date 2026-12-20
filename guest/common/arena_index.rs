// SPDX-License-Identifier: GPL-3.0-or-later
//! Direct lookup of an allocator grant by a page in the kernel direct map.
//! Session RAM takes one bounds check. The fixed boot board also has a
//! small bootstrap heap, so it must accept its main RAM without allocating.
//! Later donations use sparse, fixed-depth arrays indexed by page number.
//! Only the donating CPU adds segments. Published nodes and pools are stable.

extern crate alloc;

use self::alloc::{alloc::alloc_zeroed, boxed::Box, vec::Vec};
use super::{Acquire, AtomicPtr, Layout, Pool, Relaxed, Release, PAGE};
use core::ptr::{null_mut, NonNull};

const BITS: u32 = 9;
const WIDTH: usize = 1 << BITS;
const TOP: u32 = (usize::BITS - PAGE.trailing_zeros() - 1) / BITS * BITS;

// Whole subranges point straight at the grant. Only the two partial
// endpoints of a contiguous range can require arrays at the next depth.
const WHOLE: usize = 1;
const _: () = assert!(core::mem::align_of::<Pool>() > WHOLE);
struct Node([AtomicPtr<()>; WIDTH]);

#[cfg(test)]
std::thread_local! {
    pub(super) static BUDGET: std::cell::Cell<usize> = const { std::cell::Cell::new(usize::MAX) };
}

impl Node {
    fn allocate() -> Option<Box<Self>> {
        #[cfg(test)]
        BUDGET.with(|left| left.get().checked_sub(1).map(|n| left.set(n)))?;
        // SAFETY: an all-zero atomic pointer array contains only nulls.
        // Initialize directly in its allocation, off the vCPU stack.
        let raw = unsafe { alloc_zeroed(Layout::new::<Self>()) };
        NonNull::new(raw.cast()).map(|p| unsafe { Box::from_raw(p.as_ptr()) })
    }

    // The range is in local page numbers for this node, inclusive. Reserve
    // missing arrays without changing a single published pointer. If allocation
    // fails all unpublished nodes are dropped and the donor keeps its grant.
    fn reserve(
        here: Option<&Self>,
        first: usize,
        last: usize,
        shift: u32,
        spare: &mut Vec<Box<Self>>,
    ) -> Option<()> {
        if here.is_none() {
            spare.try_reserve(1).ok()?;
            spare.push(Self::allocate()?);
        }
        if shift != 0 {
            let mask = (1 << shift) - 1;
            for i in first >> shift..=last >> shift {
                let base = i << shift;
                let lo = first.saturating_sub(base);
                let hi = (last - base).min(mask);
                if lo == 0 && hi == mask {
                    continue;
                }
                let ptr = here.map_or(null_mut(), |node| node.0[i].load(Relaxed));
                // The donor rejected overlap, so no whole link can intersect.
                assert_eq!(ptr.addr() & WHOLE, 0);
                // SAFETY: untagged links above leaves name permanent nodes.
                let child = unsafe { ptr.cast::<Self>().as_ref() };
                Self::reserve(child, lo, hi, shift - BITS, spare)?;
            }
        }
        Some(())
    }

    fn publish(
        link: &AtomicPtr<()>,
        first: usize,
        last: usize,
        shift: u32,
        pool: *mut Pool,
        spare: &mut Vec<Box<Self>>,
    ) {
        let old = link.load(Relaxed).cast::<Self>();
        let raw = if old.is_null() {
            Box::into_raw(spare.pop().expect("reserved directory"))
        } else {
            old
        };
        // SAFETY: initialized here or published by an earlier donation.
        let node = unsafe { &*raw };
        if shift == 0 {
            for slot in &node.0[first..=last] {
                debug_assert!(slot.load(Relaxed).is_null());
                slot.store(pool.cast(), Release);
            }
        } else {
            let mask = (1 << shift) - 1;
            for i in first >> shift..=last >> shift {
                let base = i << shift;
                let lo = first.saturating_sub(base);
                let hi = (last - base).min(mask);
                if lo == 0 && hi == mask {
                    debug_assert!(node.0[i].load(Relaxed).is_null());
                    node.0[i].store(pool.map_addr(|p| p | WHOLE).cast(), Release);
                } else {
                    Self::publish(&node.0[i], lo, hi, shift - BITS, pool, spare);
                }
            }
        }
        if old.is_null() {
            link.store(raw.cast(), Release);
        }
    }

    #[cfg(test)]
    unsafe fn destroy(raw: *mut Self, shift: u32) {
        if !raw.is_null() && raw.addr() & WHOLE == 0 {
            // SAFETY: test Arena is exclusive, one Box per directory link.
            let node = unsafe { Box::from_raw(raw) };
            if shift != 0 {
                for child in &node.0 {
                    unsafe { Self::destroy(child.load(Relaxed).cast(), shift - BITS) }
                }
            }
        }
    }
}

pub(super) struct Index {
    primary: AtomicPtr<Pool>,
    extension: AtomicPtr<Pool>,
    other: AtomicPtr<()>,
}

impl Index {
    pub(super) const fn new() -> Self {
        Self {
            primary: AtomicPtr::new(null_mut()),
            extension: AtomicPtr::new(null_mut()),
            other: AtomicPtr::new(null_mut()),
        }
    }

    // SAFETY: the serialized donor has already checked disjointness. All
    // payloads remain mapped through the last use of this arena.
    pub(super) unsafe fn insert(&self, raw: *mut Pool) -> Option<()> {
        if self.primary.load(Relaxed).is_null() {
            self.primary.store(raw, Release);
            return Some(());
        }
        if self.extension.load(Relaxed).is_null() {
            self.extension.store(raw, Release);
            return Some(());
        }
        // SAFETY: the pool, allocation and slab bitmaps are initialized.
        let pool = unsafe { &*raw };
        let first = pool.base / PAGE;
        let last = first + pool.pages - 1;
        let mut spare = Vec::new();
        // SAFETY: only donations initialize links and nodes never move.
        let root = unsafe { self.other.load(Relaxed).cast::<Node>().as_ref() };
        Node::reserve(root, first, last, TOP, &mut spare)?;
        Node::publish(&self.other, first, last, TOP, raw, &mut spare);
        debug_assert!(spare.is_empty());
        Some(())
    }

    #[inline]
    pub(super) fn get(&self, address: usize) -> Option<&Pool> {
        // SAFETY: acquire pairs with publication after successful attach.
        let first = unsafe { self.primary.load(Acquire).as_ref()? };
        if address.wrapping_sub(first.base) < first.pages * PAGE {
            return Some(first);
        }
        // SAFETY: the boot extension has the same lifetime as primary.
        let second = unsafe { self.extension.load(Acquire).as_ref()? };
        if address.wrapping_sub(second.base) < second.pages * PAGE {
            return Some(second);
        }
        self.additional(address / PAGE)
    }

    fn additional(&self, pfn: usize) -> Option<&Pool> {
        let mut ptr = self.other.load(Acquire);
        let mut shift = TOP;
        loop {
            // SAFETY: links to whole ranges terminate the walk below.
            // All other links above shift zero point to permanent arrays.
            let node = unsafe { ptr.cast::<Node>().as_ref()? };
            ptr = node.0[(pfn >> shift) & (WIDTH - 1)].load(Acquire);
            if shift == 0 || ptr.addr() & WHOLE != 0 {
                // SAFETY: leaf and tagged links name initialized pools.
                return unsafe { ptr.map_addr(|p| p & !WHOLE).cast::<Pool>().as_ref() };
            }
            shift -= BITS;
        }
    }
}

#[cfg(test)]
impl Drop for Index {
    fn drop(&mut self) {
        // SAFETY: no readers can outlive the test arena. Pools belong to
        // their donors so only the directory arrays need disposal.
        unsafe { Node::destroy(self.other.load(Relaxed).cast(), TOP) }
    }
}
