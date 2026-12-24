//! Intrusive chains with one opportunistic visitor per shard. A paused
//! visitor does not prevent pushing a new segment or returning an object.
use core::ptr::{NonNull, null_mut};
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering};

use crate::protocol;
use crate::segment::{AdviceList, Header, Visit};
use crate::{Advice, PAGE_SIZE, SEGMENT_SIZE, SegmentSource};

pub(crate) const SHARDS: usize = 16;

// A failed search covers a suffix of the chain. The segment number is
// an equality key only, never converted back to a pointer. Prepending
// preserves the suffix. Unlinking first erases the key under the guard.
const PAGES: usize = SEGMENT_SIZE / PAGE_SIZE;

#[inline]
fn key(header: *mut Header) -> usize {
    header.addr() / SEGMENT_SIZE * PAGES
}

#[inline]
fn excludes(bound: usize, current: *mut Header, pages: usize) -> bool {
    // Valid keys are >= PAGES. Values 0 and 1 never match a live head.
    bound.wrapping_sub(key(current)) <= pages
}

// Visitors to unrelated chains should not invalidate one another.
#[repr(align(128))]
struct Shard {
    head: AtomicPtr<Header>,
    visiting: AtomicBool,
    miss: AtomicUsize,
}

struct Guard<'a>(&'a Shard);

impl Shard {
    const fn new() -> Self {
        Self {
            head: AtomicPtr::new(null_mut()),
            visiting: AtomicBool::new(false),
            miss: AtomicUsize::new(0),
        }
    }

    fn enter(&self) -> Option<Guard<'_>> {
        self.visiting
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| Guard(self))
    }

    fn push(&self, new: Visit) {
        let base = new.into_base().as_ptr();
        // While next == self visitors skip this unfinished chain. Swap
        // returns the actual predecessor, even if an address was recycled.
        // SAFETY: only this publisher can replace the self link. This is
        // the last access by the publisher without a lease or live object.
        protocol::prepend(&self.head, base, unsafe { &(*base).next });
    }
}

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        self.0.visiting.store(false, Ordering::Release);
    }
}

impl Guard<'_> {
    #[inline(always)]
    fn find<const TRACK: bool, T>(
        &mut self,
        pages: usize,
        f: &mut impl FnMut(&mut Visit) -> Option<T>,
    ) -> Option<T> {
        let old = if TRACK {
            protocol::arm_pages(&self.0.miss)
        } else {
            0
        };
        let mut complete = TRACK;
        let head = self.0.head.load(Ordering::Acquire);
        let mut current = head;
        while let Some(base) = NonNull::new(current) {
            if TRACK && excludes(old, current, pages) {
                break;
            }
            #[cfg(feature = "bench-counters")]
            crate::inspect::SCANNED.fetch_add(1, Ordering::Relaxed);
            // SAFETY: we are the sole visitor, hence nobody can unlink.
            let next = unsafe { base.as_ref() }.next.load(Ordering::Acquire);
            if next == current {
                return None;
            }
            if let Some(mut visit) = unsafe { Visit::existing(base) } {
                #[cfg(feature = "bench-counters")]
                crate::inspect::VISITS.fetch_add(1, Ordering::Relaxed);
                if let Some(value) = f(&mut visit) {
                    return Some(value);
                }
                // A slab can later yield its pages after a small-object
                // return or lease drop, neither of which touches the hint.
                if complete && visit.has_slabs() {
                    complete = false;
                }
            } else {
                complete = false;
            }
            current = next;
        }
        if complete && !head.is_null() {
            protocol::record_miss(&self.0.miss, old, key(head) + pages);
        }
        None
    }

    fn detach_empty<S: SegmentSource>(&mut self, pending: &mut AdviceList) -> *mut Header {
        protocol::invalidate_pages(&self.0.miss);
        let mut retired = null_mut();
        let mut link = &self.0.head;
        let mut current = link.load(Ordering::Acquire);
        while let Some(base) = NonNull::new(current) {
            // SAFETY: nobody else can unlink. The only other possible
            // writer prepends at head, or finishes publishing a self link.
            let next_link = unsafe { &base.as_ref().next };
            let next = next_link.load(Ordering::Acquire);
            if next == current {
                break;
            }
            if let Some(mut visit) = unsafe { Visit::existing(base) } {
                if visit.empty() {
                    if protocol::unlink(link, current, next) {
                        next_link.store(retired, Ordering::Relaxed);
                        retired = current;
                        current = next;
                        continue;
                    }
                    // A concurrent prepend won, so defer this head.
                } else if S::ADVISE {
                    visit.schedule(pending, Advice::Discard);
                }
            }
            link = next_link;
            current = next;
        }
        retired
    }
}

