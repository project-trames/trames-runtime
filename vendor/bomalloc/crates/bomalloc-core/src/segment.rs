//! The directory visitor controls unused territory. A lease controls an
//! active slice independently, so transferring territory never moves objects.
use crate::{Advice, SegmentSource};
use core::cell::UnsafeCell;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};

use crate::class::Class;
use crate::pages::{Map, Returns};
use crate::protocol;
use crate::slot::Slot;
use crate::{PAGE_SIZE, SEGMENT_SIZE, SLICE_SIZE};

pub(crate) struct Header {
    pub next: AtomicPtr<Header>,
    locality: Option<u32>,
    shard: usize,
    growth_depth: u8,
    leases: AtomicU64,
    pages: Returns,
    advising: AtomicBool,
    territory: UnsafeCell<Territory>,
    slots: [Slot; 64],
}

struct Territory {
    map: Map,
    slabs: u64,
    pending: u64,
    next_advice: Option<NonNull<Header>>,
}

const _: () = assert!(size_of::<Header>() <= SLICE_SIZE);

// A single pointer per active class. The slot comes from the original
// segment pointer, retaining provenance over the header for lease release.
pub(crate) struct Lease(NonNull<Slot>);

impl Lease {
    pub fn is_last(&self) -> bool {
        let slot = self.0.as_ptr();
        let header = base_of(slot.cast());
        // SAFETY: the lease pins the header. Compare addresses only.
        slot == unsafe { &raw mut (*header).slots[63] }
    }

    // SAFETY: fresh is an exclusive segment from the same arena.
    pub unsafe fn advise_growth<S: SegmentSource>(&self, source: &S, fresh: NonNull<u8>) -> u8 {
        // SAFETY: these fields are immutable until the lease is released.
        let previous = unsafe { NonNull::new_unchecked(base_of(self.0.as_ptr().cast())) };
        let header = unsafe { previous.as_ref() };
        if header.growth_depth < S::GROWTH_LIMIT && header.locality.is_none()
            // SAFETY: the old segment stays pinned throughout this call.
            && unsafe { source.advise_growth(previous.cast(), fresh) }
        {
            header.growth_depth + 1
        } else {
            0
        }
    }

    #[inline(always)]
    pub fn take(&mut self, class: Class) -> *mut u8 {
        // SAFETY: a lease pins the segment and is the unique consumer.
        unsafe { (*self.0.as_ref().state()).take(class) }
    }

    pub fn receive(&mut self, class: Class) -> *mut u8 {
        // SAFETY: no borrow of the state survives across drain.
        unsafe { self.0.as_ref().drain() };
        self.take(class)
    }

    // SAFETY: block is an outstanding small allocation in this arena.
    #[inline]
    pub unsafe fn try_put(&mut self, block: *mut u8) -> bool {
        if unsafe { slot_of(block) } != self.0.as_ptr() {
            return false;
        }
        // SAFETY: identity establishes exclusive access via our lease.
        unsafe { (*self.0.as_ref().state()).put(block) };
        true
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let slot = self.0.as_ptr();
        let header = base_of(slot.cast());
        let offset = slot.addr() - header.addr() - core::mem::offset_of!(Header, slots);
        let index = offset / size_of::<Slot>();
        // SAFETY: the slot is in this segment's inline array. Publish all
        // consumer writes and never touch the header after relinquishing.
        protocol::relinquish(unsafe { &(*header).leases }, index);
    }
}

#[inline]
fn base_of(block: *mut u8) -> *mut Header {
    block.map_addr(|addr| addr & !(SEGMENT_SIZE - 1)).cast()
}

#[inline]
pub(crate) unsafe fn slot_of(block: *mut u8) -> *mut Slot {
    let index = block.addr() % SEGMENT_SIZE / SLICE_SIZE;
    // SAFETY: only called for live allocations inside a pooled segment.
    unsafe { &raw mut (*base_of(block)).slots[index] }
}

// SAFETY: block is a live, exclusively owned small allocation.
pub(crate) unsafe fn return_small(block: *mut u8, stride: usize) {
    // SAFETY: an outstanding block pins both the slot and its stride.
    let (word, mask) = unsafe { Slot::target(slot_of(block), block, stride) };
    #[cfg(feature = "bench-counters")]
    crate::inspect::PUBLISHED.fetch_add(1, Ordering::Relaxed);
    protocol::publish_returns(unsafe { &*word }, mask);
}

