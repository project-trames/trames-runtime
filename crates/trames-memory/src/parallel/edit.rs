// SPDX-License-Identifier: GPL-3.0-or-later
//! Original-mm anonymous edits; complex mappings keep joined custody.
use super::*;

/// An installed root remains covered from acquisition through TLB retirement.
/// Only this mapping reader can request a nonblocking upgrade on a fault.
pub struct MappingRead<'a> {
    view: &'a View,
    pub(super) permit: &'a trames_shared::access::Reader<'a, false>,
}
impl core::ops::Deref for MappingRead<'_> {
    type Target = View;
    fn deref(&self) -> &View {
        self.view
    }
}

/// A worker owns this admission only until it detaches the hardware root.
/// Each entry borrows the actual View afresh. Pinning the snapshot prevents
/// identity reuse even when the original task leaves through an error.
#[cfg(target_os = "none")]
pub struct MappingLease {
    snapshot: Arc<Snapshot>,
    permit: trames_shared::access::Reader<'static, false>,
}

#[cfg(target_os = "none")]
impl MappingLease {
    pub fn acquire(view: &View) -> Result<Self, Arc<PageWait>> {
        let gate = &view.snapshot.anonymous.index().gate;
        let permit = gate
            .try_read_owned()
            .ok_or_else(|| PageWait::resource(gate.clone()))?;
        Ok(Self {
            snapshot: view.snapshot.clone(),
            permit,
        })
    }

    pub fn covers(&self, view: &View) -> bool {
        Arc::ptr_eq(&self.snapshot, &view.snapshot)
    }

    pub fn read<'a>(&'a self, view: &'a mut View) -> MappingRead<'a> {
        assert!(self.covers(view));
        view.refresh_mappings();
        MappingRead {
            view,
            permit: &self.permit,
        }
    }
}

