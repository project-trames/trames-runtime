// SPDX-License-Identifier: GPL-3.0-or-later
//! Anonymous access to the original mm. Only software users need frame rows.
//! Splits and merges do not duplicate the cache or create another range tree.
use super::*;
use crate::anonymous::{spans, Layout, Mappings, Physical, Range, Resident, Shards};
use trames_shared::{intervals::Index as Table, state::Catalog};

fn shard(base: u64) -> usize {
    ((base >> 12) ^ (base >> 18)) as usize & 63
}

pub(crate) struct Anonymous {
    mappings: Arc<Mappings>,
    // No page table or array of locks per VMA. A stripe exists only
    // after the first reference to one of its anonymous pages.
    pages: Shards<Table<Arc<Frame>>>,
    code_epoch: Arc<AtomicU64>,
    pub(super) native_allowed: bool,
    pub(super) report: crate::MemoryReport,
}

/// Window projections and the pending list belong to the interpreter only.
/// Anonymous hardware faults use the original store directly.
pub(super) struct SoftwareFrames {
    // Performance-only cold Frame publication generation, not a store counter.
    frame_generation: AtomicU64,
    pending_enabled: core::sync::atomic::AtomicBool,
    pending_frames: Catalog<Table<Weak<Frame>>>,
    mmu: mmu::Pool,
    space: u64,
    #[cfg(feature = "native-code")]
    cpu: mmu::Lazy,
}
impl Anonymous {
    pub(super) fn index(&self) -> &Arc<Mappings> {
        &self.mappings
    }

    // The mm writer excludes insertions between collecting the superseded
    // references and publishing the new root. Hardware keeps its own PFN
    // pins. Old software accesses retain only frames in the edited intervals.
    pub(super) fn replace_live(
        &self,
        current: &mut crate::anonymous::Anonymous,
        layout: &Layout,
        changes: &[core::ops::Range<u64>],
        preserve_frames: bool,
    ) -> Vec<mapping::Owner> {
        let mut retired: Vec<mapping::Owner> = Vec::new();
        for change in changes {
            for pages in self.pages.populated() {
                if !pages.inspect(|frames| frames.range(change.clone()).next().is_some()) {
                    continue;
                }
                let removed = pages.edit(|frames| {
                    let addresses: Vec<_> = frames
                        .range(change.clone())
                        .map(|(&base, _)| base)
                        .collect();
                    addresses
                        .into_iter()
                        .map(|base| frames.remove(&base).unwrap())
                        .collect::<Vec<_>>()
                });
                for frame in removed {
                    if preserve_frames {
                        if let Some((_, range)) = current.containing(frame.base) {
                            let next =
                                Arc::new(frame.with_permissions(range.template.page.permissions));
                            let prior =
                                pages.edit(|frames| frames.insert(frame.base, next.clone()));
                            debug_assert!(prior.is_none());
                        }
                    }
                    retired.push(frame);
                }
            }
        }
        current.publish(&self.mappings, layout);
        retired
    }
}

impl SoftwareFrames {
    pub(super) fn new(pool: &mmu::Pool, space: u64) -> Self {
        Self {
            mmu: pool.clone(),
            space,
            #[cfg(feature = "native-code")]
            cpu: mmu::Lazy::default(),
            frame_generation: AtomicU64::new(0),
            pending_enabled: core::sync::atomic::AtomicBool::new(false),
            pending_frames: Default::default(),
        }
    }
    pub(super) fn frame_generation(&self) -> u64 {
        self.frame_generation.load(Ordering::Relaxed)
    }
    /// # Safety
    /// Complete idle execution set, inherited from View::try_private_epoch.
    pub(super) unsafe fn prepare_backend<const RAW: bool>(
        &self,
        anonymous: &Anonymous,
        full: bool,
        invalidate: &mut impl FnMut(u64),
    ) -> usize {
        let mut visited = 0;
        let mut prepare = |frame: &Frame| {
            visited += 1;
            if unsafe {
                if RAW {
                    frame.prepare_raw()
                } else {
                    frame.prepare_stripes()
                }
            } {
                invalidate(frame.base);
            }
        };
        if full {
            // First actual shared cohort, backend switch or mapping generation.
            // The complete set is idle; future publications join this queue.
            self.pending_enabled.store(true, Ordering::Relaxed);
            if !self.pending_frames.inspect(Table::is_empty) {
                drop(self.pending_frames.edit(core::mem::take));
            }
            anonymous.for_each_cached_frame(&mut prepare);
        } else if !self.pending_frames.inspect(Table::is_empty) {
            let pending = self.pending_frames.edit(core::mem::take);
            for (_, frame) in &pending {
                if let Some(frame) = frame.upgrade() {
                    prepare(&frame);
                }
            }
        }
        visited
    }
    #[cfg(feature = "native-code")]
    pub(super) fn cpu_page(&self, frame: &Frame) -> Option<mmu::LazyPage> {
        self.cpu
            .page(frame.base, frame.bytes.mutable()?, frame.permissions)
    }
}

