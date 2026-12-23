// SPDX-License-Identifier: GPL-3.0-or-later
//! Original-mm edits and completion of hardware or software withdrawal.
use super::*;

#[cfg(any(feature = "software-execution", test))]
impl View {
    /// Covers cold metadata lookup and PTE installation. End the closure
    /// before waiting for any TLB acknowledgement.
    #[cfg(not(target_os = "none"))]
    pub fn with_mapping_read<R>(&mut self, run: impl FnOnce(&Self) -> R) -> R {
        let gate = self.mm().admission.clone();
        let _guard = gate.read();
        self.refresh_mappings();
        run(self)
    }
    /// On contention no installer has run. Suspend at the caller and retry
    /// the entire installation once the original domain is readable.
    pub fn try_with_mapping_read<R>(
        &mut self,
        run: impl FnOnce(&Self) -> R,
    ) -> Result<R, Arc<PageWait>> {
        let mm = self.mm.as_ref().expect("live mm").clone();
        let _loan = mm.read_root()?;
        self.refresh_mappings();
        Ok(run(self))
    }
}

/// An admitted move can touch only its two declared intervals. Keep
/// Linux's address selection, limit checks and errno ordering at the caller.
/// In particular, a failed fixed move may already have cleared its target.
pub struct Remap<'a> {
    memory: &'a mut Memory,
    source: core::ops::Range<u64>,
    target: core::ops::Range<u64>,
}

impl Remap<'_> {
    pub fn memory(&self) -> &Memory {
        self.memory
    }
    pub fn remove_target(&mut self) -> Result<(), MemoryError> {
        self.memory
            .unmap(self.target.start, self.target.end - self.target.start)
    }
    pub fn shrink_source(&mut self) -> Result<(), MemoryError> {
        let end = self.source.start + (self.target.end - self.target.start);
        if end < self.source.end {
            self.memory.unmap(end, self.source.end - end)?;
            self.source.end = end;
        }
        Ok(())
    }
    pub fn commit(self, tail_lock: Option<bool>) -> Result<(), MemoryError> {
        let old = self.source.start;
        let len = self.source.end - old;
        let at = self.target.start;
        let new_len = self.target.end - at;
        if len == 0 {
            self.memory.alias_shared_mapping(old, at, new_len)?;
        } else {
            // A fixed destination was cleared by remove_target, before
            // validating growth. Never run its teardown twice.
            self.memory.remap(old, len, at, new_len, false)?;
        }
        if tail_lock == Some(false) && new_len > len {
            let _ = self
                .memory
                .set_range_lock(at + len, new_len - len, tail_lock);
        }
        Ok(())
    }
}

impl Memory {
    /// The joined and live paths commit the same checked VMA operation.
    pub fn apply_anonymous_edit(
        &mut self,
        address: u64,
        len: u64,
        edit: AnonymousEdit,
    ) -> Result<(), MemoryError> {
        match edit {
            AnonymousEdit::Map {
                permissions,
                replace,
            } => {
                if replace {
                    self.map_fixed(address, len, permissions)
                } else {
                    self.map(address, len, permissions)
                }
            }
            AnonymousEdit::Reserve { replace } => self.reserve(address, len, replace),
            AnonymousEdit::Unmap => self.unmap(address, len),
            AnonymousEdit::Protect(permissions) => self.protect(address, len, permissions),
            AnonymousEdit::Discard => self.discard(address, len),
        }
    }

    /// None declines before effects. An immutable software projection,
    /// explicit device slot or non-local callback needs its original owner.
    pub fn edit_anonymous_live(
        &mut self,
        address: u64,
        len: u64,
        edit: AnonymousEdit,
    ) -> Option<Result<MappingProgress, MemoryError>> {
        if let Some(root) = self.owner.shared() {
            return root.borrow_mut().edit_anonymous_live(address, len, edit);
        }
        let end = Self::mapping_end(address, len).ok()?;
        self.edit_live_ranges(core::slice::from_ref(&(address..end)), Some(edit), |m| {
            m.apply_anonymous_edit(address, len, edit)
        })
    }

