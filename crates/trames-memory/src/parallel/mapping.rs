// SPDX-License-Identifier: GPL-3.0-or-later
//! Mapping publication and software capability retirement, shared by backends.
use super::*;
use parking_lot::{Condvar, Mutex};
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
pub(super) struct Publication(Mutex<Journal>, Condvar);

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
    pub(super) fn since(&self, previous: u64, current: u64) -> Option<Vec<Range<u64>>> {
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
        self.1.notify_all();
        // Allocator/provider destruction must never run under publication custody.
        drop(released);
    }
    fn wait(&self, target: u64) {
        let mut journal = self.0.lock();
        while journal
            .actors
            .iter()
            .filter_map(Weak::upgrade)
            .any(|actor| actor.load(Ordering::Acquire) < target)
        {
            self.1.wait(&mut journal);
        }
    }
}

/// Software engines share the publication protocol, not hardware page tables.
/// They must poll and revoke their CPU loans before acknowledging an epoch.
struct Software;
impl ExecutionState for Software {
    fn invalidate_instructions(&self) {}
    fn concurrent_mappings(&self) -> bool {
        true
    }
    fn software_mappings(&self) -> bool {
        true
    }
    fn invalidate_mappings(&self, _: Range<u64>) -> Result<u64, MemoryError> {
        Ok(0)
    }
    fn complete_mapping_edit(&self, _: u64) -> Result<(), MemoryError> {
        Ok(())
    }
}
impl Memory {
    /// Cold executor admission. Does not create a hardware map or extra worker.
    pub fn prepare_interpreter_mappings(&mut self) -> Result<(), MemoryError> {
        if let Some(shared) = self.shared.clone() {
            return shared.borrow_mut().prepare_interpreter_mappings();
        }
        if self.execution_state.is_some() {
            return Ok(());
        }
        let state: Arc<dyn ExecutionState> = Arc::new(Software);
        if let Some(cache) = self.parallel_cache.as_mut() {
            // External/service Views can predate the first executor entry.
            // Retain their original Snapshot and pending writeback custody;
            // they keep legacy joined edits until a later idle admission.
            if cache.snapshot.hardware {
                return Ok(());
            }
            let Some(snapshot) = Arc::get_mut(&mut cache.snapshot) else {
                return Ok(());
            };
            snapshot.execution_state = Some(state.clone());
        }
        self.execution_state = Some(state);
        Ok(())
    }
}

