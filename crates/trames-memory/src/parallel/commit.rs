// SPDX-License-Identifier: GPL-3.0-or-later
//! Joined snapshot construction, publication and original-mm commit.
use super::*;

pub(super) fn prepare_frame(
    space: u64,
    page: &mut Page,
    base: u64,
    root_frame: usize,
    previous: Option<&Frame>,
    can_refault: bool,
    registry: &mut Registry,
) -> Option<Frame> {
    page.refresh_private_backing();
    let error = page.check_backing(base).err();
    let write_error = page.write_fault(base);
    let backing_version = page.backing.as_ref().map_or(0, |b| b.object.version());
    let source = page
        .backing
        .as_ref()
        .filter(|backing| !backing.private_copy && error.is_none())
        .and_then(|backing| backing.object.page_source());
    let resident_backing = page
        .backing
        .as_ref()
        .filter(|b| b.shared || (!b.private_copy && !page.permissions.write))
        .filter(|_| error.is_none())
        .and_then(|b| b.object.shared_page());
    let hardware_shared_export = page.backing.as_ref().is_none_or(|b| !b.shared)
        || resident_backing.is_some()
        || source.is_some();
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
            && f.write_error == write_error
    });
    let direct_owned = page
        .backing
        .as_ref()
        .is_none_or(|b| !b.shared && b.private_copy);
    // A new, joined hardware cohort can keep the fork snapshot until
    // a real write. External pins and retained writers already received
    // isolated child storage in try_fork_for. Do not infer COW merely from
    // an extra descriptor reference or an unfaulted zero.
    let fork_cow = can_refault
        && direct_owned
        && page.permissions.write
        && Arc::strong_count(&page.bytes) > 1
        && page.charge.resident()
        && page.charge.fork_pending();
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
            frame.bytes.source.is_some() && frame.bytes.source_generation == generation
        });
        let make = || {
            same.map(|frame| frame.bytes.clone()).unwrap_or_else(|| {
                Arc::new(ConcurrentPage::deferred(
                    if private {
                        new_backing_identity()
                    } else {
                        source_key.map_or_else(new_backing_identity, |key| key.0)
                    },
                    source,
                    private,
                    registry.code_epoch.clone(),
                ))
            })
        };
        if let Some(key) = source_key.filter(|_| !private) {
            registry
                .shared
                .intern(
                    key,
                    |bytes| bytes.source.is_some() && bytes.source_generation == generation,
                    make,
                )
                .0
        } else {
            make()
        }
    } else if fork_cow && page.bytes.shared().is_none() {
        // Heap and mapped storage have no concurrent writers. Retaining
        // the exact PageBytes also forces any original-mm mutation to COW.
        registry.metrics.shared_frames += 1;
        Arc::new(ConcurrentPage::from_storage(
            Some(page.bytes.clone()),
            None,
            registry.code_epoch.clone(),
        ))
    } else if direct_owned {
        let shared = if page.bytes.shared().is_some()
            && (fork_cow || Arc::strong_count(&page.bytes) == 1 || !page.permissions.write)
        {
            page.bytes.shared().unwrap().clone()
        } else {
            let old = core::mem::replace(&mut page.bytes, Arc::new(PageBytes::Zero));
            let owned = Arc::try_unwrap(old).unwrap_or_else(|old| {
                if !page.charge.resident() {
                    return PageBytes::Zero;
                }
                if !old.is_zero() {
                    registry.metrics.cow_detach_bytes += PAGE_SIZE;
                }
                (*old).clone()
            });
            let slot = (owned.is_zero() && page.charge.resident())
                .then(|| {
                    if registry.hardware {
                        None
                    } else {
                        registry.mmu.slot(space, base)
                    }
                })
                .flatten();
            let shared = SharedPage::from_owned(owned, slot);
            page.bytes = Arc::new(PageBytes::Concurrent(shared.clone()));
            shared
        };
        registry.metrics.shared_frames += 1;
        if fork_cow {
            Arc::new(ConcurrentPage::forked(shared, registry.code_epoch.clone()))
        } else if let Some(previous) = previous.filter(|f| {
            // A fork wrapper still identifies and pins the read-only source.
            f.fork_source.is_none()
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
                    if registry.hardware {
                        None
                    } else {
                        registry.mmu.slot(space, base)
                    }
                } else {
                    None
                },
            ))
        }
    };
    if page.permissions.execute {
        if let Some(backing) = page
            .backing
            .as_ref()
            .filter(|backing| !backing.private_copy)
        {
            backing.object.watch_instruction_epoch(&registry.code_epoch);
        }
        bytes.executable.store(true, Ordering::Relaxed);
    }

    let private_unique = direct_owned
        && Arc::strong_count(&page.bytes) == 1
        && bytes
            .mutable()
            .is_some_and(|bytes| Arc::strong_count(bytes) == 2);
    let hardware_write_epoch = (!page.permissions.execute && direct)
        .then(|| page.backing.as_ref()?.object.hardware_write_epoch())
        .flatten();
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
        write_error,
        fork_source: fork_cow.then(|| Arc::downgrade(&page.bytes)),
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
        hardware_shared_export,
        // Hardware executes private code from these same canonical bytes.
        // Guest IC/DC maintenance handles guest stores; actual host writes
        // publish their range at the producer. Executability alone must not
        // invent a write and rebuild code metadata after every joined epoch.
        hardware_track_writes: hardware_write_epoch.is_none()
            && (!direct || page.backing.as_ref().is_some_and(|b| b.shared)),
        hardware_writer_versions: direct
            && !page.permissions.execute
            && hardware_write_epoch.is_none()
            && page
                .backing
                .as_ref()
                .is_some_and(|b| b.shared && b.object.hardware_writer_versions()),
        hardware_write_epoch,
        dynamic_code: page.permissions.execute
            && (page.permissions.write
                || page
                    .backing
                    .as_ref()
                    .is_some_and(|b| b.shared || !b.private_copy)),
    })
}

