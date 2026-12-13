// SPDX-License-Identifier: GPL-3.0-or-later
use crate::sync::Lock;
use alloc::{collections::BTreeMap, vec::Vec};
use core::{
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

type Entries<K, V> = BTreeMap<(Duration, K), V>;

/// A truncated hint can request an early recheck, never a late one.
/// The state under the object lock always owns the exact Duration.
pub(super) struct Hint(AtomicU64);
impl Default for Hint {
    fn default() -> Self {
        Self(AtomicU64::new(u64::MAX))
    }
}
impl Hint {
    pub fn next(&self) -> Option<Duration> {
        let ns = self.0.load(Ordering::Relaxed);
        (ns != u64::MAX).then(|| Duration::from_nanos(ns))
    }
    /// The clock sample may race insertion of a shorter deadline. The
    /// first read can skip an idle clock, but only the second can exclude
    /// work at this sample. A new first entry must also recheck on arm.
    pub fn due(&self, now: impl FnOnce() -> Duration) -> Option<Duration> {
        self.next()?;
        let now = now();
        (now >= self.next()?).then_some(now)
    }
    pub fn set(&self, first: Option<Duration>) {
        self.0.store(
            first.map_or(u64::MAX, |d| {
                d.as_nanos().min((u64::MAX - 1) as u128) as u64
            }),
            Ordering::Relaxed,
        );
    }
}

/// The atomic is a hint for idle workers. Ownership and removal are always
/// decided under the queue's object lock. This lock must support allocation.
pub struct DeadlineQueue<K, V, L: Lock<Entries<K, V>>> {
    hint: Hint,
    entries: L,
    marker: core::marker::PhantomData<fn(K, V)>,
}
impl<K, V, L: Lock<Entries<K, V>>> Default for DeadlineQueue<K, V, L> {
    fn default() -> Self {
        Self {
            hint: Hint::default(),
            entries: L::from(BTreeMap::new()),
            marker: core::marker::PhantomData,
        }
    }
}
impl<K: Copy + Ord, V, L: Lock<Entries<K, V>>> DeadlineQueue<K, V, L> {
    pub fn next(&self) -> Option<Duration> {
        self.hint.next()
    }
    fn publish(&self, entries: &Entries<K, V>) -> Option<Duration> {
        let first = entries.first_key_value().map(|((d, _), _)| *d);
        self.hint.set(first);
        first
    }
    /// Returns true only if a parked worker might need an earlier wake.
    pub fn update(&self, key: K, old: Option<Duration>, new: Option<(Duration, V)>) -> bool {
        let mut entries = self.entries.guard();
        let previous = entries.first_key_value().map(|((d, _), _)| *d);
        if let Some(d) = old {
            entries.remove(&(d, key));
        }
        if let Some((d, entry)) = new {
            entries.insert((d, key), entry);
        }
        self.publish(&entries)
            .is_some_and(|d| previous.is_none_or(|p| d < p))
    }
    /// Only sample active clocks, then recheck the current earliest entry.
    pub fn due_sample(&self, now: impl FnOnce() -> Duration) -> Option<Duration> {
        self.hint.due(now)
    }
    /// Release the queue before acquiring a timer, dispatching a signal or
    /// waking a sleeper. Rearms go into the next batch, even at a 1 ns period.
    pub fn take_due(&self, now: Duration) -> Vec<((Duration, K), V)> {
        let mut entries = self.entries.guard();
        let mut due = Vec::new();
        while entries
            .first_key_value()
            .is_some_and(|((d, _), _)| *d <= now)
        {
            due.push(entries.pop_first().unwrap());
        }
        self.publish(&entries);
        due
    }
    #[cfg(test)]
    pub(crate) fn keys(&self) -> Vec<(Duration, K)> {
        self.entries.guard().keys().copied().collect()
    }
}