impl View {
    pub(super) fn software_mapping_edits(&self) -> bool {
        self.snapshot
            .execution_state
            .as_ref()
            .is_some_and(|state| state.software_mappings())
    }
    pub fn finish_mapping_edit(&mut self) {
        if !self.software_mapping_edits() {
            return;
        }
        self.refresh_mappings();
        let target = self.cached_tlb_epoch;
        // Do not make two simultaneous mapping issuers wait for one another's
        // ended native scopes. Existing parked rows remain inert until entry.
        self.park_mappings();
        self.snapshot.mapping.wait(target);
        self.refresh_mappings();
    }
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
        if !self.software_mapping_edits() {
            self.interpreter_scope = None;
            self.read_leases.get_mut().clear();
        }
        self.retire_raw_writes();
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
        if !self.software_mapping_edits() {
            self.interpreter_scope = None;
        }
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
            self.read_leases
                .get_mut()
                .retain(|(base, _), _| !affected(*base));
        } else {
            self.clear_tlb();
            self.read_leases.get_mut().clear();
        }
        // InterpreterRead carries auxiliary lease addresses. The CPU revokes
        // affected accessors before acknowledgement; unaffected leases and hot
        // translations remain stable. A history gap revokes the whole scope.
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
    fn first_software_admission_preserves_prior_views_and_pending_snapshot_writes() {
        let base = 0x1000_0000;
        let mut memory = Memory::default();
        memory.map(base, 2 * 1024 * 1024, Permissions::RW).unwrap();
        let mut old = memory.parallel_view(&mut Registry::default()).unwrap();
        let identity = Arc::as_ptr(&old.snapshot);
        old.write_array(base, [37; 8]).unwrap();
        memory.prepare_interpreter_mappings().unwrap();
        assert!(
            memory.execution_state.is_none(),
            "retained actor must keep old admission"
        );
        assert_eq!(
            Arc::as_ptr(&memory.parallel_cache.as_ref().unwrap().snapshot),
            identity
        );
        drop(old);
        memory.prepare_interpreter_mappings().unwrap();
        assert!(memory.execution_state.as_ref().unwrap().software_mappings());
        assert_eq!(
            Arc::as_ptr(&memory.parallel_cache.as_ref().unwrap().snapshot),
            identity
        );
        let view = memory.parallel_view(&mut Registry::default()).unwrap();
        assert!(view.software_mapping_edits());
        assert_eq!(view.read_array::<8>(base).unwrap(), [37; 8]);
    }

    #[test]
    fn software_mapping_completion_waits_for_running_scopes_but_not_parked_jobs() {
        let base = 0x1000_0000;
        let mut memory = Memory::default();
        memory.map(base, 2 * 1024 * 1024, Permissions::RW).unwrap();
        memory.prepare_interpreter_mappings().unwrap();
        let mut issuer = memory.parallel_view(&mut Registry::default()).unwrap();
        let mut reader = issuer.clone();
        assert!(!issuer.snapshot.hardware);
        reader.read_array::<8>(base).unwrap();
        let mut parked: Vec<_> = (0..20).map(|_| issuer.clone()).collect();
        for view in &mut parked {
            view.park_mappings();
        }
        memory
            .edit_anonymous_live(base, PAGE_SIZE, AnonymousEdit::Unmap)
            .unwrap()
            .unwrap();
        let (started_tx, started) = std::sync::mpsc::channel();
        let (done_tx, done) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            issuer.finish_mapping_edit();
            done_tx.send(()).unwrap();
        });
        started
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert_eq!(done.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty));
        reader.refresh_mappings();
        done.recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        worker.join().unwrap();
        assert_eq!(
            reader.read_array::<8>(base),
            Err(MemoryError::Unmapped(base))
        );
        for view in &mut parked {
            view.refresh_mappings();
            assert_eq!(view.read_array::<8>(base), Err(MemoryError::Unmapped(base)));
        }
    }

    #[test]
    fn software_protection_keeps_the_admitted_storage_protocol_across_rw_ro_rw() {
        let base = 0x1000_0000;
        let mut memory = Memory::default();
        memory.map(base, 2 * 1024 * 1024, Permissions::RW).unwrap();
        memory
            .map(base + 4 * 1024 * 1024, 2 * 1024 * 1024, Permissions::R)
            .unwrap();
        memory.prepare_interpreter_mappings().unwrap();
        let mut a = memory.parallel_view(&mut Registry::default()).unwrap();
        let mut b = a.clone();
        assert!(unsafe { View::try_shared_raw_epoch(&mut [&mut a, &mut b]) });
        a.write_array(base, [17; 8]).unwrap();
        let original = a.frame(base, Access::Read).unwrap().bytes.clone();
        for permissions in [Permissions::R, Permissions::RW] {
            memory
                .edit_anonymous_live(base, PAGE_SIZE, AnonymousEdit::Protect(permissions))
                .unwrap()
                .unwrap();
            a.refresh_mappings();
            b.refresh_mappings();
            let frame = a.frame(base, Access::Read).unwrap();
            assert!(Arc::ptr_eq(&original, &frame.bytes));
            assert_eq!(frame.private_access & PrivateMode::ReadOnly as u8, 0);
            assert_eq!(a.read_array::<8>(base).unwrap(), [17; 8]);
            assert_eq!(a.check(base, 1, Access::Write).is_ok(), permissions.write);
        }
        // Cold frames in a temporarily RO part of a mutable cohort must also
        // remain guarded/raw, even when no old cache entry was reached.
        memory
            .edit_anonymous_live(
                base + PAGE_SIZE,
                PAGE_SIZE,
                AnonymousEdit::Protect(Permissions::R),
            )
            .unwrap()
            .unwrap();
        a.refresh_mappings();
        b.refresh_mappings();
        assert_eq!(
            a.frame(base + PAGE_SIZE, Access::Read)
                .unwrap()
                .private_access
                & PrivateMode::ReadOnly as u8,
            0
        );
        memory
            .edit_anonymous_live(
                base + PAGE_SIZE,
                PAGE_SIZE,
                AnonymousEdit::Protect(Permissions::RW),
            )
            .unwrap()
            .unwrap();
        assert!(
            memory
                .edit_anonymous_live(
                    base + 4 * 1024 * 1024,
                    PAGE_SIZE,
                    AnonymousEdit::Protect(Permissions::RW)
                )
                .is_none()
        );
    }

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
