use core::alloc::Layout;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::SEGMENT_SIZE;
use crate::class::{BINS, CLASSES, Class, Route, STRIDES, bin, page_count, route};
use crate::directory::Directory;
use crate::segment::{self, AdviceList, Lease, Visit};

// A small heap should not be swept while a worker hands the same
// objects back and forth. Scale subsequent thresholds with heap size.
const MIN_SWEEP: usize = 4 * SEGMENT_SIZE;

const SEGMENT: Layout = match Layout::from_size_align(SEGMENT_SIZE, SEGMENT_SIZE) {
    Ok(layout) => layout,
    Err(_) => panic!("invalid segment geometry"),
};

/// Advisory changes to a contiguous group of whole idle slices.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Advice {
    /// The contents may be discarded. Keep the address range mapped.
    Discard,
    /// The arena will use these slices again.
    Reuse,
}

/// Backing memory for pooled segments and direct allocations.
///
/// # Safety
///
/// For every successful nonzero request the source must provide a disjoint,
/// writable allocation of at least the requested size and alignment. It must
/// remain at a stable address until released with the same layout. The
/// source must not access the allocation while it is lent out except in
/// explicitly advised subranges during callbacks. Shared
/// implementations must allow calls from different contexts, including
/// release on a different thread. A source must not unwind or recursively
/// call the arena it backs.
pub unsafe trait SegmentSource {
    /// Enable discard and reuse callbacks for fully idle slices.
    const ADVISE: bool = false;

    /// Notify the source about an idle range. Both hints must leave the
    /// mapping immediately readable and writable. A source can ignore them.
    ///
    /// # Safety
    ///
    /// The caller exclusively owns this whole-slice subrange of a live
    /// allocation obtained with at least slice alignment. The source
    /// must not touch adjacent ranges. Backing allocations can be larger
    /// than one segment, for example in a cached source.
    unsafe fn advise(&self, _ptr: NonNull<u8>, _length: usize, _advice: Advice) {}

    /// Maximum number of consecutive growth hints accepted along one
    /// chain of small-object segments. Zero disables the hook entirely.
    const GROWTH_LIMIT: u8 = 0;

    /// Prepare a new segment after the same class exhausted the last
    /// slice of an earlier segment. Return true if a hint was applied.
    /// A skipped or declined hint starts a new chain. Implementations
    /// may query the old mapping's residency, never its contents.
    ///
    /// # Safety
    ///
    /// Both pointers are live, distinct segment bases from this source.
    /// `previous` can have concurrent readers and writers. The caller
    /// owns `fresh` exclusively and has not yet initialized its header.
    /// Do not retain either pointer or change the previous mapping.
    unsafe fn advise_growth(&self, _previous: NonNull<u8>, _fresh: NonNull<u8>) -> bool {
        false
    }

    /// Obtain uninitialized storage, or return `None` without side effects.
    fn acquire(&self, layout: Layout) -> Option<NonNull<u8>>;

    /// Request a 2 MiB segment with 2 MiB alignment in a preferred
    /// allocation domain. The caller chooses logical IDs, for example a
    /// NUMA node. Default sources rely on the issuing context's placement.
    /// A source may decline. Return with the normal segment layout.
    fn acquire_segment(&self, _locality: u32) -> Option<NonNull<u8>> {
        self.acquire(SEGMENT)
    }

    /// Return backing storage.
    ///
    /// # Safety
    ///
    /// The pointer and layout must match a live acquisition from this
    /// source. There must be no further accesses to the allocation.
    unsafe fn release(&self, ptr: NonNull<u8>, layout: Layout);
}

/// An independent allocation domain with a hard limit on requested backing
/// bytes. A pooled segment costs 2 MiB including its header. A direct request
/// costs its exact layout size. Source overhead and RSS are not measured.
///
/// Raw pointers must not be used after the arena or its backing is dropped.
/// Free direct allocations explicitly; the arena owns a directory of pooled
/// segments only. Dropping the arena returns all remaining pooled segments.
pub struct Arena<S: SegmentSource> {
    source: S,
    limit: usize,
    reserved: AtomicUsize,
    next_shard: AtomicUsize,
    pub(crate) directory: Directory,
}

