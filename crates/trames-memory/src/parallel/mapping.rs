// SPDX-License-Identifier: GPL-3.0-or-later
//! Mapping publication and software capability retirement, shared by backends.
use super::*;
use core::ops::Range;
mod domain;
pub(super) use domain::{Actor, Owner, Publication};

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
    fn invalidate_mappings(&self, _: &[Range<u64>]) -> Result<MappingWithdrawal, MemoryError> {
        Ok(0.into())
    }
    fn complete_mapping_edit(&self, _: u64) -> Result<(), MemoryError> {
        Ok(())
    }
}
impl Memory {
    /// Cold executor admission. Does not create a hardware map or extra worker.
    pub fn prepare_interpreter_mappings(&mut self) -> Result<(), MemoryError> {
        if let Some(shared) = self.owner.shared().cloned() {
            return shared.borrow_mut().prepare_interpreter_mappings();
        }
        if self.owner.mm.state.is_some()
            || self
                .owner
                .parallel_cache
                .as_ref()
                .is_some_and(|cache| cache.hardware())
        {
            return Ok(());
        }
        // Service users may predate first execution. Preserve their admission
        // and the journal until every active user has returned. A retained
        // cache alone never prevents attaching the software backend.
        if let Some(mm) = Arc::get_mut(&mut self.owner.mm) {
            mm.state = Some(Arc::new(Software));
        }
        Ok(())
    }
}

impl View {
    pub(super) fn software_mapping_edits(&self) -> bool {
        self.operands.is_some()
            && self
                .mm()
                .state
                .as_ref()
                .is_some_and(|state| state.software_mappings())
    }
    fn park_mapping_issuer(&mut self) -> Option<u64> {
        if !self.software_mapping_edits() {
            return None;
        }
        self.refresh_mappings();
        let target = self.operands().loans.epoch;
        // Two issuers must not wait on each other's completed access scopes.
        self.park_mappings();
        Some(target)
    }

    /// The operation has already committed. Subscribe before checking ready,
    /// then refresh this View on re-entry. Never repeat the mapping syscall.
    #[must_use]
    pub fn request_mapping_completion(&mut self) -> Option<Arc<PageWait>> {
        let target = self.park_mapping_issuer()?;
        if let Some(wait) = self.snapshot.translations().mapping.completion(target) {
            return Some(PageWait::resource(wait));
        }
        self.refresh_mappings();
        None
    }

