//! Atomic transitions shared verbatim with tests/loom.rs. All non-atomic
//! storage remains with the caller, including private return masks.
use super::atomics::{AtomicPtr, AtomicU8, AtomicU64, AtomicUsize, Ordering::*};

#[inline]
pub(crate) fn invalidate_pages(miss: &AtomicUsize) {
    // Use an RMW even if another producer has already invalidated the
    // hint. The next arm must observe *all* preceding page returns.
    miss.swap(0, Release);
}

/// Zero is dirty. Only the sole visitor can change a dirty word to one
/// (clean, no bound yet) or replace a clean word with a search result.
#[inline]
pub(crate) fn arm_pages(miss: &AtomicUsize) -> usize {
    let old = miss.load(Acquire);
    if old != 0 {
        return old;
    }
    miss.swap(1, Acquire);
    1
}

#[inline]
pub(crate) fn record_miss(miss: &AtomicUsize, old: usize, bound: usize) {
    // A return after arming cancels the result. A successful search or
    // incomplete walk can keep the old bound on an unchanged suffix.
    debug_assert!(old != 0 && bound > 1);
    let _ = miss.compare_exchange(old, bound, Relaxed, Relaxed);
}

/// Only an exclusive consumer can remove bits or reissue blocks. During
/// this scan each word can only gain distinct returns. A partial snapshot
/// can delay retirement, but equality means the last access to every
/// outstanding object has been published. Acquire each word before reuse.
#[inline]
pub(crate) fn retire_returns(words: &[AtomicU64], outstanding: u16) -> bool {
    if outstanding == 0 {
        return true;
    }
    let mut remaining = outstanding;
    for word in words {
        remaining -= word.load(Acquire).count_ones() as u16;
    }
    if remaining != 0 {
        return false;
    }
    // There can be no remaining producers. The consumer will release
    // the next lease or the directory guard after resetting this mask.
    for word in words {
        word.store(0, Relaxed);
    }
    true
}

/// Only the directory visitor can set a lease. Publication to the next
/// visitor is via the shard guard or initial chain insertion.
#[inline]
pub(crate) fn claim(bits: &AtomicU64, index: usize) {
    bits.fetch_or(1 << index, Relaxed);
}

#[inline]
pub(crate) fn relinquish(bits: &AtomicU64, index: usize) {
    bits.fetch_and(!(1 << index), Release);
}

#[inline]
pub(crate) fn available(bits: &AtomicU64, slabs: u64) -> u64 {
    slabs & !bits.load(Acquire)
}

#[inline]
pub(crate) fn publish_returns(word: &AtomicU64, mask: u64) {
    word.fetch_or(mask, Release);
}

#[inline]
pub(crate) fn take_returns(word: &AtomicU64) -> u64 {
    if word.load(Relaxed) == 0 {
        0
    } else {
        word.swap(0, Acquire)
    }
}

/// The publisher owns a self-linked node. Visitors stop at a self link
/// until this store makes the predecessor available.
#[inline]
pub(crate) fn prepend<T>(head: &AtomicPtr<T>, node: *mut T, link: &AtomicPtr<T>) {
    let prior = head.swap(node, AcqRel);
    link.store(prior, Release);
}

/// A prepend may race only at the head. Visitor exclusion orders all
/// removals, so this CAS only checks that the link has not changed.
#[inline]
pub(crate) fn unlink<T>(link: &AtomicPtr<T>, node: *mut T, next: *mut T) -> bool {
    link.compare_exchange(node, next, Relaxed, Relaxed).is_ok()
}

// An elastic region has one visitor. A return during a visit asks the
// current visitor to reap it before leaving. If no visitor exists the
// returning context becomes the visitor. No producer waits for a visitor.
const IDLE: u8 = 0;
const VISITING: u8 = 1;
const REQUESTED: u8 = 2;

pub(crate) fn try_visit(state: &AtomicU8) -> bool {
    state
        .compare_exchange(IDLE, VISITING, Acquire, Relaxed)
        .is_ok()
}

pub(crate) fn request_reap(state: &AtomicU8) -> bool {
    state.swap(REQUESTED, AcqRel) == IDLE
}

// Only the visitor calls this. False releases ownership. True acquires
// every request made before the exchange and retains the visit.
pub(crate) fn reap_again(state: &AtomicU8) -> bool {
    if state
        .compare_exchange(VISITING, IDLE, Release, Relaxed)
        .is_ok()
    {
        false
    } else {
        let prior = state.swap(VISITING, Acquire);
        debug_assert_eq!(prior, REQUESTED);
        true
    }
}
