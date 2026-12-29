// SPDX-License-Identifier: GPL-3.0-or-later
//! Joined snapshot construction, publication and original-mm commit.
use super::*;

pub(super) fn prepare_frame(
    space: u64,
    file_code_epoch: &Arc<AtomicU64>,
    page: &mut Page,
    base: u64,
    root_frame: usize,
    previous: Option<&Frame>,
    registry: &mut Registry,
) -> Option<Frame> {
    page.refresh_private_backing();
    let error = page.check_backing(base).err();
    let write_error = page.write_fault(base);
    let backing_version = page.backing.as_ref().map_or(0, |b| b.object.version());
    let resident_backing = page
        .backing
        .as_ref()
        .filter(|b| b.shared || (!b.private_copy && !page.permissions.write))
        .filter(|_| error.is_none())
        .and_then(|b| b.object.shared_page());
    let source = page
        .backing
        .as_ref()
        .filter(|b| !b.private_copy && error.is_none() && resident_backing.is_none())
        .and_then(|b| crate::backing::FileInput::new(&b.object, b.shared));
    let key = page
        .backing
        .as_ref()
        .filter(|b| b.shared || resident_backing.is_some())
        .and_then(|b| b.object.parallel_key());
    let previous = previous.filter(|f| {
        f.root_frame == root_frame
            && f.code_revision == page.instruction_revision
            && f.permissions == page.permissions
    });
    let same = previous.filter(|f| {
        f.data_revision.load(Ordering::Relaxed) == page.data_revision
            && f.backing_version.load(Ordering::Relaxed) == backing_version
            && f.error == error
            && f.target.error() == write_error.as_ref()
    });
    let direct_owned = page
        .backing
        .as_ref()
        .is_none_or(|b| !b.shared && b.private_copy);
    let direct = direct_owned
        || resident_backing.is_some()
        || (source.is_some()
            && page
                .backing
                .as_ref()
                .is_some_and(|b| b.shared || !page.permissions.write));
    // A resident backing already owns the canonical allocation. Retain it
    // directly so a rebuilt snapshot preserves its physical identity and a
    // retained hardware PTE can publish without faulting the source in again.
    let bytes = if let Some(shared) = resident_backing {
        registry.metrics.shared_frames += 1;
        let previous = previous.map(|f| &f.bytes);
        let matches =
            |bytes: &ConcurrentPage| bytes.mutable().is_some_and(|old| Arc::ptr_eq(old, &shared));
        let make = || {
            previous
                .filter(|bytes| matches(bytes))
                .cloned()
                .unwrap_or_else(|| {
                    Arc::new(ConcurrentPage::shared(
                        shared.clone(),
                        registry.code_epoch.clone(),
                    ))
                })
        };
        if let Some(key) = key {
            registry.shared.intern(key, matches, make).0
        } else {
            make()
        }
    } else if let Some(source) = source {
        let private = page
            .backing
            .as_ref()
            .is_some_and(|b| !b.shared && page.permissions.write);
        let source_key = page.backing.as_ref().and_then(|b| b.object.parallel_key());
        let generation = source.generation();
        let same = same.filter(|frame| {
            frame
                .bytes
                .source()
                .is_some_and(|s| s.private == private && s.generation == generation)
        });
        let make = || {
            same.map(|frame| frame.bytes.clone()).unwrap_or_else(|| {
                Arc::new(ConcurrentPage::deferred(
                    if private {
                        new_backing_identity()
                    } else {
                        source_key.map_or_else(new_backing_identity, |key| key.0)
                    },
                    page.backing
                        .as_ref()
                        .and_then(Backed::file_fault)
                        .filter(|file| file.private == private && file.generation == generation)
                        .unwrap_or_else(|| crate::backing::FileFault::new(source, private)),
                    registry.code_epoch.clone(),
                ))
            })
        };
        if let Some(key) = source_key.filter(|_| !private) {
            registry
                .shared
                .intern(
                    key,
                    |bytes| {
                        bytes
                            .source()
                            .is_some_and(|s| !s.private && s.generation == generation)
                    },
                    make,
                )
                .0
        } else {
            make()
        }
    } else if direct_owned {
        let (shared, copied) = page.physical_bytes(false, |bytes, resident_zero| {
            let slot = resident_zero
                .then(|| {
                    registry
                        .interpreter_pool()
                        .and_then(|pool| pool.slot(space, base))
                })
                .flatten();
            if bytes.is_zero() {
                Arc::new(SharedPage::new_zero(slot))
            } else {
                SharedPage::from_owned(bytes)
            }
        });
        registry.metrics.cow_detach_bytes += copied;
        registry.metrics.shared_frames += 1;
        if let Some(previous) = previous.filter(|f| {
            // A fork wrapper still identifies and pins the read-only source.
            f.target.fork().is_none()
                && f.direct
                && f.bytes
                    .mutable()
                    .is_some_and(|old| Arc::ptr_eq(old, &shared))
        }) {
            previous.bytes.clone()
        } else {
            Arc::new(ConcurrentPage::shared(shared, registry.code_epoch.clone()))
        }
    } else if let Some(frame) = same {
        frame.bytes.clone()
    } else if error.is_some() {
        Arc::new(ConcurrentPage::new(
            [0; PAGE_SIZE as usize],
            true,
            true,
            registry.code_epoch.clone(),
            None,
        ))
    } else {
        let mut data = [0; PAGE_SIZE as usize];
        // A live EOF/backing error rejects every access before byte transport.
        // Do not allocate/copy placeholder RAM for an oversized ELF mmap tail.
        let zero = error.is_some() || (page.backing.is_none() && page.bytes.is_zero());
        if error.is_none() && !zero {
            registry.metrics.source_page_reads += 1;
            registry.metrics.copied_publish_bytes += PAGE_SIZE;
            page.read_bytes(0, &mut data).ok()?;
        }
        if let Some(key) = key {
            let (bytes, inserted) = registry.shared.intern(
                key,
                |_| true,
                || {
                    Arc::new(ConcurrentPage::new(
                        data,
                        false,
                        false,
                        registry.code_epoch.clone(),
                        None,
                    ))
                },
            );
            if !inserted {
                bytes.refresh(&data).ok()?;
            }
            bytes
        } else if let Some(frame) = previous.filter(|f| f.bytes.constant.is_none()) {
            frame.bytes.refresh(&data).ok()?;
            frame.bytes.clone()
        } else {
            Arc::new(ConcurrentPage::new(
                data,
                zero,
                !page.permissions.write || error.is_some(),
                registry.code_epoch.clone(),
                if page.backing.is_none() {
                    registry
                        .interpreter_pool()
                        .and_then(|pool| pool.slot(space, base))
                } else {
                    None
                },
            ))
        }
    };
    if let Some(backing) = page.backing.as_mut().filter(|b| !b.private_copy) {
        // A byte-only provider does not promise that its callbacks can
        // run on an interpreter worker. Keep the original joined import
        // boundary for software. Hardware without a projection resolves
        // only the page that actually faulted.
        if let Some(file) = bytes.source().filter(|file| {
            matches!(file.source, crate::backing::FileInput::Private(_)) && file.get().is_none()
        }) {
            registry.metrics.source_page_reads += 1;
            registry.metrics.copied_publish_bytes += PAGE_SIZE;
            file.load().ok()?;
        }
        backing.bind_file_fault(bytes.source().cloned());
    }
    if page.permissions.execute {
        if let Some(backing) = page
            .backing
            .as_ref()
            .filter(|backing| !backing.private_copy)
        {
            backing.object.watch_instruction_epoch(file_code_epoch);
        }
        bytes.observe_code();
    }

    let private_unique = direct_owned
        && Arc::strong_count(&page.bytes) == 1
        && bytes
            .mutable()
            .is_some_and(|bytes| Arc::strong_count(bytes) == 2);
    let target = if let Some(error) = write_error {
        WriteTarget::Denied(error)
    } else if let Some(backing) = page.backing.as_ref().filter(|b| b.shared) {
        WriteTarget::Shared(Arc::downgrade(&backing.object))
    } else {
        WriteTarget::Private
    };
    Some(Frame {
        #[cfg(feature = "native-code")]
        lazy_cpu: trames_shared::Published::new(),
        base,
        root_frame,
        has_backing: page.backing.is_some(),
        backed: page
            .backing
            .as_ref()
            .is_some_and(|backing| backing.object.charge_reads()),
        permissions: page.permissions,
        code_revision: page.instruction_revision,
        data_revision: AtomicU64::new(page.data_revision),
        backing_version: AtomicU64::new(backing_version),
        backing_domain: page.parallel_domain(),
        native_retryable: core::sync::atomic::AtomicBool::new(page.native_retryable()),
        native_one_shot: core::sync::atomic::AtomicBool::new(page.native_one_shot()),
        proc_anonymous: core::sync::atomic::AtomicBool::new(page.proc_anonymous()),
        native_live_private: core::sync::atomic::AtomicBool::new(
            page.backing
                .as_ref()
                .is_some_and(|b| !b.shared && !b.private_copy && !direct),
        ),
        error,
        target,
        charge: page.charge.clone(),
        private_access: if private_unique {
            PrivateMode::Exclusive as u8
                | if !page.permissions.write {
                    PrivateMode::ReadOnly as u8
                } else {
                    0
                }
        } else {
            0
        },
        bytes,
        direct,
        dynamic_code: page.permissions.execute
            && (page.permissions.write
                || page
                    .backing
                    .as_ref()
                    .is_some_and(|b| b.shared || !b.private_copy)),
    })
}

