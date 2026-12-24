//! Optional, bounded reuse for large requests. The core arena and its
//! quotas have no dependency on this policy.
use core::alloc::Layout;
use core::cell::UnsafeCell;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

use crate::pages::{Map, Returns, runs};
use crate::protocol;
use crate::{Advice, SegmentSource};

// Reuse the 512-bit map with 64 KiB units. The map reserves indices
// 0..8 for a header. Here the metadata is external, so map only the
// remaining 504 units and subtract that bias on address translation.
const UNIT: usize = 64 * 1024;
const BIAS: usize = 8;
const GROUP: usize = BIAS * UNIT;
const REGION: Layout = match Layout::from_size_align(504 * UNIT, UNIT) {
    Ok(layout) => layout,
    Err(_) => panic!("invalid cache geometry"),
};

/// Optional density checks and mapping preferences for large runs.
/// See [`CachedSource::with_region_advice`] for the safety requirements.
#[derive(Clone, Copy)]
pub struct RegionAdvisor {
    /// Query residency in one 64 KiB unit. Its payload may be in use.
    /// A positive answer can trigger advice for unused space.
    pub dense: unsafe fn(NonNull<u8>) -> bool,
    /// Suggest a mapping policy for an untouched range in bytes.
    /// Both address and length are multiples of 64 KiB.
    pub prepare: unsafe fn(NonNull<u8>, usize),
}

struct Region {
    base: Option<NonNull<u8>>,
    map: Map,
    // Placements grow downward. Only a new low address can reach space
    // below this offset. Zero also disables further observations.
    untouched: usize,
    previous_dense: bool,
    sampled: Option<bool>,
}

struct Slot {
    busy: AtomicU8,
    returns: Returns,
    region: UnsafeCell<Region>,
}

// SAFETY: try_visit and request_reap transfer exclusive access through
// the same state word. Returns publish bits only for their own live runs.
unsafe impl Sync for Slot {}
// SAFETY: the source must support cross-context returns. Moving this
// exclusively owned metadata does not move any backing allocation.
unsafe impl Send for Slot {}

impl Slot {
    const fn new() -> Self {
        Self {
            busy: AtomicU8::new(0),
            returns: Returns::new(),
            region: UnsafeCell::new(Region {
                base: None,
                map: Map::new(),
                untouched: 0,
                previous_dense: false,
                sampled: None,
            }),
        }
    }
}

impl Region {
    // A full region may be visited repeatedly before another mapping is
    // needed. Sample each new boundary at most once, including on misses.
    fn density(&mut self, base: NonNull<u8>, advisor: RegionAdvisor) -> bool {
        if self.untouched == 0 {
            return self.previous_dense;
        }
        debug_assert!(self.untouched <= REGION.size() - UNIT);
        self.sampled.unwrap_or_else(|| {
            // SAFETY: this visitor pins the mapping and the unit beginning
            // at the previous low address. No payload bytes are accessed.
            let dense = unsafe { (advisor.dense)(base.add(self.untouched)) };
            self.sampled = Some(dense);
            dense
        })
    }

    fn grow(
        &mut self,
        base: NonNull<u8>,
        start: usize,
        nearby_dense: bool,
        advisor: RegionAdvisor,
    ) {
        // Only the first grant can use evidence from the previous region.
        // In that case it counts as one observation, never two.
        let dense = if self.untouched == REGION.size() {
            nearby_dense
        } else {
            self.density(base, advisor)
        };
        let confirmed = dense && self.previous_dense;
        if dense {
            // Leave a sample unit outside the hint until two successive
            // observations justify preparing the entire remaining prefix.
            let low = if confirmed { 0 } else { start + UNIT };
            if low < self.untouched {
                // SAFETY: every earlier placement started at or above
                // untouched. This range is exclusive even if the upper
                // portion of the new run overlaps a previously used run.
                unsafe { (advisor.prepare)(base.add(low), self.untouched - low) };
            }
        }
        self.untouched = if confirmed { 0 } else { start };
        self.previous_dense = dense;
        self.sampled = None;
    }

    fn advise<S: SegmentSource>(&mut self, base: NonNull<u8>, source: &S, kind: Advice) {
        if S::ADVISE {
            runs(self.map.advice(kind), |start, count| {
                // SAFETY: group zero is permanently unavailable. These
                // groups are exclusively owned by the current visitor.
                unsafe { source.advise(base.add((start - 1) * GROUP), count * GROUP, kind) };
            });
        }
    }
}

// Only the selected large requests use this prefix. Their exact
// layout determines the padding and number of units. Do not infer
// membership by inspecting a concurrently recycled region address.
#[repr(C)]
#[derive(Clone, Copy)]
struct Location {
    slot: usize,
    start: usize,
}

fn selected(layout: Layout) -> bool {
    (1024 * 1024 < layout.size() && layout.size() <= 16 * 1024 * 1024) && layout.align() <= 4096
}