impl Anonymous {
    // The joined hardware backend has dropped every root and the TLB
    // epoch has advanced. Resident bytes and charges belong to Store.
    // A subsequent fault republishes the wrapper against the same bytes.
    pub(super) fn shrink_hardware_cache(&mut self) {
        self.pages = Default::default();
    }
    fn for_each_cached_frame(&self, mut visit: impl FnMut(&Frame)) {
        for pages in self.pages.populated() {
            let frames = pages.inspect(Clone::clone);
            for (_, frame) in &frames {
                visit(frame);
            }
        }
    }
    pub(super) fn freeze(memory: &mut Memory, epoch: Arc<AtomicU64>) -> Self {
        Self {
            report: memory.memory_report(),
            mappings: memory.anonymous.observe(&memory.region_layout),
            pages: Default::default(),
            code_epoch: epoch,
            native_allowed: memory.account.native_allowed(),
        }
    }
}
impl Snapshot {
    // Unique joined cache. Surviving users of older generations keep
    // their own immutable roots. Only reached pages require reconciliation.
    pub(super) fn refresh_anonymous(
        &mut self,
        current: &mut crate::anonymous::Anonymous,
        layout: &Layout,
        changes: &[core::ops::Range<u64>],
    ) {
        // Joined mapping refresh invalidates backend admission. Its next full
        // scan supersedes old candidates, including dead Weak control blocks.
        if let Some(interpreter) = &mut self.interpreter {
            interpreter.anonymous.pending_frames = Catalog::default();
            #[cfg(feature = "native-code")]
            interpreter.anonymous.cpu.prune();
        }
        self.anonymous.prune_against(current, changes);
        current.publish(&self.anonymous.mappings, layout);
    }
}
impl Anonymous {
    pub(super) fn hardware_block_range(
        &self,
        base: u64,
        len: usize,
    ) -> Option<Arc<dyn crate::HardwareRange>> {
        let r = self.range(base)?;
        if r.template.page.backing.is_some()
            || base.checked_add(len as u64)? > r.end
            || r.template.page.permissions != Permissions::RW
        {
            return None;
        }
        r.template.store.hardware_block_range(base, len)
    }
    pub(super) fn export_range(
        &self,
        base: u64,
        len: usize,
        access: Access,
        allocate: impl FnOnce() -> Result<Arc<dyn crate::HardwareRange>, MemoryError>,
    ) -> Result<Option<Arc<dyn crate::HardwareRange>>, MemoryError> {
        let Some(r) = self.range(base) else {
            return Ok(None);
        };
        if r.template.page.backing.is_some()
            || base.checked_add(len as u64).is_none_or(|end| end > r.end)
            || r.template.page.permissions != Permissions::RW
            || access == Access::Execute
        {
            return Ok(None);
        }
        r.template.store.export_range(base, len, allocate)
    }
    // The current Snapshot is unique before removing Frames. Cold/full rebuilds
    // create fresh frame caches, so other View generations never hold these
    // Frame addresses (only the separate canonical byte stores are shared).
    fn prune_against(
        &self,
        current: &crate::anonymous::Anonymous,
        changes: &[core::ops::Range<u64>],
    ) {
        for change in changes {
            #[cfg(test)]
            crate::anonymous::note_prune_scope();
            let mut released = Vec::new();
            for shard in self.pages.populated() {
                let pages = shard.inspect(Clone::clone);
                let retired: Vec<_> = pages
                    .range(change.clone())
                    .filter_map(|(&base, frame)| {
                        #[cfg(test)]
                        crate::anonymous::note_prune_visit();
                        let keep = current.containing(base).is_some_and(|(_, r)| {
                            frame.permissions == r.template.page.permissions
                                && frame.code_revision == r.template.page.instruction_revision
                                && self.range(base).is_some_and(|before| {
                                    Arc::ptr_eq(&before.template.store, &r.template.store)
                                })
                        });
                        (!keep).then_some(base)
                    })
                    .collect();
                drop(pages);
                if !retired.is_empty() {
                    released.extend(shard.edit(|pages| {
                        retired
                            .iter()
                            .map(|base| (*base, pages.remove(base).unwrap()))
                            .collect::<Vec<_>>()
                    }));
                }
            }
            // Keep native reclamation contiguous across the cache shards.
            released.sort_unstable_by_key(|(base, _)| *base);
            for (_, page) in released {
                drop(page);
            }
        }
    }
    fn range(&self, address: u64) -> Option<Range> {
        self.mappings.lookup(address)
    }
    pub(super) fn next_mapped_range(&self, start: u64, end: u64) -> Option<core::ops::Range<u64>> {
        let roots = self.mappings.read();
        let next = spans(&roots.ranges, start, end)
            .next()
            .map(|(base, r)| base.max(start)..r.end.min(end));
        next
    }
    pub(super) fn retained(&self, mm: &Mm, address: u64) -> Option<Physical> {
        let _scope = mm.admission.enter()?;
        Physical::existing(address, &self.range(address)?)
    }
    pub(super) fn validate_write(&self, mm: &Mm, base: u64, id: u64) -> Result<(), MemoryError> {
        let _scope = mm
            .admission
            .enter()
            .ok_or_else(|| PageWait::resource(mm.admission.clone()).fault(base))?;
        let page = self
            .range(base)
            .and_then(|r| Physical::existing(base, &r))
            .ok_or(MemoryError::InvalidRange)?;
        if !page.permissions.write || page.bytes.identity != id {
            return Err(MemoryError::InvalidRange);
        }
        Ok(())
    }