impl Memory {
    /// Re-enter through the original mapping journal. The first writer
    /// already paid for its physical owner. A changed mapping or a newer
    /// fork must retry against the new generation instead.
    pub(crate) fn activate_fork_write(&mut self, base: u64, identity: u64) {
        let Some(snapshot) = self.parallel_cache.as_ref().map(|c| &c.snapshot) else {
            return;
        };
        let Some(&slot) = snapshot.pages.get(&base) else {
            return;
        };
        let old = &snapshot.frames[slot];
        if old.fork_source.is_none() || old.bytes.identity != identity || !old.charge.write_ready()
        {
            return;
        }
        let Some(&index) = self.pages.get(&base) else {
            return;
        };
        let page = self.frames[index].as_ref().unwrap();
        if !Arc::ptr_eq(&page.charge, &old.charge) || !page.permissions.write {
            return;
        }
        // Frozen readers keep the old storage until they all leave. The
        // next prepare_frame can take sole ownership or detach one page.
        if self.parallel_mappings.insert(base) {
            self.invalidate_translations();
            self.revision = self.revision.wrapping_add(1);
        }
    }

    /// Workers journal mapped writes before the next original-mm commit. Aliases
    /// of the same file page share the physical frame's dirty fragments.
    pub(crate) fn worker_dirty_backing(&self, base: u64) -> Option<bool> {
        let snapshot = &self.parallel_cache.as_ref()?.snapshot;
        let frame = &snapshot.frames[*snapshot.pages.get(&base)?];

        (frame.bytes.dirty.load(Ordering::Relaxed) != 0
            || snapshot.dirty_pages.armed(frame.root_frame)
            || frame
                .bytes
                .mutable()
                .and_then(|page| page.hardware_writers.get())
                .is_some_and(|writers| writers.pending()))
        .then_some(frame.bytes.private_source)
    }
}

