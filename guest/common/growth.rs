// SPDX-License-Identifier: GPL-3.0-or-later
//! The direct map reserves addresses. The monitor owns the actual second
//! stage mapping. One donor publishes new pools, without stopping users of
//! earlier grants or waiting for other CPUs. Loaning free payload within a
//! grant is independent of extending the range.
use super::{elastic::BLOCK, ram::LOW, Acquire, AtomicU64, AtomicUsize, Relaxed, Release};
use core::{ops::Range, sync::atomic::AtomicBool};

pub(super) struct Grants {
    active: AtomicBool,
    pending: AtomicUsize,
    pub(super) end: AtomicUsize,
}
impl Grants {
    pub(super) const fn new() -> Self {
        Self {
            active: AtomicBool::new(false),
            pending: AtomicUsize::new(0),
            end: AtomicUsize::new(0),
        }
    }

    pub(super) fn extend(
        &self,
        target: usize,
        limit: usize,
        request: Option<(&AtomicU64, u64)>,
        mut accept: impl FnMut(Range<usize>) -> bool,
        mut publish: impl FnMut(Range<usize>, bool) -> bool,
    ) -> bool {
        let target = target.min(limit);
        let initial = self.end.load(Acquire);
        if initial == 0
            || initial >= target
            || (initial | target | limit) % BLOCK != 0
            || self.active.swap(true, Acquire)
        {
            return false;
        }
        // Only the current donor can consume the console offer. A busy
        // donor leaves it pending. Never clear a newer request, and don't
        // retry a rejected hardware offer on every scheduling boundary.
        if let Some((slot, value)) = request {
            if slot.compare_exchange(value, 0, Acquire, Relaxed).is_err() {
                self.active.store(false, Release);
                return false;
            }
        }
        let mut start = self.end.load(Acquire);
        while start < target {
            // Offsets are contiguous. A physical grant must not span the
            // device hole between low and high RAM.
            let stop = if start < LOW as usize {
                target.min(LOW as usize)
            } else {
                target
            };
            let pending = self.pending.load(Relaxed);
            let stop = if pending != 0 {
                pending
            } else {
                if !accept(start..stop) {
                    break;
                }
                self.pending.store(stop, Relaxed);
                stop
            };
            // A prior failed descriptor installation can have dirtied
            // metadata. Retry only that donation, never the hardware map.
            if !publish(start..stop, pending == 0) {
                break;
            }
            self.pending.store(0, Relaxed);
            self.end.store(stop, Release);
            start = stop;
        }
        self.active.store(false, Release);
        start > initial
    }
}

#[cfg(not(test))]
use super::super::{word, HEADER};
#[cfg(not(test))]
use super::HEAP;

#[cfg(not(test))]
static GRANTS: Grants = Grants::new();
#[cfg(not(test))]
const V3: u64 = 0x5452414d52414d33;

#[cfg(not(test))]
pub(in crate::session) fn initialize() {
    GRANTS.end.store(word(2) as usize, Release);
}
#[cfg(not(test))]
pub(in crate::session) fn granted() -> usize {
    GRANTS.end.load(Acquire)
}
#[cfg(not(test))]
fn extend(target: usize, request: Option<(&AtomicU64, u64)>) -> bool {
    if word(52) != V3 {
        return false;
    }
    let limit = word(51) as usize;
    if limit > usize::MAX - crate::DIRECT as usize
        || crate::DIRECT as usize + limit > word(96) as usize
    {
        return false;
    }
    GRANTS.extend(
        target,
        limit,
        request,
        |range| super::super::transfer_ram(range.start as u64, range.len(), V3),
        |range, clean| {
            let start = crate::DIRECT as usize + range.start;
            let end = crate::DIRECT as usize + range.end;
            // SAFETY: synchronous stage-2 admission, non-overlapping
            // append only. Every pool and directory is permanent.
            unsafe { HEAP.donate(start..end, clean) }
        },
    )
}
#[cfg(not(test))]
fn publish() {
    // SAFETY: only the authorized collector announces published bytes.
    let header = HEADER as *const AtomicU64;
    unsafe {
        (*header.add(54)).fetch_max(granted() as u64, Release);
    }
}
#[cfg(not(test))]
pub(in crate::session) fn balance() {
    if word(52) != V3 {
        return;
    }
    // SAFETY: disjoint atomic request on the supervisor control page.
    let slot = unsafe { &*(HEADER as *const AtomicU64).add(53) };
    let request = slot.load(Acquire);
    let target = request as usize & !(BLOCK - 1);
    if target > granted() && target <= word(51) as usize && extend(target, Some((slot, request))) {
        publish();
        if let Some(pressure) = PRESSURE.get().and_then(|p| p.upgrade()) {
            pressure.source_changed();
        }
    }
}
#[cfg(not(test))]
static PRESSURE: trames_shared::Published<
    trames_shared::state::WeakTarget<trames_memory::MemoryPressure>,
