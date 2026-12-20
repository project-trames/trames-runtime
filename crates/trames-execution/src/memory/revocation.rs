// SPDX-License-Identifier: GPL-3.0-or-later
//! Lifetime of revoked mappings. The original address space serializes
//! membership and publication; only the owning worker advances an actor.
//! Software acknowledgement never replaces a hardware TLB flush.
extern crate alloc;
use alloc::{
    collections::VecDeque,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    ops::Range,
    sync::atomic::{AtomicU64, Ordering},
};

const HISTORY: usize = 8;
const PARKED: u64 = u64::MAX;

/// One software access scope. A parked scope may retain exact frame owners,
/// but cannot use them until refreshing its translations on re-entry.
pub struct Actor(Arc<AtomicU64>);
impl Actor {
    pub fn new(epoch: u64) -> Self {
        Self(Arc::new(AtomicU64::new(epoch)))
    }
    pub fn shared(&self) -> Arc<AtomicU64> {
        self.0.clone()
    }
    pub fn ptr_eq(&self, other: &Arc<AtomicU64>) -> bool {
        Arc::ptr_eq(&self.0, other)
    }
    pub fn epoch(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
    pub fn parked(&self) -> bool {
        self.epoch() == PARKED
    }
    pub fn park(&self) {
        self.0.store(PARKED, Ordering::Release);
    }
    /// Close an access scope without taking the publication lock. Only a
    /// scope that could hold an older translation needs to drive retirement.
    /// The owner is the only writer of a different value to this word.
    pub fn park_before(&self, epoch: &AtomicU64) -> bool {
        let previous = self.0.swap(PARKED, Ordering::AcqRel);
        previous < epoch.load(Ordering::Relaxed)
    }
    /// Observe a possible dependency under the publisher's lock. Pair the
    /// slow case with park_before on the *same word*. Either the observer
    /// sees PARKED, or the later swap acquires the publication of the epoch
    /// and will request reclamation. Two independent loads could miss both
    /// sides of a concurrent park and strand a waiter.
    pub fn observed_epoch(actor: &AtomicU64, target: u64) -> u64 {
        let current = actor.load(Ordering::Acquire);
        if current < target {
            actor.fetch_or(0, Ordering::AcqRel)
        } else {
            current
        }
    }
    pub fn acknowledge(&self, epoch: u64) {
        debug_assert_ne!(epoch, PARKED);
        self.0.store(epoch, Ordering::Release);
    }
}

/// The owner type is opaque. Release retired storage outside the caller's
/// lock; destruction may call an allocator or wake a blocked provider.
#[derive(Clone)]
pub struct Revocations<T> {
    actors: Vec<Weak<AtomicU64>>,
    changes: VecDeque<(u64, Range<u64>)>,
    retired: VecDeque<(u64, Vec<T>)>,
}
impl<T> Default for Revocations<T> {
    fn default() -> Self {
        Self {
            actors: Vec::new(),
            changes: VecDeque::new(),
            retired: VecDeque::new(),
        }
    }
}
impl<T> Revocations<T> {
    pub fn members(&self) -> usize {
        self.actors
            .iter()
            .filter(|actor| actor.strong_count() != 0)
            .count()
    }
    pub fn register(&mut self, epoch: &AtomicU64) -> Actor {
        let actor = Arc::new(AtomicU64::new(epoch.load(Ordering::Acquire)));
        self.actors.retain(|actor| actor.strong_count() != 0);
        self.actors.push(Arc::downgrade(&actor));
        Actor(actor)
    }
    pub fn unregister(&mut self, actor: &Actor) {
        let weak = Arc::downgrade(&actor.0);
        self.actors.retain(|current| !current.ptr_eq(&weak));
    }
    pub fn activate(&self, actor: &Actor, epoch: &AtomicU64) {
        actor.acknowledge(epoch.load(Ordering::Acquire));
    }
    pub fn pending(&self, target: u64) -> bool {
        self.actors
            .iter()
            .filter_map(Weak::upgrade)
            .any(|actor| actor.load(Ordering::Acquire) < target)
    }
    /// The caller holds the mm's mapping writer, has updated the live index and
    /// withdrawn hardware PTEs. Old owners remain local until this publication;
    /// the Release epoch publishes both the index and the bounded history.
    pub fn publish(&mut self, epoch: &AtomicU64, range: Range<u64>, owners: Vec<T>) -> u64 {
        self.stage(epoch, range, owners);
        self.publish_staged(epoch)
    }