impl<S: SegmentSource> Arena<S> {
    /// Construct an empty arena. No backing is requested until first use.
    pub const fn new(source: S, limit: usize) -> Self {
        Self {
            source,
            limit,
            reserved: AtomicUsize::new(0),
            next_shard: AtomicUsize::new(0),
            directory: Directory::new(),
        }
    }

    /// Create an exclusive cache. Keep it between calls for local reuse.
    pub const fn local(&self) -> Local<'_, S> {
        self.new_local(false)
    }

    /// Keep one private mask for consecutive remote returns to the same
    /// word of a slice. Limited to 16 objects or 16 KiB. Flush before parking so
    /// other contexts can reuse them. A plain local publishes immediately.
    pub const fn local_batched(&self) -> Local<'_, S> {
        self.new_local(true)
    }

    /// Opt into short private free lists and batched remote returns.
    /// Only classes previously requested by this context accept returns.
    /// Full lists grow on demand within a shared 1600 KiB capacity.
    /// Cached blocks count as outstanding until flush, drop or collection
    /// by this local. Other contexts cannot reclaim them independently.
    pub const fn local_buffered(&self) -> BufferedLocal<'_, S> {
        self.new_local(true)
    }

    const fn new_local<const N: usize>(&self, batch: bool) -> Local<'_, S, N> {
        Local {
            arena: self,
            hot: [const { None }; CLASSES],
            bins: [const { segment::Bin::new() }; N],
            hint: 0,
            locality: None,
            pending: segment::Pending::new(batch),
            returns: 0,
            threshold: 0,
            budget: EXTRA,
            page_reserve: None,
        }
    }

    /// Bytes charged, including pending acquisitions and idle segments.
    pub fn reserved(&self) -> usize {
        self.reserved.load(Ordering::Relaxed)
    }

    fn acquire(&self, layout: Layout, locality: Option<u32>) -> Option<NonNull<u8>> {
        let n = layout.size();
        // This counter conveys no ownership, only a numeric limit.
        let mut old = self.reserved();
        loop {
            let new = old.checked_add(n).filter(|&total| total <= self.limit)?;
            match self.reserved.compare_exchange_weak(
                old,
                new,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => old = actual,
            }
        }
        let result = match locality {
            Some(node) => {
                debug_assert_eq!(layout, SEGMENT);
                self.source.acquire_segment(node)
            }
            None => self.source.acquire(layout),
        };
        if result.is_none() {
            self.reserved.fetch_sub(n, Ordering::Relaxed);
        }
        result
    }

    // SAFETY: storage came from this arena and no references remain.
    unsafe fn release(&self, ptr: NonNull<u8>, layout: Layout) {
        unsafe { self.source.release(ptr, layout) };
        self.reserved.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    fn pooled<T>(
        &self,
        hint: &mut usize,
        locality: Option<u32>,
        previous: Option<&Lease>,
        pages: usize,
        mut request: impl FnMut(&mut Visit) -> Option<T>,
    ) -> Option<T> {
        let mut find = |preferred: Option<u32>| {
            let mut pending = AdviceList::new();
            // A miss in one preferred domain says nothing about the rest.
            let bound = if preferred.is_none() { pages } else { 0 };
            let value = self.directory.find(hint, bound, |visit| {
                if !visit.matches_locality(preferred) {
                    return None;
                }
                let result = request(visit)?;
                if S::ADVISE {
                    visit.schedule(&mut pending, Advice::Reuse);
                }
                Some(result)
            })?;
            pending.run(&self.source, Advice::Reuse);
            Some(value)
        };
        if let Some(value) = find(locality) {
            return Some(value);
        }
        // Try fresh local backing before taking another domain's spare
        // space. Only a quota or source miss enables cross-domain reuse.
        let (raw, tag) = match self.acquire(SEGMENT, locality) {
            Some(raw) => (raw, locality),
            None if locality.is_some() => {
                if let Some(value) = find(None) {
                    return Some(value);
                }
                (self.acquire(SEGMENT, None)?, None)
            }
            None => return None,
        };
        // No directory guard spans a source call. Only new, untagged
        // segments can receive a growth hint, before the first write.
        let depth = if let Some(lease) = previous {
            // SAFETY: acquire returned an exclusive, aligned segment.
            unsafe { lease.advise_growth(&self.source, raw) }
        } else {
            0
        };
        *hint = self.next_shard.fetch_add(1, Ordering::Relaxed) % crate::directory::SHARDS;
        // SAFETY: the source supplied an exclusive aligned segment.
        let mut new = unsafe { Visit::init(raw, tag, *hint, depth) };
        let result = request(&mut new);
        self.directory.push(*hint, new);
        result
    }

    /// Reserve and zero an exclusively owned run of 4 KiB logical pages.
    /// Both arguments are in pages. Alignment must be a power of two.
    /// A run fits within a single segment, up to 504 pages with unit
    /// alignment. Even one page uses external occupancy bits instead of
    /// a small-object lease. This makes no promise about physical frames.
    pub fn try_zeroed_pages(&self, count: usize, align: usize) -> Option<crate::PageRun<'_, S>> {
        self.try_zeroed_pages_in(count, align, None)
    }

    /// Like [`Self::try_zeroed_pages`] with a preferred segment domain.
    /// The preference is advisory. It is not an isolation boundary.
    pub fn try_zeroed_pages_in(
        &self,
        count: usize,
        align: usize,
        locality: Option<u32>,
    ) -> Option<crate::PageRun<'_, S>> {
        const TOTAL: usize = SEGMENT_SIZE / crate::PAGE_SIZE;
        const HEADER: usize = crate::SLICE_SIZE / crate::PAGE_SIZE;
        // The first usable aligned index is max(HEADER,align) because
        // both are powers of two. Reject impossible layouts before growth.
        if count == 0
            || !align.is_power_of_two()
            || align >= TOTAL
            || count > TOTAL - HEADER.max(align)
        {
            return None;
        }
        let mut hint = 0;
        let mut attempt = || {
            self.pooled(&mut hint, locality, None, page_bound(count, align), |v| {
                v.pages(count, align)
            })
        };
        let base = attempt().or_else(|| {
            self.collect();
            attempt()
        })?;
        // SAFETY: the reservation pins the whole run and reuse advice
        // has completed before initialization begins.
        Some(unsafe { crate::PageRun::zeroed(self, base, count) })
    }

    /// Allocate without retaining a local cache. Zero size returns `None`.
    /// Under pressure a busy shard can cause a transient failure.
    pub fn try_alloc(&self, layout: Layout) -> Option<NonNull<u8>> {
        self.local().try_alloc(layout)
    }

    /// Return an object from any context, even after its original local has
    /// gone away. Pooled memory becomes reusable on a subsequent visit.
    ///
    /// # Safety
    ///
    /// Pass the original live pointer and exact layout from this arena.
    /// Retain the allocation's original pointer, including its provenance,
    /// separately from any reference to a shorter user payload. The caller
    /// must exclusively own the object and never access it again.
    pub unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        // SAFETY: routing depends only on the original layout.
        unsafe {
            match route(layout) {
                Route::Small(class) => segment::return_small(ptr.as_ptr(), class.stride),
                Route::Pages { count, .. } => {
                    segment::return_pages(&self.directory, ptr.as_ptr(), count);
                }
                Route::Direct => self.release(ptr, layout),
            }
        }
    }

    /// Reap returned objects in unleased slices and release whole empty
    /// segments. Skips busy shards. Returns bytes given back to the source.
    pub fn collect(&self) -> usize {
        let mut bytes = 0;
        self.directory.collect(&self.source, |base| {
            // SAFETY: this segment has been detached after proving it empty.
            unsafe { self.release(base, SEGMENT) };
            bytes += SEGMENT_SIZE;
        });
        #[cfg(feature = "bench-counters")]
        {
            crate::inspect::SWEEPS.fetch_add(1, Ordering::Relaxed);
            crate::inspect::RELEASED.fetch_add(bytes, Ordering::Relaxed);
        }
        bytes
    }
}

