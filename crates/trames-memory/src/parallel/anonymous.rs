// SPDX-License-Identifier: GPL-3.0-or-later
//! Frozen anonymous ranges with metadata allocated only for reached pages.
use super::*;
use parking_lot::RwLock;
use std::sync::atomic::AtomicBool;
use std::sync::Mutex;

type FrameCache = [parking_lot::RwLock<BTreeMap<u64, Arc<Frame>>>; 64];
fn shard(base: u64) -> usize {
    ((base >> 12) ^ (base >> 18)) as usize & 63
}

struct Range {
    end: u64,
    permissions: Permissions,
    code_revision: u64,
    store: Arc<crate::anonymous::Store>,
    pages: Arc<FrameCache>,
}
pub(crate) struct Anonymous {
    live: Arc<Additions>,
    ranges: BTreeMap<u64, Range>,
    code_epoch: Arc<AtomicU64>,
    hardware: bool,
    pub(super) native_allowed: bool,
    // Performance-only cold Frame publication generation, not a store counter.
    frame_generation: AtomicU64,
    pending_enabled: std::sync::atomic::AtomicBool,
    pending_frames: Mutex<Vec<Weak<Frame>>>,
    chunks: RwLock<BTreeMap<u64, u64>>,
    executable_ranges: usize,
    mmu: mmu::Pool,
    space: u64,
    #[cfg(feature = "native-code")]
    cpu: mmu::Lazy,
}
/// Insert-only range publication. Heap Range/Frame addresses stay owned
/// until every Snapshot using this generation retires. There is no removal,
/// permission edit or frame-cache pruning through this shared index.
#[derive(Default)]
pub(crate) struct Additions {
    ranges: RwLock<BTreeMap<u64, Arc<Range>>>,
    non_empty: AtomicBool,
}
impl Additions {
    pub(crate) fn publish(&self, base: u64, source: &crate::anonymous::Range) {
        let range = Arc::new(Anonymous::freeze_range(source, None));
        let mut ranges = self.ranges.write();
        assert!(
            ranges.insert(base, range).is_none(),
            "additions never replace a live range"
        );
        drop(ranges);
        self.non_empty.store(true, Ordering::Release);
    }
    fn range_entry(&self, address: u64) -> Option<(u64, &Range)> {
        if !self.non_empty.load(Ordering::Acquire) {
            return None;
        }
        let ranges = self.ranges.read();
        let (&base, range) = ranges
            .range(..=address)
            .next_back()
            .filter(|(_, r)| address < r.end)?;
        let pointer = Arc::as_ptr(range);
        // SAFETY: this insert-only owner outlives the borrow. Inserts never
        // move/remove heap allocations; no mutable Range/Frame reference exists.
        Some((base, unsafe { &*pointer }))
    }
    fn overlaps(&self, start: u64, end: u64) -> bool {
        if !self.non_empty.load(Ordering::Acquire) {
            return false;
        }
        let ranges = self.ranges.read();
        ranges
            .range(..=start)
            .next_back()
            .is_some_and(|(_, r)| start < r.end)
            || ranges.range(start..end).next().is_some()
    }
}
impl Anonymous {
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
            self.pending_frames.lock().unwrap().clear();
            self.for_each_cached_frame(&mut prepare);
        } else {
            for frame in self.pending_frames.lock().unwrap().drain(..) {
                if let Some(frame) = frame.upgrade() {
                    prepare(&frame);
                }
            }
        }
        visited
    }
    fn for_each_cached_frame(&self, mut visit: impl FnMut(&Frame)) {
        // Splitting a mapping retains its shared cache in each surviving range.
        // Prepare each cache once, including caches shared with live additions.
        let mut visited = BTreeSet::new();
        let mut range = |range: &Range| {
            if !visited.insert(Arc::as_ptr(&range.pages)) {
                return;
            }
            for shard in range.pages.iter() {
                for frame in shard.read().values() {
                    visit(frame);
                }
            }
        };
        for item in self.ranges.values() {
            range(item);
        }
        for item in self.live.ranges.read().values() {
            range(item);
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
        self.ranges
            .last_key_value()
            .is_some_and(|(_, range)| address < range.end)
            || self
                .live
                .ranges
                .read()
                .last_key_value()
                .is_some_and(|(_, range)| address < range.end)
    }
    fn freeze_range(source: &crate::anonymous::Range, previous: Option<&Range>) -> Range {
        #[cfg(test)]
        crate::anonymous::note_index_visit();
        Range {
            end: source.end,
            permissions: source.page.permissions,
            code_revision: source.page.instruction_revision,
            store: source.store.clone(),
            pages: previous
                .filter(|old| {
                    old.end >= source.end
                        && old.permissions == source.page.permissions
                        && old.code_revision == source.page.instruction_revision
                        && Arc::ptr_eq(&old.store, &source.store)
                })
                .map(|old| old.pages.clone())
                .unwrap_or_else(|| {
                    Arc::new(std::array::from_fn(|_| {
                        parking_lot::RwLock::new(BTreeMap::new())
                    }))
                }),
        }
    }
    pub(super) fn freeze(
        memory: &Memory,
        epoch: Arc<AtomicU64>,
        hardware: bool,
        _mmu: &mmu::Pool,
    ) -> Self {
        let ranges: BTreeMap<_, _> = memory
            .anonymous
            .ranges
            .iter()
            .map(|(&base, r)| (base, Self::freeze_range(r, None)))
            .collect();
        let executable_ranges = ranges.values().filter(|r| r.permissions.execute).count();
        Self {
            mmu: _mmu.clone(),
            space: memory.identity,
            #[cfg(feature = "native-code")]
            cpu: mmu::Lazy::default(),
            live: memory.anonymous.live.clone(),
            ranges,
            executable_ranges,
            code_epoch: epoch,
            hardware,
            native_allowed: memory.account.native_allowed(),
            frame_generation: AtomicU64::new(0),
            pending_enabled: std::sync::atomic::AtomicBool::new(false),
            pending_frames: Default::default(),
            chunks: RwLock::new(BTreeMap::new()),
        }
    }
    fn overlapping(&self, start: u64, end: u64) -> Vec<(u64, &Range)> {
        let mut out = Vec::new();
        if let Some((&base, r)) = self.ranges.range(..start).next_back() {
            if r.end > start {
                out.push((base, r));
            }
        }
        out.extend(self.ranges.range(start..end).map(|(&base, r)| (base, r)));
        out
    }
    // No current Snapshot View is live. Other generations retain their own
    // immutable index; byte/frame owners can be shared through unchanged ranges.
    pub(super) fn refresh(
        &mut self,
        current: &crate::anonymous::Anonymous,
        changes: &[std::ops::Range<u64>],
    ) {
        // Joined mapping refresh invalidates backend admission. Its next full
        // scan supersedes old candidates, including dead Weak control blocks.
        self.pending_frames.get_mut().unwrap().clear();
        self.prune_against(current, changes);
        #[cfg(feature = "native-code")]
        self.cpu.prune();
        self.live = current.live.clone();
        let mut windows: Vec<std::ops::Range<u64>> = Vec::new();
        for change in changes {
            if windows
                .last()
                .is_some_and(|last| last.start <= change.start && last.end >= change.end)
            {
                continue;
            }
            let mut start = change.start;
            let mut end = change.end;
            loop {
                let mut a = start;
                let mut b = end;
                for (base, r) in self.overlapping(start, end) {
                    a = a.min(base);
                    b = b.max(r.end);
                }
                for (base, r) in current.overlapping(start, end) {
                    a = a.min(base);
                    b = b.max(r.end);
                }
                if a == start && b == end {
                    break;
                }
                start = a;
                end = b;
            }
            if let Some(last) = windows.last_mut() {
                if start <= last.end {
                    last.end = last.end.max(end);
                    continue;
                }
            }
            windows.push(start..end);
        }
        for window in windows {
            let replacements: Vec<_> = current
                .overlapping(window.start, window.end)
                .into_iter()
                .map(|(base, r)| (base, Self::freeze_range(r, self.base_range(base))))
                .collect();
            let keys: Vec<_> = self
                .ranges
                .range(window.clone())
                .map(|(&base, _)| base)
                .collect();
            for base in keys {
                self.executable_ranges -=
                    usize::from(self.ranges.remove(&base).unwrap().permissions.execute);
            }
            for (base, r) in replacements {
                self.executable_ranges += usize::from(r.permissions.execute);
                self.ranges.insert(base, r);
            }
        }
    }
    pub(super) fn hardware_block_range(
        &self,
        base: u64,
        len: usize,
    ) -> Option<Arc<dyn crate::HardwareRange>> {
        let r = self.range(base)?;
        if base.checked_add(len as u64)? > r.end || r.permissions != Permissions::RW {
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
        if base.checked_add(len as u64).is_none_or(|end| end > r.end)
            || r.permissions != Permissions::RW
            || access == Access::Execute
        {
            return Ok(None);
        }
        let result = r.store.export_range(base, len, allocate)?;
        if result.is_some() {
            self.chunks
                .write()
                .entry(base / crate::HARDWARE_MAPPING_CHUNK_SIZE)
                .or_insert_with(new_backing_identity);
        }
        Ok(result)
    }
    pub(super) fn chunk_version(&self, chunk: u64) -> Option<u64> {
        self.chunks.read().get(&chunk).copied()
    }
    pub(super) fn note_changes(&self, ranges: &[std::ops::Range<u64>], generation: u64) {
        let mut chunks = self.chunks.write();
        for range in ranges {
            let first = range.start / crate::HARDWARE_MAPPING_CHUNK_SIZE;
            let last = (range.end - 1) / crate::HARDWARE_MAPPING_CHUNK_SIZE;
            let keys: Vec<_> = chunks.range(first..=last).map(|(&key, _)| key).collect();
            for key in keys {
                if self.overlaps(
                    key * crate::HARDWARE_MAPPING_CHUNK_SIZE,
                    (key + 1) * crate::HARDWARE_MAPPING_CHUNK_SIZE,
                ) {
                    *chunks.get_mut(&key).unwrap() = generation;
                } else {
                    chunks.remove(&key);
                }
            }
        }
    }
    // The current Snapshot is unique before removing Frames. Cold/full rebuilds
    // create fresh frame caches, so other View generations never hold these
    // Frame addresses (only the separate canonical byte stores are shared).
    fn prune_against(
        &self,
        current: &crate::anonymous::Anonymous,
        changes: &[std::ops::Range<u64>],
    ) {
        for change in changes {
            let mut seen = BTreeSet::new();
            for (_, range) in self.overlapping(change.start, change.end) {
                if !seen.insert(Arc::as_ptr(&range.pages) as usize) {
                    continue;
                }
                #[cfg(test)]
                crate::anonymous::note_prune_scope();
                let mut released = Vec::new();
                for shard in range.pages.iter() {
                    let mut pages = shard.write();
                    let retired: Vec<_> = pages
                        .range(change.clone())
                        .filter_map(|(&base, frame)| {
                            #[cfg(test)]
                            crate::anonymous::note_prune_visit();
                            (!current.containing(base).is_some_and(|(_, r)| {
                                Arc::ptr_eq(&r.store, &range.store)
                                    && frame.permissions == r.page.permissions
                                    && frame.code_revision == r.page.instruction_revision
                            }))
                            .then_some(base)
                        })
                        .collect();
                    for base in retired {
                        released.push((base, pages.remove(&base).unwrap()));
                    }
                }
                // Keep native reclamation contiguous across the 64 cache shards.
                // Destruction may invoke a host allocator; hold no shard lock.
                released.sort_unstable_by_key(|(base, _)| *base);
                for (_, page) in released {
                    drop(page);
                }
            }
        }
    }
    fn base_range(&self, address: u64) -> Option<&Range> {
        self.ranges
            .range(..=address)
            .next_back()
            .filter(|(_, r)| address < r.end)
            .map(|(_, r)| r)
    }
    fn range_entry(&self, address: u64) -> Option<(u64, &Range)> {
        self.ranges
            .range(..=address)
            .next_back()
            .filter(|(_, r)| address < r.end)
            .map(|(&base, r)| (base, r))
            .or_else(|| self.live.range_entry(address))
    }
    fn range(&self, address: u64) -> Option<&Range> {
        self.range_entry(address).map(|(_, r)| r)
    }
    pub(super) fn next_mapped_range(&self, start: u64, end: u64) -> Option<std::ops::Range<u64>> {
        let current = self
            .ranges
            .range(..=start)
            .next_back()
            .filter(|(_, r)| start < r.end)
            .or_else(|| self.ranges.range(start..end).next())
            .map(|(&base, r)| base.max(start)..r.end.min(end));
        if !self.live.non_empty.load(Ordering::Acquire) {
            return current;
        }
        let live = self.live.ranges.read();
        let added = live
            .range(..=start)
            .next_back()
            .filter(|(_, r)| start < r.end)
            .or_else(|| live.range(start..end).next())
            .map(|(&base, r)| base.max(start)..r.end.min(end));
        current.into_iter().chain(added).min_by_key(|r| r.start)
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
                // caller. Skip to the next sparse extent in either publication.
                let next = self
                    .ranges
                    .range(at..end)
                    .next()
                    .map_or(end, |(&base, _)| base);
                at = self
                    .live
                    .ranges
                    .read()
                    .range(at..next)
                    .next()
                    .map_or(next, |(&base, _)| base);
            }
        }
        Ok(())
    }
    pub(super) fn overlaps(&self, start: u64, end: u64) -> bool {
        self.base_range(start).is_some()
            || self.ranges.range(start..end).next().is_some()
            || self.live.overlaps(start, end)
    }
    pub(super) fn executable(&self) -> bool {
        self.executable_ranges != 0
    }
    pub(super) fn retained(&self, address: u64) -> Option<&Frame> {
        self.retained_in(self.range(address)?, address)
    }
    fn retained_in<'a>(&'a self, range: &'a Range, address: u64) -> Option<&'a Frame> {
        if let Some(frame) = Self::cached_in(range, address) {
            return Some(frame);
        }
        let resident = range.store.lookup(address)?;
        if !resident.charge.resident() || resident.bytes.retained_hardware().is_none() {
            return None;
        }
        self.get_in(range, address, None).ok().flatten()
    }
    /// Visit one direction with one range lookup per contiguous anonymous span.
    /// The retained frame cache releases its shard lock before calling the visitor.
    pub(super) fn retained_neighbors(
        &self,
        mut start: u64,
        mut end: u64,
        back: bool,
        permissions: Permissions,
        visit: &mut impl FnMut(u64, &Frame) -> bool,
    ) -> bool {
        while start < end {
            let address = if back { end - PAGE_SIZE } else { start };
            let Some((base, range)) = self.range_entry(address) else {
                return false;
            };
            if range.permissions != permissions {
                return false;
            }
            let lo = start.max(base);
            let hi = end.min(range.end);
            let mut at = if back { hi } else { lo };
            while if back { at > lo } else { at < hi } {
                let address = if back { at - PAGE_SIZE } else { at };
                let Some(frame) = self.retained_in(range, address) else {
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
    pub(super) fn cached(&self, address: u64) -> Option<&Frame> {
        Self::cached_in(self.range(address)?, address)
    }
    fn cached_in(r: &Range, address: u64) -> Option<&Frame> {
        let shard = shard(address);
        let pointer = Arc::as_ptr(r.pages[shard].read().get(&address)?);
        // SAFETY: the frozen range owns every Arc until Snapshot teardown or a
        // unique joined replacement. Inserts never move/remove its Frame heap
        // objects. No mutable reference to a published Frame is constructed.
        Some(unsafe { &*pointer })
    }
    pub(super) fn get(&self, address: u64, access: Access) -> Result<Option<&Frame>, MemoryError> {
        self.get_inner(address, Some(access))
    }
    pub(crate) fn metadata(&self, address: u64) -> Result<Option<&Frame>, MemoryError> {
        self.get_inner(address, None)
    }
    fn get_inner(
        &self,
        address: u64,
        access: Option<Access>,
    ) -> Result<Option<&Frame>, MemoryError> {
        let base = address & !(PAGE_SIZE - 1);
        let Some(r) = self.range(base) else {
            return Ok(None);
        };
        self.get_in(r, address, access)
    }
    fn get_in<'a>(
        &'a self,
        r: &'a Range,
        address: u64,
        access: Option<Access>,
    ) -> Result<Option<&'a Frame>, MemoryError> {
        let base = address & !(PAGE_SIZE - 1);
        if let Some(access) = access {
            if !r.permissions.allows(access) {
                return Err(MemoryError::Permission { address, access });
            }
        }
        let shard = shard(base);
        if let Some(frame) = r.pages[shard].read().get(&base) {
            let pointer = Arc::as_ptr(frame);
            // SAFETY: immutable Snapshot ownership retains this insert-only
            // Frame cache; pruning requires no live View and bumps tlb_epoch.
            return Ok(Some(unsafe { &*pointer }));
        }
        let mut pages = r.pages[shard].write();
        let frame = pages.entry(base).or_insert_with(|| {
            // Existing metadata miss/publication only. No ordinary load/store
            // increments this and it is not a byte-change observation token.
            if !self.hardware && crate::acceleration::fast_paths() {
                self.frame_generation.fetch_add(1, Ordering::Relaxed);
            }
            if self.hardware {
                self.chunks
                    .write()
                    .entry(base / crate::HARDWARE_MAPPING_CHUNK_SIZE)
                    .or_insert_with(new_backing_identity);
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
                (!self.hardware && windows && !r.permissions.execute)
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
                .store(r.permissions.execute, Ordering::Relaxed);
            let frame = Arc::new(Frame {
                #[cfg(feature = "native-code")]
                lazy_cpu: std::sync::OnceLock::new(),
                write_error: None,
                base,
                root_frame: usize::MAX,
                permissions: r.permissions,
                code_revision: r.code_revision,
                data_revision: AtomicU64::new(0),
                backing_version: AtomicU64::new(0),
                backing_domain: None,
                native_retryable: std::sync::atomic::AtomicBool::new(r.permissions.write),
                native_one_shot: std::sync::atomic::AtomicBool::new(true),
                native_live_private: std::sync::atomic::AtomicBool::new(false),
                proc_anonymous: std::sync::atomic::AtomicBool::new(true),
                error: None,
                bytes,
                charge: resident.charge.clone(),
                direct: true,
                hardware_shared_export: true,
                hardware_track_writes: false,
                hardware_write_epoch: None,
                backed: false,
                has_backing: false,
                dynamic_code: r.permissions.execute && r.permissions.write,
                private_access: if private {
                    PrivateMode::Exclusive as u8
                        | if !r.permissions.write {
                            PrivateMode::ReadOnly as u8
                        } else {
                            0
                        }
                } else {
                    0
                },
            });
            if self.pending_enabled.load(Ordering::Relaxed) {
                self.pending_frames
                    .lock()
                    .unwrap()
                    .push(Arc::downgrade(&frame));
            }
            frame
        });
        let pointer = Arc::as_ptr(frame);
        drop(pages);
        // SAFETY: same retained immutable-frame ownership proof as cached().
        Ok(Some(unsafe { &*pointer }))
    }
}
impl Snapshot {
    #[inline]
    pub(super) fn frame_token(&self, token: usize) -> &Frame {
        if token & crate::anonymous::TOKEN != 0 {
            // SAFETY: pointers name this Snapshot's fixed-capacity explicit Frame
            // chunks or insertion-only anonymous cache. Epoch invalidation
            // precedes every joined move/replacement; live Views pin both.
            unsafe { &*((token & !crate::anonymous::TOKEN) as *const Frame) }
        } else {
            &self.frames[token]
        }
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
        assert!(anonymous.pending_frames.lock().unwrap().is_empty());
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
        assert_eq!(a.snapshot.anonymous.pending_frames.lock().unwrap().len(), 1);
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
                .lock()
                .unwrap()
                .is_empty());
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
        let ranges: Vec<_> = anonymous.ranges.values().collect();
        assert_eq!(ranges.len(), 2);
        assert!(Arc::ptr_eq(&ranges[0].pages, &ranges[1].pages));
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