    #[cfg(not(target_os = "none"))]
    pub fn finish_mapping_edit(&mut self) {
        if let Some(target) = self.park_mapping_issuer() {
            self.snapshot.translations().mapping.wait(target);
            self.refresh_mappings();
        }
    }
    /// End an idle worker's native/CPU borrow scope. Dormant software rows pin
    /// their exact Frames, so this actor cannot retain the entire retirement
    /// queue while waiting on futex/I/O. Resume through refresh_mappings.
    pub fn park_mappings(&mut self) {
        if !self
            .mm()
            .state
            .as_ref()
            .is_some_and(|state| state.concurrent_mappings())
        {
            return;
        }
        if !self.software_mapping_edits() {
            if let Some(operands) = &mut self.operands {
                operands.loans.scope = None;
                operands.loans.read_leases.get_mut().clear();
            }
        }
        self.retire_raw_writes();
        self.scoped_frames.get_mut().clear();
        if let Some(active) = &self.operands {
            let translations = self.snapshot.translations();
            translations
                .mapping
                .park(&active.actor, &translations.tlb_epoch);
        }
    }
    /// End the previous CPU/native access scope and admit the current mapping
    /// generation. Ordinary guest loads/stores do not poll or lock this state.
    /// The mutable borrow excludes outstanding safe Frame borrows. Unsafe CPU
    /// capabilities must observe the new interpreter_scope before reuse.
    pub fn refresh_mappings(&mut self) {
        if let Some(epoch) = self.mapping_epoch_for_entry() {
            self.refresh_to(epoch);
        } else {
            self.scoped_frames.get_mut().clear();
        }
    }
    pub(super) fn mapping_epoch_for_entry(&self) -> Option<u64> {
        let active = self.operands.as_ref()?;
        let translations = self.snapshot.translations();
        translations
            .mapping
            .activate(&active.actor, &translations.tlb_epoch);
        Some(translations.tlb_epoch.load(Ordering::Acquire))
    }
    pub(super) fn refresh_to(&mut self, epoch: u64) {
        let previous = self.operands().loans.epoch;
        if epoch == previous {
            self.scoped_frames.get_mut().clear();
            return;
        }
        if !self.software_mapping_edits() {
            self.operands.as_mut().unwrap().loans.scope = None;
        }
        if let Some(ranges) = self.snapshot.translations().mapping.since(previous, epoch) {
            let affected = |base| ranges.iter().any(|range| range.contains(&base));
            // Iterate only dirty software table slots, never the full table or virtual range.
            for slot in self.operands().dirty_slots() {
                let entry = self.operands().entries[slot].get();
                let base = entry.tag & !(PAGE_SIZE - 1);
                if entry.tag & Translation::VALID != 0 && affected(base) {
                    self.clear_cached_page(base);
                }
            }
            self.operands
                .as_mut()
                .unwrap()
                .loans
                .read_leases
                .get_mut()
                .retain(|(base, _), _| !affected(*base));
        } else {
            self.clear_tlb();
        }
        // InterpreterRead carries auxiliary lease addresses. The CPU revokes
        // affected accessors before acknowledgement; unaffected leases and hot
        // translations remain stable. A history gap revokes the whole scope.
        self.scoped_frames.get_mut().clear();
        let active = self.operands.as_mut().unwrap();
        active.loans.epoch = epoch;
        active.actor.acknowledge(epoch);
        self.snapshot.translations().mapping.reclaim();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn park_racing_publication_retires_the_owner_and_signals_the_last_observer() {
        use std::sync::Barrier;
        use trames_shared::{IoSignal, IoWake};
        struct Listener;
        impl IoWake for Listener {
            fn wake_io(&self, _: &Arc<IoSignal>) {}
        }

        const ROUNDS: usize = 2048;
        let domain = Publication::default();
        let epoch = AtomicU64::new(0);
        let actor = domain.register(&epoch);
        let phase = Barrier::new(2);
        let listener: Arc<dyn IoWake> = Arc::new(Listener);
        let mut missed = 0;
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for _ in 0..ROUNDS {
                    domain.activate(&actor, &epoch);
                    phase.wait();
                    domain.park(&actor, &epoch);
                    phase.wait();
                }
            });
            for n in 0..ROUNDS {
                let bytes = Arc::new(n);
                let weak = Arc::downgrade(&bytes);
                let signal = IoSignal::new(1, Arc::downgrade(&listener));
                let owners = if n % 2 == 0 {
                    vec![bytes as Owner]
                } else {
                    drop(bytes);
                    Vec::new()
                };
                phase.wait();
                let target = domain.publish(&epoch, 0..PAGE_SIZE, owners);
                domain.reclaim();
                let wait = domain.completion(target);
                let _interest = wait.as_ref().map(|w| w.subscribe(&signal));
                let blocked = wait.as_ref().is_some_and(|w| !w.ready());
                phase.wait();
                // Test before any subsequent edit, unregister, or reclaim.
                // The next activation cannot borrow an older generation.
                if weak.upgrade().is_some()
                    || (blocked && !signal.ready())
                    || wait.as_ref().is_some_and(|w| !w.ready())
                {
                    missed += 1;
                }
            }
        });
        assert_eq!(missed, 0);
    }

    #[test]
    fn unchanged_handoffs_never_revisit_the_mapping_journal() {
        let base = 0x1000_0000;
        let mut memory = Memory::default();
        memory.map(base, 2 * 1024 * 1024, Permissions::RW).unwrap();
        memory.prepare_interpreter_mappings().unwrap();
        let mut issuer = memory.parallel_view(&mut Registry::default()).unwrap();
        let mut peer = issuer.clone();
        let mut sleepers: Vec<_> = (0..96).map(|_| issuer.clone()).collect();
        for sleeper in &mut sleepers {
            sleeper.park_mappings();
        }
        let snapshot = issuer.snapshot.clone();
        let quiet = |view: &mut View| {
            let before = snapshot.translations().mapping.reclaims();
            for _ in 0..1024 {
                view.park_mappings();
                view.refresh_mappings();
            }
            assert_eq!(snapshot.translations().mapping.reclaims(), before);
        };
        quiet(&mut issuer);
        for index in 0..2 {
            let addr = base + index * PAGE_SIZE;
            peer.read_array::<8>(addr).unwrap();
            memory
                .edit_anonymous_live(addr, PAGE_SIZE, AnonymousEdit::Unmap)
                .unwrap()
                .unwrap();
            let wait = issuer.request_mapping_completion().unwrap();
            assert!(!wait.ready());
            peer.park_mappings();
            assert!(wait.ready());
            peer.refresh_mappings();
            issuer.refresh_mappings();
            quiet(&mut peer);
            quiet(&mut issuer);
        }
    }

    #[test]
    fn software_completion_resumes_after_park_or_drop_without_reissuing_the_edit() {
        use trames_shared::{IoSignal, IoWake};
        struct Listener;
        impl IoWake for Listener {
            fn wake_io(&self, _: &Arc<IoSignal>) {}
        }
        for release in [false, true] {
            let base = 0x1000_0000;
            let mut memory = Memory::default();
            memory.map(base, 2 * 1024 * 1024, Permissions::RW).unwrap();
            memory.prepare_interpreter_mappings().unwrap();
            let mut issuer = memory.parallel_view(&mut Registry::default()).unwrap();
            let mut peer = issuer.clone();
            peer.read_array::<8>(base).unwrap();
            memory
                .edit_anonymous_live(base, PAGE_SIZE, AnonymousEdit::Unmap)
                .unwrap()
                .unwrap();
            let wait = CpuMemory::request_mapping_completion(&mut issuer).unwrap();
            assert!(issuer.operands.as_ref().unwrap().actor.parked());
            let listener: Arc<dyn IoWake> = Arc::new(Listener);
            let signal = IoSignal::new(1, Arc::downgrade(&listener));
            let _subscriptions = wait.subscribe(&signal);
            assert!(!wait.ready());
            if release {
                drop(peer);
            } else {
                peer.park_mappings();
            }
            assert!(signal.ready() && wait.ready());
            issuer.refresh_mappings();
            assert!(!issuer.operands.as_ref().unwrap().actor.parked());
            assert_eq!(
                issuer.read_array::<8>(base),
                Err(MemoryError::Unmapped(base))
            );
            assert!(issuer.request_mapping_completion().is_none());
        }
    }

    #[test]
    fn invalidation_does_not_acknowledge_a_newer_generation() {
        let mut memory = Memory::default();
        let mut view = memory.parallel_view(&mut Registry::default()).unwrap();
        let snapshot = view.snapshot.clone();
        let previous = view.operands().loans.epoch;
        let first = snapshot.translations().mapping.publish(
            &snapshot.translations().tlb_epoch,
            1..2,
            vec![],
        );
        let owner = Arc::new(32u64);
        let weak = Arc::downgrade(&owner);
        let acknowledged = view.refresh_interpreter_mappings(previous, |ranges| {
            assert_eq!(ranges.unwrap(), core::slice::from_ref(&(1..2)));
            snapshot.translations().mapping.publish(
                &snapshot.translations().tlb_epoch,
                2..3,
                vec![owner],
            );
        });
        assert_eq!(acknowledged, first);
        assert_eq!(view.operands.as_ref().unwrap().actor.epoch(), first);
        assert!(weak.upgrade().is_some());
        view.refresh_interpreter_mappings(first, |ranges| {
            assert_eq!(ranges.unwrap(), core::slice::from_ref(&(2..3)));
        });
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn installer_wait_holds_no_view_guard_and_invokes_the_callback_only_after_retry() {
        let mut memory = Memory::default();
        let mut view = memory.parallel_view(&mut Registry::default()).unwrap();
        let gate = view.mm().admission.clone();
        let writer = gate.write().unwrap();
        let wait = view
            .try_with_mapping_read(|_| panic!("premature installer"))
            .err()
            .unwrap();
        assert!(!wait.ready());
        drop(writer);
        assert!(wait.ready());
        assert_eq!(view.try_with_mapping_read(|_| 42).ok(), Some(42));
    }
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
            memory.owner.mm.state.is_none(),
            "retained actor must keep old admission"
        );
        assert_eq!(
            Arc::as_ptr(&memory.owner.parallel_cache.as_ref().unwrap().snapshot),
            identity
        );
        drop(old);
        memory.prepare_interpreter_mappings().unwrap();
        assert!(memory.owner.mm.state.as_ref().unwrap().software_mappings());
        assert_eq!(
            Arc::as_ptr(&memory.owner.parallel_cache.as_ref().unwrap().snapshot),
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
        assert!(!issuer.snapshot.hardware());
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
            .recv_timeout(core::time::Duration::from_secs(5))
            .unwrap();
        assert_eq!(done.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty));
        reader.refresh_mappings();
        done.recv_timeout(core::time::Duration::from_secs(5))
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
        assert!(memory
            .edit_anonymous_live(
                base + 4 * 1024 * 1024,
                PAGE_SIZE,
                AnonymousEdit::Protect(Permissions::RW)
            )
            .is_none());
    }

    #[test]
    fn live_discard_replaces_bytes_without_widening_the_writable_cohort() {
        let base = 0x1000_0000;
        let len = 2 * 1024 * 1024;
        let immutable = base + len;
        let temp = immutable - PAGE_SIZE;
        let mut memory = Memory::default();
        memory.map(base, len, Permissions::RW).unwrap();
        memory.map(immutable, len, Permissions::R).unwrap();
        memory.prepare_interpreter_mappings().unwrap();
        let mut a = memory.parallel_view(&mut Registry::default()).unwrap();
        let mut b = a.clone();
        // SAFETY: the two idle Views are the entire private execution set.
        assert!(unsafe { View::try_shared_raw_epoch(&mut [&mut a, &mut b]) });
        a.write_array(temp, [17; 8]).unwrap();
        let old = a.frame(temp, Access::Read).unwrap().bytes.clone();
        for (length, edit) in [
            (PAGE_SIZE, AnonymousEdit::Protect(Permissions::R)),
            (2 * PAGE_SIZE, AnonymousEdit::Discard),
        ] {
            memory
                .edit_anonymous_live(temp, length, edit)
                .unwrap()
                .unwrap();
            a.refresh_mappings();
            b.refresh_mappings();
        }
        let fresh = a.frame(temp, Access::Read).unwrap();
        assert!(!Arc::ptr_eq(&old, &fresh.bytes));
        assert_eq!(fresh.private_access & PrivateMode::ReadOnly as u8, 0);
        assert_eq!(a.read_array::<8>(temp).unwrap(), [0; 8]);
        assert!(a.check(temp, 1, Access::Write).is_err());
        assert_eq!(b.read_array::<8>(immutable).unwrap(), [0; 8]);
        assert!(memory
            .edit_anonymous_live(temp, 2 * PAGE_SIZE, AnonymousEdit::Protect(Permissions::RW))
            .is_none());
        memory
            .edit_anonymous_live(temp, PAGE_SIZE, AnonymousEdit::Protect(Permissions::RW))
            .unwrap()
            .unwrap();
        a.refresh_mappings();
        b.refresh_mappings();
        b.write_array(temp, [23; 8]).unwrap();
        assert_eq!(a.read_array::<8>(temp).unwrap(), [23; 8]);
        assert!(b.check(immutable, 1, Access::Write).is_err());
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
            Some(core::iter::once(8 * PAGE_SIZE..9 * PAGE_SIZE).collect())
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
        a.acknowledge(generation);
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
        let kept = view.operands().entry(0x41000).get();
        view.snapshot.translations().mapping.publish(
            &view.snapshot.translations().tlb_epoch,
            0x40000..0x41000,
            vec![],
        );
        view.refresh_mappings();
        assert_eq!(view.operands().entry(0x40000).get().tag, 0);
        assert_eq!(view.operands().entry(0x41000).get().tag, kept.tag);
        for i in 0..9 {
            view.snapshot.translations().mapping.publish(
                &view.snapshot.translations().tlb_epoch,
                i * PAGE_SIZE..(i + 1) * PAGE_SIZE,
                vec![],
            );
        }
        view.refresh_mappings();
        assert_eq!(view.operands().entry(0x41000).get().tag, 0);
    }
}
