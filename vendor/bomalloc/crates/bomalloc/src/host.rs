//! Process-wide backing for the hosted heap. Repeated huge buffers can
//! reuse one mapping without changing the policy of explicit arenas.

use super::{Advice, CachedSource, Layout, NonNull, OsSource, SegmentSource, null_mut};
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};

pub(super) struct Host {
    inner: CachedSource<OsSource, 8>,
    seen_return: AtomicBool,
    spare: AtomicPtr<usize>,
}

const PREFIX: usize = 4096;
const MAX: usize = 64 << 20;

fn eligible(layout: Layout) -> bool {
    layout.size() > 16 << 20 && layout.size() <= MAX && layout.align() <= PREFIX
}

fn backing(capacity: usize) -> Layout {
    debug_assert!(capacity <= MAX && capacity % PREFIX == 0);
    // SAFETY: the payload is bounded by MAX and PREFIX is a power of two.
    unsafe { Layout::from_size_align_unchecked(capacity + PREFIX, PREFIX) }
}

impl Host {
    pub(super) const fn new() -> Self {
        let inner = CachedSource::with_idle_limit(OsSource, 1);
        // SAFETY: the Linux callback only queries resident pages and
        // changes mapping preferences on untouched OS backing.
        #[cfg(all(target_os = "linux", feature = "linux-thp", not(miri)))]
        let inner = unsafe { inner.with_region_advice(super::os::REGION_ADVISOR) };
        Self {
            inner,
            seen_return: AtomicBool::new(false),
            spare: AtomicPtr::new(null_mut()),
        }
    }

    pub(super) fn reserved(&self) -> usize {
        self.inner.reserved()
    }

    pub(super) fn collect(&self) -> usize {
        self.drain() + self.inner.collect()
    }

    // Only the winner of this exchange can access the mapping, including
    // its capacity. No observer follows a pointer loaded from a busy slot.
    fn take(&self) -> Option<(NonNull<u8>, usize)> {
        let base = NonNull::new(self.spare.swap(null_mut(), Ordering::Acquire))?;
        // SAFETY: acquired the prefix written before the release CAS.
        Some((base.cast(), unsafe { base.read() }))
    }

    fn drain(&self) -> usize {
        self.seen_return.store(false, Ordering::Relaxed);
        let Some((base, capacity)) = self.take() else {
            return 0;
        };
        let layout = backing(capacity);
        // SAFETY: take transferred sole ownership of the entire mapping.
        unsafe { (&self.inner).release(base, layout) };
        layout.size()
    }

    fn buffer(&self, size: usize) -> Option<NonNull<u8>> {
        if let Some((base, capacity)) = self.take() {
            if capacity >= size {
                // SAFETY: eligible alignments divide the reserved prefix.
                return Some(unsafe { base.add(PREFIX) });
            }
            // SAFETY: the spare was exclusively removed and cannot fit.
            unsafe { (&self.inner).release(base, backing(capacity)) };
        }
        let capacity = size.next_multiple_of(PREFIX);
        let base = (&self.inner).acquire(backing(capacity))?;
        // SAFETY: the first page belongs to this mapping. Save its full
        // capacity across reuse by smaller requests with other alignments.
        unsafe {
            base.cast::<usize>().write(capacity);
            Some(base.add(PREFIX))
        }
    }
}

// SAFETY: the inner source owns every backing allocation. The extra prefix
// applies only to entire, independent huge mappings. The cache can only
// reissue a mapping after the last access by the returning context.
unsafe impl SegmentSource for &Host {
    const ADVISE: bool = true;

    // Force an ordinary mapping after every seven hints. An earlier
    // huge page can look fully resident even after a single write.
    #[cfg(all(target_os = "linux", feature = "linux-thp", not(miri)))]
    const GROWTH_LIMIT: u8 = 7;

    #[cfg(all(target_os = "linux", feature = "linux-thp", not(miri)))]
    unsafe fn advise_growth(&self, previous: NonNull<u8>, fresh: NonNull<u8>) -> bool {
        // SAFETY: segment layouts bypass both the huge and large caches.
        unsafe { super::os::advise_growth(previous, fresh) }
    }

    unsafe fn advise(&self, p: NonNull<u8>, len: usize, kind: Advice) {
        // SAFETY: ordinary segments are forwarded without a prefix.
        unsafe { (&self.inner).advise(p, len, kind) }
    }

    fn acquire(&self, layout: Layout) -> Option<NonNull<u8>> {
        if eligible(layout) {
            return self.buffer(layout.size());
        }
        // Changing workload or growing the pooled heap ends a huge burst.
        // Never hit this path on a cache, lease, or segment-local allocation.
        // A concurrent release can fill the slot just after a drain reset
        // its hint. Check both so the next growth also clears that spare.
        if self.seen_return.load(Ordering::Relaxed) || !self.spare.load(Ordering::Relaxed).is_null()
        {
            self.drain();
        }
        (&self.inner).acquire(layout)
    }

    unsafe fn release(&self, p: NonNull<u8>, layout: Layout) {
        if !eligible(layout) {
            // SAFETY: the acquisition was forwarded unchanged.
            return unsafe { (&self.inner).release(p, layout) };
        }
        // SAFETY: only buffer() supplies this class of layouts. The prefix
        // remains outside the payload even when a smaller request reuses it.
        let base = unsafe { p.sub(PREFIX) };
        // A single return after collection does not retain memory. This
        // flag is only a policy hint. The slot itself transfers ownership.
        if self.seen_return.swap(true, Ordering::Relaxed)
            && self
                .spare
                .compare_exchange(
                    null_mut(),
                    base.as_ptr().cast(),
                    Ordering::Release,
                    Ordering::Relaxed,
                )
                .is_ok()
        {
            return;
        }
        // SAFETY: no publication took place, so the prefix is still ours.
        let capacity = unsafe { base.cast::<usize>().read() };
        unsafe { (&self.inner).release(base, backing(capacity)) };
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.drain();
    }
}
