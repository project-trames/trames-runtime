// SPDX-License-Identifier: GPL-3.0-or-later
//! Trim freed physical payload at a quiescent board boundary. The hints
//! carry no ownership. Only the original allocator bitmap can exclude an
//! allocation, a CPU cache, a table frame or a device/translation pin.
use super::{mask, Acquire, Arena, AtomicU64, AtomicUsize, Pool, Relaxed, Release, PAGE, WORD};
use core::sync::atomic::AtomicBool;

pub(super) const BLOCK: usize = 2 << 20;
pub(super) const MIN_PAGES: usize = BLOCK / PAGE;
// Not a slab tag or a page-table level. Withheld frames cannot be
// resolved by frame_at. Their bits stay owned until the grant grows.
const WITHHELD: u16 = u16::MAX;
const _: () = assert!(super::CLASSES < (u16::MAX / (super::COUNT + 1)) as usize);

pub(super) struct Returns {
    first: usize,
    blocks: usize,
    hints: *mut AtomicU64,
    pending: AtomicBool,
}
impl Returns {
    pub(super) const fn words(pages: usize) -> usize {
        (pages / MIN_PAGES).div_ceil(WORD)
    }
    // SAFETY: caller provides words(pages) initialized, exclusive bitmap words.
    pub(super) unsafe fn new(
        base: usize,
        prefix: usize,
        pages: usize,
        hints: *mut AtomicU64,
    ) -> Self {
        let low = base + prefix * PAGE;
        let skip = low.wrapping_neg() % BLOCK;
        let first = prefix + skip / PAGE;
        Self {
            first,
            blocks: pages.saturating_sub(first) / MIN_PAGES,
            hints,
            pending: AtomicBool::new(false),
        }
    }
    fn word(&self, index: usize) -> &AtomicU64 {
        debug_assert!(index < self.blocks.div_ceil(WORD));
        // SAFETY: part of the pool's permanent metadata, never in a return.
        unsafe { &*self.hints.add(index) }
    }
    /// Called after releasing page bits, including partial groups and
    /// single slab pages. Never allocate, take a lock or call the monitor.
    pub(super) fn note(&self, start: usize, end: usize) {
        let mut at = start.saturating_sub(self.first) / MIN_PAGES;
        let limit = end
            .saturating_sub(self.first)
            .div_ceil(MIN_PAGES)
            .min(self.blocks);
        if at >= limit {
            return;
        }
        while at < limit {
            let next = (at / WORD * WORD + WORD).min(limit);
            self.word(at / WORD).fetch_or(mask(at, next), Release);
            at = next;
        }
        self.pending.store(true, Release);
    }
}

impl Pool {
    fn tag_return(&self, first: usize, pages: usize, state: u16) {
        for page in first..first + pages {
            self.group(page / WORD).state[page % WORD].store(state, Relaxed);
        }
    }
    fn readmit(&self, still: &mut usize, target: usize) {
        for block in 0..self.returns.blocks {
            if *still <= target {
                break;
            }
            let first = self.returns.first + block * MIN_PAGES;
            if self.group(first / WORD).state[first % WORD].load(Relaxed) != WITHHELD {
                continue;
            }
            // Metadata was never loaned. New owners initialize payload as
            // usual, including when the host kept the original dirty bytes.
            self.tag_return(first, MIN_PAGES, 0);
            self.return_claim(first, MIN_PAGES);
            *still -= BLOCK;
        }
    }
    fn return_claim(&self, first: usize, pages: usize) {
        super::account(&self.reserved, (pages * PAGE).wrapping_neg());
        self.clear(first, first + pages);
        self.extent.fetch_min(first, Relaxed);
    }
    fn trim(
        &self,
        all: bool,
        discard: bool,
        still: &mut usize,
        target: usize,
        offer: &mut impl FnMut(usize, usize) -> bool,
    ) {
        let releases = &self.returns;
        if !releases.pending.swap(false, Acquire) && !all {
            return;
        }
        for i in 0..releases.blocks.div_ceil(WORD) {
            let mut bits = releases.word(i).swap(0, Acquire);
            let mut cold = if all {
                mask(0, (releases.blocks - i * WORD).min(WORD)) & !bits
            } else {
                0
            };
            while bits != 0 || cold != 0 {
                // An elastic loan ends at the requested byte count. A fresh
                // request can scan cold blocks again, so unused hints here
                // need not be replayed. Legacy discard never withholds RAM.
                if !discard && *still >= target {
                    return;
                }
                let source = if bits != 0 { &mut bits } else { &mut cold };
                let block = i * WORD + source.trailing_zeros() as usize;
                *source &= *source - 1;
                let first = releases.first + block * MIN_PAGES;
                if self.claim(first, first + MIN_PAGES).is_err() {
                    continue;
                }
                // Claim only one block across an external call. Other CPUs
                // can reuse every other free block even if this CPU stalls.
                // Never speculate through a pressure loan. Readmission
                // keeps demand paging until a new physical donation.
                self.advice.stop();
                self.tag_return(first, MIN_PAGES, WITHHELD);
                let accepted = offer(self.base + first * PAGE, BLOCK);
                if accepted && !discard {
                    *still += BLOCK;
                } else {
                    self.tag_return(first, MIN_PAGES, 0);
                    self.return_claim(first, MIN_PAGES);
                }
            }
        }
    }
}

/// One nonblocking collector per arena. A suspended collector never owns a
/// lock required by an allocator. Requests are absolute, so coalescing both
/// pressure and its cancellation cannot duplicate any block transfer.
pub(super) struct Collector {
    active: AtomicBool,
    request: AtomicUsize,
    pub(super) withheld: AtomicUsize,
}
impl Collector {
    pub(super) const fn new() -> Self {
        Self {
            active: AtomicBool::new(false),
            request: AtomicUsize::new(0),
            withheld: AtomicUsize::new(0),
        }
    }
}
impl Arena {
    pub(super) fn reclaim(
        &self,
        requested: impl FnOnce() -> Option<usize>,
        mut offer: impl FnMut(usize, usize) -> bool,
        publish: impl FnOnce(usize),
    ) -> Option<usize> {
        let collector = &self.collector;
        if collector.active.swap(true, Acquire) {
            return None;
        }
        // The original monitor had no request word and only accepted
        // discard hints. With elastic RAM, zero explicitly asks to retain
        // the grant. The low bits distinguish retries of a partial loan.
        let request = requested();
        let discard = request.is_none();
        let request = request.unwrap_or(0);
        let target = request & !(BLOCK - 1);
        let fresh = collector.request.swap(request, Relaxed) != request;
        let mut bytes = collector.withheld.load(Relaxed);
        for pool in self.pools() {
            if bytes > target {
                pool.readmit(&mut bytes, target);
            }
            if discard || bytes < target {
                pool.trim(fresh, discard, &mut bytes, target, &mut offer);
            }
            if !discard && bytes == target {
                break;
            }
        }
        collector.withheld.store(bytes, Release);
        publish(bytes);
        collector.active.store(false, Release);
        Some(bytes)
    }
}