impl Memory {
    /// A layout checkpoint must account for retained Views from every mapping
    /// generation, not just the scheduler's current job list.
    /// Reborrow this frozen generation after the caller has quiesced every
    /// private execution actor. Guarded external borrows may remain. This does
    /// not rebuild mappings, change permissions or extend a private epoch.
    pub fn current_parallel_view(&self) -> Option<View> {
        if let Some(memory) = self.owner.shared() {
            return memory.borrow().current_parallel_view();
        }
        if self.mapping_cleanup_pending()
            || self
                .owner
                .mm
                .writes
                .load()
                .is_some_and(|j| j.retry_required())
        {
            return None;
        }
        let cache = self.owner.software_cache.as_ref()?;
        if self.owner.mm.layout_publication.load().is_none()
            && self
                .owner
                .layout_index
                .as_ref()
                .is_some_and(|index| !index.is_empty())
        {
            return None;
        }
        Some(View::new(
            &self.owner.mm,
            cache.snapshot.clone(),
            self.owner.mm.layout_publication.load(),
        ))
    }
    /// Park a byte operation performed by the owner of a stopped mm. An
    /// ordinary actor can wait for the next checkpoint, but the current
    /// checkpoint cannot wait on a request only it can service. Subscribe
    /// before checking the last external borrower and never keep the view
    /// across a retry. The caller must have dropped its view and stopped
    /// private execution before entering this path.
    #[inline]
    pub(crate) fn note_parallel_write(&mut self, frame: usize) {
        if self.owner.software_cache.is_some() {
            let page = self.owner.frames[frame].as_mut().expect("written page");
            if !page.translation_dirty {
                page.data_revision = page.data_revision.wrapping_add(1);
                page.translation_dirty = true;
                self.owner.translation_dirty.push(frame);
            }
        }
    }
    pub(crate) fn prepare_shared_storage(
        &mut self,
        base: u64,
        frame: usize,
        registry: &mut Registry,
    ) {
        // prepare_frame already handles hardware canonical ownership and true
        // fork detachment. A temporary software MMU slot here would be copied
        // into hardware RAM and its protected CPU alias immediately retired.
        if registry.fastmem {
            return;
        }
        let page = self.owner.frames[frame].as_ref().expect("mapped frame");
        // Untouched anonymous zeros need neither RAM nor a physical VA owner.
        // Publishing them into mapped storage would retain whole windows over
        // fork even though no guest store has ever charged these bytes. The
        // existing SharedPage::zero path allocates only on its first write.
        if page.backing.is_some() || !page.charge.resident() {
            return;
        }
        let forked = Arc::strong_count(&page.bytes) > 1;
        let zero = page.bytes.is_zero();
        let copy = !zero
            && ((forked && page.permissions.write) || matches!(&*page.bytes, PageBytes::Heap(_)));
        if zero || copy {
            // Keep eligible hardware aliases over the same source physical slot.
            // A true fork detaches a writable COW page once, into mapped RAM;
            // worker Arc owners alone never trigger that copy.
            let data = copy.then(|| page.bytes.snapshot());
            if let Some(mut bytes) = self.owner.mmu.as_ref().and_then(|mmu| mmu.page(base)) {
                if let Some(data) = data {
                    Arc::get_mut(&mut bytes)
                        .expect("fresh page owner")
                        .with_write(0, PAGE_SIZE as usize, |out| out.copy_from_slice(&data));
                    if forked {
                        registry.metrics.cow_detach_bytes += PAGE_SIZE;
                    }
                }
                self.owner.frames[frame].as_mut().unwrap().bytes = bytes;
            }
        }
    }
    /// Shared futexes identify the backing page, including aliases at different
    /// virtual addresses and after fork. Private/anonymous addresses use mm+VA.
    pub fn parallel_view(&mut self, registry: &mut Registry) -> Option<View> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().parallel_view(registry);
        }
        let view = self.prepare_view(registry)?;
        if registry.fastmem {
            // A later fault can move a SharedPage from a software window to
            // hardware RAM without changing the guest mapping. Retire the
            // coordinator's cached CPU addresses before exposing the View,
            // just as on hardware handoff. PageBytes retains the actual RAM.
            self.owner.mmu = None;
        }
        self.owner
            .frames
            .expose(view.snapshot.anonymous.index().slots.as_ref());
        Some(view)
    }
    fn prepare_view(&mut self, registry: &mut Registry) -> Option<View> {
        if !self.reap_mapping_cleanup().ok()? {
            return None;
        }
        // Never refresh or replace a projection over failed writes. A
        // projection cannot report the provider error to its caller. Leave
        // those effects with the original mm for an explicit joined retry.
        if self.owner.mm.file_writes.pending()
            || self.owner.mm.writes.load().is_some_and(|j| {
                j.retry_required()
                    || (j.pending() && self.owner.software_cache.is_none() && !self.has_accessors())
            })
        {
            return None;
        }
        // Standalone View users may have no session read waker. A joined
        // retry services their pending descriptors through the same path.
        if !self.has_accessors() {
            self.service_faults();
        }
        // Acquire before any provider read or metadata refresh. A failed
        // admission retains the original mm and lets its caller park on the
        // original backing; no page access is used to probe a native mutation.
        let publication = self.prepare_parallel_layouts()?;
        // The software executor consumes the same explicit edit log for
        // its own frames. Relinquish the hardware registrations before
        // consuming edits, including removals that have no surviving slot.
        if self.owner.providers.registered() {
            if self.has_accessors() {
                return None;
            }
            self.retire_hardware_providers();
        }
        // Interpreter and JIT writes require a stable software frame.
        // All hardware COW decisions belong to the original mm fault.
        if self.owner.fork_epoch.get() != 0
            && self
                .owner
                .software_cache
                .as_ref()
                .is_none_or(|cache| cache.source_fork_epoch != self.owner.fork_epoch.get())
        {
            self.project_fork_shares();
        }
        if !self.has_accessors() && self.mapping_retirements_pending() {
            self.reclaim_unused();
        }
        // A resumed runtime can construct a new coordinator registry. Cached
        // shared pages must join that registry's alias/code domain, not silently
        // retain an earlier one while fork peers allocate duplicate snapshots.
        if self.owner.software_cache.as_ref().is_some_and(|c| {
            c.snapshot.fastmem() != registry.fastmem
                || c.snapshot.va_limit != self.va_limit()
                || !Arc::ptr_eq(c.snapshot.anonymous.code_epoch(), &registry.code_epoch)
                || c.source_fork_epoch != self.owner.fork_epoch.get()
        }) {
            self.owner.software_cache = None;
        }
        let backing_revision = self.backing_epoch();
        if let Some(c) = &self.owner.software_cache {
            if c.source_revision == self.owner.revision
                && c.source_backing_revision == backing_revision
                && !self.owner.edits.sparse
            {
                registry.metrics.cache_hits += 1;
                return Some(View::new(&self.owner.mm, c.snapshot.clone(), publication));
            }
        }
        // Data-only coordinator writes reuse the immutable mapping table and
        // refresh just dirty frames. No Arc/map rebuild or full page-table walk
        // for each libc call. Executable/mapping/EOF changes take the slow path.
        if self.owner.software_cache.as_ref().is_some_and(|c| {
            c.snapshot.code_revision == self.owner.code_revision
                && c.source_backing_revision == backing_revision
                && c.snapshot.code_identity == self.owner.code_identity
                && self.owner.edits.explicit.is_empty()
                && !self.owner.edits.sparse
                && self.owner.translation_dirty.iter().all(|&index| {
                    let frame = c.snapshot.frames.get(index).expect("dirty frame");
                    !frame.direct
                        || direct_matches(self.owner.frames[index].as_ref().unwrap(), frame)
                })
        }) {
            registry.metrics.dirty_refreshes += 1;
            let mut cache = self.owner.software_cache.take().expect("checked cache");
            let dirty = core::mem::take(&mut self.owner.translation_dirty);
            for &index in &dirty {
                self.owner.frames[index]
                    .as_mut()
                    .expect("same mapped frame")
                    .translation_dirty = false;
            }
            for index in dirty {
                let page = self.owner.frames[index]
                    .as_mut()
                    .expect("same mapped frame");
                let frame = cache.snapshot.frames.get(index).expect("same mapped frame");
                if !frame.direct {
                    let mut data = [0; PAGE_SIZE as usize];
                    registry.metrics.source_page_reads += 1;
                    registry.metrics.copied_publish_bytes += PAGE_SIZE;
                    page.read_bytes(0, &mut data).ok()?;
                    frame.bytes.refresh(&data).ok()?;
                }
                frame.refresh_content_metadata(page);
            }
            cache.source_revision = self.owner.revision;
            let view = View::new(&self.owner.mm, cache.snapshot.clone(), publication);
            self.owner.software_cache = Some(cache);
            return Some(view);
        }
        if self
            .owner
            .mm
            .writes
            .load()
            .is_some_and(|j| j.pending() && j.word_count() < self.owner.frames.len().div_ceil(64))
        {
            // Never retire a live writer's slot bitmap to admit a larger mapping.
            return None;
        }
        if self.owner.software_cache.as_ref().is_some_and(|cache| {
            Arc::strong_count(&cache.snapshot) == 1
                && Arc::strong_count(&cache.snapshot.dirty_pages) == 2
        }) {
            let view = self.update_parallel_snapshot(registry, backing_revision, publication);
            if view.is_none() {
                // The failed provider may have consumed the staged slot set.
                // No later standalone install may accept the previous root.
                self.reset_active_mappings(self.owner.mm.hardware_ranges_enabled());
            }
            return view;
        }
        // Unknown mutable backings retain the existing serial path.
        if self.owner.frames.iter().flatten().any(|p| {
            p.backing
                .as_ref()
                .is_some_and(|b| b.object.parallel_key().is_none())
        }) {
            return None;
        }
        registry.shared.prune();
        if let Some(pool) = registry.interpreter_pool() {
            pool.prune();
        }
        registry.metrics.full_rebuilds += 1;
        registry.metrics.full_rebuild_pages += self.owner.pages.len() as u64;
        if let Some(cache) = &self.owner.software_cache {
            registry.metrics.backing_invalidations +=
                u64::from(cache.source_backing_revision != backing_revision);
            registry.metrics.code_invalidations +=
                u64::from(cache.snapshot.code_revision != self.owner.code_revision);
        }
        // A complete admission may replace provider or slot identities.
        // Revoke previous grants even if a later admission fails.
        if registry.fastmem || self.owner.mm.tracking_mappings() {
            let enabled = self.owner.mm.account.native_allowed();
            // A retained reader pins the original slots. Refreshing only
            // its translation cache must not invalidate an outstanding
            // store to the very same page and journal. Mapping edits,
            // lost storage and journal replacement revoke as usual.
            let retained = self.has_accessors()
                && self.owner.software_cache.is_some()
                && self.owner.edits.explicit.is_empty()
                && !self.owner.edits.sparse
                && self.owner.mm.writes.with(|j| {
                    j.as_ref()
                        .is_some_and(|j| j.word_count() >= self.owner.frames.len().div_ceil(64))
                });
            Mm::reset_root(&mut self.owner.mm, enabled, retained);
        }
        let old = self.owner.software_cache.take();
        let mut frames = crate::slots::Sparse::new();
        let source = self.owner.pages.clone();
        let mut backings = snapshot::BackingIndex::default();
        for (&base, &root_frame) in &source {
            self.prepare_shared_storage(base, root_frame, registry);
            let original = &mut *self.owner;
            let page = original.frames[root_frame].as_mut().expect("mapped frame");
            let previous = old.as_ref().and_then(|c| c.snapshot.explicit(base));
            let frame = prepare_frame(
                original.code_identity,
                &original.mm.file_code_epoch,
                page,
                base,
                root_frame,
                previous,
                registry,
            )?;
            if let Some(backing) = &page.backing {
                backings.insert(
                    base,
                    frame.backing_domain,
                    backing,
                    frame.bytes.identity,
                    shared_futex_page_key(page),
                );
            }
            frames.insert(root_frame, frame).ok()?;
        }
        let dynamic_code_pages = frames.iter().filter(|frame| frame.dynamic_code).count();
        let anonymous = anonymous::Anonymous::freeze(self, registry.code_epoch.clone());
        let anonymous_executable = self.owner.anonymous.executable();
        let mut snapshot = Snapshot {
            va_limit: self.va_limit(),
            translations: Default::default(),
            interpreter: registry
                .interpreter_pool()
                .map(|pool| operands::Interpreter::new(pool, self.owner.code_identity)),
            anonymous,
            dynamic_code: dynamic_code_pages != 0 || anonymous_executable,
            dynamic_code_pages,
            external_code: self.owner.has_external_code,
            backings,
            backing_revision,
            code_identity: self.owner.code_identity,
            code_revision: self.owner.code_revision,
            #[cfg(feature = "native-code")]
            executable_revision: self.owner.executable_revision,
            dirty_pages: self.write_set()?,
            frames,
            users: Generation::new(self.owner.task_users.get_or_init(Default::default)),
        };
        snapshot.refresh_mmu_all();
        let snapshot = Arc::new(snapshot);
        self.owner.software_cache = Some(SnapshotCache {
            snapshot: snapshot.clone(),
            source_revision: self.owner.revision,
            source_fork_epoch: self.owner.fork_epoch.get(),
            source_backing_revision: backing_revision,
        });
        // The child's first table is now accounted by the physical heap.
        self.owner.fork_view = None;
        self.owner.edits.explicit.clear();
        self.owner.edits.sparse = false;
        self.owner.edits.ranges.clear();
        let original = &mut *self.owner;
        for index in original.translation_dirty.drain(..) {
            if let Some(page) = original.frames[index].as_mut() {
                page.translation_dirty = false;
            }
        }
        Some(View::new(&original.mm, snapshot, publication))
    }
    /// This mm's joined CPUs publish dirty metadata and persistence/code hooks.
    /// Isolated providers may retain live other-mm users of canonical storage.
    /// Resident
    /// source pages already contain the writes; only legacy/custom backings copy
    /// dirty fragments through the provider's write method.
    pub(crate) fn observe_page_write(&mut self, root: usize, split: bool) {
        let original = &mut *self.owner;
        let Some(frame) = original
            .software_cache
            .as_ref()
            .and_then(|c| c.snapshot.frames.get(root))
        else {
            return;
        };
        let page = original.frames[root].as_ref().unwrap();
        if split
            || page.instruction_revision != frame.code_revision
            || (!frame.direct
                && page
                    .backing
                    .as_ref()
                    .is_some_and(|b| !b.shared && b.private_copy))
        {
            original.edits.explicit.insert(frame.base);
        }
        frame.refresh_content_metadata(page);
    }
    pub(crate) fn observe_join(&mut self) {
        let original = &mut *self.owner;
        if let Some(cache) = &mut original.software_cache {
            // Preserve the backing epoch so a peer still invalidates stale
            // private file translations. Layout/code edits require a refresh.
            cache.source_revision = if cache.snapshot.code_revision != original.code_revision
                || !original.edits.explicit.is_empty()
                || original.edits.sparse
                || !original.translation_dirty.is_empty()
            {
                original.revision.wrapping_sub(1)
            } else {
                original.revision
            };
        }
    }
}