impl<S: SegmentSource> Drop for Arena<S> {
    fn drop(&mut self) {
        self.directory.clear(|base| {
            // SAFETY: exclusive access to the arena ends pooled lifetimes.
            unsafe { self.source.release(base, SEGMENT) };
        });
    }
}

// Reserve a first slot in every small class and in page bins through
// 64 KiB. Larger page bins must pay for their first slot, too.
const EXTRA: usize = 1600 * 1024 - crate::class::GUARANTEED_BYTES;

/// Context with a fixed set of private return bins. Construct one with
/// [`Arena::local_buffered`]. Plain locals omit this storage entirely.
pub type BufferedLocal<'a, S> = Local<'a, S, BINS>;

/// One execution context's small-object leases. Exclusive access replaces
/// owner IDs and TLS. Flush before a long park; drop also gives up all leases.
/// Live allocations may outlive the local, but never the arena. The bin
/// count is selected by the arena constructor, not a runtime sizing knob.
pub struct Local<'a, S: SegmentSource, const N: usize = 0> {
    bins: [segment::Bin; N],
    arena: &'a Arena<S>,
    hot: [Option<Lease>; CLASSES],
    hint: usize,
    locality: Option<u32>,
    pending: segment::Pending,
    returns: usize,
    threshold: usize,
    budget: usize,
    page_reserve: Option<segment::PageReserve>,
}