pub(crate) struct Directory([Shard; SHARDS]);

impl Directory {
    pub const fn new() -> Self {
        Self([const { Shard::new() }; SHARDS])
    }

    // Specialize the walk so small-object leases and short runs neither
    // load a hint nor test the segment number in the loop.
    #[inline(always)]
    pub fn find<T>(
        &self,
        hint: &mut usize,
        pages: usize,
        f: impl FnMut(&mut Visit) -> Option<T>,
    ) -> Option<T> {
        if pages == 0 {
            self.search::<false, _>(hint, 0, f)
        } else {
            self.search::<true, _>(hint, pages, f)
        }
    }

    #[inline(always)]
    fn search<const TRACK: bool, T>(
        &self,
        hint: &mut usize,
        pages: usize,
        mut f: impl FnMut(&mut Visit) -> Option<T>,
    ) -> Option<T> {
        #[cfg(feature = "bench-counters")]
        crate::inspect::LOOKUPS.fetch_add(1, Ordering::Relaxed);
        for offset in 0..SHARDS {
            let idx = (*hint + offset) % SHARDS;
            let shard = &self.0[idx];
            let head = shard.head.load(Ordering::Relaxed);
            if head.is_null()
                || (TRACK && excludes(shard.miss.load(Ordering::Relaxed), head, pages))
            {
                continue;
            }
            if let Some(mut guard) = shard.enter() {
                if let Some(result) = guard.find::<TRACK, _>(pages, &mut f) {
                    *hint = idx;
                    return Some(result);
                }
            }
        }
        None
    }

    pub fn push(&self, index: usize, new: Visit) {
        self.0[index % SHARDS].push(new);
    }

    // SAFETY: block pins a live run of old pages in this directory.
    // Both layouts use the page route and have the same alignment.
    pub unsafe fn try_grow<S: SegmentSource>(
        &self,
        block: NonNull<u8>,
        old: usize,
        new: usize,
        preferred: Option<u32>,
        source: &S,
    ) -> bool {
        debug_assert!(old < new);
        let start = block.as_ptr().addr() % SEGMENT_SIZE / PAGE_SIZE;
        if start + new > PAGES {
            return false;
        }
        // SAFETY: the original run pins the segment and its immutable home.
        let (base, home) = unsafe { crate::segment::page_home(block.as_ptr()) };
        let Some(guard) = self.0[home].enter() else {
            return false;
        };
        // SAFETY: the home guard serializes visitors. Skip any OS advice
        // in flight, just as a normal directory walk would.
        let Some(mut visit) = (unsafe { Visit::existing(base) }) else {
            return false;
        };
        if !visit.matches_locality(preferred) || !visit.try_extend(start + old, new - old) {
            return false;
        }
        // Occupying more pages cannot invalidate a cached failed search.
        if S::ADVISE {
            let mut pending = AdviceList::new();
            visit.schedule(&mut pending, Advice::Reuse);
            drop(guard);
            pending.run(source, Advice::Reuse);
        }
        true
    }

    pub fn returned(&self, index: usize) {
        protocol::invalidate_pages(&self.0[index].miss);
    }

    pub fn collect<S: SegmentSource>(&self, source: &S, mut release: impl FnMut(NonNull<u8>)) {
        for shard in &self.0 {
            if let Some(mut guard) = shard.enter() {
                let mut pending = AdviceList::new();
                let retired = guard.detach_empty::<S>(&mut pending);
                drop(guard);
                pending.run(source, Advice::Discard);
                // SAFETY: only detached and empty segments are retired.
                unsafe { release_chain(retired, &mut release) };
            }
        }
    }

    pub fn clear(&mut self, mut release: impl FnMut(NonNull<u8>)) {
        for shard in &mut self.0 {
            let chain = core::mem::replace(shard.head.get_mut(), null_mut());
            // SAFETY: the arena is being destroyed with exclusive access.
            unsafe { release_chain(chain, &mut release) };
        }
    }
}

// SAFETY: exclusively owned, fully linked chain.
unsafe fn release_chain(mut head: *mut Header, release: &mut impl FnMut(NonNull<u8>)) {
    while let Some(base) = NonNull::new(head) {
        // SAFETY: read the next link before releasing the current node.
        head = unsafe { base.as_ref() }.next.load(Ordering::Relaxed);
        release(base.cast());
    }
}
