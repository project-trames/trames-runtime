//! Owned, page-aligned storage for clients that cannot embed free links.
use crate::{Arena, PAGE_SIZE, SegmentSource, segment};
use core::ops::{Deref, DerefMut};
use core::ptr::NonNull;
use core::slice;

/// Exclusive ownership of a nonempty run of zero-initialized logical pages.
///
/// The allocator never puts a free-list link in a returned page. The backing
/// source determines physical contiguity. Before dropping or splitting a run,
/// revoke any outstanding external mappings and device access to those pages.
/// A run cannot outlive its originating arena.
///
/// Obtain one with [`Arena::try_zeroed_pages`]. Dropping each piece publishes
/// its page bits independently, including after a cross-context transfer.
pub struct PageRun<'a, S: SegmentSource> {
    arena: &'a Arena<S>,
    base: NonNull<u8>,
    pages: usize,
}

// SAFETY: a run owns a disjoint range. Its immutable views contain only
// initialized bytes, mutation requires exclusive access, and the page
// return protocol supports remote returns when the arena is shared.
unsafe impl<S: SegmentSource + Sync> Send for PageRun<'_, S> {}
// SAFETY: an immutable borrow exposes only shared byte slices.
unsafe impl<S: SegmentSource + Sync> Sync for PageRun<'_, S> {}

impl<'a, S: SegmentSource> PageRun<'a, S> {
    // SAFETY: the page map has reserved these pages exclusively for this
    // caller. The range is nonempty, in one segment and still outstanding.
    pub(crate) unsafe fn zeroed(arena: &'a Arena<S>, base: NonNull<u8>, pages: usize) -> Self {
        unsafe { base.as_ptr().write_bytes(0, pages * PAGE_SIZE) };
        Self { arena, base, pages }
    }

    /// Number of 4 KiB logical pages in this run.
    pub fn page_count(&self) -> usize {
        self.pages
    }

    /// Split at a page boundary. Keep the prefix and return the suffix.
    /// Both must be nonempty. An invalid index leaves this run unchanged.
    pub fn split_off(&mut self, at: usize) -> Option<Self> {
        if at == 0 || at >= self.pages {
            return None;
        }
        let pages = self.pages - at;
        self.pages = at;
        // SAFETY: both pieces are disjoint, initialized and outstanding.
        let base = unsafe { self.base.add(at * PAGE_SIZE) };
        Some(Self {
            arena: self.arena,
            base,
            pages,
        })
    }
}

impl<S: SegmentSource> Deref for PageRun<'_, S> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        // SAFETY: initialization covers the entire owned range.
        unsafe { slice::from_raw_parts(self.base.as_ptr(), self.pages * PAGE_SIZE) }
    }
}

impl<S: SegmentSource> DerefMut for PageRun<'_, S> {
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: exclusive borrow of this live piece of the run.
        unsafe { slice::from_raw_parts_mut(self.base.as_ptr(), self.pages * PAGE_SIZE) }
    }
}

impl<S: SegmentSource> Drop for PageRun<'_, S> {
    fn drop(&mut self) {
        // SAFETY: split_off transfers the tail out of this count. No
        // borrowing views outlive this owner. Never touch the payload.
        unsafe { segment::return_pages(&self.arena.directory, self.base.as_ptr(), self.pages) };
    }
}