impl Memory {
    /// A layout checkpoint must account for retained Views from every mapping
    /// generation, not just the scheduler's current job list.
    /// Reborrow this frozen generation after the caller has quiesced every
    /// private execution actor. Guarded external borrows may remain. This does
    /// not rebuild mappings, change permissions or extend a private epoch.
    pub fn current_parallel_view(&self) -> Option<View> {
        if let Some(memory) = &self.shared {
            return memory.borrow().current_parallel_view();
        }
        if self.mapping_cleanup_pending() {
            return None;
        }
        let cache = self.parallel_cache.as_ref()?;
        if self.layout_publication.is_none() && cache.snapshot.backings.has_layouts() {
            return None;
        }
        Some(View::new(
            cache.snapshot.clone(),
            self.layout_publication.clone(),
            self.vma_policy.nodes.clone(),
        ))
    }
    /// Park a byte operation performed by the owner of a stopped mm. An
    /// ordinary actor can wait for the next checkpoint, but the current
    /// checkpoint cannot wait on a request only it can service. Subscribe
    /// before checking the last external borrower and never keep the view
    /// across a retry. The caller must have dropped its view and stopped
    /// private execution before entering this path.
    pub fn subscribe_joined_fault(
        &mut self,
        registry: &mut Registry,
        wait: &PageWait,
        signal: &Arc<trames_shared::IoSignal>,
    ) -> Result<Vec<trames_shared::IoSubscription>, MemoryError> {
        let mut subscriptions = wait.subscribe(signal);
        if wait.mapping_request() && !wait.ready() {
            let idle = self.subscribe_parallel_idle(signal);
            if self.parallel_views_quiescent() {
                drop(idle);
                self.commit_parallel()?;
                // Publication drains local demands before layout admission.
                // A blocked layout will be acquired by the normal view retry.
                drop(self.parallel_view(registry));
            } else {
                subscriptions.push(idle);
            }
        }
        if wait.ready() {
            signal.notify();
        }
        Ok(subscriptions)
    }