impl View {
    /// Covers cold metadata lookup and PTE installation. End the closure
    /// before waiting for any TLB acknowledgement.
    #[cfg(not(target_os = "none"))]
    pub fn with_mapping_read<R>(&mut self, run: impl FnOnce(&Self) -> R) -> R {
        let snapshot = self.snapshot.clone();
        let _guard = snapshot.anonymous.index().gate.read();
        self.refresh_mappings();
        run(self)
    }
    /// On contention no installer has run. Suspend at the caller and retry
    /// the entire installation once the original domain is readable.
    pub fn try_with_mapping_read<R>(
        &mut self,
        run: impl FnOnce(&MappingRead<'_>) -> R,
    ) -> Result<R, Arc<PageWait>> {
        let snapshot = self.snapshot.clone();
        let gate = &snapshot.anonymous.index().gate;
        let Some(permit) = gate.try_read() else {
            return Err(PageWait::resource(gate.clone()));
        };
        self.refresh_mappings();
        let read = MappingRead {
            view: self,
            permit: &permit,
        };
        Ok(run(&read))
    }
}

impl Memory {
    /// None declines before effects. File/custom mappings, pins materialized
    /// into explicit descriptors, userfaults and older retained generations
    /// continue through the original complete checkpoint.
    pub fn edit_anonymous_live(
        &mut self,
        address: u64,
        len: u64,
        edit: AnonymousEdit,
    ) -> Option<Result<(), MemoryError>> {
        if let Some(root) = &self.shared {
            return root.borrow_mut().edit_anonymous_live(address, len, edit);
        }
        let end = Self::mapping_end(address, len).ok()?;
        let state = self
            .execution_state
            .clone()
            .filter(|state| state.concurrent_mappings())?;
        let snapshot = self.parallel_cache.as_ref()?.snapshot.clone();
        let cache = self.parallel_cache.as_ref()?;
        if (!snapshot.hardware && !state.software_mappings())
            || !Arc::ptr_eq(snapshot.anonymous.index(), &self.anonymous.live)
            || !snapshot.mapping.covers(&self.parallel_users.count)
            || self.userfaults.is_some()
            || self.mapping_cleanup_pending()
            || !self.parallel_mappings.is_empty()
            || !self.parallel_dirty.is_empty()
            || !self.reservation_changes.is_empty()
            || cache.source_fork_epoch != self.fork_epoch.get()
            || (cache.source_revision != self.revision && !self.parallel_anonymous_dirty)
            || !snapshot
                .anonymous
                .published_changes(&self.anonymous, &self.parallel_anonymous_changes)
            || self.pages.range(address..end).next().is_some()
            || self.locks.overlaps(address, end)
            || self
                .anonymous
                .overlapping(address, end)
                .iter()
                .any(|(_, r)| r.page.permissions.execute || r.page.backing.is_some())
            || matches!(edit, AnonymousEdit::Protect(p) if p.execute)
        {
            return None;
        }
        // Unmapping a placement-bound VMA changes the old View's immutable
        // NUMA policy too. Other cold fork/dump flags remain original-mm owned.
        if matches!(edit, AnonymousEdit::Unmap) && self.vma_policy.nodes.overlaps(address, end) {
            return None;
        }
        if state.software_mappings()
            && matches!(edit, AnonymousEdit::Protect(p) if !snapshot.anonymous.permits_software_protect(address, end, p))
        {
            // Immutable private read borrows were admitted before this cohort.
            // A permission upgrade needs the original complete idle admission.
            return None;
        }

        let index = self.anonymous.live.clone();
        let writer = index.gate.write()?;
        // Reuse the complete original VMA validation and mutation, including
        // split budgets, proc layout, origins and Linux errno. Its normal
        // retire_sparse detaches the publication for joined edits. This scope
        // alone restores the same live index and publishes its replacement
        // before releasing the writer; no new View can be constructed through
        // this exclusively owned original Memory in between.
        let result = match edit {
            AnonymousEdit::Unmap => self.unmap(address, len),
            AnonymousEdit::Protect(permissions) => self.protect(address, len, permissions),
            AnonymousEdit::Discard => self.discard(address, len),
        };
        self.anonymous.live = index.clone();
        if let Err(error) = result {
            return Some(Err(error));
        }
        let retired = snapshot.anonymous.replace_live(
            &self.anonymous,
            address,
            end,
            state.software_mappings() && matches!(edit, AnonymousEdit::Protect(_)),
        );
        if !self.reservation_changes.is_empty() {
            snapshot
                .reservations
                .edit(|r| r.refresh(&self.reservations, &mut self.reservation_changes));
        }
        // Withdraw the old hardware mappings while export/install is excluded.
        // Their independent strong owners stay in the backend retirement queue.
        let generation = state.invalidate_mappings(address..end);
        let change = address..end;
        snapshot
            .anonymous
            .note_changes(core::slice::from_ref(&change), new_backing_identity());
        snapshot
            .mapping
            .publish(&snapshot.tlb_epoch, change, retired);
        // Canonical residents may now leave the source index. Old software
        // Frames and hardware PTE owners still pin their physical allocations.
        self.anonymous.prune(&self.anonymous_retired);
        self.anonymous_retired.clear();
        self.parallel_anonymous_dirty = false;
        self.parallel_anonymous_changes.clear();
        self.parallel_cache.as_mut().unwrap().source_revision = self.revision;
        drop(writer);
        // Never wait with the writer held: an interrupted peer can be in its
        // original page-fault path and must acquire the read side to finish.
        let result = generation.and_then(|generation| state.complete_mapping_edit(generation));
        snapshot.mapping.reclaim();
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[derive(Default)]
    struct Backend {
        edits: AtomicU64,
        completions: AtomicU64,
    }
    impl ExecutionState for Backend {
        fn invalidate_instructions(&self) {}
        fn concurrent_mappings(&self) -> bool {
            true
        }
        fn invalidate_mappings(&self, _: core::ops::Range<u64>) -> Result<u64, MemoryError> {
            Ok(self.edits.fetch_add(1, Ordering::Relaxed) + 1)
        }
        fn complete_mapping_edit(&self, _: u64) -> Result<(), MemoryError> {
            self.completions.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }
    const BASE: u64 = 0x1000_0000;
    fn source() -> (Memory, Registry, Arc<Backend>) {
        let mut memory = Memory::default();
        memory.map(BASE, 2 * 1024 * 1024, Permissions::RW).unwrap();
        let backend = Arc::new(Backend::default());
        memory.set_execution_state(backend.clone());
        let mut registry = Registry::default();
        registry.use_hardware();
        (memory, registry, backend)
    }
    #[test]
    fn destructive_edits_reuse_the_same_index_and_view_and_revoke_cached_frames() {
        let (mut memory, mut registry, backend) = source();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        let original = view.snapshot.clone();
        view.write_array(BASE, 73u64.to_le_bytes()).unwrap();
        view.write_array(BASE + PAGE_SIZE, 91u64.to_le_bytes())
            .unwrap();
        memory
            .edit_anonymous_live(BASE, PAGE_SIZE, AnonymousEdit::Protect(Permissions::R))
            .unwrap()
            .unwrap();
        view.refresh_mappings();
        assert_eq!(view.read_u64(BASE), Ok(73));
        assert!(matches!(
            view.write_array(BASE, [0; 8]),
            Err(MemoryError::Permission { .. })
        ));
        memory
            .edit_anonymous_live(BASE, PAGE_SIZE, AnonymousEdit::Discard)
            .unwrap()
            .unwrap();
        view.refresh_mappings();
        assert_eq!(view.read_u64(BASE), Ok(0));
        assert_eq!(view.read_u64(BASE + PAGE_SIZE), Ok(91));
        memory
            .edit_anonymous_live(BASE, PAGE_SIZE, AnonymousEdit::Unmap)
            .unwrap()
            .unwrap();
        view.refresh_mappings();
        assert_eq!(view.read_u64(BASE), Err(MemoryError::Unmapped(BASE)));
        let resumed = memory.parallel_view(&mut registry).unwrap();
        assert!(Arc::ptr_eq(&original, &resumed.snapshot));
        assert_eq!(registry.metrics.full_rebuilds, 1);
        assert_eq!(backend.edits.load(Ordering::Relaxed), 3);
        assert_eq!(backend.completions.load(Ordering::Relaxed), 3);
    }
    #[test]
    fn old_frame_owners_survive_until_every_access_scope_has_advanced() {
        let (mut memory, mut registry, _) = source();
        let mut a = memory.parallel_view(&mut registry).unwrap();
        a.enable_hardware();
        let mut b = a.clone();
        a.write_array(BASE, 17u64.to_le_bytes()).unwrap();
        assert_eq!(b.read_u64(BASE), Ok(17));
        let old = Arc::downgrade(&a.frame(BASE, Access::Read).unwrap().bytes);
        memory
            .edit_anonymous_live(BASE, PAGE_SIZE, AnonymousEdit::Discard)
            .unwrap()
            .unwrap();
        assert!(old.upgrade().is_some());
        a.refresh_mappings();
        assert!(old.upgrade().is_some());
        assert_eq!(b.read_u64(BASE), Ok(17)); // already admitted old native scope
        b.refresh_mappings();
        assert!(old.upgrade().is_none());
        assert_eq!(b.read_u64(BASE), Ok(0));
    }
    #[test]
    fn complex_or_older_generations_decline_without_effects() {
        let (mut memory, mut registry, _) = source();
        memory
            .map(BASE - PAGE_SIZE, PAGE_SIZE, Permissions::RW)
            .unwrap();
        let view = memory.parallel_view(&mut registry).unwrap();
        assert!(memory
            .edit_anonymous_live(BASE - PAGE_SIZE, PAGE_SIZE, AnonymousEdit::Discard)
            .is_none());
        // Force an original destructive edit while a prior generation survives.
        memory.unmap(BASE, PAGE_SIZE).unwrap();
        let next = memory.parallel_view(&mut registry).unwrap();
        assert!(!Arc::ptr_eq(&view.snapshot, &next.snapshot));
        assert!(memory
            .edit_anonymous_live(BASE + PAGE_SIZE, PAGE_SIZE, AnonymousEdit::Unmap)
            .is_none());
        assert!(memory.check(BASE + PAGE_SIZE, 1, Access::Read).is_ok());
    }
    #[test]
    fn unpublished_source_changes_cannot_be_mistaken_for_live_additions() {
        let (mut memory, mut registry, _) = source();
        let view = memory.parallel_view(&mut registry).unwrap();
        memory
            .map(BASE + 4 * 1024 * 1024, 2 * 1024 * 1024, Permissions::RW)
            .unwrap();
        assert!(memory
            .edit_anonymous_live(BASE, PAGE_SIZE, AnonymousEdit::Discard)
            .is_none());
        assert!(view.check(BASE, 1, Access::Read).is_ok());
        drop(view);
        let view = memory.parallel_view(&mut registry).unwrap();
        assert!(view.check(BASE + 4 * 1024 * 1024, 1, Access::Read).is_ok());
    }
    #[test]
    fn twenty_fault_export_scopes_can_progress_at_once() {
        let (mut memory, mut registry, _) = source();
        let view = memory.parallel_view(&mut registry).unwrap();
        let entered = Arc::new(std::sync::Barrier::new(20));
        std::thread::scope(|scope| {
            let mut workers = Vec::new();
            for i in 0..20 {
                let mut view = view.clone();
                let entered = entered.clone();
                workers.push(scope.spawn(move || {
                    view.with_mapping_read(|view| {
                        entered.wait();
                        assert_eq!(view.read_array::<8>(BASE + i * PAGE_SIZE), Ok([0; 8]));
                    })
                }));
            }
            for worker in workers {
                worker.join().unwrap();
            }
        });
    }
    #[test]
    fn parked_hardware_actor_releases_the_last_access_pin() {
        let (mut memory, mut registry, _) = source();
        let mut parked = memory.parallel_view(&mut registry).unwrap();
        parked.enable_hardware();
        parked.write_array(BASE, [11u8; 8]).unwrap();
        let old = Arc::downgrade(&parked.frame(BASE, Access::Read).unwrap().bytes);
        parked.park_mappings();
        memory
            .edit_anonymous_live(BASE, PAGE_SIZE, AnonymousEdit::Discard)
            .unwrap()
            .unwrap();
        assert!(old.upgrade().is_none());
        parked.refresh_mappings();
        assert_eq!(parked.read_u64(BASE), Ok(0));
        assert!(parked.operands.is_none());
    }
    #[test]
    fn parked_fastmem_actor_pins_only_cached_frames_and_cold_reads_stay_owned_across_collisions() {
        let (mut memory, mut registry, _) = source();
        memory
            .map(BASE + 2 * 1024 * 1024, 8 * 1024 * 1024, Permissions::RW)
            .unwrap();
        let mut active = memory.parallel_view(&mut registry).unwrap();
        active.enable_fastmem();
        let mut parked = active.clone();
        parked.read_array::<8>(BASE).unwrap();
        active.read_array::<8>(BASE + PAGE_SIZE).unwrap();
        let cached = Arc::downgrade(&parked.frame(BASE, Access::Read).unwrap().bytes);
        let unrelated =
            Arc::downgrade(&active.frame(BASE + PAGE_SIZE, Access::Read).unwrap().bytes);
        parked.park_mappings();
        memory
            .edit_anonymous_live(BASE, 2 * PAGE_SIZE, AnonymousEdit::Discard)
            .unwrap()
            .unwrap();
        active.refresh_mappings();
        assert!(
            unrelated.upgrade().is_none(),
            "parked task retained unrelated frames"
        );
        assert!(
            cached.upgrade().is_some(),
            "dormant row lost its exact owner"
        );
        parked.refresh_mappings();
        assert!(cached.upgrade().is_none());
        assert_eq!(parked.read_array::<8>(BASE).unwrap(), [0; 8]);
        // A cold borrow can outlive replacement of its row in a safe shared
        // View borrow. The row's old owner moves to scoped_frames on collision.
        let frame = parked.frame(BASE, Access::Read).unwrap();
        let old = Arc::downgrade(&frame.bytes);
        let slot = parked.operands().entry(BASE) as *const _;
        let collision = (BASE + PAGE_SIZE..BASE + 10 * 1024 * 1024)
            .step_by(PAGE_SIZE as usize)
            .find(|&at| core::ptr::eq(parked.operands().entry(at), slot))
            .unwrap();
        parked.read_array::<8>(collision).unwrap();
        memory
            .edit_anonymous_live(BASE, PAGE_SIZE, AnonymousEdit::Discard)
            .unwrap()
            .unwrap();
        assert_eq!(frame.base, BASE);
        assert!(old.upgrade().is_some());
        parked.refresh_mappings();
        active.refresh_mappings();
        assert!(old.upgrade().is_none());
    }
}
