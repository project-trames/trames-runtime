// SPDX-License-Identifier: GPL-3.0-or-later
//! Mapping publication and software capability retirement, shared by backends.
use super::*;
use parking_lot::Mutex;
use std::{any::Any, collections::VecDeque, ops::Range};

pub(super) type Owner = Arc<dyn Any + Send + Sync>;
const HISTORY: usize = 8;

#[derive(Default)]
struct Journal {
    actors: Vec<Weak<AtomicU64>>,
    changes: VecDeque<(u64, Range<u64>)>,
    retired: VecDeque<(u64, Vec<Owner>)>,
}

/// A View's acknowledgement covers its software pointers, including dormant
/// interpreter capabilities. Hardware page-table owners have their separate
/// architectural flush proof. Neither proof substitutes for the other.
#[derive(Default)]
pub(super) struct Publication(Mutex<Journal>);

impl Publication {
    fn activate(&self, actor: &AtomicU64, epoch: &AtomicU64) {
        if actor.load(Ordering::Relaxed) != u64::MAX {
            return;
        }
        let _journal = self.0.lock();
        actor.store(epoch.load(Ordering::Acquire), Ordering::Release);
    }
    pub(super) fn covers(&self, users: &Users) -> bool {
        // Read the all-generation count inside membership custody. Registration
        // increments it before insertion; Drop removes membership before its
        // decrement. A transient clone/drop therefore only causes a decline,
        // never hides a surviving actor from an older Snapshot generation.
        self.0
            .lock()
            .actors
            .iter()
            .filter(|actor| actor.strong_count() != 0)
            .count()
            == users.count.load(Ordering::Acquire)
    }
    pub(super) fn unregister(&self, actor: &Arc<AtomicU64>) {
        let weak = Arc::downgrade(actor);
        self.0
            .lock()
            .actors
            .retain(|current| !current.ptr_eq(&weak));
    }
    pub(super) fn register(&self, epoch: &AtomicU64) -> Arc<AtomicU64> {
        let mut journal = self.0.lock();
        let actor = Arc::new(AtomicU64::new(epoch.load(Ordering::Acquire)));
        journal.actors.retain(|actor| actor.strong_count() != 0);
        journal.actors.push(Arc::downgrade(&actor));
        actor
    }

    /// The caller holds the mm's mapping writer, has updated the live index and
    /// withdrawn hardware PTEs. Old owners remain local until this publication;
    /// the Release epoch publishes both the index and the bounded history.
    pub(super) fn publish(&self, epoch: &AtomicU64, range: Range<u64>, owners: Vec<Owner>) -> u64 {
        let mut journal = self.0.lock();
        let next = epoch
            .load(Ordering::Relaxed)
            .checked_add(1)
            .expect("mapping epochs exhausted");
        if journal.changes.len() == HISTORY {
            journal.changes.pop_front();
        }
        journal.changes.push_back((next, range));
        if !owners.is_empty() {
            journal.retired.push_back((next, owners));
        }
        epoch.store(next, Ordering::Release);
        next
    }