// A batch holds one mask for at most 16 objects within one group of 64.
// A nonempty mask pins the target word until the final release operation.
pub(crate) struct Pending {
    word: *const AtomicU64,
    mask: u64,
    len: u16,
    enabled: bool,
}

impl Pending {
    pub const fn new(enabled: bool) -> Self {
        Self {
            word: core::ptr::null(),
            mask: 0,
            len: 0,
            enabled,
        }
    }

    // SAFETY: block is a unique outstanding allocation of this class.
    #[inline]
    pub unsafe fn push(&mut self, block: *mut u8, class: Class) {
        // SAFETY: the original layout determines the active stride.
        let (word, mask) = unsafe { Slot::target(slot_of(block), block, class.stride) };
        if !self.enabled {
            #[cfg(feature = "bench-counters")]
            crate::inspect::PUBLISHED.fetch_add(1, Ordering::Relaxed);
            return protocol::publish_returns(unsafe { &*word }, mask);
        }
        #[cfg(feature = "bench-counters")]
        {
            crate::inspect::PENDING.fetch_add(1, Ordering::Relaxed);
            if !self.word.is_null() && self.word != word {
                crate::inspect::SWITCHES.fetch_add(1, Ordering::Relaxed);
            }
        }
        if self.word != word {
            self.flush();
            self.word = word;
        }
        self.mask |= mask;
        self.len += 1;
        #[cfg(feature = "bench-counters")]
        crate::inspect::PEAK.fetch_max(self.len as usize, Ordering::Relaxed);
        if self.len == 16 || (self.len as usize + 1) * class.stride > 16 * 1024 {
            self.flush();
        }
    }

    #[inline]
    pub fn flush(&mut self) {
        if self.mask != 0 {
            #[cfg(feature = "bench-counters")]
            crate::inspect::PUBLISHED.fetch_add(1, Ordering::Relaxed);
            self.len = 0;
            let mask = core::mem::take(&mut self.mask);
            let word = core::mem::replace(&mut self.word, core::ptr::null());
            // SAFETY: every unpublished block pins this exact slot.
            protocol::publish_returns(unsafe { &*word }, mask);
        }
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.flush();
    }
}

// The first 64 entries may come from unrelated segments. An extension
// must stay in the segment of entry 64, including when refilling a bin
// that grew in an earlier burst. Keep the fast path to one signed test.
const BASE_DEPTH: usize = 64;
const SMALL_LIMIT: usize = 512 * 1024;
const OTHER_LIMIT: usize = 256 * 1024;
const _: () = assert!(SMALL_LIMIT / crate::class::MIN - BASE_DEPTH <= i16::MAX as usize);

// An optional second budget for page lists that have demonstrated reuse.
// Each bit is a run length (2..=32 pages). Only a miss after growing
// beyond the first slot proves we actually consumed returned blocks.
pub(crate) struct PageReserve {
    drained: u32,
    used: u32,
}

impl PageReserve {
    pub const fn new() -> Self {
        Self {
            drained: 0,
            used: 0,
        }
    }

    const TOTAL: usize = 2 * 1024 * 1024;
    const PER_BIN: usize = 1536 * 1024;

    fn bit(bytes: usize) -> u32 {
        debug_assert!(bytes % PAGE_SIZE == 0 && (2..=32).contains(&(bytes / PAGE_SIZE)));
        1 << (bytes / PAGE_SIZE - 1)
    }

    fn charge(&mut self, bytes: usize, next: usize) -> bool {
        if bytes <= crate::class::MAX_SMALL
            || next * bytes > Self::PER_BIN
            || self.used as usize + bytes > Self::TOTAL
            || self.drained & Self::bit(bytes) == 0
        {
            return false;
        }
        self.used += bytes as u32;
        true
    }
}

// A bin lends out storage without changing its original slice accounting.
// The segment stays pinned, even when every block came from a different
// owner. Start closed so pure consumers publish instead of retaining.
pub(crate) struct Bin {
    first: *mut u8,
    // min(capacity, BASE_DEPTH) minus the number of cached objects.
    // A negative balance counts the entries in the extension.
    room: i16,
    capacity: u16,
    // Capacity per block. Also sufficient to route a flush.
    bytes: u32,
}

impl Bin {
    // At a quiescent boundary the owner can walk its private chain without
    // publishing any of the links or touching the lease state.
    #[cfg(feature = "bench-internals")]
    pub fn inspect(&self, record: &mut impl FnMut(usize)) -> (usize, usize) {
        let mut ptr = self.first;
        let mut count = 0;
        while !ptr.is_null() {
            record(base_of(ptr).addr());
            count += 1;
            assert!(count <= self.capacity as usize);
            // SAFETY: each private link was initialized by put or grow.
            ptr = unsafe { ptr.cast::<*mut u8>().read() };
        }
        (
            self.capacity as usize * self.bytes as usize,
            count * self.bytes as usize,
        )
    }