    /// Visit one direction with one lookup per span. Keep the immutable
    /// source handles across callbacks, never the publication lock. Stop on
    /// an intervening edit before supplying any further page.
    pub(super) fn retained_neighbors(
        &self,
        mm: &Mm,
        mut start: u64,
        mut end: u64,
        back: bool,
        permissions: Permissions,
        visit: &mut impl FnMut(u64, Physical) -> bool,
    ) -> bool {
        while start < end {
            let address = if back { end - PAGE_SIZE } else { start };
            let ranges = self.mappings.read().ranges.clone();
            let Some((base, range)) = crate::anonymous::covering(&ranges, address) else {
                return false;
            };
            if range.template.page.permissions != permissions {
                return false;
            }
            let lo = start.max(base);
            let hi = end.min(range.end);
            let mut at = if back { hi } else { lo };
            while if back { at > lo } else { at < hi } {
                let address = if back { at - PAGE_SIZE } else { at };
                let page = {
                    let Some(_scope) = mm.admission.enter() else {
                        return false;
                    };
                    if !self.mappings.read().ranges.shares_root(&ranges) {
                        return false;
                    }
                    let Some(page) = Physical::existing(address, range) else {
                        return false;
                    };
                    page
                };
                if !visit(address, page) {
                    return false;
                }
                at = if back { address } else { address + PAGE_SIZE };
            }
            if back {
                end = lo;
            } else {
                start = hi;
            }
        }
        true
    }
    pub(super) fn withdraw_cached(&self, base: u64) {
        if let Some(shard) = self.pages.get(shard(base)) {
            drop(shard.edit(|pages| pages.remove(&base)));
        }
    }
    #[cfg(test)]
    pub(super) fn cached(&self, address: u64) -> Option<Arc<Frame>> {
        self.pages
            .get(shard(address))?
            .inspect(|pages| pages.get(&address).cloned())
    }
}
impl Snapshot {
    pub(super) fn anonymous_frame(
        &self,
        mm: &Mm,
        address: u64,
        access: Access,
    ) -> Result<Option<Arc<Frame>>, MemoryError> {
        self.anonymous
            .resolve(mm, address, Some(access), |r, base| {
                let software = self.interpreter.as_ref().map(|i| &i.anonymous);
                self.anonymous.software_frame(r, base, software)
            })
    }
}
impl Anonymous {
    pub(super) fn physical(
        &self,
        mm: &Mm,
        address: u64,
        access: Option<Access>,
    ) -> Result<Option<Physical>, MemoryError> {
        self.resolve(mm, address, access, |r, base| {
            Physical::new(base, r, r.template.store.get(base), access)
        })
    }