    /// None means the bounded history cannot prove every intervening edit (or
    /// an original joined admission advanced the epoch without a live edit).
    fn since(&self, previous: u64, current: u64) -> Option<Vec<Range<u64>>> {
        let journal = self.0.lock();
        let mut expected = previous.checked_add(1)?;
        let mut ranges = Vec::new();
        for (epoch, range) in &journal.changes {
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

    pub(super) fn reclaim(&self) {
        let mut journal = self.0.lock();
        let mut oldest = u64::MAX;
        journal.actors.retain(|actor| {
            if let Some(actor) = actor.upgrade() {
                oldest = oldest.min(actor.load(Ordering::Acquire));
                true
            } else {
                false
            }
        });
        let mut released = Vec::new();
        while journal
            .retired
            .front()
            .is_some_and(|(epoch, _)| *epoch <= oldest)
        {
            released.push(journal.retired.pop_front().expect("retirement head"));
        }
        drop(journal);
        // Allocator/provider destruction must never run under publication custody.
        drop(released);
    }
}

impl View {
    /// End an idle worker's native/CPU borrow scope. Dormant software rows pin
    /// their exact Frames, so this actor cannot retain the entire retirement
    /// queue while waiting on futex/I/O. Resume through refresh_mappings.
    pub fn park_mappings(&mut self) {
        if !self
            .snapshot
            .execution_state
            .as_ref()
            .is_some_and(|state| state.concurrent_mappings())
        {
            return;
        }
        self.interpreter_scope = None;
        self.retire_raw_writes();
        self.read_leases.get_mut().clear();
        self.scoped_frames.get_mut().clear();
        self.mapping_actor.store(u64::MAX, Ordering::Release);
        self.snapshot.mapping.reclaim();
    }
    /// End the previous CPU/native access scope and admit the current mapping
    /// generation. Ordinary guest loads/stores do not poll or lock this state.
    /// The mutable borrow excludes outstanding safe Frame borrows. Unsafe CPU
    /// capabilities must observe the new interpreter_scope before reuse.
    pub fn refresh_mappings(&mut self) {
        self.snapshot
            .mapping
            .activate(&self.mapping_actor, &self.snapshot.tlb_epoch);
        let epoch = self.snapshot.tlb_epoch.load(Ordering::Acquire);
        if epoch == self.cached_tlb_epoch {
            self.scoped_frames.get_mut().clear();
            return;
        }
        self.interpreter_scope = None;
        if let Some(ranges) = self.snapshot.mapping.since(self.cached_tlb_epoch, epoch) {
            let affected = |base| ranges.iter().any(|range| range.contains(&base));
            // Iterate the bounded software table, never the virtual range. An
            // enormous munmap can contain only one reached software translation.
            for row in self.translations.entries.iter() {
                let entry = row.get();
                let base = entry.tag & !(PAGE_SIZE - 1);
                if entry.tag & Translation::VALID != 0 && affected(base) {
                    self.clear_cached_page(base);
                }
            }
        } else {
            self.clear_tlb();
        }
        // InterpreterRead carries these auxiliary lease addresses; the scope
        // was revoked above. TLB read_data carries canonical bytes, not leases,
        // so unaffected hot translations survive their release.
        self.read_leases.borrow_mut().clear();
        self.scoped_frames.get_mut().clear();
        for hint in &self.hardware_chunks {
            hint.set((u64::MAX, 0));
        }
        self.cached_tlb_epoch = epoch;
        self.mapping_actor.store(epoch, Ordering::Release);
        self.snapshot.mapping.reclaim();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_requires_contiguous_epochs_and_falls_back_after_eight_edits() {
        let publication = Publication::default();
        let epoch = AtomicU64::new(0);
        for i in 0..9 {
            publication.publish(&epoch, i * PAGE_SIZE..(i + 1) * PAGE_SIZE, vec![]);
        }
        assert!(publication.since(0, 9).is_none());
        assert_eq!(publication.since(1, 9).unwrap().len(), 8);
        assert_eq!(
            publication.since(8, 9),
            Some(std::iter::once(8 * PAGE_SIZE..9 * PAGE_SIZE).collect())
        );
        epoch.store(10, Ordering::Relaxed); // original joined backend admission
        publication.publish(&epoch, 0..PAGE_SIZE, vec![]);
        assert!(publication.since(9, 11).is_none());
    }

    #[test]
    fn every_software_actor_must_retire_its_capabilities_before_owner_release() {
        let publication = Publication::default();
        let epoch = AtomicU64::new(0);
        let a = publication.register(&epoch);
        let b = publication.register(&epoch);
        let owner = Arc::new(17u64);
        let weak = Arc::downgrade(&owner);
        let generation = publication.publish(&epoch, 0..PAGE_SIZE, vec![owner]);
        publication.reclaim();
        assert!(weak.upgrade().is_some());
        a.store(generation, Ordering::Release);
        publication.reclaim();
        assert!(weak.upgrade().is_some());
        drop(b);
        publication.reclaim();
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn selective_refresh_preserves_unaffected_hot_translation_and_overflow_clears() {
        let mut memory = Memory::default();
        memory.map(0x40000, 4 * PAGE_SIZE, Permissions::RW).unwrap();
        let mut view = memory.parallel_view(&mut Registry::default()).unwrap();
        view.read_array::<8>(0x40000).unwrap();
        view.read_array::<8>(0x41000).unwrap();
        let kept = view.translations.entry(0x41000).get();
        view.snapshot
            .mapping
            .publish(&view.snapshot.tlb_epoch, 0x40000..0x41000, vec![]);
        view.refresh_mappings();
        assert_eq!(view.translations.entry(0x40000).get().tag, 0);
        assert_eq!(view.translations.entry(0x41000).get().tag, kept.tag);
        for i in 0..9 {
            view.snapshot.mapping.publish(
                &view.snapshot.tlb_epoch,
                i * PAGE_SIZE..(i + 1) * PAGE_SIZE,
                vec![],
            );
        }
        view.refresh_mappings();
        assert_eq!(view.translations.entry(0x41000).get().tag, 0);
    }
}