> = trames_shared::Published::new();
#[cfg(not(test))]
pub(in crate::session) fn bind(pressure: alloc::sync::Arc<trames_memory::MemoryPressure>) {
    if word(52) == V3 {
        PRESSURE.get_or_publish(Default::default).bind(&pressure);
        pressure.bind_growth(alloc::sync::Arc::new(shortage));
    }
}
#[cfg(not(test))]
pub(super) fn shortage(bytes: usize) -> bool {
    if word(52) != V3 || super::super::trames_guest_preemption().disabled() {
        return false;
    }
    // Explicit working-set pressure takes priority over implicit demand.
    let loan = unsafe { (*(HEADER as *const AtomicU64).add(46)).load(Acquire) } as usize;
    if loan >= BLOCK || HEAP.collector.withheld.load(Acquire) != 0 {
        return false;
    }
    let old = granted();
    let size = bytes.saturating_mul(2).max(old / 2);
    let goal = old
        .saturating_add(size)
        .checked_next_multiple_of(BLOCK)
        .unwrap_or(usize::MAX);
    if extend(goal, None) {
        publish();
        true
    } else {
        granted() > old
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    #[test]
    fn a_racing_grant_keeps_the_latest_request_and_consumes_a_refusal_once() {
        let grants = Grants::new();
        grants.end.store(BLOCK, Release);
        let slot = AtomicU64::new(1);
        let explicit = |token| {
            grants.extend(
                4 * BLOCK,
                4 * BLOCK,
                Some((&slot, token)),
                |_| false,
                |_, _| panic!(),
            )
        };
        assert!(grants.extend(
            2 * BLOCK,
            4 * BLOCK,
            None,
            |_| {
                assert!(!explicit(1));
                assert_eq!(slot.swap(2, Release), 1);
                true
            },
            |_, _| true
        ));
        assert!(!explicit(1));
        assert_eq!(slot.load(Acquire), 2);
        assert!(!explicit(2));
        assert_eq!(slot.load(Acquire), 0);
        assert_eq!(grants.end.load(Acquire), 2 * BLOCK);
    }

    #[test]
    fn physical_gap_publication_failure_and_reentrant_offer() {
        let grants = Grants::new();
        let low = LOW as usize;
        let initial = low - BLOCK;
        let end = low + 2 * BLOCK;
        grants.end.store(initial, Release);
        let mut offers = Vec::new();
        assert!(!grants.extend(end, end, None, |_| false, |_, _| panic!()));
        assert_eq!(initial, grants.end.load(Acquire));
        assert!(grants.extend(
            end,
            end,
            None,
            |range| {
                assert!(!grants.extend(end, end, None, |_| panic!(), |_, _| panic!()));
                offers.push(range);
                true
            },
            |range, clean| {
                assert!(clean);
                range.end == low
            }
        ));
        assert_eq!(offers, [initial..low, low..end]);
        assert_eq!(grants.end.load(Acquire), low);
        assert!(grants.extend(
            end + BLOCK,
            end,
            None,
            |_| panic!(),
            |range, clean| {
                assert!(!clean);
                range == (low..end)
            }
        ));
        assert_eq!(grants.end.load(Acquire), end);
        assert!(!grants.extend(end, end, None, |_| panic!(), |_, _| panic!()));
    }
}

// Only the original donor sees the two untouched edges of a new grant.
// Store both in one CAS so concurrent low/high allocations cannot prepare
// the same final block. This is a hint, never a readiness or ownership bit.
pub(super) struct Advice(AtomicU64);
impl Advice {
    #[cfg(all(not(test), target_arch = "x86_64"))]
    const PREPARE: u64 = 0x5452414d52414d34;

    pub(super) fn grant(_start: usize, _end: usize) -> Self {
        #[cfg(all(not(test), target_arch = "x86_64"))]
        if word(55) == Self::PREPARE {
            let low = (word(56) as usize).max(_start - crate::DIRECT as usize);
            let high = (word(57) as usize).min(_end - crate::DIRECT as usize);
            return Self::new(low.div_ceil(BLOCK), high / BLOCK);
        }
        Self(AtomicU64::new(0))
    }

    #[cfg(any(test, target_arch = "x86_64"))]
    pub(super) fn new(low: usize, high: usize) -> Self {
        Self(AtomicU64::new(if low < high && high <= u32::MAX as usize {
            (high as u64) << 32 | low as u64
        } else {
            0
        }))
    }
    pub(super) fn stop(&self) {
        self.0.store(0, Relaxed);
    }

    // The common path is one relaxed load per frame refill, fresh slab
    // or extent, never per ordinary allocation. A losing CPU continues
    // immediately using the original second-stage fault path.
    #[cfg(any(test, target_arch = "x86_64"))]
    pub(super) fn claim(&self, start: usize, bytes: usize) -> Option<Range<usize>> {
        let observed = self.0.load(Relaxed);
        let lo = observed as u32 as usize;
        let hi = (observed >> 32) as usize;
        let first = (start / BLOCK).max(lo);
        let end = (start + bytes).div_ceil(BLOCK).min(hi);
        if first >= end {
            return None;
        }
        // At most 16 MiB. A distant aligned request skips the gap rather
        // than populating all untouched RAM on the way to the request.
        let (range, next) = if first - lo <= hi - end {
            let right = (first + 8).min(hi);
            (first..right, (hi as u64) << 32 | right as u64)
        } else {
            let left = end.saturating_sub(8).max(lo);
            (left..end, (left as u64) << 32 | lo as u64)
        };
        self.0
            .compare_exchange(observed, next, Relaxed, Relaxed)
            .ok()?;
        Some(range.start * BLOCK..range.end * BLOCK)
    }

    #[inline]
    pub(super) fn touch(&self, _addr: usize, _bytes: usize) {
        #[cfg(all(not(test), target_arch = "x86_64"))]
        if let Some(range) = self.claim(_addr - crate::DIRECT as usize, _bytes) {
            if !super::super::transfer_ram(range.start as u64, range.len(), Self::PREPARE) {
                self.stop();
            }
        }
    }
}