fn padded(layout: Layout) -> (usize, Layout) {
    let offset = layout.align().max(size_of::<Location>());
    // SAFETY: selected sizes are bounded by 16 MiB and offset by 4096.
    (offset, unsafe {
        Layout::from_size_align_unchecked(
            layout.size() + offset,
            layout.align().max(align_of::<Location>()),
        )
    })
}

/// A source adapter for variable large allocations. Use `&CachedSource`
/// as the arena's source. Each of the N regions can keep up to 31.5 MiB
/// mapped, allocated lazily. Requests above 1 MiB through 16 MiB with
/// alignment at most 4 KiB share variable-length 64 KiB runs. A busy,
/// full or unavailable cache falls back to a separate source allocation.
///
/// An arena's limit still counts its own requested bytes. Use the original
/// source directly for a hard limit on underlying backing requests.
pub struct CachedSource<S: SegmentSource, const N: usize> {
    source: S,
    slots: [Slot; N],
    warm: usize,
    advisor: Option<RegionAdvisor>,
    live_bytes: AtomicUsize,
    mapped: AtomicUsize,
}

impl<S: SegmentSource, const N: usize> CachedSource<S, N> {
    /// Construct an empty cache without acquiring backing memory.
    pub const fn new(source: S) -> Self {
        Self::with_idle_limit(source, N)
    }

    /// Construct a cache with a limit on warm regions when all runs
    /// are idle. Allow one more warm region per started 16 MiB of
    /// active run capacity, up to a total maximum of N. Only empty regions can
    /// retire. A live object always pins its own region.
    pub const fn with_idle_limit(source: S, warm: usize) -> Self {
        Self {
            source,
            slots: [const { Slot::new() }; N],
            mapped: AtomicUsize::new(0),
            warm: if warm > N { N } else { warm },
            advisor: None,
            live_bytes: AtomicUsize::new(0),
        }
    }

    /// Configure a [`RegionAdvisor`] for newly mapped regions. It runs
    /// under the region visitor. Reuse wholly inside the previously
    /// allocated part of a region skips the callbacks.
    ///
    /// # Safety
    ///
    /// Neither callback may unwind, reenter this cache, retain pointers
    /// or read or write any bytes of the mapping. Only `prepare` may
    /// change mapping preferences and only within the exclusive range
    /// passed to it. Both must preserve accessibility. Calls on different
    /// regions may be concurrent. The source must permit these operations.
    pub const unsafe fn with_region_advice(mut self, advise: RegionAdvisor) -> Self {
        self.advisor = Some(advise);
        self
    }

    /// Snapshot of backing bytes including idle regions, prefixes on
    /// separate large allocations and requests that bypass the cache.
    pub fn reserved(&self) -> usize {
        self.mapped.load(Ordering::Relaxed)
    }

    fn map(&self, layout: Layout) -> Option<NonNull<u8>> {
        let result = self.source.acquire(layout)?;
        self.mapped.fetch_add(layout.size(), Ordering::Relaxed);
        Some(result)
    }