    fn resolve<T>(
        &self,
        mm: &Mm,
        address: u64,
        access: Option<Access>,
        acquire: impl FnOnce(&Range, u64) -> T,
    ) -> Result<Option<T>, MemoryError> {
        let _scope = mm
            .admission
            .enter()
            .ok_or_else(|| PageWait::resource(mm.admission.clone()).fault(address))?;
        // Retain the stable range under admission, but release the index
        // read guard before a cold provider, allocation or callback.
        let Some(r) = self.mappings.resolve(address, access)? else {
            return Ok(None);
        };
        if let Some(access) = access {
            if !r.template.page.permissions.allows(access) {
                return Err(MemoryError::Permission { address, access });
            }
        }
        if r.template.page.backing.is_some() {
            return Err(self.report.demand(address, r.template.page.mapping));
        }
        Ok(Some(acquire(&r, address & !(PAGE_SIZE - 1))))
    }

    fn resident(r: &Range, base: u64, interpreter: Option<&SoftwareFrames>) -> Arc<Resident> {
        r.template.store.get_with_slot(base, || {
            let software = interpreter?;
            let windows = crate::acceleration::fast_paths() || {
                #[cfg(feature = "native-code")]
                {
                    software.cpu.available()
                }
                #[cfg(not(feature = "native-code"))]
                {
                    false
                }
            };
            // Physical 4KiB slots do not require 4KiB CPU protection.
            // Pool budget/allocation failure retains the existing heap fallback.
            (windows && !r.template.page.permissions.execute)
                .then(|| software.mmu.slot(software.space, base))
                .flatten()
        })
    }