    /// Retain one result across both sides of a move. The closure cannot
    /// start before admission or gain write access outside those ranges.
    pub fn with_remap<T>(
        &mut self,
        source: core::ops::Range<u64>,
        target: core::ops::Range<u64>,
        live: bool,
        run: impl FnOnce(Remap<'_>) -> T,
    ) -> Option<Result<MappingProgress<T>, MemoryError>> {
        if let Some(root) = self.owner.shared() {
            return root.borrow_mut().with_remap(source, target, live, run);
        }
        if !live {
            return Some(Ok(MappingProgress::ready(run(Remap {
                memory: self,
                source,
                target,
            }))));
        }
        // A zero-size source is inspected, never revoked. Linux still
        // removes a fixed target before rechecking the source.
        if target.is_empty() || Self::mapping_end(target.start, target.end - target.start).is_err()
        {
            return None;
        }
        if source.is_empty() {
            if !self.hardware_mappings() || source.start != source.end {
                return None;
            }
            return self.edit_live_ranges(core::slice::from_ref(&target.clone()), None, |memory| {
                Ok(run(Remap {
                    memory,
                    source,
                    target,
                }))
            });
        }
        Self::mapping_end(source.start, source.end - source.start).ok()?;
        let mut ranges = [source.clone(), target.clone()];
        let count = if source.start == target.start {
            ranges[0].end = source.end.max(target.end);
            1
        } else {
            if source.start < target.end && target.start < source.end {
                return None;
            }
            2
        };
        self.edit_live_ranges(&ranges[..count], None, |memory| {
            Ok(run(Remap {
                memory,
                source,
                target,
            }))
        })
    }

    /// An accepted sparse file mapping or locked/populated placement can
    /// replace an occupied range. The caller owns the checked Linux plan.
    /// Keep its result, including a post-commit errno, through withdrawal.
    pub fn replace_sparse_live<T>(
        &mut self,
        address: u64,
        len: u64,
        apply: impl FnOnce(&mut Memory) -> T,
    ) -> Option<Result<MappingProgress<T>, MemoryError>> {
        if let Some(root) = self.owner.shared() {
            return root.borrow_mut().replace_sparse_live(address, len, apply);
        }
        if !self.hardware_mappings() {
            return None;
        }
        let end = Self::mapping_end(address, len).ok()?;
        self.edit_live_ranges(core::slice::from_ref(&(address..end)), None, |mm| {
            Ok(apply(mm))
        })
    }

    pub(crate) fn edit_live_ranges<T>(
        &mut self,
        ranges: &[core::ops::Range<u64>],
        edit: Option<AnonymousEdit>,
        apply: impl FnOnce(&mut Memory) -> Result<T, MemoryError>,
    ) -> Option<Result<MappingProgress<T>, MemoryError>> {
        let state = self
            .owner
            .mm
            .state
            .clone()
            .filter(|state| state.concurrent_mappings())?;
        let root = self.owner.live_mappings()?;
        // The mm gate protects the VMA transaction and all real page table
        // installers. Only a software execution cohort has cached frame loans.
        #[cfg(any(feature = "software-execution", test))]
        let snapshot = self
            .owner
            .software_cache
            .as_ref()
            .map(|cache| &cache.snapshot)
            .cloned();
        #[cfg(any(feature = "software-execution", test))]
        if let Some(cache) = self.owner.software_cache.as_ref() {
            let image = &cache.snapshot;
            if (!image.fastmem() && !state.software_mappings())
                || !Arc::ptr_eq(&root, image.anonymous.index())
                || !image.users.sole()
                || !self.owner.translation_dirty.is_empty()
                || cache.source_fork_epoch != self.owner.fork_epoch.get()
                || (cache.source_revision != self.owner.revision && !self.owner.edits.sparse)
                || (!image.fastmem()
                    && matches!(
                        edit,
                        None | Some(AnonymousEdit::Map { .. } | AnonymousEdit::Reserve { .. })
                    ))
            {
                return None;
            }
        }
        let hardware = self.hardware_mappings() && !state.software_mappings();
        if state.software_mappings() && !self.owner.projected()
            || !hardware && self.owner.mm.userfaults_active()
            || self.mapping_cleanup_pending()
            || !self.owner.edits.explicit.is_empty()
            || !hardware && matches!(edit, Some(AnonymousEdit::Protect(p)) if p.execute)
            || !hardware
                && matches!(edit, Some(AnonymousEdit::Map { permissions, .. }) if permissions.execute)
        {
            return None;
        }
        let mut layout_only = matches!(edit, Some(AnonymousEdit::Reserve { .. }));
        for region in ranges {
            let (address, end) = (region.start, region.end);
            if self.owner.pages.range(address..end).next().is_some() {
                return None;
            }
            if hardware {
                // Every sparse leaf is already covered by the mm gate and
                // its withdrawal. Source admission belongs to the fault.
                layout_only = layout_only && !self.owner.anonymous.overlaps(address, end);
                continue;
            }
            if self.owner.mm.locks.overlaps(address, end) {
                return None;
            }
            let enabling_write = state.software_mappings()
                && matches!(edit, Some(AnonymousEdit::Protect(p)) if p.write);
            for (_, r) in self.owner.anonymous.overlapping(address, end) {
                layout_only = false;
                let page = &r.template.page;
                if page.permissions.execute
                    || page.backing.is_some()
                    || enabling_write && !r.template.writable_aliases
                {
                    return None;
                }
            }
        }

        let gate = self.owner.mm.admission.clone();
        let writer = match gate.edit() {
            Ok(writer) => writer,
            Err(wait) => return Some(Ok(MappingProgress::Retry(PageWait::resource(wait)))),
        };
        // Use the complete original VMA transaction and publish its root
        // once, including both ends of a remap. Losing or failing before
        // commit leaves every existing mapping and cache entry reachable.
        let before = self.owner.revision;
        let pending = self.owner.edits.sparse;
        let result = apply(self);
        let value = match result {
            Ok(value) => value,
            Err(error) => return Some(Err(error)),
        };
        if edit.is_none() && self.owner.revision == before {
            return Some(Ok(MappingProgress::ready(value)));
        }
        let original = &mut *self.owner;
        if layout_only {
            // A reservation over a gap or another guard changes address
            // ownership without superseding any translation. Do not acknowledge
            // unrelated pending work here.
            original.anonymous.publish(&root, &original.mm);
            original.edits.sparse = pending;
            #[cfg(any(feature = "software-execution", test))]
            if let Some(cache) = &mut original.software_cache {
                cache.source_revision = original.revision;
            }
            return Some(Ok(MappingProgress::ready(value)));
        }
        #[cfg(any(feature = "software-execution", test))]
        let retired = snapshot.as_ref().map(|image| {
            image.anonymous.replace_live(
                &mut original.anonymous,
                ranges,
                state.software_mappings() && matches!(edit, Some(AnonymousEdit::Protect(_))),
            )
        });
        original.anonymous.publish(&root, &original.mm);
        // Withdraw the old hardware mappings while export/install is excluded.
        // Their independent strong owners stay in the backend retirement queue.
        let withdrawal = state.invalidate_mappings(ranges);
        // Old real PTEs retain their own PFN references until withdrawal.
        // Only software operand rows can outlive their access permit.
        #[cfg(any(feature = "software-execution", test))]
        let observed = snapshot
            .as_ref()
            .and_then(|image| image.translations.get())
            .filter(|t| !t.mapping.advance_unobserved(&t.tlb_epoch));
        #[cfg(any(feature = "software-execution", test))]
        let mut retired = retired;
        #[cfg(any(feature = "software-execution", test))]
        if let Some(translations) = observed {
            let (last, preceding) = ranges.split_last().expect("mapping edit");
            for change in preceding {
                translations
                    .mapping
                    .publish(&translations.tlb_epoch, change.clone(), Vec::new());
            }
            translations.mapping.publish(
                &translations.tlb_epoch,
                last.clone(),
                retired.take().expect("software retirement"),
            );
        }
        // Canonical residents may now leave the source index. Old software
        // Frames and hardware PTE owners still pin their physical allocations.
        let detached = self.owner.anonymous.detach(
            self.owner
                .anonymous_retired
                .iter()
                .filter(|r| r.needs_detach()),
        );
        self.owner.edits.sparse = false;
        self.owner.edits.ranges.clear();
        #[cfg(any(feature = "software-execution", test))]
        {
            let revision = self.owner.revision;
            if let Some(cache) = &mut self.owner.software_cache {
                cache.source_revision = revision;
            }
        }
        drop(writer);
        detached.release();
        self.owner.anonymous_retired.clear();
        // Never wait with the writer held: an interrupted peer can be in its
        // original page-fault path and must acquire the read side to finish.
        let result = withdrawal.and_then(|change| {
            state.complete_mapping_edit(change.generation)?;
            let completion = change.wait.filter(|wait| !wait.ready());
            // Dirty leaves disconnected by a live edit can otherwise pin
            // an entire unlinked shmem inode until this mm stops running.
            // No page-table or admission gate spans metadata notification.
            // Deferred TLB users keep the usual publication obligation.
            if hardware && completion.is_none() {
                self.owner.mm.file_writes.finish_withdrawal();
            }
            Ok(MappingProgress::Committed { value, completion })
        });
        #[cfg(any(feature = "software-execution", test))]
        drop(retired);
        #[cfg(any(feature = "software-execution", test))]
        if let Some(translations) = observed {
            translations.mapping.reclaim();
        }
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
        deferred: Option<Arc<PageWait>>,
        withdrawn: std::sync::Mutex<Vec<core::ops::Range<u64>>>,
    }
    impl ExecutionState for Backend {
        fn invalidate_instructions(&self) {}
        fn concurrent_mappings(&self) -> bool {
            true
        }
        fn invalidate_mappings(
            &self,
            ranges: &[core::ops::Range<u64>],
        ) -> Result<MappingWithdrawal, MemoryError> {
            *self.withdrawn.lock().unwrap() = ranges.to_vec();
            Ok(MappingWithdrawal {
                generation: self.edits.fetch_add(1, Ordering::Relaxed) + 1,
                wait: self.deferred.clone(),
            })
        }
        fn complete_mapping_edit(&self, _: u64) -> Result<(), MemoryError> {
            self.completions.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }
    const BASE: u64 = 0x1000_0000;
    fn source() -> (Memory, Registry, Arc<Backend>) {
        source_with_wait(None)
    }
    fn source_with_wait(deferred: Option<Arc<PageWait>>) -> (Memory, Registry, Arc<Backend>) {
        let mut memory = Memory::default();
        memory.map(BASE, 2 * 1024 * 1024, Permissions::RW).unwrap();
        let backend = memory
            .get_or_init_execution_state(|| {
                Ok(Arc::new(Backend {
                    deferred,
                    ..Backend::default()
                }))
            })
            .unwrap();
        let mut registry = Registry::default();
        registry.use_fastmem();
        (memory, registry, backend)
    }
    fn storage(task: &crate::TaskMemory, at: u64) -> Arc<SharedPage> {
        let root = task.mm().hosted_root();
        let crate::anonymous::PhysicalSource::Ready(p) =
            root.reached(&task.fault(), at, Access::Read).unwrap()
        else {
            panic!("expected resident RAM")
        };
        p.bytes
    }
    #[test]
    fn guard_publication_retires_translations_only_for_replaced_backing() {
        let (mut memory, _, backend) = source();
        let mut view = memory.task_memory().unwrap();
        let hole = BASE + (4 << 20);
        let reserve = |memory: &mut Memory, address, replace| {
            memory
                .edit_anonymous_live(address, PAGE_SIZE, AnonymousEdit::Reserve { replace })
                .unwrap()
        };
        assert_eq!(view.read_u64(hole), Err(MemoryError::Unmapped(hole)));
        reserve(&mut memory, hole, false).unwrap();
        assert!(
            matches!(reserve(&mut memory, hole, false), Err(MemoryError::Overlap(a)) if a == hole)
        );
        reserve(&mut memory, hole, true).unwrap();
        assert_eq!(
            view.read_u64(hole + 8),
            Err(MemoryError::Permission {
                address: hole + 8,
                access: Access::Read
            })
        );
        assert!(view.check_translation(hole).is_ok());
        assert_eq!(view.resident(hole, PAGE_SIZE).unwrap().unwrap(), [0]);
        assert_eq!(backend.edits.load(Ordering::Relaxed), 0);
        view.write_array(BASE, 79u64.to_le_bytes()).unwrap();
        reserve(&mut memory, BASE, true).unwrap();
        assert_eq!(backend.edits.load(Ordering::Relaxed), 1);
        assert_eq!(backend.completions.load(Ordering::Relaxed), 1);
        assert_eq!(
            view.read_u64(BASE),
            Err(MemoryError::Permission {
                address: BASE,
                access: Access::Read
            })
        );
        assert_eq!(memory.mapped_bytes(), (2 << 20) - PAGE_SIZE as usize);
    }
    #[test]
    fn private_replacement_publishes_the_same_mm_without_software_descriptors() {
        let (mut memory, _, backend) = source();
        let mut view = memory.task_memory().unwrap();
        let same = view.mm().mappings.load().unwrap();
        let range = BASE + 4 * PAGE_SIZE;
        view.write_array(BASE, 77u64.to_le_bytes()).unwrap();
        let mut old = None;
        for i in 1..=40u64 {
            for edit in [
                AnonymousEdit::Map {
                    permissions: Permissions::RW,
                    replace: true,
                },
                AnonymousEdit::Protect(Permissions::R),
                AnonymousEdit::Unmap,
                AnonymousEdit::Reserve { replace: true },
                AnonymousEdit::Protect(Permissions::RW),
            ] {
                assert!(
                    matches!(
                        memory.edit_anonymous_live(range, 2 * PAGE_SIZE, edit),
                        Some(Ok(MappingProgress::Committed {
                            completion: None,
                            ..
                        }))
                    ),
                    "{edit:?}"
                );
                assert_eq!(view.read_u64(BASE), Ok(77));
                assert!(memory
                    .owner
                    .pages
                    .range(range..range + 2 * PAGE_SIZE)
                    .next()
                    .is_none());
                match edit {
                    AnonymousEdit::Map { .. } | AnonymousEdit::Protect(Permissions::RW) => {
                        assert_eq!(view.read_u64(range), Ok(0));
                        view.write_array(range, i.to_le_bytes()).unwrap();
                        old = Some(storage(&view, range));
                    }
                    AnonymousEdit::Protect(_) => {
                        assert_eq!(view.read_u64(range), Ok(i));
                        assert!(view.write_array(range, [1; 8]).is_err());
                    }
                    AnonymousEdit::Unmap | AnonymousEdit::Reserve { .. } => {
                        assert!(view.read_u64(range).is_err());
                    }
                    _ => unreachable!(),
                }
            }
        }
        // External file changes must not rebuild a purely anonymous mm
        // or hide the existing physical generation from later editors.
        backing::backing_changed();
        let next = memory.task_memory().unwrap();
        assert!(Arc::ptr_eq(&same, &next.mm().mappings.load().unwrap()));
        // Each guard fills an unmapped gap. No PTE can require withdrawal.
        assert_eq!(backend.completions.load(Ordering::Relaxed), 160);
        drop((view, next, same, old));
        memory.publish_joined().unwrap();
        let software = memory.parallel_view(&mut Registry::default()).unwrap();
        assert_eq!(software.read_u64(range), Ok(40));
        assert_eq!(software.read_u64(BASE), Ok(77));
    }

    #[test]
    fn moving_part_of_a_sparse_vma_preserves_the_old_cpu_last_write_and_charge() {
        const P: u64 = PAGE_SIZE;
        let wait = Arc::new(PageWait::default());
        let (mut memory, _, backend) = source_with_wait(Some(wait.clone()));
        let old = BASE + 2 * P;
        let new = (1u64 << 34) - P;
        let mut view = memory.task_memory().unwrap();
        for i in 0..4u64 {
            view.write_array(old - P + i * P, (i + 10).to_le_bytes())
                .unwrap();
        }
        let original = storage(&view, old);
        let resident = memory.resident_bytes();
        let source = old..old + 2 * P;
        let destination = new..new + (1 << 30);
        let progress = memory.with_remap(source.clone(), destination.clone(), true, |op| {
            op.commit(None)
        });
        let Some(Ok(MappingProgress::Committed {
            value: Ok(()),
            completion: Some(ack),
        })) = progress
        else {
            panic!("the move must own its revocation")
        };
        assert!(Arc::ptr_eq(&wait, &ack) && !ack.ready());
        assert_eq!(backend.edits.load(Ordering::Relaxed), 1);
        assert_eq!(*backend.withdrawn.lock().unwrap(), [source, destination]);
        assert_eq!(memory.resident_bytes(), resident);
        assert!(memory.owner.pages.is_empty());
        original.copy_write(0, &91u64.to_le_bytes());
        wait.finish();
        assert_eq!(view.read_u64(old), Err(MemoryError::Unmapped(old)));
        assert_eq!(view.read_u64(old + P), Err(MemoryError::Unmapped(old + P)));
        assert_eq!(view.read_u64(old - P), Ok(10));
        assert_eq!(view.read_u64(old + 2 * P), Ok(13));
        assert_eq!(view.read_u64(new), Ok(91));
        assert_eq!(view.read_u64(new + P), Ok(12));
        assert_eq!(memory.resident_bytes(), resident);
        assert_eq!(view.read_u64(new + 2 * P), Ok(0));
        assert_eq!(view.read_u64(new + (1 << 30) - P), Ok(0));
        drop((view, original));
        memory.publish_joined().unwrap();
        let software = memory.parallel_view(&mut Registry::default()).unwrap();
        assert_eq!(software.read_u64(new), Ok(91));
        assert_eq!(software.read_u64(new + P), Ok(12));
        assert_eq!(software.read_u64(old + 2 * P), Ok(13));
    }

    #[test]
    fn failed_replacement_preserves_bytes_and_executable_replacement_retires_them() {
        let (mut memory, _, backend) = source();
        let mut view = memory.task_memory().unwrap();
        view.write_array(BASE, 17u64.to_le_bytes()).unwrap();
        assert!(matches!(
            memory.edit_anonymous_live(
                BASE,
                PAGE_SIZE,
                AnonymousEdit::Map {
                    permissions: Permissions::RW,
                    replace: false
                }
            ),
            Some(Err(MemoryError::Overlap(BASE)))
        ));
        assert_eq!(view.read_u64(BASE), Ok(17));
        assert_eq!(backend.edits.load(Ordering::Relaxed), 0);
        assert!(matches!(
            memory.edit_anonymous_live(
                BASE,
                PAGE_SIZE,
                AnonymousEdit::Map {
                    permissions: Permissions::RX,
                    replace: true,
                }
            ),
            Some(Ok(MappingProgress::Committed {
                completion: None,
                ..
            }))
        ));
        view.refresh_mappings();
        assert_eq!(view.read_u64(BASE), Ok(0));
        assert_eq!(view.check(BASE, 1, Access::Execute), Ok(()));
        assert!(matches!(
            view.write_array(BASE, [17]),
            Err(MemoryError::Permission { .. })
        ));
        assert_eq!(backend.edits.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn committed_edit_can_wait_without_replaying_or_holding_the_installer() {
        let wait = Arc::new(PageWait::default());
        let (mut memory, _, backend) = source_with_wait(Some(wait.clone()));
        let mut view = memory.task_memory().unwrap();
        view.write_array(BASE, 42u64.to_le_bytes()).unwrap();
        let MappingProgress::Committed {
            completion: Some(ack),
            ..
        } = memory
            .edit_anonymous_live(BASE, PAGE_SIZE, AnonymousEdit::Discard)
            .unwrap()
            .unwrap()
        else {
            panic!("published discard must wait for its own acknowledgement")
        };
        assert!(Arc::ptr_eq(&wait, &ack) && !ack.ready());
        assert!(view.mm().admission.edit().is_ok());
        assert_eq!(view.read_u64(BASE), Ok(0));
        view.write_array(BASE, 19u64.to_le_bytes()).unwrap();
        drop(ack);
        wait.finish();
        assert_eq!(view.read_u64(BASE), Ok(19));
        assert!(matches!(
            memory.edit_anonymous_live(BASE, PAGE_SIZE, AnonymousEdit::Protect(Permissions::R)),
            Some(Ok(MappingProgress::Committed {
                completion: None,
                ..
            }))
        ));
        assert_eq!(backend.edits.load(Ordering::Relaxed), 2);
        assert_eq!(backend.completions.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn destructive_edits_reuse_the_same_index_and_view_and_revoke_cached_frames() {
        let (mut memory, _, backend) = source();
        let mut view = memory.task_memory().unwrap();
        let original = view.mm().mappings.load().unwrap();
        view.write_array(BASE, 73u64.to_le_bytes()).unwrap();
        view.write_array(BASE + PAGE_SIZE, 91u64.to_le_bytes())
            .unwrap();
        memory
            .edit_anonymous_live(BASE, PAGE_SIZE, AnonymousEdit::Protect(Permissions::R))
            .unwrap()
            .unwrap();
        assert_eq!(view.read_u64(BASE), Ok(73));
        assert!(matches!(
            view.write_array(BASE, [0; 8]),
            Err(MemoryError::Permission { .. })
        ));
        memory
            .edit_anonymous_live(BASE, PAGE_SIZE, AnonymousEdit::Discard)
            .unwrap()
            .unwrap();
        assert_eq!(view.read_u64(BASE), Ok(0));
        assert_eq!(view.read_u64(BASE + PAGE_SIZE), Ok(91));
        memory
            .edit_anonymous_live(BASE, PAGE_SIZE, AnonymousEdit::Unmap)
            .unwrap()
            .unwrap();
        assert_eq!(view.read_u64(BASE), Err(MemoryError::Unmapped(BASE)));
        let resumed = memory.task_memory().unwrap();
        assert!(Arc::ptr_eq(
            &original,
            &resumed.mm().mappings.load().unwrap()
        ));
        assert!(!memory.has_software_translations());
        assert_eq!(backend.edits.load(Ordering::Relaxed), 3);
        assert_eq!(backend.completions.load(Ordering::Relaxed), 3);
    }
    #[test]
    fn old_frame_owners_survive_until_every_access_scope_has_advanced() {
        let (mut memory, mut registry, _) = source();
        let mut a = memory.parallel_view(&mut registry).unwrap();
        a.enable_fastmem();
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
        // A short VMA is sparse even before initial admission. Use a real
        // original-mm write to exercise the explicit-page exclusion.
        memory.write_array(BASE - PAGE_SIZE, [37]).unwrap();
        assert!(memory.owner.pages.contains_key(&(BASE - PAGE_SIZE)));
        let view = memory.parallel_view(&mut registry).unwrap();
        assert!(memory
            .edit_anonymous_live(BASE - PAGE_SIZE, PAGE_SIZE, AnonymousEdit::Discard)
            .is_none());
        assert_eq!(view.read_array::<1>(BASE - PAGE_SIZE).unwrap(), [37]);
        // Force an original destructive edit while a prior generation survives.
        memory.unmap(BASE, PAGE_SIZE).unwrap();
        let next = memory.parallel_view(&mut registry).unwrap();
        assert!(!Arc::ptr_eq(&view.snapshot, &next.snapshot));
        assert!(!Arc::ptr_eq(
            view.snapshot.anonymous.index(),
            next.snapshot.anonymous.index()
        ));
        assert!(Arc::ptr_eq(&view.mm().admission, &next.mm().admission));
        let prior = view.mm().admission.try_read().unwrap();
        assert!(next.mm().admission.try_write().is_none());
        drop(prior);
        assert!(next.mm().admission.try_write().is_some());
        assert!(memory
            .edit_anonymous_live(BASE + PAGE_SIZE, PAGE_SIZE, AnonymousEdit::Unmap)
            .is_none());
        assert!(memory.check(BASE + PAGE_SIZE, 1, Access::Read).is_ok());
    }
    #[test]
    fn mapping_admission_is_shared_by_clone_vm_and_independent_after_fork() {
        let (mut memory, mut registry, _) = source();
        let mut shared = memory.share();
        let mut child = shared.try_fork().unwrap();
        let first = memory.parallel_view(&mut registry).unwrap();
        let peer = shared.parallel_view(&mut registry).unwrap();
        let separate = child.parallel_view(&mut registry).unwrap();
        let gate = &first.mm().admission;
        assert!(Arc::ptr_eq(gate, &peer.mm().admission));
        assert!(!Arc::ptr_eq(gate, &separate.mm().admission));
        let _parent = gate.try_read().unwrap();
        assert!(peer.mm().admission.try_write().is_none());
        assert!(separate.mm().admission.try_write().is_some());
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
    fn old_generation_cannot_be_hidden_by_concurrent_current_view_churn() {
        let (mut memory, mut registry, backend) = source();
        let old = memory.parallel_view(&mut registry).unwrap();
        memory.unmap(BASE, PAGE_SIZE).unwrap();
        let current = memory.parallel_view(&mut registry).unwrap();
        let snapshot = &current.snapshot;
        assert!(!Arc::ptr_eq(&old.snapshot, snapshot));
        let edit = || AnonymousEdit::Protect(Permissions::R);
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let worker = current.clone();
            scope.spawn(|| {
                let local = worker;
                barrier.wait();
                for _ in 0..8192 {
                    drop(local.clone());
                }
            });
            barrier.wait();
            for _ in 0..2048 {
                assert!(!snapshot.users.sole());
                assert!(memory
                    .edit_anonymous_live(BASE + PAGE_SIZE, PAGE_SIZE, edit())
                    .is_none());
            }
        });
        assert_eq!(backend.edits.load(Ordering::Relaxed), 0);
        // A hardware lease may outlive its task but still owns the generation.
        let pin = old.snapshot.clone();
        drop(old);
        assert!(!snapshot.users.sole());
        drop(pin);
        assert!(snapshot.users.sole());
        memory
            .edit_anonymous_live(BASE + PAGE_SIZE, PAGE_SIZE, edit())
            .unwrap()
            .unwrap();
        assert_eq!(backend.completions.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn physical_views_pin_only_the_pages_they_borrow_and_skip_software_retirement() {
        let (mut memory, _, backend) = source();
        let mut owner = memory.task_memory().unwrap();
        let mut readers: Vec<_> = (0..96).map(|_| owner.clone()).collect();
        let original = owner.mm().mappings.load().unwrap();
        assert!(!memory.has_software_translations());
        assert!(Arc::ptr_eq(&original, &owner.mm().mappings.load().unwrap()));
        for (i, reader) in readers.iter_mut().enumerate() {
            reader
                .write_array(BASE + i as u64 * PAGE_SIZE, [42])
                .unwrap();
        }
        let retained = storage(&readers[0], BASE);
        let pinned = Arc::downgrade(&retained);
        for i in 0..readers.len() {
            let at = BASE + i as u64 * PAGE_SIZE;
            memory
                .edit_anonymous_live(at, PAGE_SIZE, AnonymousEdit::Discard)
                .unwrap()
                .unwrap();
            assert!(!memory.has_software_translations());
            assert_eq!(owner.read_array::<1>(at).unwrap(), [0]);
            owner.park_mappings();
        }
        assert_eq!(backend.completions.load(Ordering::Relaxed), 96);
        assert!(pinned.upgrade().is_some());
        assert_eq!(retained.snapshot()[0], 42);
        assert_eq!(readers[0].read_array::<1>(BASE).unwrap(), [0]);
        drop(retained);
        // The 95 other live users refer to different pages. None may
        // delay the release of this frame or the next hardware admission.
        assert!(pinned.upgrade().is_none());

        assert_eq!(readers[0].read_array::<1>(BASE).unwrap(), [0]);
        drop(readers);
        assert!(Arc::ptr_eq(&original, &owner.mm().mappings.load().unwrap()));
        assert!(!memory.has_software_translations());
    }

    #[test]
    fn first_fastmem_readers_share_one_journal_and_cannot_bypass_a_writer() {
        let (mut memory, mut registry, _) = source();
        let mut producer = memory.task_memory().unwrap();
        producer.write_array(BASE, [42]).unwrap();
        drop(producer);
        memory.publish_joined().unwrap();
        // Start from a cold JIT owner. Only readers about to execute
        // acquire operand tables or instigate translation publication.
        let mut owner = memory.parallel_view(&mut registry).unwrap();
        owner.park_mappings();
        let gate = owner.mm().admission.clone();
        let writer = gate.write().unwrap();
        assert!(owner.snapshot.translations.get().is_none());
        let start = std::sync::Barrier::new(8);
        let mut readers = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..8)
                .map(|_| {
                    let start = &start;
                    let mut reader = owner.clone();
                    scope.spawn(move || {
                        start.wait();
                        reader.enable_fastmem();
                        // Hosted byte reads can sleep. Try the nonblocking
                        // install entrance while the writer still owns it.
                        let wait = reader
                            .try_with_mapping_read(|_| panic!("reader passed writer"))
                            .err()
                            .unwrap();
                        assert!(!wait.ready());
                        reader
                    })
                })
                .collect();
            workers
                .into_iter()
                .map(|worker| worker.join().unwrap())
                .collect::<Vec<_>>()
        });
        drop(writer);
        let translations = owner.snapshot.translations();
        assert_eq!(translations.mapping.software_work().0, readers.len());
        assert!(owner.snapshot.interpreter.is_none());
        for reader in &readers {
            assert_eq!(reader.read_array::<1>(BASE), Ok([42]));
        }
        let old = Arc::downgrade(&readers[0].frame(BASE, Access::Read).unwrap().bytes);
        memory
            .edit_anonymous_live(BASE, PAGE_SIZE, AnonymousEdit::Discard)
            .unwrap()
            .unwrap();
        for reader in &mut readers {
            assert!(old.upgrade().is_some());
            reader.refresh_mappings();
            assert_eq!(reader.read_array::<1>(BASE), Ok([0]));
        }
        assert!(old.upgrade().is_none());
        drop(readers);
        assert_eq!(translations.mapping.software_work().0, 0);
        assert!(!registry.shared.has_interpreter_pool());
    }

    #[test]
    fn fastmem_registers_before_reusing_rows_and_retires_on_hardware_transition() {
        let (mut memory, mut registry, _) = source();
        let owner = memory.parallel_view(&mut registry).unwrap();

        let snapshot = owner.snapshot.clone();
        for i in 1..=32 {
            let mut view = owner.clone();
            view.enable_fastmem();
            view.write_array(BASE, [i]).unwrap();
            let mut sibling = view.clone();
            assert_eq!(sibling.read_array::<1>(BASE).unwrap(), [i]);
            assert_eq!(snapshot.translations().mapping.software_work().0, 2);
            sibling.park_mappings();
            drop(sibling);
            assert_eq!(snapshot.translations().mapping.software_work().0, 1);
            memory
                .edit_anonymous_live(BASE, PAGE_SIZE, AnonymousEdit::Discard)
                .unwrap()
                .unwrap();
            assert_eq!(snapshot.translations().mapping.software_work().2, 1);

            drop(view);
            assert_eq!(snapshot.translations().mapping.software_work().0, 0);
            assert_eq!(snapshot.translations().mapping.software_work().2, 0);
            assert!(snapshot.users.sole());
            memory
                .edit_anonymous_live(BASE, PAGE_SIZE, AnonymousEdit::Protect(Permissions::R))
                .unwrap()
                .unwrap();
            let mut view = owner.clone();
            view.enable_fastmem();
            assert_eq!(view.read_array::<1>(BASE).unwrap(), [0]);
            assert!(matches!(
                view.write_array(BASE, [i]),
                Err(MemoryError::Permission { .. })
            ));

            drop(view);
            memory
                .edit_anonymous_live(BASE, PAGE_SIZE, AnonymousEdit::Protect(Permissions::RW))
                .unwrap()
                .unwrap();
        }
    }

    #[test]
    fn parked_hardware_actor_releases_the_last_access_pin() {
        let (mut memory, _, _) = source();
        let mut parked = memory.task_memory().unwrap();
        parked.write_array(BASE, [11u8; 8]).unwrap();
        let old = Arc::downgrade(&storage(&parked, BASE));
        parked.park_mappings();
        memory
            .edit_anonymous_live(BASE, PAGE_SIZE, AnonymousEdit::Discard)
            .unwrap()
            .unwrap();
        assert!(old.upgrade().is_none());
        assert_eq!(parked.read_u64(BASE), Ok(0));
        assert!(!memory.has_software_translations());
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
