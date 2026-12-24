#![deny(unsafe_op_in_unsafe_fn, missing_docs)]
//! Hosted allocation with a process-wide arena and thread-local leases.
//!
//! ```
//! use bomalloc::BoGlobalAllocator;
//! #[global_allocator]
//! static GLOBAL: BoGlobalAllocator = BoGlobalAllocator;
//! let v = vec![7_u64; 32];
//! assert_eq!(v[31], 7);
//! ```
//!
//! All instances use the same arena. For explicit limits create an
//! [`Arena`] with [`OsSource`] and keep a [`Local`] per worker instead.

#[cfg_attr(
    all(
        windows,
        target_arch = "x86_64",
        target_env = "gnu",
        target_abi = "",
        not(miri)
    ),
    path = "mingw.rs"
)]
mod cache;
mod host;
mod os;
pub use bomalloc_core::{
    Advice, Arena, BufferedLocal, CachedSource, Local, PageRun, RegionAdvisor, SegmentSource,
};

pub use os::OsSource;
use std::alloc::{GlobalAlloc, Layout};
use std::cell::RefCell;
use std::ptr::{NonNull, null_mut};

type SharedSource = &'static host::Host;
static SOURCE: host::Host = host::Host::new();
static HEAP: Arena<SharedSource> = Arena::new(&SOURCE, usize::MAX);

type ThreadCache = RefCell<BufferedLocal<'static, SharedSource>>;

const fn new_cache() -> ThreadCache {
    RefCell::new(
        HEAP.local_buffered()
            .with_page_reserve()
            .with_automatic_collection(),
    )
}

/// A handle to the shared hosted allocator. Suitable for `#[global_allocator]`.
#[derive(Clone, Copy, Debug, Default)]
pub struct BoGlobalAllocator;

#[cold]
#[inline(never)]
fn temporary<R>(f: impl Fn(&mut BufferedLocal<'_, SharedSource>) -> R) -> R {
    f(&mut HEAP.local_buffered())
}

#[inline(always)]
fn with_local<R>(f: impl Fn(&mut BufferedLocal<'_, SharedSource>) -> R) -> R {
    // During TLS destruction and reentrancy, use a temporary lease on the
    // same arena. No recursion guard needs a different pointer domain.
    try_local(&f).unwrap_or_else(|| temporary(f))
}

#[inline(always)]
fn try_local<R>(f: impl FnOnce(&mut BufferedLocal<'_, SharedSource>) -> R) -> Option<R> {
    cache::with(|cell| cell.try_borrow_mut().ok().map(|mut local| f(&mut local))).flatten()
}

impl BoGlobalAllocator {
    /// Enable or disable collection during a long burst of pooled frees
    /// on this thread. Enabled by default. Disabling can reduce release
    /// latency but retains more memory until explicit collection.
    pub fn set_thread_automatic_collection(&self, enabled: bool) {
        with_local(|local| local.set_automatic_collection(enabled));
    }

    /// Prefer segments tagged with this logical domain on the calling
    /// thread. Changing domains flushes local storage. The OS decides
    /// physical placement. This does not bind CPUs or migrate live data.
    pub fn set_thread_locality(&self, locality: Option<u32>) {
        with_local(|local| local.set_locality(locality));
    }

    /// Release this thread's leases before a long park.
    pub fn flush(&self) {
        with_local(|local| local.flush());
    }

    /// Relinquish this thread's leases and return empty segments to the OS.
    /// Other threads are not stopped. Returns the number of backing bytes released.
    pub fn collect(&self) -> usize {
        self.flush();
        HEAP.collect() + SOURCE.collect()
    }

    /// Snapshot of requested OS mapping bytes including cached regions.
    pub fn reserved(&self) -> usize {
        SOURCE.reserved()
    }
}

#[inline]
fn raw(block: Option<NonNull<u8>>) -> *mut u8 {
    block.map_or(null_mut(), NonNull::as_ptr)
}

// A Box or a reference can narrow its pointer's permissions to the old
// object. A return must be able to access the header, the entire size
// class (including padding) and the original OS allocation. Recover the
// provenance exposed by OsSource while this block still pins its mapping.
// Also expose the returning pointer itself so access within a dropping
// Box can use that Box's own permission until its destructor returns.
// SAFETY: ptr names a live allocation of the hosted arena, with no
// remaining access through the old user pointer.
#[inline(always)]
unsafe fn recover(ptr: *mut u8) -> NonNull<u8> {
    unsafe {
        NonNull::new_unchecked(std::ptr::with_exposed_provenance_mut(
            ptr.expose_provenance(),
        ))
    }
}

// Keep captured arguments to the reentrant fallback out of the hit path.
// Pass them by value across the cold call boundary.
#[cold]
#[inline(never)]
fn fallback_alloc(layout: Layout) -> *mut u8 {
    raw(HEAP.local_buffered().try_alloc(layout))
}

#[cold]
#[inline(never)]
unsafe fn fallback_free(ptr: *mut u8, layout: Layout) {
    unsafe { HEAP.local_buffered().deallocate(recover(ptr), layout) }
}

// SAFETY: each request goes to the same static arena. The source maps OS
// pages directly and the local cache is inline. No operation unwinds on OOM.
unsafe impl GlobalAlloc for BoGlobalAllocator {
    #[inline(always)]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        try_local(|l| raw(l.try_alloc(layout))).unwrap_or_else(|| fallback_alloc(layout))
    }

    #[inline(always)]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        raw(with_local(|l| l.try_alloc_zeroed(layout)))
    }

    #[inline(always)]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: GlobalAlloc requires the original allocation and layout.
        if try_local(|l| unsafe { l.deallocate(recover(ptr), layout) }).is_none() {
            unsafe { fallback_free(ptr, layout) };
        }
    }

    #[inline(always)]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        // SAFETY: GlobalAlloc transfers the live allocation on success.
        raw(with_local(|l| unsafe {
            l.try_realloc(recover(ptr), layout, size)
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    #[test]
    #[cfg_attr(miri, ignore = "concurrent stress test")]
    fn distinct_thread_caches_and_reentrant_allocations() {
        const WORKERS: usize = 8;
        let both = Barrier::new(WORKERS);
        let addresses = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..WORKERS)
                .map(|_| {
                    scope.spawn(|| {
                        let address = cache::with(|cell| {
                            let _guard = cell.borrow_mut();
                            let layout = Layout::new::<[u8; 128]>();
                            // SAFETY: the nested calls must see a busy cache and
                            // use temporary leases on the same hosted arena.
                            unsafe {
                                let p = BoGlobalAllocator.alloc(layout);
                                assert!(!p.is_null());
                                p.write(0x55);
                                BoGlobalAllocator.dealloc(p, layout);
                            }
                            std::ptr::from_ref(cell).addr()
                        })
                        .unwrap();
                        both.wait();
                        let next = cache::with(|cell| std::ptr::from_ref(cell).addr());
                        assert_eq!(next, Some(address));
                        address
                    })
                })
                .collect();
            threads
                .into_iter()
                .map(|t| t.join().unwrap())
                .collect::<Vec<_>>()
        });
        let mut unique = addresses;
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), WORKERS);
        BoGlobalAllocator.collect();
        assert_eq!(BoGlobalAllocator.reserved(), 0);
    }
}