    fn software_frame(
        &self,
        r: &Range,
        base: u64,
        interpreter: Option<&SoftwareFrames>,
    ) -> Arc<Frame> {
        let pages = self.pages.open(shard(base));
        if let Some(frame) = pages.inspect(|pages| pages.get(&base).cloned()) {
            return frame;
        }
        let resident = Self::resident(r, base, interpreter);
        // A kernel read may borrow a COW page. Its access scope keeps
        // the old frame alive across a physical split, but is never
        // authority to write the shared bytes.
        let (storage, fork_source, unique) = resident.with_anonymous(|bytes, owner| {
            let unique = owner.is_none() && Arc::strong_count(bytes) == 1;
            let fork = owner.filter(|p| Arc::strong_count(p) > 1);
            (bytes.clone(), fork.map(Arc::downgrade), unique)
        });
        let private = unique && storage.owns_private_storage();
        let bytes = Arc::new(if fork_source.is_some() {
            ConcurrentPage::forked(storage, self.code_epoch.clone())
        } else {
            ConcurrentPage::shared(storage, self.code_epoch.clone())
        });
        bytes
            .executable
            .store(r.template.page.permissions.execute, Ordering::Relaxed);
        let frame = Arc::new(Frame {
            #[cfg(feature = "native-code")]
            lazy_cpu: trames_shared::Published::new(),
            write_error: None,
            fork_source,
            base,
            root_frame: usize::MAX,
            permissions: r.template.page.permissions,
            code_revision: r.template.page.instruction_revision,
            data_revision: AtomicU64::new(0),
            backing_version: AtomicU64::new(0),
            backing_domain: None,
            native_retryable: core::sync::atomic::AtomicBool::new(
                r.template.page.permissions.write,
            ),
            native_one_shot: core::sync::atomic::AtomicBool::new(true),
            native_live_private: core::sync::atomic::AtomicBool::new(false),
            proc_anonymous: core::sync::atomic::AtomicBool::new(true),
            error: None,
            bytes,
            charge: resident.charge.clone(),
            direct: true,
            hardware_shared_export: true,
            hardware_track_writes: false,
            hardware_writer_versions: false,
            hardware_write_epoch: None,
            backed: false,
            has_backing: false,
            dynamic_code: r.template.page.permissions.execute && r.template.page.permissions.write,
            private_access: if private {
                PrivateMode::Exclusive as u8
                    | if !r.template.writable_aliases {
                        PrivateMode::ReadOnly as u8
                    } else {
                        0
                    }
            } else {
                0
            },
        });
        if let Some(winner) = pages.edit(|pages| {
            if let Some(winner) = pages.get(&base) {
                return Some(winner.clone());
            }
            pages.insert(base, frame.clone());
            None
        }) {
            return winner;
        }
        // Only the installing worker records a candidate. Backend admission
        // requires all workers to be idle, including this publisher.
        let Some(software) = interpreter else {
            return frame;
        };
        if crate::acceleration::fast_paths() {
            software.frame_generation.fetch_add(1, Ordering::Relaxed);
        }
        if software.pending_enabled.load(Ordering::Relaxed) {
            software.pending_frames.edit(|pending| {
                pending.insert(pending.len() as u64, Arc::downgrade(&frame));
            });
        }
        frame
    }
}
impl Snapshot {
    #[inline]
    pub(super) fn frame_token(&self, token: usize) -> &Frame {
        // SAFETY: only valid parallel Entries reach this point. Entry::new
        // takes a Frame from this Snapshot's stable explicit chunks or a
        // pinned anonymous allocation. Eviction moves its row owner to the
        // current borrow scope before releasing the row.
        unsafe { &*(token as *const Frame) }
    }
}
impl Memory {
    pub(super) fn project_fork_shares(&mut self) {
        for base in self.anonymous.populated() {
            let range = self.anonymous.containing(base).unwrap().1;
            if range.template.page.backing.is_none()
                && range
                    .template
                    .store
                    .lookup(base)
                    .is_some_and(|page| page.owner_count() > 1)
            {
                self.materialize_descriptors(base, PAGE_SIZE as usize);
            }
        }
    }
    pub(crate) fn adopt_anonymous(&mut self) {
        let pages = self.anonymous.populated();
        for base in pages {
            self.materialize_descriptors(base, PAGE_SIZE as usize);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptor_ownership_does_not_grant_private_software_access() {
        let mut memory = Memory::default();
        let base = 0x1000000;
        memory.map(base, 512 * PAGE_SIZE, Permissions::RW).unwrap();
        let id = memory.sparse_page(base).bytes.shared().unwrap().identity;
        let view = memory.parallel_view(&mut Default::default()).unwrap();
        let frame = view
            .snapshot
            .anonymous_frame(view.mm(), base, Access::Read)
            .unwrap()
            .unwrap();
        assert_eq!(frame.bytes.mutable().unwrap().identity, id);
        assert!(!frame.pending_fork());
        assert_eq!(frame.private_access, 0);
    }

    #[test]
    fn simultaneous_frame_misses_enqueue_only_the_published_owner() {
        let mut memory = Memory::default();
        let base = 0x1000000;
        memory.map(base, 512 * PAGE_SIZE, Permissions::RW).unwrap();
        let view = memory.parallel_view(&mut Default::default()).unwrap();
        let mm = view.mm();
        let snapshot = &view.snapshot;
        let anonymous = &snapshot.anonymous;
        let software = &snapshot.interpreter.as_ref().unwrap().anonymous;
        // SAFETY: no worker has entered this snapshot yet.
        assert_eq!(
            unsafe { software.prepare_backend::<true>(anonymous, true, &mut |_| {}) },
            0
        );
        let start = std::sync::Barrier::new(12);
        let frames: Vec<_> = std::thread::scope(|scope| {
            let joins: Vec<_> = (0..12)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        snapshot
                            .anonymous_frame(mm, base, Access::Read)
                            .unwrap()
                            .unwrap()
                    })
                })
                .collect();
            joins.into_iter().map(|t| t.join().unwrap()).collect()
        });
        assert!(frames.iter().all(|f| Arc::ptr_eq(f, &frames[0])));
        drop(frames);
        assert_eq!(software.pending_frames.inspect(Table::len), 1);
        // SAFETY: all publishers have joined and released their frames.
        assert_eq!(
            unsafe { software.prepare_backend::<true>(anonymous, false, &mut |_| {}) },
            1
        );
        assert!(software.pending_frames.inspect(Table::is_empty));
    }

    #[test]
    fn admission_visits_only_new_frames_after_the_first_shared_scan() {
        let base = 0x1000000;
        let mut memory = Memory::default();
        memory.map(base, 256 * PAGE_SIZE, Permissions::RW).unwrap();
        let mut a = memory.parallel_view(&mut Default::default()).unwrap();
        let _b = a.clone();
        for page in [0, 10, 20] {
            a.write_array(base + page * PAGE_SIZE, [7]).unwrap();
        }
        let snapshot = a.snapshot.clone();
        let anonymous = &snapshot.anonymous;
        let software = &snapshot.interpreter.as_ref().unwrap().anonymous;
        assert!(!software.pending_enabled.load(Ordering::Relaxed));
        assert!(software.pending_frames.inspect(Table::is_empty));
        assert_eq!(
            unsafe { software.prepare_backend::<true>(anonymous, true, &mut |_| {}) },
            3
        );
        assert_eq!(
            unsafe { software.prepare_backend::<true>(anonymous, false, &mut |_| {}) },
            0
        );
        a.write_array(base + 30 * PAGE_SIZE, [9]).unwrap();
        assert_eq!(
            unsafe { software.prepare_backend::<true>(anonymous, false, &mut |_| {}) },
            1
        );
        assert_eq!(
            unsafe { software.prepare_backend::<true>(anonymous, false, &mut |_| {}) },
            0
        );
        assert_eq!(
            unsafe { software.prepare_backend::<false>(anonymous, true, &mut |_| {}) },
            4
        );
    }
    #[test]
    fn mapping_refresh_retires_old_admission_candidates() {
        let base = 0x2000000;
        let mut memory = Memory::default();
        memory.map(base, 256 * PAGE_SIZE, Permissions::RW).unwrap();
        let mut a = memory.parallel_view(&mut Default::default()).unwrap();
        let b = a.clone();
        a.write_array(base, [1]).unwrap();
        let software = &b.snapshot.interpreter.as_ref().unwrap().anonymous;
        unsafe {
            software.prepare_backend::<true>(&a.snapshot.anonymous, true, &mut |_| {});
        }
        a.write_array(base + PAGE_SIZE, [2]).unwrap();
        assert_eq!(software.pending_frames.inspect(Table::len), 1);
        drop(a);
        drop(b);
        memory.commit_parallel().unwrap();
        memory.unmap(base, 256 * PAGE_SIZE).unwrap();
        memory.reclaim_unused();
        if let Some(cache) = &memory.parallel_cache {
            assert!(cache
                .snapshot
                .interpreter
                .as_ref()
                .unwrap()
                .anonymous
                .pending_frames
                .inspect(Table::is_empty));
        }
    }
    #[test]
    fn split_ranges_prepare_each_shared_frame_cache_once() {
        let mut memory = Memory::default();
        let base = 0x1000000;
        memory.map(base, 256 * PAGE_SIZE, Permissions::RW).unwrap();
        let mut registry = Registry::default();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        for offset in [0, 128, 255] {
            view.write_array(base + offset * PAGE_SIZE, [7]).unwrap();
        }
        drop(view);
        memory.commit_parallel().unwrap();
        memory.unmap(base + 64 * PAGE_SIZE, PAGE_SIZE).unwrap();
        let view = memory.parallel_view(&mut registry).unwrap();
        let anonymous = &view.snapshot.anonymous;
        let index = anonymous.mappings.read();
        let ranges: Vec<_> = index.ranges.values().collect();
        assert_eq!(ranges.len(), 2);
        assert!(Arc::ptr_eq(
            &ranges[0].template.store,
            &ranges[1].template.store
        ));
        assert!(index.ranges.shares_root(&memory.anonymous.ranges));
        assert!(index.layout.shares_root(&memory.region_layout.read().index));
        assert_eq!(anonymous.pages.populated().count(), 3);
        let mut visited = Vec::new();
        anonymous.for_each_cached_frame(|frame| visited.push(frame.base));
        visited.sort_unstable();
        assert_eq!(
            visited,
            [base, base + 128 * PAGE_SIZE, base + 255 * PAGE_SIZE]
        );
        assert!(matches!(
            view.read_array::<1>(base + 64 * PAGE_SIZE),
            Err(MemoryError::Unmapped(_))
        ));
    }
}