    pub const fn new() -> Self {
        Self {
            first: core::ptr::null_mut(),
            room: 0,
            capacity: 0,
            bytes: 0,
        }
    }

    #[inline(always)]
    pub fn take(
        &mut self,
        bytes: u32,
        locality: Option<u32>,
        budget: &mut usize,
    ) -> Option<NonNull<u8>> {
        if let Some(ptr) = NonNull::new(self.first) {
            debug_assert_eq!(bytes, self.bytes);
            // SAFETY: put initialized the link. We own every cached block.
            self.first = unsafe { ptr.cast::<*mut u8>().read() };
            self.room += 1;
            Some(ptr)
        } else {
            // Tagged contexts use their leases and batches directly. This
            // avoids checking a segment tag on every buffered return.
            if self.capacity == 0 && locality.is_none() {
                self.open(bytes, budget);
            }
            None
        }
    }

    #[inline(never)]
    fn open(&mut self, bytes: u32, budget: &mut usize) {
        // The first entry of a large run is charged to the same pool
        // as all subsequent growth. A miss can always bypass a closed bin.
        if bytes as usize > crate::class::GUARANTEED_LIMIT {
            if *budget < bytes as usize {
                return;
            }
            *budget -= bytes as usize;
        }
        self.room = 1;
        self.capacity = 1;
        self.bytes = bytes;
    }

    // SAFETY: p is live, uniquely owned, pointer-aligned and belongs
    // to this bin's small class or exact page count. Success consumes p.
    #[inline(always)]
    pub unsafe fn put(&mut self, p: *mut u8) -> bool {
        if self.room <= 0 {
            return false;
        }
        unsafe { p.cast::<*mut u8>().write(self.first) };
        self.room -= 1;
        self.first = p;
        true
    }

    // A second slot is paid for only on return to a full bin. Seeing
    // that bin empty again requires actual reuse since the last flush.
    pub fn note_empty(&self, reserve: &mut PageReserve) {
        if self.capacity > 1 && self.bytes as usize > crate::class::MAX_SMALL {
            debug_assert!(self.first.is_null());
            reserve.drained |= PageReserve::bit(self.bytes as usize);
        }
    }

    // SAFETY: same requirements as put. Call only after put rejected
    // this block. Closed bins stay closed for consumers and tagged locals.
    // Grow by one slot at high water, without charging on ordinary hits.
    #[inline]
    pub unsafe fn grow(
        &mut self,
        p: *mut u8,
        budget: &mut usize,
        reserve: &mut Option<PageReserve>,
    ) -> bool {
        debug_assert!(self.room <= 0);
        let capacity = self.capacity as usize;
        if capacity == 0 {
            return false;
        }
        let extending = capacity >= BASE_DEPTH;
        let bytes = self.bytes as usize;
        if extending && (bytes > SLICE_SIZE / BASE_DEPTH || base_of(self.first) != base_of(p)) {
            return false;
        }
        // While refilling a previously paid-for extension, only room
        // changes. An ordinary bin reaches this point only when full.
        if !extending || BASE_DEPTH + self.room.unsigned_abs() as usize == capacity {
            let limit = if extending { SMALL_LIMIT } else { OTHER_LIMIT };
            if *budget >= bytes && (capacity + 1) * bytes <= limit {
                *budget -= bytes;
            } else if !reserve
                .as_mut()
                .is_some_and(|r| r.charge(bytes, capacity + 1))
            {
                return false;
            }
            self.capacity += 1;
        }
        if extending {
            self.room -= 1;
        }
        // SAFETY: ownership transfers into the newly reserved slot.
        unsafe { p.cast::<*mut u8>().write(self.first) };
        self.first = p;
        true
    }

    pub fn flush(&mut self, directory: &crate::directory::Directory) {
        while let Some(ptr) = NonNull::new(self.first) {
            // SAFETY: read the private link before publication. Only the
            // matching small class or page length can have entered here.
            self.first = unsafe { ptr.cast::<*mut u8>().read() };
            let size = self.bytes as usize;
            if size <= crate::class::MAX_SMALL {
                unsafe { return_small(ptr.as_ptr(), size) };
            } else {
                unsafe { return_pages(directory, ptr.as_ptr(), size / PAGE_SIZE) };
            }
        }
        self.room = 0;
        self.capacity = 0;
    }
}