    unsafe fn unmap(&self, ptr: NonNull<u8>, layout: Layout) {
        // SAFETY: original backing pointer and corresponding request.
        unsafe { self.source.release(ptr, layout) };
        self.mapped.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    fn separate(&self, layout: Layout) -> Option<NonNull<u8>> {
        self.map(layout).or_else(|| {
            if self.collect() == 0 {
                None
            } else {
                self.map(layout)
            }
        })
    }

    fn visit<T>(&self, slot: &Slot, f: impl FnOnce(&mut Region) -> T) -> Option<(T, usize)> {
        if !protocol::try_visit(&slot.busy) {
            return None;
        }
        // SAFETY: only the visitor can mutate the region. The closure
        // does not return references to it. Sources cannot unwind.
        let region = unsafe { &mut *slot.region.get() };
        region.map.reap(&slot.returns);
        let result = f(region);
        let retired = self.finish_visit(slot);
        Some((result, retired))
    }

    fn release_empty(&self, region: &mut Region) -> usize {
        if !region.map.empty() {
            return 0;
        }
        let Some(base) = region.base.take() else {
            return 0;
        };
        region.map = Map::new();
        // SAFETY: all runs have returned and this visitor is exclusive.
        unsafe { self.unmap(base, REGION) };
        REGION.size()
    }

    // SAFETY invariant: callers hold the visitor state. Each successful
    // iteration consumes a new return notification. While this slot is
    // busy no new runs can be issued from it.
    fn finish_visit(&self, slot: &Slot) -> usize {
        let mut bytes = 0;
        while protocol::reap_again(&slot.busy) {
            let region = unsafe { &mut *slot.region.get() };
            region.map.reap(&slot.returns);
            bytes += self.release_empty(region);
        }
        bytes
    }

    fn keep(&self, live: usize) -> usize {
        (self.warm + live.div_ceil(16 * 1024 * 1024)).min(N)
    }

    fn reclaim(&self, index: usize) {
        let slot = &self.slots[index];
        if protocol::request_reap(&slot.busy) {
            self.finish_visit(slot);
        }
    }

    fn account_return(&self, index: usize, bytes: usize) {
        // The last downward crossing must observe every earlier return.
        // The cutoff affects retention only. Every actual unmap still
        // requires an exclusive visitor and an empty page map.
        let before = self.live_bytes.fetch_sub(bytes, Ordering::AcqRel);
        let old = self.keep(before);
        let new = self.keep(before - bytes);
        for i in new..old {
            self.reclaim(i);
        }
        if index >= old {
            self.reclaim(index);
        }
    }

    fn allocate_run(&self, layout: Layout) -> Option<(NonNull<u8>, Location)> {
        let count = layout.size().div_ceil(UNIT);
        // Carry only a density observation through this search. A busy
        // region cannot block the visitor or lend it a pointer.
        let mut nearby_dense = false;
        for (slot, entry) in self.slots.iter().enumerate() {
            let choice = self.visit(entry, |region| {
                let base = match region.base {
                    Some(p) => p,
                    None => {
                        let mapped = self.map(REGION)?;
                        region.untouched = if self.advisor.is_some() {
                            REGION.size()
                        } else {
                            0
                        };
                        region.previous_dense = false;
                        region.sampled = None;
                        *region.base.insert(mapped)
                    }
                };
                let Some(start) = region.map.take_pages(count, 1) else {
                    if let Some(advisor) = self.advisor {
                        nearby_dense = region.density(base, advisor);
                    }
                    return None;
                };
                let offset = (start - BIAS) * UNIT;
                if offset < region.untouched {
                    if let Some(advise) = self.advisor {
                        region.grow(base, offset, nearby_dense, advise);
                    }
                }
                region.advise(base, &self.source, Advice::Reuse);
                // SAFETY: this region now owns a disjoint range starting
                // after the bias. The publication below will pin it.
                let ptr = unsafe { base.add(offset) };
                Some((ptr, Location { slot, start }))
            });
            if let Some((Some(found), _)) = choice {
                if self.warm < N {
                    self.live_bytes.fetch_add(count * UNIT, Ordering::Relaxed);
                }
                return Some(found);
            }
        }
        Some((self.separate(layout)?, Location { slot: N, start: 0 }))
    }

    /// Discard fully idle groups and return completely empty regions.
    /// Busy regions are skipped. Returns bytes released to the source.
    pub fn collect(&self) -> usize {
        let mut bytes = 0;
        for slot in &self.slots {
            let result = self.visit(slot, |region| {
                let released = self.release_empty(region);
                if let Some(base) = region.base {
                    region.advise(base, &self.source, Advice::Discard);
                }
                released
            });
            if let Some((released, late)) = result {
                bytes += released + late;
            }
        }
        bytes
    }
}

impl<S: SegmentSource, const N: usize> Drop for CachedSource<S, N> {
    fn drop(&mut self) {
        self.collect();
    }
}

// SAFETY: the source owns disjoint backing allocations. The map subdivides
// only selected requests. A slot remains live until every run is returned.
unsafe impl<S: SegmentSource, const N: usize> SegmentSource for &CachedSource<S, N> {
    const ADVISE: bool = S::ADVISE;
    const GROWTH_LIMIT: u8 = S::GROWTH_LIMIT;

    unsafe fn advise_growth(&self, previous: NonNull<u8>, fresh: NonNull<u8>) -> bool {
        // SAFETY: both segment layouts bypass the variable run cache.
        unsafe { self.source.advise_growth(previous, fresh) }
    }

    unsafe fn advise(&self, ptr: NonNull<u8>, length: usize, advice: Advice) {
        // SAFETY: the arena's highly aligned segments bypass this cache.
        unsafe { self.source.advise(ptr, length, advice) };
    }

    fn acquire_segment(&self, locality: u32) -> Option<NonNull<u8>> {
        // The segment alignment always bypasses the variable run cache.
        let ptr = self.source.acquire_segment(locality)?;
        self.mapped
            .fetch_add(crate::SEGMENT_SIZE, Ordering::Relaxed);
        Some(ptr)
    }

    fn acquire(&self, layout: Layout) -> Option<NonNull<u8>> {
        if !selected(layout) {
            return self.separate(layout);
        }
        let (offset, actual) = padded(layout);
        let (base, location) = self.allocate_run(actual)?;
        // SAFETY: actual has room for the aligned prefix and the payload.
        unsafe {
            base.cast::<Location>().write(location);
            Some(base.add(offset))
        }
    }

    unsafe fn release(&self, ptr: NonNull<u8>, layout: Layout) {
        if !selected(layout) {
            return unsafe { self.unmap(ptr, layout) };
        }
        let (offset, actual) = padded(layout);
        // SAFETY: the live pointer and exact layout recover the prefix.
        let base = unsafe { ptr.sub(offset) };
        let location = unsafe { base.cast::<Location>().read() };
        if location.slot == N {
            unsafe { self.unmap(base, actual) };
        } else {
            // No accesses to the block or its prefix after publication.
            let slot = &self.slots[location.slot];
            let units = actual.size().div_ceil(UNIT);
            slot.returns.publish(location.start, units);
            // Slot metadata is external to the potentially retired mapping.
            if self.warm < N {
                self.account_return(location.slot, units * UNIT);
            }
        }
    }
}