    /// The sole mapping writer can prepare a replacement root off-lock.
    /// No speculative edit may advance an externally visible epoch.
    pub fn stage(&mut self, epoch: &AtomicU64, range: Range<u64>, owners: Vec<T>) {
        let next = epoch
            .load(Ordering::Relaxed)
            .checked_add(1)
            .filter(|v| *v != PARKED)
            .expect("mapping epochs exhausted");
        if self.changes.len() == HISTORY {
            self.changes.pop_front();
        }
        self.changes.push_back((next, range));
        if !owners.is_empty() {
            self.retired.push_back((next, owners));
        }
    }

    /// Commit only after installing the exact journal containing this edit.
    pub fn publish_staged(&self, epoch: &AtomicU64) -> u64 {
        let next = self.changes.back().expect("prepared mapping edit").0;
        epoch.store(next, Ordering::Release);
        next
    }

    /// None means the bounded history cannot prove every intervening edit (or
    /// an original joined admission advanced the epoch without a live edit).
    pub fn since(&self, previous: u64, current: u64) -> Option<Vec<Range<u64>>> {
        let mut expected = previous.checked_add(1)?;
        let mut ranges = Vec::new();
        for (epoch, range) in &self.changes {
            if *epoch < expected {
                continue;
            }
            if *epoch > current {
                break;
            }
            if *epoch != expected {
                return None;
            }
            ranges.push(range.clone());
            expected = expected.checked_add(1)?;
        }
        (expected == current.checked_add(1)?).then_some(ranges)
    }

    pub fn has_retired(&self) -> bool {
        !self.retired.is_empty()
    }

    pub fn reclaim(&mut self) -> Vec<(u64, Vec<T>)> {
        if self.retired.is_empty() {
            return Vec::new();
        }
        let mut oldest = u64::MAX;
        self.actors.retain(|actor| {
            if let Some(actor) = actor.upgrade() {
                oldest = oldest.min(actor.load(Ordering::Acquire));
                true
            } else {
                false
            }
        });
        let mut released = Vec::new();
        while self
            .retired
            .front()
            .is_some_and(|(epoch, _)| *epoch <= oldest)
        {
            released.push(self.retired.pop_front().expect("retirement head"));
        }
        released
    }
}

/// Why the bounded mapping journal cannot describe an older hardware translation.
#[derive(Default, Clone, Copy, Debug, Eq, PartialEq)]
pub enum HardwareMappingReset {
    Cow,
    #[default]
    Domain,
    OversizedChange,
    HistoryExpired,
}

struct HardwareChange {
    before: u64,
    ranges: Vec<Range<u64>>,
}
pub const HARDWARE_HISTORY_ENTRIES: usize = 2048;
const HARDWARE_HISTORY_RANGES: usize = 4096;

/// Joined generations are opaque IDs, not consecutive software epochs.
/// A late vCPU can resume incrementally while both retention limits hold.
#[derive(Default)]
pub struct HardwareHistory {
    changes: VecDeque<HardwareChange>,
    ranges: usize,
    reset: HardwareMappingReset,
}
impl HardwareHistory {
    pub fn range_count(&self) -> usize {
        self.ranges
    }
    pub fn record(&mut self, before: u64, merged: Vec<Range<u64>>) {
        if merged.len() > HARDWARE_HISTORY_RANGES {
            self.changes.clear();
            self.ranges = 0;
            self.reset = HardwareMappingReset::OversizedChange;
            return;
        }
        // Retire before appending. Growing the ring just to discard its
        // oldest entry can double the allocation at the retention boundary.
        while self.changes.len() >= HARDWARE_HISTORY_ENTRIES
            || self.ranges + merged.len() > HARDWARE_HISTORY_RANGES
        {
            self.expire_front();
        }
        if self.changes.try_reserve(1).is_err() {
            // This is only an incremental refresh cache. Never lose a middle
            // generation: older observers must fall back to a full refresh.
            // Leave room for more edits without retrying growth on every page.
            self.reset = HardwareMappingReset::HistoryExpired;
            if self.changes.is_empty() {
                return;
            }
            for _ in 0..self.changes.len().div_ceil(2) {
                self.expire_front();
            }
        }
        self.ranges += merged.len();
        self.changes.push_back(HardwareChange {
            before,
            ranges: merged,
        });
    }

    fn expire_front(&mut self) {
        self.ranges -= self.changes.pop_front().unwrap().ranges.len();
        self.reset = HardwareMappingReset::HistoryExpired;
    }