// Only a failed unit-alignment search rules out every run of at least
// this length. Keep short page requests off the hint maintenance path.
fn page_bound(count: usize, align: usize) -> usize {
    if align == 1 && count >= 16 { count } else { 0 }
}

impl<S: SegmentSource, const N: usize> Drop for Local<'_, S, N> {
    fn drop(&mut self) {
        for bin in &mut self.bins {
            bin.flush(&self.arena.directory);
        }
    }
}

impl<S: SegmentSource> BufferedLocal<'_, S> {
    /// Allow drained page lists to grow on future bursts. At most 2 MiB
    /// of additional object capacity is shared across all recycled page
    /// lengths, with a 1536 KiB total limit per such list. A flush clears
    /// both eligibility and capacity. No backing is acquired by enabling this option.
    pub const fn with_page_reserve(mut self) -> Self {
        if self.page_reserve.is_none() {
            self.page_reserve = Some(segment::PageReserve::new());
        }
        self
    }
}

impl<S: SegmentSource, const N: usize> Local<'_, S, N> {
    /// Record the segment address of each privately cached block. Returns
    /// capacity and occupied bytes. Excludes leases and pending masks.
    #[doc(hidden)]
    #[cfg(feature = "bench-internals")]
    pub fn inspect_bins(&self, mut record: impl FnMut(usize)) -> (usize, usize) {
        self.bins
            .iter()
            .map(|b| b.inspect(&mut record))
            .fold((0, 0), |(c, u), (x, y)| (c + x, u + y))
    }

    /// Prefer existing segments in a logical allocation domain, then
    /// request a new segment there. Fall back to any segment on pressure.
    /// Changing preference publishes all currently held blocks and leases.
    /// This affects segment selection, not direct allocations, thread
    /// placement or the ownership of live objects. While a preference is
    /// set, buffered locals use leases and batching without reuse bins.
    /// None removes the hint.
    pub fn set_locality(&mut self, locality: Option<u32>) {
        if self.locality != locality {
            self.flush();
            self.locality = locality;
            self.hint = 0;
        }
    }

    /// Enable collection after a sustained burst of pooled returns
    /// without local refills. This may call the underlying source during
    /// a deallocation. The default is explicit or pressure-only collection.
    pub const fn with_automatic_collection(mut self) -> Self {
        self.set_automatic_collection(true);
        self
    }

    /// Change the return-burst collection policy for this local.
    /// This does not disable explicit collection or retry under pressure.
    pub const fn set_automatic_collection(&mut self, enabled: bool) {
        self.returns = 0;
        self.threshold = if enabled { MIN_SWEEP } else { 0 };
    }

    fn publish_returns(&mut self) {
        self.budget = EXTRA;
        if let Some(reserve) = &mut self.page_reserve {
            *reserve = segment::PageReserve::new();
        }
        for bin in &mut self.bins {
            bin.flush(&self.arena.directory);
        }
        self.pending.flush();
    }

    /// Publish all private returns and relinquish every lease without
    /// waiting for live objects or other producers.
    pub fn flush(&mut self) {
        self.returns = 0;
        self.publish_returns();
        for lease in &mut self.hot {
            *lease = None;
        }
    }

    /// Allocate uninitialized storage. Zero size returns `None`. On a miss
    /// under pressure, relinquish leases and collect before retrying once.
    #[inline(always)]
    pub fn try_alloc(&mut self, layout: Layout) -> Option<NonNull<u8>> {
        if layout.size() == 0 {
            return None;
        }
        if N != 0 {
            return self.alloc_buffered(layout, bin(layout));
        }
        self.unbuffered(layout, route(layout))
    }

    #[inline(always)]
    fn alloc_buffered(&mut self, layout: Layout, index: Option<usize>) -> Option<NonNull<u8>> {
        debug_assert_eq!(index, bin(layout));
        if let Some(index) = index {
            if let Some(ptr) =
                self.bins[index].take(STRIDES[index], self.locality, &mut self.budget)
            {
                #[cfg(feature = "bench-counters")]
                if index < CLASSES {
                    crate::inspect::REUSED.fetch_add(1, Ordering::Relaxed);
                }
                return Some(ptr);
            }
        }
        self.refill_buffered(layout)
    }

    // Keep lease and page replenishment off the short buffered hit path.
    // An unbuffered local can take from its lease directly in the caller.
    #[inline(never)]
    fn refill_buffered(&mut self, layout: Layout) -> Option<NonNull<u8>> {
        self.unbuffered(layout, route(layout))
    }

    #[inline(always)]
    fn unbuffered(&mut self, layout: Layout, route: Route) -> Option<NonNull<u8>> {
        match route {
            Route::Small(class) => self.take_small(class, layout),
            _ => self.miss(layout),
        }
    }

    #[inline(always)]
    fn take_small(&mut self, class: Class, layout: Layout) -> Option<NonNull<u8>> {
        if let Some(lease) = &mut self.hot[class.index] {
            if let Some(block) = NonNull::new(lease.take(class)) {
                return Some(block);
            }
        }
        self.miss(layout)
    }

    #[inline(never)]
    fn miss(&mut self, layout: Layout) -> Option<NonNull<u8>> {
        let route = route(layout);
        if let Route::Small(class) = route {
            if let Some(lease) = &mut self.hot[class.index] {
                if let Some(block) = NonNull::new(lease.receive(class)) {
                    return Some(block);
                }
            }
            // The normal case relinquishes the lease before searching.
            // Sources which sample growth can pin just the final slice
            // until we know whether this refill actually needs a new map.
            if S::GROWTH_LIMIT == 0
                || self.locality.is_some()
                || !self.hot[class.index].as_ref().is_some_and(Lease::is_last)
            {
                self.hot[class.index] = None;
            }
        } else if N != 0 {
            // The common small-object lease refill never needs to look up
            // the bin a second time. Only page bins can earn extra capacity.
            if let Some(reserve) = &mut self.page_reserve {
                if let Some(index) = bin(layout) {
                    self.bins[index].note_empty(reserve);
                }
            }
        }
        // Let alternating short bursts reuse the same backing. Only a
        // sustained run of slow returns should trigger a collection.
        self.returns = 0;
        self.pending.flush();
        self.slow(route, layout).or_else(|| {
            self.flush();
            self.arena.collect();
            self.slow(route, layout)
        })
    }

    #[inline(never)]
    fn slow(&mut self, route: Route, layout: Layout) -> Option<NonNull<u8>> {
        match route {
            Route::Small(class) => self.refill(class),
            Route::Pages { count, align } => self.arena.pooled(
                &mut self.hint,
                self.locality,
                None,
                page_bound(count, align),
                |v| v.pages(count, align),
            ),
            Route::Direct => self.arena.acquire(layout, None),
        }
    }

    fn refill(&mut self, class: Class) -> Option<NonNull<u8>> {
        // Dropped on both success and failure, before any pressure retry.
        let previous = self.hot[class.index].take();
        let mut lease =
            self.arena
                .pooled(&mut self.hint, self.locality, previous.as_ref(), 0, |v| {
                    v.lease(class)
                })?;
        let ptr = lease.take(class);
        self.hot[class.index] = Some(lease);
        NonNull::new(ptr)
    }

    /// Allocate and zero all requested bytes, including reused blocks.
    #[inline]
    pub fn try_alloc_zeroed(&mut self, layout: Layout) -> Option<NonNull<u8>> {
        let block = self.try_alloc(layout)?;
        // SAFETY: the new allocation covers the requested size.
        unsafe { block.as_ptr().write_bytes(0, layout.size()) };
        Some(block)
    }

    /// Resize with the original alignment. Failure (including zero or
    /// overflow) preserves the allocation. Success transfers ownership to
    /// the returned pointer even when its address has not changed.
    ///
    /// # Safety
    ///
    /// Supply a live allocation and exact layout as for [`Self::deallocate`].
    pub unsafe fn try_realloc(
        &mut self,
        ptr: NonNull<u8>,
        old: Layout,
        size: usize,
    ) -> Option<NonNull<u8>> {
        if size == 0 {
            return None;
        }
        if size == old.size() {
            return Some(ptr);
        }
        let new = Layout::from_size_align(size, old.align()).ok()?;
        let (from, to) = (route(old), route(new));
        match (from, to) {
            (Route::Small(a), Route::Small(b)) if a == b => return Some(ptr),
            (Route::Pages { count: a, .. }, Route::Pages { count: b, .. }) if b <= a => {
                if b < a {
                    // SAFETY: release only the exclusive tail. The prefix
                    // remains live and pins the same segment.
                    unsafe {
                        segment::return_pages(
                            &self.arena.directory,
                            ptr.as_ptr().add(b * crate::PAGE_SIZE),
                            a - b,
                        )
                    };
                }
                return Some(ptr);
            }
            (Route::Pages { count: a, .. }, Route::Pages { count: b, .. }) => {
                // SAFETY: growth only appends pages to this live run.
                if unsafe {
                    self.arena
                        .directory
                        .try_grow(ptr, a, b, self.locality, &self.arena.source)
                } {
                    return Some(ptr);
                }
            }
            _ => {}
        }
        // The two routes already identify the bins. Keep ordinary alloc
        // and free on their compact lookup table.
        let replacement = if N != 0 {
            self.alloc_buffered(new, to.bin())
        } else {
            self.unbuffered(new, to)
        }?;
        // SAFETY: both allocations are live and disjoint through the copy.
        unsafe {
            ptr.as_ptr()
                .copy_to_nonoverlapping(replacement.as_ptr(), size.min(old.size()));
            if N != 0 {
                self.free_buffered(ptr, old, from.bin());
            } else {
                self.return_unbuffered(ptr, old, from);
            }
        }
        Some(replacement)
    }

    #[inline(never)]
    unsafe fn return_non_small(&mut self, ptr: NonNull<u8>, layout: Layout) {
        debug_assert!(!matches!(route(layout), Route::Small(_)));
        if let Some(count) = page_count(layout.size(), layout.align()) {
            #[cfg(feature = "bench-counters")]
            crate::inspect::PAGE_RETURNS.fetch_add(1, Ordering::Relaxed);
            // Try the shard that just gained space on the next miss.
            // SAFETY: read its immutable index while our run still
            // pins the segment. Never retain or follow a stale pointer.
            self.hint =
                unsafe { segment::return_pages(&self.arena.directory, ptr.as_ptr(), count) };
            self.returned(count * crate::PAGE_SIZE);
        } else {
            // SAFETY: this is an entire non-pooled allocation.
            unsafe { self.arena.release(ptr, layout) };
        }
    }

    #[inline]
    fn returned(&mut self, bytes: usize) {
        if self.threshold != 0 {
            self.returns += bytes;
            if self.returns >= self.threshold {
                self.sweep();
            }
        }
    }

    #[inline(never)]
    fn sweep(&mut self) {
        self.returns = 0;
        if self.arena.reserved() >= MIN_SWEEP {
            self.publish_returns();
            self.arena.collect();
        }
        self.threshold = MIN_SWEEP.max(self.arena.reserved() / 4);
    }

    /// Return a block, reusing its storage immediately if we hold its lease.
    ///
    /// # Safety
    ///
    /// Same requirements as [`Arena::deallocate`]. The allocating local need
    /// not be the same, but the arena must match.
    #[inline(always)]
    pub unsafe fn deallocate(&mut self, ptr: NonNull<u8>, layout: Layout) {
        if N != 0 {
            return unsafe { self.free_buffered(ptr, layout, bin(layout)) };
        }
        unsafe { self.return_unbuffered(ptr, layout, route(layout)) };
    }

    // SAFETY: index must be the bin for the original live allocation.
    #[inline(always)]
    unsafe fn free_buffered(&mut self, ptr: NonNull<u8>, layout: Layout, index: Option<usize>) {
        debug_assert_eq!(index, bin(layout));
        if let Some(index) = index {
            // SAFETY: all members of a bin have identical strides and
            // can satisfy every supported alignment in that bin.
            if unsafe { self.bins[index].put(ptr.as_ptr()) } {
                #[cfg(feature = "bench-counters")]
                if index < CLASSES {
                    crate::inspect::LOCAL.fetch_add(1, Ordering::Relaxed);
                }
                return;
            }
            return unsafe { self.return_full(ptr, layout, index) };
        }
        unsafe { self.return_non_small(ptr, layout) };
    }

    #[inline(never)]
    unsafe fn return_full(&mut self, ptr: NonNull<u8>, layout: Layout, index: usize) {
        // SAFETY: this exact bin just rejected the original block.
        if unsafe { self.bins[index].grow(ptr.as_ptr(), &mut self.budget, &mut self.page_reserve) }
        {
            #[cfg(feature = "bench-counters")]
            if index < CLASSES {
                crate::inspect::LOCAL.fetch_add(1, Ordering::Relaxed);
            }
            return;
        }
        // Pure consumers often arrive here with a closed bin. Its index
        // already determines the small class, even for a foreign block.
        if index < CLASSES {
            let class = Class {
                index,
                stride: STRIDES[index] as usize,
            };
            unsafe { self.return_small(ptr, class) };
        } else {
            unsafe { self.return_non_small(ptr, layout) };
        }
    }

    #[inline(always)]
    unsafe fn return_unbuffered(&mut self, ptr: NonNull<u8>, layout: Layout, route: Route) {
        match route {
            Route::Small(class) => unsafe { self.return_small(ptr, class) },
            _ => unsafe { self.return_non_small(ptr, layout) },
        }
    }

    #[inline(always)]
    unsafe fn return_small(&mut self, ptr: NonNull<u8>, class: Class) {
        if let Some(lease) = &mut self.hot[class.index] {
            // SAFETY: caller supplies a unique small object from this arena.
            if unsafe { lease.try_put(ptr.as_ptr()) } {
                #[cfg(feature = "bench-counters")]
                crate::inspect::LOCAL.fetch_add(1, Ordering::Relaxed);
                return;
            }
        }
        // SAFETY: the caller transferred this block and no local
        // lease accepted it. It pins its original slice until drained.
        unsafe { self.pending.push(ptr.as_ptr(), class) };
        self.returned(class.stride);
    }
}