// SAFETY: block belongs to a live page run, pinning the segment.
pub(crate) unsafe fn page_home(block: *mut u8) -> (NonNull<Header>, usize) {
    let base = unsafe { NonNull::new_unchecked(base_of(block)) };
    // SAFETY: the shard is immutable once published.
    (base, unsafe { base.as_ref().shard })
}

// SAFETY: block and count describe exactly one live page run owned by
// this directory. Only the directory can be accessed after publication.
pub(crate) unsafe fn return_pages(
    directory: &crate::directory::Directory,
    block: *mut u8,
    count: usize,
) -> usize {
    let page = block.addr() % SEGMENT_SIZE / PAGE_SIZE;
    // SAFETY: all unpublished pages still pin the segment.
    let (header, home) = unsafe { page_home(block) };
    unsafe { &header.as_ref().pages }.publish(page, count);
    directory.returned(home);
    home
}

/// A unique visitor to the territory, created before publication or under
/// the shard guard. The raw base retains provenance over the entire segment.
pub(crate) struct Visit {
    base: NonNull<Header>,
}

impl Visit {
    // SAFETY: raw is a fresh allocation of SEGMENT_LAYOUT.
    pub unsafe fn init(
        raw: NonNull<u8>,
        locality: Option<u32>,
        shard: usize,
        growth_depth: u8,
    ) -> Self {
        let base = raw.cast::<Header>();
        // Build the slot array in place to keep kernel stack usage bounded.
        let p = base.as_ptr();
        // SAFETY: all fields are initialized before external publication.
        unsafe {
            (&raw mut (*p).next).write(AtomicPtr::new(p));
            (&raw mut (*p).locality).write(locality);
            (&raw mut (*p).shard).write(shard);
            (&raw mut (*p).growth_depth).write(growth_depth);
            (&raw mut (*p).leases).write(AtomicU64::new(0));
            (&raw mut (*p).pages).write(Returns::new());
            (&raw mut (*p).advising).write(AtomicBool::new(false));
            (&raw mut (*p).territory).write(UnsafeCell::new(Territory {
                map: Map::new(),
                slabs: 0,
                pending: 0,
                next_advice: None,
            }));
            let slots = (&raw mut (*p).slots).cast::<Slot>();
            for i in 0..64 {
                slots.add(i).write(Slot::new());
            }
        }
        Self { base }
    }

    // SAFETY: header is live and the shard guard excludes other visitors
    // throughout the use of this Visit.
    pub unsafe fn existing(base: NonNull<Header>) -> Option<Self> {
        // SAFETY: only this visitor can set advising. Its previous owner
        // releases all writes when the external callbacks finish.
        if unsafe { base.as_ref() }.advising.load(Ordering::Acquire) {
            return None;
        }
        Some(Self { base })
    }

    // This must be the visitor's final operation on this territory.
    pub fn schedule(&mut self, list: &mut AdviceList, kind: Advice) {
        // SAFETY: only a directory visitor can transfer this territory.
        let header = unsafe { self.base.as_ref() };
        let area = unsafe { &mut *header.territory.get() };
        let mask = area.map.advice(kind);
        if mask != 0 {
            area.pending = mask;
            area.next_advice = list.0.replace(self.base);
            // Published to other visitors by the guard's release store.
            header.advising.store(true, Ordering::Relaxed);
        }
    }

    pub fn matches_locality(&self, preferred: Option<u32>) -> bool {
        // SAFETY: a live visitor pins this immutable publication tag.
        preferred.is_none() || unsafe { self.base.as_ref().locality == preferred }
    }

    pub fn has_slabs(&self) -> bool {
        // SAFETY: only this visitor can mutate the territory.
        unsafe { (*self.base.as_ref().territory.get()).slabs != 0 }
    }

    pub fn into_base(self) -> NonNull<Header> {
        self.base
    }