    /// Subscribe before checking quiescence. This covers external retained
    /// generations as well as jobs in the current execution queue.
    pub fn subscribe_parallel_idle(
        &self,
        signal: &Arc<trames_shared::IoSignal>,
    ) -> trames_shared::IoSubscription {
        if let Some(memory) = &self.shared {
            return memory.borrow().subscribe_parallel_idle(signal);
        }
        self.parallel_users
            .idle
            .get_or_publish(Default::default)
            .subscribe(signal)
    }
    pub fn parallel_views_quiescent(&self) -> bool {
        self.shared.as_ref().map_or_else(
            || !self.has_parallel_users(),
            |memory| memory.borrow().parallel_views_quiescent(),
        )
    }
    #[inline]
    pub(crate) fn note_parallel_write(&mut self, frame: usize) {
        if self.parallel_cache.is_some() {
            let page = self.frames[frame].as_mut().expect("written page");
            if !page.parallel_dirty {
                page.data_revision = page.data_revision.wrapping_add(1);
                page.parallel_dirty = true;
                self.parallel_dirty.push(frame);
            }
        }
    }
    pub(crate) fn has_parallel_users(&self) -> bool {
        self.parallel_users.count.load(Ordering::Acquire) != 0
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
        if registry.hardware {
            return;
        }
        let page = self.frames[frame].as_ref().expect("mapped frame");
        // Untouched anonymous zeros need neither RAM nor a physical VA owner.
        // Publishing them into mapped storage would retain whole windows over
        // fork even though no guest store has ever charged these bytes. The
        // existing SharedPage::zero path allocates only on its first write.
        if page.backing.is_some() || !page.charge.resident() {
            return;
        }
        let forked = Arc::strong_count(&page.bytes) > 1;
        let zero = page.bytes.is_zero() || (!page.charge.resident() && forked);
        let copy = !zero
            && ((forked && page.permissions.write) || matches!(&*page.bytes, PageBytes::Heap(_)));
        if zero || copy {
            // Keep eligible hardware aliases over the same source physical slot.
            // A true fork detaches a writable COW page once, into mapped RAM;
            // worker Arc owners alone never trigger that copy.
            let data = copy.then(|| page.bytes.snapshot());
            if let Some(mut bytes) = self.mmu.page(base) {
                if let Some(data) = data {
                    Arc::get_mut(&mut bytes)
                        .expect("fresh page owner")
                        .with_write(0, PAGE_SIZE as usize, |out| out.copy_from_slice(&data));
                    if forked {
                        registry.metrics.cow_detach_bytes += PAGE_SIZE;
                    }
                }
                self.frames[frame].as_mut().unwrap().bytes = bytes;
            }
        }
    }
    /// Shared futexes identify the backing page, including aliases at different
    /// virtual addresses and after fork. Private/anonymous addresses use mm+VA.
    pub fn shared_futex_key(&self, address: u64) -> Result<Option<(u64, u64, u64)>, MemoryError> {
        let address = address & 0x00ffffffffffffff;
        if let Some(shared) = &self.shared {
            return shared.borrow().shared_futex_key(address);
        }
        let page = self.page_for_access(address, 4, Access::Read)?;
        Ok(shared_futex_page_key(page)
            .map(|(identity, offset)| (identity, offset, address % PAGE_SIZE)))
    }
    /// Freeze mapping metadata while retaining coherent shared bytes. The host
    /// must join every view user before kernel operations or backing commit.
    pub fn parallel_view(&mut self, registry: &mut Registry) -> Option<View> {
        if let Some(shared) = &self.shared {
            return shared.borrow_mut().parallel_view(registry);
        }
        if !self.reap_mapping_cleanup().ok()? {
            return None;
        }
        // Standalone View users may have no session read waker. A joined
        // retry services their pending descriptors through the same path.
        if !self.has_parallel_users() {
            let report = self
                .report_cache
                .borrow()
                .as_ref()
                .filter(|(_, r, _)| r.has_demands())
                .map(|(_, report, _)| report.clone());
            if let Some(report) = report {
                report.finish_demands(Some(self));
            }
        }
        // Acquire before any provider read or metadata refresh. A failed
        // admission retains the original mm and lets its caller park on the
        // original backing; no page access is used to probe a native mutation.
        let publication = self.prepare_parallel_layouts()?;
        if self
            .parallel_cache
            .as_ref()
            .map_or(self.fork_epoch.get() != 0, |cache| {
                cache.source_fork_epoch != self.fork_epoch.get()
            })
        {
            self.adopt_anonymous();
        }
        if !self.has_parallel_users()
            && (!self.anonymous_retired.is_empty()
                || self.has_backings
                    && self.private_invalidation_revision
                        != backing::private_invalidation_revision())
        {
            self.reclaim_unused();
        }
        // A resumed runtime can construct a new coordinator registry. Cached
        // shared pages must join that registry's alias/code domain, not silently
        // retain an earlier one while fork peers allocate duplicate snapshots.
        if self.parallel_cache.as_ref().is_some_and(|c| {
            c.snapshot.hardware != registry.hardware
                || c.snapshot.hardware_cow != registry.hardware_cow
                || c.snapshot.va_limit != self.va_limit()
                || !Arc::ptr_eq(&c.snapshot.code_epoch, &registry.code_epoch)
                || c.source_fork_epoch != self.fork_epoch.get()
        }) {
            self.parallel_cache = None;
        }
        let backing_revision = self.backing_epoch();
        if let Some(c) = &self.parallel_cache {
            if c.source_revision == self.revision
                && c.source_backing_revision == backing_revision
                && !self.parallel_anonymous_dirty
            {
                registry.metrics.cache_hits += 1;
                return Some(View::new(
                    c.snapshot.clone(),
                    publication,
                    self.vma_policy.nodes.clone(),
                ));
            }
        }
        // Data-only coordinator writes reuse the immutable mapping table and
        // refresh just dirty frames. No Arc/map rebuild or full page-table walk
        // for each libc call. Executable/mapping/EOF changes take the slow path.
        if self.parallel_cache.as_ref().is_some_and(|c| {
            c.snapshot.code_revision == self.code_revision
                && c.source_backing_revision == backing_revision
                && c.snapshot.identity == self.identity
                && self.parallel_mappings.is_empty()
                && self.reservation_changes.is_empty()
                && !self.parallel_anonymous_dirty
                && self.parallel_dirty.iter().all(|&index| {
                    let frame =
                        &c.snapshot.frames[c.snapshot.positions[index].expect("dirty frame")];
                    !frame.direct || direct_matches(self.frames[index].as_ref().unwrap(), frame)
                })
        }) {
            registry.metrics.dirty_refreshes += 1;
            let mut cache = self.parallel_cache.take().expect("checked cache");
            let dirty = core::mem::take(&mut self.parallel_dirty);
            for &index in &dirty {
                self.frames[index]
                    .as_mut()
                    .expect("same mapped frame")
                    .parallel_dirty = false;
            }
            for index in dirty {
                let page = self.frames[index].as_mut().expect("same mapped frame");
                let frame = &cache.snapshot.frames
                    [cache.snapshot.positions[index].expect("same mapped frame")];
                if !frame.direct {
                    let mut data = [0; PAGE_SIZE as usize];
                    registry.metrics.source_page_reads += 1;
                    registry.metrics.copied_publish_bytes += PAGE_SIZE;
                    page.read_bytes(0, &mut data).ok()?;
                    frame.bytes.refresh(&data).ok()?;
                }
                frame.refresh_content_metadata(page);
            }
            cache.source_revision = self.revision;
            let view = View::new(
                cache.snapshot.clone(),
                publication,
                self.vma_policy.nodes.clone(),
            );
            self.parallel_cache = Some(cache);
            return Some(view);
        }
        if self.parallel_cache.as_ref().is_some_and(|cache| {
            Arc::strong_count(&cache.snapshot) == 1
                && Arc::strong_count(&cache.snapshot.dirty_pages) == 1
        }) {
            return self.update_parallel_snapshot(registry, backing_revision, publication);
        }
        // Unknown mutable backings retain the existing serial path.
        if self.frames.iter().flatten().any(|p| {
            p.backing
                .as_ref()
                .is_some_and(|b| b.object.parallel_key().is_none())
        }) {
            return None;
        }
        registry.shared.prune();
        registry.mmu.prune();
        registry.metrics.full_rebuilds += 1;
        registry.metrics.full_rebuild_pages += self.pages.len() as u64;
        if let Some(cache) = &self.parallel_cache {
            registry.metrics.backing_invalidations +=
                u64::from(cache.source_backing_revision != backing_revision);
            registry.metrics.code_invalidations +=
                u64::from(cache.snapshot.code_revision != self.code_revision);
        }
        let can_refault = registry.hardware_cow && self.memory_report().supports_reads();
        let old = self.parallel_cache.take();
        let mut frames = Slots::new();
        let mut positions: Slots<_> = (0..self.frames.len()).map(|_| None).collect();
        let mut pages = BTreeMap::new();
        let mut identities = BTreeMap::new();
        let mut alias_count = 0usize;
        let mut backed_pages = BTreeSet::new();
        let mut backings = snapshot::BackingIndex::default();
        let mapped: Slots<_> = self
            .pages
            .iter()
            .map(|(&base, &frame)| (base, frame))
            .collect();
        for (base, root_frame) in mapped {
            self.prepare_shared_storage(base, root_frame, registry);
            let page = self.frames[root_frame].as_mut().expect("mapped frame");
            let previous = old
                .as_ref()
                .and_then(|c| c.snapshot.pages.get(&base).map(|&i| &c.snapshot.frames[i]));
            let frame = prepare_frame(
                self.identity,
                page,
                base,
                root_frame,
                previous,
                can_refault,
                registry,
            )?;
            let count = identities.entry(frame.bytes.identity).or_insert(0usize);
            alias_count += usize::from(*count == 1);
            *count += 1;
            if let Some(backing) = &page.backing {
                backed_pages.insert(base);
                backings.insert(
                    base,
                    frame.backing_domain,
                    backing,
                    frame.bytes.identity,
                    shared_futex_page_key(page),
                );
            }
            pages.insert(base, frames.len());
            positions[root_frame] = Some(frames.len());
            frames.push(frame);
        }
        let dynamic_code_pages = frames.iter().filter(|frame| frame.dynamic_code).count();
        let hardware_generation = new_backing_identity();
        let mut hardware_chunks = BTreeMap::new();
        if registry.hardware {
            let mut last = None;
            for &address in pages.keys() {
                let chunk = address / crate::HARDWARE_MAPPING_CHUNK_SIZE;
                if last != Some(chunk) {
                    hardware_chunks.insert(chunk, hardware_generation);
                    last = Some(chunk);
                }
            }
        }
        let anonymous = anonymous::Anonymous::freeze(
            self,
            registry.code_epoch.clone(),
            registry.hardware,
            &registry.mmu,
        );
        let anonymous_executable = anonymous.executable();
        let mut snapshot = Snapshot {
            hardware_publication: (crate::new_backing_identity(), 0),
            execution_state: self.execution_state.clone(),
            ic_epoch: self.ic_epoch.clone(),
            va_limit: self.va_limit(),
            tlb_epoch: AtomicU64::new(0),
            mapping: Default::default(),
            tlbs: Default::default(),
            fast_reads: crate::acceleration::fast_paths(),
            striped_tlb_epoch: AtomicU64::new(u64::MAX),
            striped_anonymous_epoch: AtomicU64::new(u64::MAX),
            prepared_raw: core::sync::atomic::AtomicBool::new(false),
            account: self.account.clone(),
            anonymous,
            hardware: registry.hardware,
            hardware_cow: registry.hardware_cow,
            hardware_generation,
            hardware_chunks,
            hardware_changes: Default::default(),
            hardware_writes: AtomicU64::new(0),
            hardware_private_dirty: core::sync::atomic::AtomicBool::new(false),
            anonymous_dirty: old
                .as_ref()
                .filter(|cache| cache.snapshot.identity == self.identity)
                .map_or_else(
                    || Arc::new(core::sync::atomic::AtomicBool::new(false)),
                    |cache| cache.snapshot.anonymous_dirty.clone(),
                ),
            mmu: mmu::Frozen::default(),
            has_aliases: alias_count != 0,
            dynamic_code: dynamic_code_pages != 0 || anonymous_executable,
            dynamic_code_pages,
            external_code: self.has_external_code,
            userfaults: self.userfaults.clone(),
            async_sources: self.has_async_sources,
            identities,
            alias_count,
            backed_pages,
            backings,
            positions,
            backing_revision,
            identity: self.identity,
            original_identity: self.original_identity,
            locks: self.locks.clone(),
            code_revision: self.code_revision,
            pages,
            // Backing-epoch refreshes can retain the same ConcurrentPages in
            // earlier views. Keep their publication tracker in that domain too.
            // Mapping changes require joined workers and get a fresh tracker.
            dirty_pages: old
                .as_ref()
                .filter(|c| {
                    c.snapshot.code_revision == self.code_revision
                        && c.snapshot.identity == self.identity
                        && self.parallel_mappings.is_empty()
                        && self.reservation_changes.is_empty()
                })
                .map_or_else(
                    || Arc::new(DirtyPages::new(self.frames.len())),
                    |c| c.snapshot.dirty_pages.clone(),
                ),
            frames,
            reservations: trames_shared::state::SingleWriter::new(self.reservations.clone()),
            code_epoch: registry.code_epoch.clone(),
            users: Generation::new(&self.parallel_users),
        };
        snapshot.refresh_mmu_all();
        let snapshot = Arc::new(snapshot);
        self.parallel_cache = Some(SnapshotCache {
            snapshot: snapshot.clone(),
            source_revision: self.revision,
            source_fork_epoch: self.fork_epoch.get(),
            source_backing_revision: backing_revision,
        });
        // The child's first table is now accounted by the physical heap.
        self.fork_view = None;
        self.parallel_mappings.clear();
        self.reservation_changes = Default::default();
        self.parallel_anonymous_dirty = false;
        self.parallel_anonymous_changes.clear();
        for index in self.parallel_dirty.drain(..) {
            if let Some(page) = self.frames[index].as_mut() {
                page.parallel_dirty = false;
            }
        }
        Some(View::new(
            snapshot,
            publication,
            self.vma_policy.nodes.clone(),
        ))
    }
    /// This mm's joined CPUs publish dirty metadata and persistence/code hooks.
    /// Isolated providers may retain live other-mm users of canonical storage.
    /// Resident
    /// source pages already contain the writes; only legacy/custom backings copy
    /// dirty fragments through the provider's write method.
    pub fn commit_parallel(&mut self) -> Result<(), MemoryError> {
        self.commit_parallel_state(false)
    }
    /// Publish a retired task's writes while guarded external borrows remain.
    /// No private execution actor may run: the unsafe private-epoch admission
    /// contract still forbids concurrent coordinate access. Do not clear this
    /// mm's dirty-word journal until every retained generation returns; a later
    /// borrower can write another frame while a provider is publishing this one.
    pub fn commit_retired_parallel(&mut self) -> Result<(), MemoryError> {
        self.commit_parallel_state(true)?;
        if self.parallel_views_quiescent() {
            self.commit_parallel_state(false)?;
        }
        Ok(())
    }
    pub(super) fn commit_parallel_state(&mut self, retain_dirty: bool) -> Result<(), MemoryError> {
        if let Some(shared) = &self.shared {
            return shared.borrow_mut().commit_parallel_state(retain_dirty);
        }
        let Some(mut cache) = self.parallel_cache.take() else {
            self.release_layout_publication();
            return Ok(());
        };
        let result = {
            let mut published = trames_shared::collections::HashSet::default();
            let mut joined = JoinedWrites::default();
            let journal = &cache.snapshot.dirty_pages;
            // Harvest before draining anything. A provider failure leaves
            // even the unvisited suffix journaled after the CPU bits clear.
            if let Some(state) = &cache.snapshot.execution_state {
                state.harvest_hardware_writes(&mut |va| {
                    let frame = &cache.snapshot.frames[cache.snapshot.pages[&va]];
                    debug_assert!(frame.hardware_writer_versions && frame.permissions.write);
                    if retain_dirty {
                        journal.arm(frame.root_frame);
                    } else {
                        journal.arm_joined(frame.root_frame);
                    }
                });
            }
            journal.commit(retain_dirty, |root, armed| {
                let index = cache.snapshot.positions[root].expect("dirty mapped frame");
                let frame = &cache.snapshot.frames[index];
                debug_assert!(frame.permissions.write);
                let mut dirty = frame.bytes.dirty.swap(0, Ordering::Relaxed);
                // Another mm may already have taken the physical mask.
                // Keep the original per-allocation alias coalescing here.
                if armed && (!cache.snapshot.has_aliases || published.insert(frame.bytes.identity))
                {
                    dirty = u64::MAX;
                }
                if dirty == 0 {
                    return Ok(());
                }
                if frame.direct {
                    let page = self.frames[frame.root_frame]
                        .as_mut()
                        .expect("mapped shared bytes");
                    if frame.fork_source.is_some() {
                        if let Some(split) = frame.bytes.loaded.get() {
                            // The sole hardware actor installed this byte
                            // owner on its first write. Keep that allocation,
                            // including subsequent stores in the same slice.
                            if !page.bytes.shared().is_some_and(|p| Arc::ptr_eq(p, split)) {
                                page.bytes = Arc::new(PageBytes::Concurrent(split.clone()));
                                self.parallel_mappings.insert(frame.base);
                            }
                        }
                    }
                    assert!(
                        direct_matches(page, frame),
                        "mapping changes require joined commit"
                    );
                    if let Some(backing) = page.backing.as_ref().filter(|b| b.shared) {
                        // Dirty byte ranges still drive persistence/version
                        // hooks; the backing already owns these exact bytes.
                        while dirty != 0 {
                            let first = dirty.trailing_zeros() as usize;
                            let count = (dirty >> first).trailing_ones() as usize;
                            if let Err(error) = backing.object.publish_joined_write(
                                first * 64,
                                count * 64,
                                &mut joined,
                            ) {
                                frame.bytes.dirty.fetch_or(dirty, Ordering::Relaxed);
                                return Err(error);
                            }
                            dirty &= if count == 64 {
                                0
                            } else {
                                !(((1u64 << count) - 1) << first)
                            };
                        }
                    }
                    // The bytes are already authoritative. Only publish the
                    // coordinator's instruction/data generations here.
                    page.data_revision = page.data_revision.wrapping_add(1);
                    self.revision = self.revision.wrapping_add(1);
                    if page.permissions.execute {
                        page.instruction_revision = self.code_revision.wrapping_add(1);
                        self.advance_code_revision();
                    }
                } else {
                    let guard = frame
                        .bytes
                        .mutable()
                        .expect("dirty writable page")
                        .lock(0, PAGE_SIZE as usize);
                    while dirty != 0 {
                        let first = dirty.trailing_zeros() as usize;
                        let count = (dirty >> first).trailing_ones() as usize;
                        if let Err(error) = guard.with_read(first * 64, count * 64, |bytes| {
                            self.write(frame.base + (first * 64) as u64, bytes)
                        }) {
                            frame.bytes.dirty.fetch_or(dirty, Ordering::Relaxed);
                            return Err(error);
                        }
                        // Coalesce adjacent dirty fragments without writing through
                        // a clean hole or overwriting another backing alias's bytes.
                        if count == 64 {
                            dirty = 0;
                        } else {
                            dirty &= !(((1u64 << count) - 1) << first);
                        }
                    }
                }
                let page = self.frames[frame.root_frame]
                    .as_ref()
                    .expect("committed page");
                if page.instruction_revision != frame.code_revision
                    || (!frame.direct
                        && page
                            .backing
                            .as_ref()
                            .is_some_and(|b| !b.shared && b.private_copy))
                {
                    self.parallel_mappings.insert(frame.base);
                }
                frame
                    .native_retryable
                    .store(page.native_retryable(), Ordering::Relaxed);
                frame
                    .native_one_shot
                    .store(page.native_one_shot(), Ordering::Relaxed);
                frame.native_live_private.store(
                    page.backing
                        .as_ref()
                        .is_some_and(|b| !b.shared && !b.private_copy && !frame.direct),
                    Ordering::Relaxed,
                );
                frame
                    .data_revision
                    .store(page.data_revision, Ordering::Relaxed);
                frame.backing_version.store(
                    page.backing.as_ref().map_or(0, |b| b.object.version()),
                    Ordering::Relaxed,
                );
                Ok(())
            })
        };
        // Private RAM already is the coordinator's canonical storage. One
        // conservative VM generation replaces per-page fake dirty writes.
        // Guest code stores use architectural IC/DC maintenance; actual host
        // writers publish their affected range, not a joined code generation.
        if cache
            .snapshot
            .hardware_private_dirty
            .swap(false, Ordering::Relaxed)
            | cache
                .snapshot
                .anonymous_dirty
                .swap(false, Ordering::Relaxed)
        {
            self.revision = self.revision.wrapping_add(1);
        }
        // The joined handoff orders this token; no byte fence is needed.
        cache
            .snapshot
            .hardware_writes
            .fetch_add(1, Ordering::Relaxed);
        // Frame generations are rebuilt after kernel writes. Keep data-only
        // worker rounds cheap when there was no coordinator mutation.
        cache.source_revision = self.revision;
        // Retain the captured backing epoch: writes through another mapping
        // may require refreshing an undetached private file view next round.
        if cache.snapshot.code_revision != self.code_revision
            || !self.parallel_mappings.is_empty()
            || self.parallel_anonymous_dirty
        {
            cache.source_revision = self.revision.wrapping_sub(1);
        }
        self.parallel_cache = Some(cache);
        // Do not unblock the writer before publishing every dirty fragment.
        // Retained guarded generations can write again until their last View
        // returns; their root publication survives a partial retirement commit.
        if result.is_ok() {
            self.release_layout_publication();
        }
        result
    }
    pub(super) fn release_layout_publication(&mut self) {
        if !self.has_parallel_users()
            && self
                .layout_publication
                .as_ref()
                .is_some_and(|p| p.pending())
        {
            self.layout_publication = None;
            self.layout_cold_revision = None;
        }
    }
}
