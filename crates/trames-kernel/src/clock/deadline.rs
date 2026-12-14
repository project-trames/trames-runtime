// SPDX-License-Identifier: GPL-3.0-or-later
//! A published deadline is a scheduling hint. Only the holder of a probe
//! calls into the resource, after leaving the scheduler's critical section.
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub struct Deadline<S> {
    source: S,
    next: AtomicU64,
    sampling: AtomicBool,
}

const NEVER: u64 = u64::MAX;
fn encode(tick: Option<u64>) -> u64 {
    tick.map_or(NEVER, |at| at.min(NEVER - 1))
}

impl<S> Deadline<S> {
    pub fn new(source: S, next: Option<u64>) -> Arc<Self> {
        Arc::new(Self {
            source,
            next: AtomicU64::new(encode(next)),
            sampling: AtomicBool::new(false),
        })
    }
    pub fn next(&self) -> Option<u64> {
        let at = self.next.load(Ordering::Relaxed);
        (at != NEVER).then_some(at)
    }
    /// A concurrent or reentrant executor uses the published hint. It
    /// neither waits for the sampler nor starts an overlapping query.
    pub fn probe(self: &Arc<Self>) -> Option<Probe<S>> {
        self.sampling
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| Probe(self.clone()))
    }
}

#[must_use]
pub struct Probe<S>(Arc<Deadline<S>>);
impl<S> Probe<S> {
    /// A detached registration can update only its own object. Replacing
    /// the wait, including on the same task, always creates a new clock.
    pub fn refresh(self, query: impl FnOnce(&S) -> Option<u64>) {
        let tick = query(&self.0.source);
        self.0.next.store(encode(tick), Ordering::Relaxed);
    }
}
impl<S> Drop for Probe<S> {
    fn drop(&mut self) {
        self.0.sampling.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reentry_cancellation_and_replacement_preserve_original_deadline_ownership() {
        let clock = Deadline::new(123, None);
        drop(clock.probe().unwrap());
        clock.probe().unwrap().refresh(|source| {
            assert_eq!(*source, 123);
            assert!(clock.probe().is_none());
            assert_eq!(clock.next(), None);
            Some(42)
        });
        assert_eq!(clock.next(), Some(42));
        let stale = clock.probe().unwrap();
        let retired = Arc::downgrade(&clock);
        drop(clock);
        let replacement = Deadline::new(123, Some(u64::MAX));
        stale.refresh(|_| Some(0));
        assert!(retired.upgrade().is_none());
        assert_eq!(replacement.next(), Some(u64::MAX - 1));
        replacement.probe().unwrap().refresh(|_| None);
        assert_eq!(replacement.next(), None);
    }
}