    pub fn delta(
        &self,
        since: u64,
        current: u64,
        cow: u64,
    ) -> Result<impl Iterator<Item = Range<u64>> + Clone + '_, HardwareMappingReset> {
        // Fork write-protects mappings independently of the interval log.
        // Even a newer ordinary edit cannot supersede that requirement.
        if since < cow {
            return Err(HardwareMappingReset::Cow);
        }
        let changes = &self.changes;
        let start = if cow > current {
            if since != cow {
                return Err(HardwareMappingReset::Cow);
            }
            changes.len()
        } else if since == current {
            changes.len()
        } else {
            // Active workers normally consume the newest entry. Search from
            // that end; retaining more history must not penalize current views.
            changes
                .iter()
                .rposition(|change| change.before == since)
                .ok_or(self.reset)?
        };
        Ok(changes
            .iter()
            .skip(start)
            .flat_map(|change| change.ranges.iter().cloned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn retired_prefix_tracks_the_slowest_active_observer() {
        let mut journal = Revocations::default();
        let epoch = AtomicU64::new(4);
        let a = journal.register(&epoch);
        let b = journal.register(&epoch);
        let parked = journal.register(&epoch);
        parked.park();
        let first = journal.publish(&epoch, 0..1, vec![13]);
        let last = journal.publish(&epoch, 1..2, vec![21, 34]);
        a.acknowledge(last);
        assert!(journal.pending(first));
        assert!(journal.reclaim().is_empty());
        b.acknowledge(first);
        assert!(!journal.pending(first));
        assert!(journal.pending(last));
        assert_eq!(journal.reclaim(), vec![(first, vec![13])]);
        journal.unregister(&b);
        assert_eq!(journal.members(), 2);
        assert_eq!(journal.reclaim(), vec![(last, vec![21, 34])]);
        journal.activate(&parked, &epoch);
        assert_eq!(parked.epoch(), last);
        let next = journal.publish(&epoch, 2..3, vec![55]);
        a.park();
        assert!(journal.pending(next));
        drop(parked);
        assert!(!journal.pending(next));
        assert_eq!(journal.reclaim(), vec![(next, vec![55])]);
    }

    #[test]
    fn history_loss_requires_full_refresh_but_cannot_release_an_active_owner() {
        let mut journal = Revocations::default();
        let epoch = AtomicU64::new(0);
        let old = journal.register(&epoch);
        for i in 0..=HISTORY as u64 {
            journal.publish(&epoch, i..i + 1, vec![i]);
        }
        let current = epoch.load(Ordering::Relaxed);
        assert!(journal.since(0, current).is_none());
        assert_eq!(journal.since(1, current).unwrap().len(), HISTORY);
        assert!(journal.reclaim().is_empty());
        old.acknowledge(current);
        assert_eq!(journal.reclaim().len(), HISTORY + 1);
        epoch.store(current + 1, Ordering::Relaxed);
        let next = journal.publish(&epoch, 40..50, vec![]);
        assert!(journal.since(current, next).is_none());
    }

    #[test]
    fn joined_history_counts_ranges_and_distinguishes_cow_from_eviction() {
        let mut h = HardwareHistory::default();
        let spans = |n: usize| (0..n as u64).map(|i| 2 * i..2 * i + 1).collect();
        assert!(matches!(
            h.delta(1, 3, 0),
            Err(HardwareMappingReset::Domain)
        ));
        h.record(3, spans(3));
        h.record(8, spans(HARDWARE_HISTORY_RANGES - 2));
        assert_eq!(h.range_count(), HARDWARE_HISTORY_RANGES - 2);
        assert!(matches!(
            h.delta(3, 12, 0),
            Err(HardwareMappingReset::HistoryExpired)
        ));
        assert_eq!(h.delta(8, 12, 0).unwrap().count(), h.range_count());
        assert!(matches!(
            h.delta(12, 12, 20),
            Err(HardwareMappingReset::Cow)
        ));
        assert_eq!(h.delta(20, 12, 20).unwrap().count(), 0);
        // A later ordinary change must not hide a fork from an older CPU,
        // even while its pre-fork journal entry still exists.
        assert!(matches!(h.delta(8, 24, 20), Err(HardwareMappingReset::Cow)));
        h.record(12, spans(HARDWARE_HISTORY_RANGES + 1));
        assert_eq!(h.range_count(), 0);
        assert!(matches!(
            h.delta(8, 30, 0),
            Err(HardwareMappingReset::OversizedChange)
        ));
        h.record(30, spans(2));
        assert_eq!(h.delta(30, 40, 0).unwrap().count(), 2);
    }
}