    // Collect completed returns. A local may release its lease after our
    // snapshot; we will see that slice on the next visit.
    fn refresh(&mut self, wanted: Option<Class>) -> Option<usize> {
        // SAFETY: only this visitor may access the territory. Remote writers
        // use incoming heads and the page-return words, never the map.
        let header = unsafe { self.base.as_ref() };
        let area = unsafe { &mut *header.territory.get() };
        let mut released = protocol::available(&header.leases, area.slabs);
        while released != 0 {
            let idx = released.trailing_zeros() as usize;
            released &= released - 1;
            let slot = &header.slots[idx];
            // SAFETY: no outstanding lease; a new lease requires this visitor.
            if wanted.is_some_and(|class| unsafe { slot.matches(class) }) {
                if unsafe { slot.adopt() } {
                    return Some(idx);
                }
                // A full matching slice just scanned its inbox. As with
                // a concurrent lease drop, revisit late returns next time.
                continue;
            }
            if unsafe { slot.retire() } {
                area.slabs &= !(1 << idx);
                area.map.release_slice(idx);
            }
        }
        None
    }

    pub fn lease(&mut self, class: Class) -> Option<Lease> {
        let existing = self.refresh(Some(class));
        // SAFETY: this visitor controls all unleased slices.
        let header = unsafe { self.base.as_ref() };
        let index = match existing {
            Some(idx) => idx,
            None => {
                let area = unsafe { &mut *header.territory.get() };
                area.map.reap(&header.pages);
                let idx = area.map.take_slice()?;
                area.slabs |= 1 << idx;
                // SAFETY: take_slice exclusively reserves a whole empty slice.
                unsafe {
                    let start = self.base.as_ptr().cast::<u8>().add(idx * SLICE_SIZE);
                    (*header.slots[idx].state()).start(class, start);
                }
                idx
            }
        };
        protocol::claim(&header.leases, index);
        // SAFETY: claimed index in the live inline slot array.
        let slot = unsafe { &raw mut (*self.base.as_ptr()).slots[index] };
        NonNull::new(slot).map(Lease)
    }

    pub fn pages(&mut self, count: usize, align: usize) -> Option<NonNull<u8>> {
        // Reap page returns first. Only inspect unleased slabs if there
        // is no adequate page run, keeping a normal page allocation
        // independent of the number of outstanding small objects.
        // SAFETY: only this visitor mutates the map. End the mutable
        // borrow before calling refresh, which may free whole slices.
        let (first, slabs) = unsafe {
            let header = self.base.as_ref();
            let area = &mut *header.territory.get();
            area.map.reap(&header.pages);
            (area.map.take_pages(count, align), area.slabs)
        };
        let first = match first {
            Some(p) => p,
            None if slabs == 0 => return None,
            None => {
                self.refresh(None);
                // SAFETY: the visitor still owns the map. A second
                // search is useful only if a slab actually became free.
                let area = unsafe { &mut *self.base.as_ref().territory.get() };
                if area.slabs == slabs {
                    return None;
                }
                area.map.take_pages(count, align)?
            }
        };
        // SAFETY: this reservation pins a disjoint range until returned.
        Some(unsafe { self.base.cast::<u8>().add(first * PAGE_SIZE) })
    }

    pub fn try_extend(&mut self, start: usize, count: usize) -> bool {
        // SAFETY: the shard guard excludes other map writers. Only
        // published returns are reusable, never blocks still in bins.
        let header = unsafe { self.base.as_ref() };
        let area = unsafe { &mut *header.territory.get() };
        area.map.reap(&header.pages);
        area.map.try_extend(start, count)
    }

    pub fn empty(&mut self) -> bool {
        self.refresh(None);
        // SAFETY: only this visitor mutates the occupancy map.
        unsafe {
            let header = self.base.as_ref();
            let area = &mut *header.territory.get();
            area.map.reap(&header.pages);
            area.map.empty()
        }
    }
}

/// A deferred list keeps OS calls outside the shard guard. Each listed
/// segment remains linked and pinned. Existing leases and remote returns
/// continue independently while new visitors skip only this territory.
pub(crate) struct AdviceList(Option<NonNull<Header>>);

impl AdviceList {
    pub fn new() -> Self {
        Self(None)
    }

    pub fn run(mut self, source: &impl SegmentSource, kind: Advice) {
        while let Some(base) = self.0 {
            // SAFETY: advising excludes unlinking and transfers exclusive
            // access to the territory to this list.
            let header = unsafe { base.as_ref() };
            let area = unsafe { &*header.territory.get() };
            self.0 = area.next_advice;
            crate::pages::runs(area.pending, |start, count| {
                // SAFETY: this run covers only complete idle slices. Reuse
                // runs have not yet been handed to the new requester.
                unsafe {
                    let ptr = base.cast::<u8>().add(start * SLICE_SIZE);
                    source.advise(ptr, count * SLICE_SIZE, kind);
                }
            });
            // A waiting visitor may retire the segment immediately.
            header.advising.store(false, Ordering::Release);
        }
    }
}
