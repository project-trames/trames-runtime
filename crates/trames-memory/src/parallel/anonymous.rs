// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-execution frame cache over the original mm's immutable VMA root.
//! Splits and merges do not duplicate the cache or create another range tree.
use super::*;
use crate::anonymous::{Mappings, Range, Shards};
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
    hardware: bool,
    pub(super) native_allowed: bool,
    // Performance-only cold Frame publication generation, not a store counter.
    frame_generation: AtomicU64,
    pending_enabled: core::sync::atomic::AtomicBool,
    pending_frames: Catalog<Table<Weak<Frame>>>,
    chunks: Catalog<Table<u64>>,
    mmu: mmu::Pool,
    space: u64,
    pub(super) report: crate::MemoryReport,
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
                            let next = Arc::new(frame.with_permissions(range.page.permissions));
                            let prior =
                                pages.edit(|frames| frames.insert(frame.base, next.clone()));
                            debug_assert!(prior.is_none());
                        }
                    }
                    retired.push(frame);
                }
            }
        }
        current.publish(&self.mappings);
        retired
    }

    pub(super) fn frame_generation(&self) -> u64 {
        self.frame_generation.load(Ordering::Relaxed)
    }
    /// # Safety
    /// Complete idle execution set, inherited from View::try_private_epoch.
    pub(super) unsafe fn prepare_backend<const RAW: bool>(
        &self,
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
            self.for_each_cached_frame(&mut prepare);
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
    // The joined hardware backend has dropped every root and the TLB
    // epoch has advanced. Resident bytes and charges belong to Store.
    // A subsequent fault republishes the wrapper against the same bytes.
    pub(super) fn shrink_hardware_cache(&mut self) {
        debug_assert!(self.hardware);
        self.pending_frames = Catalog::default();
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
    #[cfg(feature = "native-code")]
    pub(super) fn cpu_page(&self, frame: &Frame) -> Option<mmu::LazyPage> {
        if self.hardware {
            return None;
        }
        self.cpu
            .page(frame.base, frame.bytes.mutable()?, frame.permissions)
    }
    pub(super) fn mapped_at_or_after(&self, address: u64) -> bool {
        self.mappings
            .read()
            .last_key_value()
            .is_some_and(|(_, r)| address < r.end)
    }
    pub(super) fn freeze(
        memory: &mut Memory,
        epoch: Arc<AtomicU64>,
        hardware: bool,
        _mmu: &mmu::Pool,
    ) -> Self {
        Self {
            mmu: _mmu.clone(),
            space: memory.identity,
            report: memory.memory_report(),
            #[cfg(feature = "native-code")]
            cpu: mmu::Lazy::default(),
            mappings: memory.anonymous.observe(),
            pages: Default::default(),
            code_epoch: epoch,
            hardware,
            native_allowed: memory.account.native_allowed(),
            frame_generation: AtomicU64::new(0),
            pending_enabled: core::sync::atomic::AtomicBool::new(false),
            pending_frames: Default::default(),
            chunks: Catalog::default(),
        }
    }
    // Unique joined cache. Surviving users of older generations keep
    // their own immutable roots. Only reached pages require reconciliation.
    pub(super) fn refresh(
        &mut self,
        current: &mut crate::anonymous::Anonymous,
        changes: &[core::ops::Range<u64>],
    ) {
        // Joined mapping refresh invalidates backend admission. Its next full
        // scan supersedes old candidates, including dead Weak control blocks.
        self.pending_frames = Catalog::default();
        self.prune_against(current, changes);
        #[cfg(feature = "native-code")]
        self.cpu.prune();
        current.publish(&self.mappings);
    }
    pub(super) fn hardware_block_range(
        &self,
        base: u64,
        len: usize,
    ) -> Option<Arc<dyn crate::HardwareRange>> {
        let r = self.range(base)?;
        if r.page.backing.is_some()
            || base.checked_add(len as u64)? > r.end
            || r.page.permissions != Permissions::RW
        {
            return None;
        }
        r.store.hardware_block_range(base, len)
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
        if r.page.backing.is_some()
            || base.checked_add(len as u64).is_none_or(|end| end > r.end)
            || r.page.permissions != Permissions::RW
            || access == Access::Execute
        {
            return Ok(None);
        }
        let result = r.store.export_range(base, len, allocate)?;
        if result.is_some() {
            self.ensure_chunk(base);
        }
        Ok(result)
    }
    fn ensure_chunk(&self, base: u64) {
        let key = base / crate::HARDWARE_MAPPING_CHUNK_SIZE;
        if self.chunks.inspect(|chunks| chunks.contains_key(&key)) {
            return;
        }
        let version = new_backing_identity();
        self.chunks.edit(|chunks| {
            if !chunks.contains_key(&key) {
                chunks.insert(key, version);
            }
        });
    }
    pub(super) fn chunk_version(&self, chunk: u64) -> Option<u64> {
        self.chunks.inspect(|chunks| chunks.get(&chunk).copied())
    }
    pub(super) fn note_changes(&self, ranges: &[core::ops::Range<u64>], generation: u64) {
        if self.chunks.inspect(Table::is_empty) {
            return;
        }
        let live = self.mappings.read().clone();
        self.chunks.edit(|chunks| {
            for range in ranges {
                let first = range.start / crate::HARDWARE_MAPPING_CHUNK_SIZE;
                let last = (range.end - 1) / crate::HARDWARE_MAPPING_CHUNK_SIZE;
                let keys: Vec<_> = chunks.range(first..=last).map(|(&key, _)| key).collect();
                for key in keys {
                    let start = key * crate::HARDWARE_MAPPING_CHUNK_SIZE;
                    let end = start + crate::HARDWARE_MAPPING_CHUNK_SIZE;
                    if live
                        .range(..end)
                        .next_back()
                        .is_some_and(|(_, r)| r.end > start)
                    {
                        chunks.insert(key, generation);
                    } else {
                        chunks.remove(&key);
                    }
                }
            }
        });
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
                            frame.permissions == r.page.permissions
                                && frame.code_revision == r.page.instruction_revision
                                && self
                                    .range(base)
                                    .is_some_and(|before| Arc::ptr_eq(&before.store, &r.store))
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
    fn range_entry(&self, address: u64) -> Option<(u64, Range)> {
        self.mappings.containing(address)
    }
    fn range(&self, address: u64) -> Option<Range> {
        self.range_entry(address).map(|(_, r)| r)
    }
    pub(super) fn next_mapped_range(&self, start: u64, end: u64) -> Option<core::ops::Range<u64>> {
        let ranges = self.mappings.read();
        ranges
            .range(..=start)
            .next_back()
            .filter(|(_, r)| start < r.end)
            .or_else(|| ranges.range(start..end).next())
            .map(|(&base, r)| base.max(start)..r.end.min(end))
    }
    pub(super) fn mapped_end(&self, address: u64) -> Option<u64> {
        Some(self.range(address)?.end)
    }
    pub(super) fn residency(&self, address: u64, pages: &mut [u8]) -> Result<(), MemoryError> {
        let end = address + pages.len() as u64 * PAGE_SIZE;
        let mut at = address;
        while at < end {
            if let Some(range) = self.range(at) {
                let hi = end.min(range.end);
                let indices =
                    ((at - address) / PAGE_SIZE) as usize..((hi - address) / PAGE_SIZE) as usize;
                range.store.residency(at, &mut pages[indices])?;
                at = hi;
            } else {
                // Explicit frames and PROT_NONE reservations are handled by the
                // caller. Skip to the next extent in the execution index.
                at = self
                    .mappings
                    .read()
                    .range(at..end)
                    .next()
                    .map_or(end, |(&base, _)| base);
            }
        }
        Ok(())
    }
    pub(super) fn overlaps(&self, start: u64, end: u64) -> bool {
        self.mappings.overlaps(start, end)
    }
    pub(super) fn retained(&self, mm: &Mm, address: u64) -> Option<Arc<Frame>> {
        let range = self.range(address)?;
        self.retained_in(mm, &range, address)
    }
    fn retained_in(&self, mm: &Mm, range: &Range, address: u64) -> Option<Arc<Frame>> {
        if let Some(frame) = self.cached(address) {
            return Some(frame);
        }
        let resident = range.store.lookup(address)?;
        if !resident.charge.resident() || resident.bytes.retained_hardware().is_none() {
            return None;
        }
        let _scope = mm.admission.enter()?;
        let current = self.range(address)?;
        if !Arc::ptr_eq(&range.store, &current.store)
            || range.page.permissions != current.page.permissions
            || range.page.instruction_revision != current.page.instruction_revision
        {
            return None;
        }
        self.get_in(&current, address, None).ok().flatten()
    }
    /// Visit one direction with one range lookup per contiguous anonymous span.
    /// The retained frame cache releases its shard lock before calling the visitor.
    pub(super) fn retained_neighbors(
        &self,
        mm: &Mm,
        mut start: u64,
        mut end: u64,
        back: bool,
        permissions: Permissions,
        visit: &mut impl FnMut(u64, Arc<Frame>) -> bool,
    ) -> bool {
        while start < end {
            let address = if back { end - PAGE_SIZE } else { start };
            let Some((base, range)) = self.range_entry(address) else {
                return false;
            };
            if range.page.permissions != permissions {
                return false;
            }
            let lo = start.max(base);
            let hi = end.min(range.end);
            let mut at = if back { hi } else { lo };
            while if back { at > lo } else { at < hi } {
                let address = if back { at - PAGE_SIZE } else { at };
                let Some(frame) = self.retained_in(mm, &range, address) else {
                    return false;
                };
                if !visit(address, frame) {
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
    pub(super) fn cached(&self, address: u64) -> Option<Arc<Frame>> {
        self.pages
            .get(shard(address))?
            .inspect(|pages| pages.get(&address).cloned())
    }
    pub(super) fn get(
        &self,
        mm: &Mm,
        address: u64,
        access: Access,
    ) -> Result<Option<Arc<Frame>>, MemoryError> {
        self.get_inner(mm, address, Some(access))
    }
    pub(crate) fn metadata(
        &self,
        mm: &Mm,
        address: u64,
    ) -> Result<Option<Arc<Frame>>, MemoryError> {
        self.get_inner(mm, address, None)
    }
    fn get_inner(
        &self,
        mm: &Mm,
        address: u64,
        access: Option<Access>,
    ) -> Result<Option<Arc<Frame>>, MemoryError> {
        let base = address & !(PAGE_SIZE - 1);
        let _scope = mm
            .admission
            .enter()
            .ok_or_else(|| PageWait::resource(mm.admission.clone()).fault(address))?;
        // Retain the stable range under admission, but release the index
        // read guard before a cold provider, allocation or callback.
        let Some(range) = self.range(base) else {
            return Ok(None);
        };
        self.get_in(&range, address, access)
    }
    fn get_in(
        &self,
        r: &Range,
        address: u64,
        access: Option<Access>,
    ) -> Result<Option<Arc<Frame>>, MemoryError> {
        let base = address & !(PAGE_SIZE - 1);
        if let Some(access) = access {
            if !r.page.permissions.allows(access) {
                return Err(MemoryError::Permission { address, access });
            }
        }
        if r.page.backing.is_some() {
            return Err(self.report.demand(address, r.page.mapping));
        }
        let pages = self.pages.open(shard(base));
        if let Some(frame) = pages.inspect(|pages| pages.get(&base).cloned()) {
            return Ok(Some(frame));
        }
        if self.hardware {
            self.ensure_chunk(base);
        }
        let resident = r.store.get_with_slot(base, || {
            let windows = crate::acceleration::fast_paths() || {
                #[cfg(feature = "native-code")]
                {
                    self.cpu.available()
                }
                #[cfg(not(feature = "native-code"))]
                {
                    false
                }
            };
            // Physical 4KiB slots do not require 4KiB CPU protection.
            // Pool budget/allocation failure retains the existing heap fallback.
            (!self.hardware && windows && !r.page.permissions.execute)
                .then(|| self.mmu.slot(self.space, base))
                .flatten()
        });
        // This store is private to the VM: fork adopts reached pages and
        // gives unreached child ranges a new store. Existing coordinator
        // wrappers/pins retain another Arc and stay guarded. Registering a
        // later pin materializes this address into the root frame table.
        let private =
            Arc::strong_count(&resident.bytes) == 1 && resident.bytes.owns_private_storage();
        let storage = resident.bytes.clone();
        let bytes = Arc::new(ConcurrentPage::shared(storage, self.code_epoch.clone()));
        bytes
            .executable
            .store(r.page.permissions.execute, Ordering::Relaxed);
        let frame = Arc::new(Frame {
            #[cfg(feature = "native-code")]
            lazy_cpu: trames_shared::Published::new(),
            write_error: None,
            fork_source: None,
            base,
            root_frame: usize::MAX,
            permissions: r.page.permissions,
            code_revision: r.page.instruction_revision,
            data_revision: AtomicU64::new(0),
            backing_version: AtomicU64::new(0),
            backing_domain: None,
            native_retryable: core::sync::atomic::AtomicBool::new(r.page.permissions.write),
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
            dynamic_code: r.page.permissions.execute && r.page.permissions.write,
            private_access: if private {
                PrivateMode::Exclusive as u8
                    | if !r.writable_aliases {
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
            return Ok(Some(winner));
        }
        // Only the installing worker records a candidate. Backend admission
        // requires all workers to be idle, including this publisher.
        if !self.hardware && crate::acceleration::fast_paths() {
            self.frame_generation.fetch_add(1, Ordering::Relaxed);
        }
        if self.pending_enabled.load(Ordering::Relaxed) {
            self.pending_frames.edit(|pending| {
                pending.insert(pending.len() as u64, Arc::downgrade(&frame));
            });
        }
        Ok(Some(frame))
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
    fn simultaneous_frame_misses_enqueue_only_the_published_owner() {
        let mut memory = Memory::default();
        let base = 0x1000000;
        memory.map(base, 512 * PAGE_SIZE, Permissions::RW).unwrap();
        let view = memory.parallel_view(&mut Default::default()).unwrap();
        let mm = view.mm();
        let anonymous = &view.snapshot.anonymous;
        // SAFETY: no worker has entered this snapshot yet.
        assert_eq!(
            unsafe { anonymous.prepare_backend::<true>(true, &mut |_| {}) },
            0
        );
        let start = std::sync::Barrier::new(12);
        let frames: Vec<_> = std::thread::scope(|scope| {
            let joins: Vec<_> = (0..12)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        anonymous.get(mm, base, Access::Read).unwrap().unwrap()
                    })
                })
                .collect();
            joins.into_iter().map(|t| t.join().unwrap()).collect()
        });
        assert!(frames.iter().all(|f| Arc::ptr_eq(f, &frames[0])));
        drop(frames);
        assert_eq!(anonymous.pending_frames.inspect(Table::len), 1);
        // SAFETY: all publishers have joined and released their frames.
        assert_eq!(
            unsafe { anonymous.prepare_backend::<true>(false, &mut |_| {}) },
            1
        );
        assert!(anonymous.pending_frames.inspect(Table::is_empty));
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
        assert!(!anonymous.pending_enabled.load(Ordering::Relaxed));
        assert!(anonymous.pending_frames.inspect(Table::is_empty));
        assert_eq!(
            unsafe { anonymous.prepare_backend::<true>(true, &mut |_| {}) },
            3
        );
        assert_eq!(
            unsafe { anonymous.prepare_backend::<true>(false, &mut |_| {}) },
            0
        );
        a.write_array(base + 30 * PAGE_SIZE, [9]).unwrap();
        assert_eq!(
            unsafe { anonymous.prepare_backend::<true>(false, &mut |_| {}) },
            1
        );
        assert_eq!(
            unsafe { anonymous.prepare_backend::<true>(false, &mut |_| {}) },
            0
        );
        assert_eq!(
            unsafe { anonymous.prepare_backend::<false>(true, &mut |_| {}) },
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
        unsafe {
            a.snapshot
                .anonymous
                .prepare_backend::<true>(true, &mut |_| {});
        }
        a.write_array(base + PAGE_SIZE, [2]).unwrap();
        assert_eq!(a.snapshot.anonymous.pending_frames.inspect(Table::len), 1);
        drop(a);
        drop(b);
        memory.commit_parallel().unwrap();
        memory.unmap(base, 256 * PAGE_SIZE).unwrap();
        memory.reclaim_unused();
        if let Some(cache) = &memory.parallel_cache {
            assert!(cache
                .snapshot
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
        let ranges: Vec<_> = index.iter().map(|(_, range)| range).collect();
        assert_eq!(ranges.len(), 2);
        assert!(Arc::ptr_eq(&ranges[0].store, &ranges[1].store));
        assert!(index.shares_root(&memory.anonymous.ranges));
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
