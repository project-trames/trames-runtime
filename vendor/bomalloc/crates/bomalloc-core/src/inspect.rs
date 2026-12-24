//! Unstable observation points for the isolated benchmark driver.
//! None of these are part of the default build.
use crate::class::{Route, route};
use crate::{PAGE_SIZE, segment, slot::Slot};
use core::alloc::Layout;
use core::ptr::NonNull;

/// Capacity of a nonempty layout and whether it uses logical pages.
/// Direct requests report their size before source-specific padding.
pub fn storage(layout: Layout) -> (usize, bool) {
    match route(layout) {
        Route::Small(c) => (c.stride, false),
        Route::Pages { count, .. } => (count * PAGE_SIZE, true),
        Route::Direct => (layout.size(), false),
    }
}

/// Exact address and bit of the return word. Only for comparing destinations.
/// # Safety
/// Supply a live, original small allocation and its layout from this core.
/// Never use the returned address to access memory.
pub unsafe fn target(ptr: NonNull<u8>, layout: Layout) -> (usize, u64) {
    let Route::Small(c) = route(layout) else {
        panic!("expected a small block")
    };
    // SAFETY: the caller retains the live object throughout this query.
    let (word, bit) =
        unsafe { Slot::target(segment::slot_of(ptr.as_ptr()), ptr.as_ptr(), c.stride) };
    (word.addr(), bit)
}

#[cfg(feature = "bench-counters")]
mod counters {
    use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    pub(crate) static LOCAL: AtomicUsize = AtomicUsize::new(0);
    pub(crate) static REUSED: AtomicUsize = AtomicUsize::new(0);
    pub(crate) static PENDING: AtomicUsize = AtomicUsize::new(0);
    pub(crate) static SWITCHES: AtomicUsize = AtomicUsize::new(0);
    pub(crate) static PUBLISHED: AtomicUsize = AtomicUsize::new(0);
    pub(crate) static DRAINED: AtomicUsize = AtomicUsize::new(0);
    pub(crate) static PEAK: AtomicUsize = AtomicUsize::new(0);
    pub(crate) static PAGE_RETURNS: AtomicUsize = AtomicUsize::new(0);

    /// Page runs published by a local after bypassing or overflowing a
    /// bin. Excludes explicit bin flushes and realloc tail releases.
    pub fn reset_page_returns() -> usize {
        PAGE_RETURNS.swap(0, Relaxed)
    }

    pub(crate) static SWEEPS: AtomicUsize = AtomicUsize::new(0);
    pub(crate) static RELEASED: AtomicUsize = AtomicUsize::new(0);
    pub(crate) static LOOKUPS: AtomicUsize = AtomicUsize::new(0);
    pub(crate) static SCANNED: AtomicUsize = AtomicUsize::new(0);
    pub(crate) static VISITS: AtomicUsize = AtomicUsize::new(0);

    /// Directory searches, linked headers followed and territories tried.
    /// Read at a quiescent boundary. Excludes collection and new segments.
    pub fn reset_search() -> [usize; 3] {
        [&LOOKUPS, &SCANNED, &VISITS].map(|a| a.swap(0, Relaxed))
    }

    /// Read and reset the per-process counters at a quiescent boundary.
    /// In order, local returns, pending objects, target switches, published
    /// masks, drained or retired objects, peak pending per local and bin hits.
    /// The final two counters track collections and whole segment bytes
    /// released by them. Object counters describe small objects only.
    pub fn reset() -> [usize; 9] {
        [
            &LOCAL, &PENDING, &SWITCHES, &PUBLISHED, &DRAINED, &PEAK, &REUSED, &SWEEPS, &RELEASED,
        ]
        .map(|a| a.swap(0, Relaxed))
    }
}

#[cfg(feature = "bench-counters")]
pub(crate) use counters::*;
#[cfg(feature = "bench-counters")]
pub use counters::{reset, reset_page_returns, reset_search};
