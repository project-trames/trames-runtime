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
    // A new, joined hardware cohort can keep the fork snapshot until
    // a real write. External pins and retained writers already received
    // isolated child storage in try_fork_for. Do not infer COW merely from
    // an extra descriptor reference or an unfaulted zero.
    let fork_cow = can_refault
        && direct_owned
        && page.permissions.write
        && Arc::strong_count(&page.bytes) > 1
        && page.charge.retains_contents()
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
                if !page.charge.retains_contents() {
                    return PageBytes::Zero;
                }
                if !old.is_zero() {
                    registry.metrics.cow_detach_bytes += PAGE_SIZE;
                }
                (*old).clone()
            });
            let slot = (owned.is_zero() && page.charge.resident())
                .then(|| {
                    registry
                        .interpreter_pool()
                        .and_then(|pool| pool.slot(space, base))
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
    let target = if let Some(error) = write_error {
        WriteTarget::Denied(error)
    } else if let Some(backing) = page.backing.as_ref().filter(|b| b.shared) {
        WriteTarget::Shared(Arc::downgrade(&backing.object))
    } else if fork_cow {
        WriteTarget::Fork(Arc::downgrade(&page.bytes))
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
    /// Re-enter through the original mapping journal. The first writer
    /// already paid for its physical owner. A changed mapping or a newer
    /// fork must retry against the new generation instead.
    pub(crate) fn activate_fork_write(&mut self, base: u64, identity: u64) {
        let Some(snapshot) = self.owner.parallel_cache.as_ref().map(|c| &c.snapshot) else {
            return;
        };
        let Some(old) = snapshot.explicit(base) else {
            // A joined write that cannot replace a live PTE uses the
            // original mm's ordinary single-page write path. Never charge
            // or move a replacement mapping on behalf of a stale waiter.
            let Some(range) = self.owner.anonymous.containing(base).map(|(_, r)| r) else {
                return;
            };
            if range.template.page.permissions.write
                && range.template.page.backing.is_none()
                && range.template.store.lookup(base).is_some_and(|p| {
                    p.with_anonymous(|bytes, _| bytes.identity == identity)
                        && p.charge.write_ready()
                })
            {
                self.materialize_descriptors(base, PAGE_SIZE as usize);
            }
            return;
        };
        if old.target.fork().is_none()
            || old.bytes.identity != identity
            || !old.charge.write_ready()
        {
            return;
        }
        let Some(&index) = self.owner.pages.get(&base) else {
            return;
        };
        let page = self.owner.frames[index].as_ref().unwrap();
        if !Arc::ptr_eq(&page.charge, &old.charge) || !page.permissions.write {
            return;
        }
        // Frozen readers keep the old storage until they all leave. The
        // next prepare_frame can take sole ownership or detach one page.
        if self.owner.parallel_mappings.insert(base) {
            self.invalidate_translations();
            self.owner.revision = self.owner.revision.wrapping_add(1);
        }
    }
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
        let cache = self.owner.parallel_cache.as_ref()?;
        if self.owner.layout_publication.is_none() && cache.snapshot.backings.has_layouts() {
            return None;
        }
        Some(View::new(
            &self.owner.mm,
            cache.snapshot.clone(),
            self.owner.layout_publication.clone(),
            self.owner.vma_policy.nodes.clone(),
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
        if let Some(memory) = self.owner.shared() {
            return memory.borrow().subscribe_parallel_idle(signal);
        }
        self.owner
            .parallel_users
            .get_or_init(Default::default)
            .idle
            .get_or_publish(Default::default)
            .subscribe(signal)
    }
    pub fn parallel_views_quiescent(&self) -> bool {
        self.owner.shared().map_or_else(
            || !self.has_parallel_users(),
            |memory| memory.borrow().parallel_views_quiescent(),
        )
    }
    #[inline]
    pub(crate) fn note_parallel_write(&mut self, frame: usize) {
        if self.owner.parallel_cache.is_some() {
            let page = self.owner.frames[frame].as_mut().expect("written page");
            if !page.parallel_dirty {
                page.data_revision = page.data_revision.wrapping_add(1);
                page.parallel_dirty = true;
                self.owner.parallel_dirty.push(frame);
            }
        }
    }
    pub(crate) fn has_parallel_users(&self) -> bool {
        self.owner
            .parallel_users
            .get()
            .is_some_and(|users| users.count.load(Ordering::Acquire) != 0)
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
    pub fn shared_futex_key(&self, address: u64) -> Result<Option<(u64, u64, u64)>, MemoryError> {
        let address = address & 0x00ffffffffffffff;
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().shared_futex_key(address);
        }
        let page = self.page_for_access(address, 4, Access::Read)?;
        Ok(shared_futex_page_key(page)
            .map(|(identity, offset)| (identity, offset, address % PAGE_SIZE)))
    }
    /// Freeze mapping metadata while retaining coherent shared bytes. The host
    /// must join every view user before kernel operations or backing commit.
    pub fn parallel_view(&mut self, registry: &mut Registry) -> Option<View> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().parallel_view(registry);
        }
        if !self.reap_mapping_cleanup().ok()? {
            return None;
        }
        // Never refresh or replace a projection over failed writes. A
        // projection cannot report the provider error to its caller. Leave
        // those effects with the original mm for an explicit joined retry.
        if self.owner.mm.writes.load().is_some_and(|j| {
            j.retry_required()
                || (j.pending()
                    && self.owner.parallel_cache.is_none()
                    && !self.has_parallel_users())
        }) {
            return None;
        }
        // Standalone View users may have no session read waker. A joined
        // retry services their pending descriptors through the same path.
        if !self.has_parallel_users() {
            let report = self
                .owner
                .mm
                .observed()
                .filter(|r| r.has_demands())
                .cloned();
            if let Some(report) = report {
                report.finish_demands(Some(self));
            }
        }
        // Acquire before any provider read or metadata refresh. A failed
        // admission retains the original mm and lets its caller park on the
        // original backing; no page access is used to probe a native mutation.
        let publication = self.prepare_parallel_layouts()?;
        // A CPU which can fault on COW consumes the original sparse
        // owners directly. Eager projections are confined to execution
        // modes which cannot resume a write at the original instruction.
        if self.owner.fork_epoch.get() != 0
            && self.owner.parallel_cache.as_ref().is_none_or(|cache| {
                cache.source_fork_epoch != self.owner.fork_epoch.get()
                    || (cache.snapshot.hardware_cow && !registry.hardware_cow)
            })
            && !(registry.hardware_cow
                && self
                    .owner
                    .mm
                    .observed()
                    .is_some_and(MemoryReport::supports_reads))
        {
            self.project_fork_shares();
        }
        if !self.has_parallel_users() && self.mapping_retirements_pending() {
            self.reclaim_unused();
        }
        // A resumed runtime can construct a new coordinator registry. Cached
        // shared pages must join that registry's alias/code domain, not silently
        // retain an earlier one while fork peers allocate duplicate snapshots.
        if self.owner.parallel_cache.as_ref().is_some_and(|c| {
            c.snapshot.hardware() != registry.hardware
                || c.snapshot.hardware_cow != registry.hardware_cow
                || c.snapshot.va_limit != self.va_limit()
                || !Arc::ptr_eq(&c.snapshot.code_epoch, &registry.code_epoch)
                || c.source_fork_epoch != self.owner.fork_epoch.get()
        }) {
            self.owner.parallel_cache = None;
        }
        let backing_revision = self.backing_epoch();
        if let Some(c) = &self.owner.parallel_cache {
            if c.source_revision == self.owner.revision
                && c.source_backing_revision == backing_revision
                && !self.owner.parallel_anonymous_dirty
            {
                registry.metrics.cache_hits += 1;
                return Some(View::new(
                    &self.owner.mm,
                    c.snapshot.clone(),
                    publication,
                    self.owner.vma_policy.nodes.clone(),
                ));
            }
        }
        // Data-only coordinator writes reuse the immutable mapping table and
        // refresh just dirty frames. No Arc/map rebuild or full page-table walk
        // for each libc call. Executable/mapping/EOF changes take the slow path.
        if self.owner.parallel_cache.as_ref().is_some_and(|c| {
            c.snapshot.code_revision == self.owner.code_revision
                && c.source_backing_revision == backing_revision
                && c.snapshot.code_identity == self.owner.code_identity
                && self.owner.parallel_mappings.is_empty()
                && !self.owner.parallel_anonymous_dirty
                && self.owner.parallel_dirty.iter().all(|&index| {
                    let frame = c.snapshot.frames.get(index).expect("dirty frame");
                    !frame.direct
                        || direct_matches(self.owner.frames[index].as_ref().unwrap(), frame)
                })
        }) {
            registry.metrics.dirty_refreshes += 1;
            let mut cache = self.owner.parallel_cache.take().expect("checked cache");
            let dirty = core::mem::take(&mut self.owner.parallel_dirty);
            for &index in &dirty {
                self.owner.frames[index]
                    .as_mut()
                    .expect("same mapped frame")
                    .parallel_dirty = false;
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
            let view = View::new(
                &self.owner.mm,
                cache.snapshot.clone(),
                publication,
                self.owner.vma_policy.nodes.clone(),
            );
            self.owner.parallel_cache = Some(cache);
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
        if self.owner.parallel_cache.as_ref().is_some_and(|cache| {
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
        if let Some(cache) = &self.owner.parallel_cache {
            registry.metrics.backing_invalidations +=
                u64::from(cache.source_backing_revision != backing_revision);
            registry.metrics.code_invalidations +=
                u64::from(cache.snapshot.code_revision != self.owner.code_revision);
        }
        let can_refault = registry.hardware_cow
            && self
                .owner
                .mm
                .observed()
                .is_some_and(MemoryReport::supports_reads);
        // A complete admission may replace provider or slot identities.
        // Revoke previous grants even if a later admission fails.
        if registry.hardware || self.owner.mm.tracking_mappings() {
            let enabled = self.owner.mm.account.native_allowed();
            // A retained reader pins the original slots. Refreshing only
            // its translation cache must not invalidate an outstanding
            // store to the very same page and journal. Mapping edits,
            // lost storage and journal replacement revoke as usual.
            let retained = self.has_parallel_users()
                && self.owner.parallel_cache.is_some()
                && self.owner.parallel_mappings.is_empty()
                && !self.owner.parallel_anonymous_dirty
                && self.owner.mm.writes.with(|j| {
                    j.as_ref()
                        .is_some_and(|j| j.word_count() >= self.owner.frames.len().div_ceil(64))
                });
            Mm::reset_root(&mut self.owner.mm, enabled, retained);
        }
        let old = self.owner.parallel_cache.take();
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
                page,
                base,
                root_frame,
                previous,
                can_refault,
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
            hardware_cow: registry.hardware_cow,
            dynamic_code: dynamic_code_pages != 0 || anonymous_executable,
            dynamic_code_pages,
            external_code: self.owner.has_external_code,
            backings,
            backing_revision,
            code_identity: self.owner.code_identity,
            code_revision: self.owner.code_revision,
            source,
            dirty_pages: self.write_set()?,
            frames,
            code_epoch: registry.code_epoch.clone(),
            users: Generation::new(self.owner.parallel_users.get_or_init(Default::default)),
        };
        snapshot.refresh_mmu_all();
        let snapshot = Arc::new(snapshot);
        self.owner.parallel_cache = Some(SnapshotCache {
            snapshot: snapshot.clone(),
            source_revision: self.owner.revision,
            source_fork_epoch: self.owner.fork_epoch.get(),
            source_backing_revision: backing_revision,
        });
        // The child's first table is now accounted by the physical heap.
        self.owner.fork_view = None;
        self.owner.parallel_mappings.clear();
        self.owner.parallel_anonymous_dirty = false;
        self.owner.parallel_anonymous_changes.clear();
        let original = &mut *self.owner;
        for index in original.parallel_dirty.drain(..) {
            if let Some(page) = original.frames[index].as_mut() {
                page.parallel_dirty = false;
            }
        }
        Some(View::new(
            &original.mm,
            snapshot,
            publication,
            original.vma_policy.nodes.clone(),
        ))
    }
    /// This mm's joined CPUs publish dirty metadata and persistence/code hooks.
    /// Isolated providers may retain live other-mm users of canonical storage.
    /// Resident
    /// source pages already contain the writes; only legacy/custom backings copy
    /// dirty fragments through the provider's write method.
    pub fn commit_parallel(&mut self) -> Result<(), MemoryError> {
        self.publish_writes(false)
    }
    /// Publish a retired task's writes while guarded external borrows remain.
    /// No private execution actor may run: the unsafe private-epoch admission
    /// contract still forbids concurrent coordinate access. Do not clear this
    /// mm's dirty-word journal until every retained generation returns; a later
    /// borrower can write another frame while a provider is publishing this one.
    pub fn commit_retired_parallel(&mut self) -> Result<(), MemoryError> {
        self.publish_writes(true)?;
        if self.parallel_views_quiescent() {
            self.publish_writes(false)?;
        }
        Ok(())
    }
    // Projections observe the result of an original page write. They are
    // disposable. The original mapping supplies the bytes and provider.
    pub(crate) fn observe_page_write(&mut self, root: usize, split: bool) {
        let original = &mut *self.owner;
        let Some(frame) = original
            .parallel_cache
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
            original.parallel_mappings.insert(frame.base);
        }
        frame.refresh_content_metadata(page);
    }
    pub(crate) fn observe_join(&mut self) {
        let original = &mut *self.owner;
        if let Some(cache) = &mut original.parallel_cache {
            // Preserve the backing epoch so a peer still invalidates stale
            // private file translations. Layout/code edits require a refresh.
            cache.source_revision = if cache.snapshot.code_revision != original.code_revision
                || !original.parallel_mappings.is_empty()
                || original.parallel_anonymous_dirty
                || !original.parallel_dirty.is_empty()
            {
                original.revision.wrapping_sub(1)
            } else {
                original.revision
            };
        }
    }
    pub(crate) fn release_layout_publication(&mut self) {
        if !self.has_parallel_users()
            && self
                .owner
                .layout_publication
                .as_ref()
                .is_some_and(|p| p.pending())
        {
            self.owner.layout_publication = None;
            self.owner.layout_cold_revision = None;
        }
    }
}
