// SPDX-License-Identifier: GPL-3.0-or-later
//! Concurrent anonymous VMA index; metadata exists only for reached pages.
use super::*;
use core::sync::atomic::AtomicBool;
use trames_shared::{
    intervals::Index as Table,
    state::{Catalog, SingleWriter},
};

type FrameCache = [Catalog<Table<Arc<Frame>>>; 64];
fn shard(base: u64) -> usize {
    ((base >> 12) ^ (base >> 18)) as usize & 63
}

#[derive(Clone)]
struct Range {
    end: u64,
    permissions: Permissions,
    code_revision: u64,
    provider: Option<u64>,
    store: Arc<crate::anonymous::Store>,
    pages: Arc<FrameCache>,
    // A live cohort that has admitted writable bytes must never turn a later
    // read-only descriptor into an unguarded immutable Rust byte borrow.
    mutable_cohort: bool,
}
pub(crate) struct Anonymous {
    live: Option<Arc<Index>>,
    code_epoch: Arc<AtomicU64>,
    hardware: bool,
    pub(super) native_allowed: bool,
    // Performance-only cold Frame publication generation, not a store counter.
    frame_generation: AtomicU64,
    pending_enabled: core::sync::atomic::AtomicBool,
    pending_frames: Catalog<Table<Weak<Frame>>>,
    chunks: Catalog<Table<u64>>,
    executable_ranges: usize,
    mmu: mmu::Pool,
    space: u64,
    pub(super) report: crate::MemoryReport,
    #[cfg(feature = "native-code")]
    cpu: mmu::Lazy,
}
/// One execution index for frozen and subsequently published anonymous VMAs.
/// Destructive live edits use gate.write(); failed translations/export/install
/// use gate.read(). Published Range/Frame addresses retire through the Snapshot
/// mapping epochs, independently of hardware TLB retirement.
#[derive(Default)]
pub(crate) struct Index {
    ranges: SingleWriter<Table<Arc<Range>>>,
    non_empty: AtomicBool,
    pub(super) gate: Arc<mapping::Gate>,
}
impl Index {
    pub(crate) fn publish(&self, base: u64, source: &crate::anonymous::Range) {
        let range = Arc::new(Anonymous::freeze_range(source, None));
        self.ranges.edit(|ranges| {
            assert!(
                ranges.insert(base, range).is_none(),
                "additions never replace a live range"
            );
        });
        self.non_empty.store(true, Ordering::Release);
    }
    fn range_entry(&self, address: u64) -> Option<(u64, Arc<Range>)> {
        if !self.non_empty.load(Ordering::Acquire) {
            return None;
        }
        let ranges = self.ranges.read();
        ranges
            .range(..=address)
            .next_back()
            .filter(|(_, r)| address < r.end)
            .map(|(&base, range)| (base, range.clone()))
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
    pub(super) fn permits_software_protect(
        &self,
        start: u64,
        end: u64,
        permissions: Permissions,
    ) -> bool {
        !permissions.write
            || self
                .overlapping(start, end)
                .iter()
                .all(|(_, r)| r.mutable_cohort)
    }
    #[inline]
    fn live(&self) -> &Arc<Index> {
        self.live.as_ref().expect("live anonymous index")
    }
    pub(super) fn index(&self) -> &Arc<Index> {
        self.live()
    }

    pub(super) fn published_changes(
        &self,
        source: &crate::anonymous::Anonymous,
        changes: &[core::ops::Range<u64>],
    ) -> bool {
        changes.iter().all(|change| {
            source
                .overlapping(change.start, change.end)
                .into_iter()
                .all(|(base, range)| {
                    let mut at = base.max(change.start);
                    let end = range.end.min(change.end);
                    while at < end {
                        let Some(old) = self.range(at) else {
                            return false;
                        };
                        if !Arc::ptr_eq(&old.store, &range.store)
                            || old.permissions != range.page.permissions
                            || old.code_revision != range.page.instruction_revision
                        {
                            return false;
                        }
                        at = end.min(old.end);
                    }
                    true
                })
        })
    }

    /// Writer held; replace only the affected VMA neighborhood. No tombstone
    /// overlay and no second lookup domain: additive and destructive edits both
    /// publish directly into this execution index.
    pub(super) fn replace_live(
        &self,
        current: &crate::anonymous::Anonymous,
        start: u64,
        end: u64,
        preserve_frames: bool,
    ) -> Vec<mapping::Owner> {
        let mut lo = start;
        let mut hi = end;
        loop {
            let previous = (lo, hi);
            for (base, range) in self.overlapping(lo, hi) {
                lo = lo.min(base);
                hi = hi.max(range.end);
            }
            for (base, range) in current.overlapping(lo, hi) {
                lo = lo.min(base);
                hi = hi.max(range.end);
            }
            if previous == (lo, hi) {
                break;
            }
        }
        let previous = self.overlapping(lo, hi);
        // Keep cache publication and index replacement in the same custody.
        // A host/native Frame miss holds the read side through its insertion;
        // no late old Frame can appear after the retirement set was collected.
        let mut retired: Vec<mapping::Owner> = Vec::new();
        let mut caches = BTreeSet::new();
        let mut old_frames = Vec::new();
        for (_, range) in &previous {
            if !caches.insert(Arc::as_ptr(&range.pages)) {
                continue;
            }
            for shard in range.pages.iter() {
                // Destructive admission excludes late insertions. Do not
                // allocate replacement Guest roots for untouched shards.
                if !shard.inspect(|frames| frames.range(start..end).next().is_some()) {
                    continue;
                }
                let removed = shard.edit(|frames| {
                    let addresses: Vec<_> =
                        frames.range(start..end).map(|(&base, _)| base).collect();
                    addresses
                        .into_iter()
                        .map(|base| frames.remove(&base).unwrap())
                        .collect::<Vec<_>>()
                });
                for frame in removed {
                    if preserve_frames {
                        old_frames.push(frame.clone());
                    }
                    retired.push(frame);
                }
            }
        }
        let replacements: Vec<_> = current
            .overlapping(lo, hi)
            .into_iter()
            .map(|(base, range)| {
                let old = previous
                    .iter()
                    .find(|(a, r)| *a <= base && base < r.end)
                    .map(|(_, r)| r.as_ref());
                let mut next = Self::freeze_range(range, old);
                // Live discard replaces storage, not the access protocol of
                // this VMA. A formerly writable range temporarily under RO
                // must keep guarded reads even on its new, empty store. Never
                // carry frames or permissions across a storage replacement.
                if base >= start
                    && next.end <= end
                    && old.is_some_and(|old| {
                        old.mutable_cohort
                            && next.end <= old.end
                            && !Arc::ptr_eq(&old.store, &next.store)
                    })
                {
                    next.mutable_cohort = true;
                }
                (base, Arc::new(next))
            })
            .collect();
        for frame in old_frames {
            if let Some((_, range)) = replacements
                .iter()
                .find(|(base, range)| *base <= frame.base && frame.base < range.end)
            {
                let next = Arc::new(frame.with_permissions(range.permissions));
                drop(
                    range.pages[shard(frame.base)]
                        .edit(|pages| pages.insert(frame.base, next.clone())),
                );
            }
        }
        self.live().ranges.edit(|ranges| {
            for (base, _) in previous {
                retired.push(ranges.remove(&base).expect("original live range"));
            }
            for (base, range) in replacements {
                ranges.insert(base, range);
            }
        });
        self.live()
            .non_empty
            .store(!self.live().ranges.read().is_empty(), Ordering::Release);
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
        let mut cursor = 0;
        loop {
            let next = self
                .live()
                .ranges
                .read()
                .range(cursor..)
                .next()
                .map(|(_, range)| range.clone());
            let Some(range) = next else { break };
            cursor = range.end;
            if range.provider.is_some() {
                continue;
            }
            for shard in range.pages.iter() {
                drop(shard.edit(core::mem::take));
            }
        }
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
                let frames = shard.inspect(Clone::clone);
                for (_, frame) in &frames {
                    visit(frame);
                }
            }
        };
        let ranges = self.live().ranges.read().clone();
        for (_, item) in &ranges {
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
        self.live()
            .ranges
            .read()
            .last_key_value()
            .is_some_and(|(_, r)| address < r.end)
    }
    fn freeze_range(source: &crate::anonymous::Range, previous: Option<&Range>) -> Range {
        #[cfg(test)]
        crate::anonymous::note_index_visit();
        Range {
            end: source.end,
            permissions: source.page.permissions,
            provider: source.page.backing.as_ref().map(|_| source.page.mapping),
            code_revision: source.page.instruction_revision,
            store: source.store.clone(),
            mutable_cohort: source.page.permissions.write
                || previous.is_some_and(|old| {
                    old.mutable_cohort && Arc::ptr_eq(&old.store, &source.store)
                }),
            pages: previous
                .filter(|old| {
                    old.end >= source.end
                        && old.permissions == source.page.permissions
                        && old.code_revision == source.page.instruction_revision
                        && Arc::ptr_eq(&old.store, &source.store)
                })
                .map(|old| old.pages.clone())
                .unwrap_or_else(|| Arc::new(core::array::from_fn(|_| Catalog::default()))),
        }
    }
    pub(super) fn freeze(
        memory: &mut Memory,
        epoch: Arc<AtomicU64>,
        hardware: bool,
        _mmu: &mmu::Pool,
    ) -> Self {
        let mut ranges = Table::default();
        let mut executable_ranges = 0;
        for (&base, r) in &memory.anonymous.ranges {
            executable_ranges += usize::from(r.page.permissions.execute);
            ranges.insert(base, Arc::new(Self::freeze_range(r, None)));
        }
        // A full publication creates a new index; retained earlier Snapshots
        // keep their own mapping generation. Incremental joined refresh below
        // reuses unchanged caches instead.
        memory.anonymous.live = Arc::new(Index {
            non_empty: AtomicBool::new(!ranges.is_empty()),
            ranges: SingleWriter::new(ranges),
            gate: Arc::default(),
        });
        Self {
            mmu: _mmu.clone(),
            space: memory.identity,
            report: memory.memory_report(),
            #[cfg(feature = "native-code")]
            cpu: mmu::Lazy::default(),
            live: Some(memory.anonymous.live.clone()),
            executable_ranges,
            code_epoch: epoch,
            hardware,
            native_allowed: memory.account.native_allowed(),
            frame_generation: AtomicU64::new(0),
            pending_enabled: core::sync::atomic::AtomicBool::new(false),
            pending_frames: Default::default(),
            chunks: Catalog::default(),
        }
    }
    fn overlapping(&self, start: u64, end: u64) -> Vec<(u64, Arc<Range>)> {
        let ranges = self.live().ranges.read();
        let mut out = Vec::new();
        if let Some((&base, r)) = ranges.range(..start).next_back() {
            if r.end > start {
                out.push((base, r.clone()));
            }
        }
        out.extend(ranges.range(start..end).map(|(&base, r)| (base, r.clone())));
        out
    }
    // No current Snapshot View is live. Other generations retain their own
    // immutable index; byte/frame owners can be shared through unchanged ranges.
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
        if !Arc::ptr_eq(self.live(), &current.live) {
            // This is the original unique, joined refresh only. Old generation
            // owners remain independent; additive entries already in the new
            // index win until the affected windows are reconciled below.
            let mut old_live = self.live.take().expect("live anonymous index");
            let mut base_table = if let Some(old_mut) = Arc::get_mut(&mut old_live) {
                old_mut.ranges.take_exclusive()
            } else {
                old_live.ranges.read().clone()
            };
            drop(old_live);
            let mut non_empty = false;
            let merge = |next: &mut Table<Arc<Range>>| {
                if next.is_empty() {
                    *next = core::mem::take(&mut base_table);
                } else {
                    let additions = core::mem::take(next);
                    for (&base, range) in additions.iter() {
                        base_table.insert(base, range.clone());
                    }
                    *next = core::mem::take(&mut base_table);
                }
                non_empty = !next.is_empty();
            };
            if let Some(live) = Arc::get_mut(&mut current.live) {
                live.ranges.edit_exclusive(merge);
                live.non_empty.store(non_empty, Ordering::Release);
            } else {
                current.live.ranges.edit(merge);
                current.live.non_empty.store(non_empty, Ordering::Release);
            }
            self.live = Some(current.live.clone());
        }
        if changes.is_empty() {
            return;
        }
        let mut windows: Vec<core::ops::Range<u64>> = Vec::new();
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
            windows.push(start..end);
        }
        if windows.is_empty() {
            return;
        }
        windows.sort_unstable_by_key(|w| w.start);
        let mut merged: Vec<core::ops::Range<u64>> = Vec::with_capacity(windows.len());
        for w in windows {
            if let Some(last) = merged.last_mut() {
                if w.start <= last.end {
                    last.end = last.end.max(w.end);
                    continue;
                }
            }
            merged.push(w);
        }
        let mut batches = Vec::with_capacity(merged.len());
        for window in merged {
            let replacements: Vec<_> = current
                .overlapping(window.start, window.end)
                .into_iter()
                .map(|(base, r)| {
                    (
                        base,
                        Arc::new(Self::freeze_range(r, self.base_range(base).as_deref())),
                    )
                })
                .collect();
            batches.push((window, replacements));
        }
        // Detach our duplicate Arc so `current.live` drops from strong_count == 2
        // to 1 whenever no external View or fork peer holds this Index, enabling
        // zero-clone in-place Ordered updates.
        let detached = self.live.take();
        drop(detached);
        let mut exec_delta: isize = 0;
        let mut non_empty = false;
        let apply = |ranges: &mut Table<Arc<Range>>| {
            for (window, replacements) in batches {
                let keys: Vec<_> = ranges.range(window).map(|(&base, _)| base).collect();
                for base in keys {
                    exec_delta -= isize::from(ranges.remove(&base).unwrap().permissions.execute);
                }
                for (base, r) in replacements {
                    exec_delta += isize::from(r.permissions.execute);
                    ranges.insert(base, r);
                }
            }
            non_empty = !ranges.is_empty();
        };
        if let Some(live) = Arc::get_mut(&mut current.live) {
            live.ranges.edit_exclusive(apply);
            live.non_empty.store(non_empty, Ordering::Release);
        } else {
            current.live.ranges.edit(apply);
            current.live.non_empty.store(non_empty, Ordering::Release);
        }
        self.executable_ranges = self
            .executable_ranges
            .checked_add_signed(exec_delta)
            .expect("executable anonymous range count");
        self.live = Some(current.live.clone());
    }
    pub(super) fn hardware_block_range(
        &self,
        base: u64,
        len: usize,
    ) -> Option<Arc<dyn crate::HardwareRange>> {
        let r = self.range(base)?;
        if r.provider.is_some()
            || base.checked_add(len as u64)? > r.end
            || r.permissions != Permissions::RW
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
        if r.provider.is_some()
            || base.checked_add(len as u64).is_none_or(|end| end > r.end)
            || r.permissions != Permissions::RW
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
        let live = self.live().ranges.read().clone();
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
            let mut seen = BTreeSet::new();
            for (_, range) in self.overlapping(change.start, change.end) {
                if !seen.insert(Arc::as_ptr(&range.pages) as usize) {
                    continue;
                }
                #[cfg(test)]
                crate::anonymous::note_prune_scope();
                let mut released = Vec::new();
                for shard in range.pages.iter() {
                    let pages = shard.inspect(Clone::clone);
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
                // Keep native reclamation contiguous across the 64 cache shards.
                // Destruction may invoke a host allocator; hold no shard lock.
                released.sort_unstable_by_key(|(base, _)| *base);
                for (_, page) in released {
                    drop(page);
                }
            }
        }
    }
    fn base_range(&self, address: u64) -> Option<Arc<Range>> {
        self.range(address)
    }
    fn range_entry(&self, address: u64) -> Option<(u64, Arc<Range>)> {
        self.live().range_entry(address)
    }
    fn range(&self, address: u64) -> Option<Arc<Range>> {
        self.range_entry(address).map(|(_, r)| r)
    }
    pub(super) fn next_mapped_range(&self, start: u64, end: u64) -> Option<core::ops::Range<u64>> {
        let ranges = self.live().ranges.read();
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
                    .live()
                    .ranges
                    .read()
                    .range(at..end)
                    .next()
                    .map_or(end, |(&base, _)| base);
            }
        }
        Ok(())
    }
    pub(super) fn overlaps(&self, start: u64, end: u64) -> bool {
        self.live().overlaps(start, end)
    }
    pub(super) fn executable(&self) -> bool {
        self.executable_ranges != 0
    }
    pub(super) fn retained(&self, address: u64) -> Option<Arc<Frame>> {
        let range = self.range(address)?;
        self.retained_in(&range, address)
    }
    fn retained_in(&self, range: &Range, address: u64) -> Option<Arc<Frame>> {
        if let Some(frame) = Self::cached_in(range, address) {
            return Some(frame);
        }
        let resident = range.store.lookup(address)?;
        if !resident.charge.resident() || resident.bytes.retained_hardware().is_none() {
            return None;
        }
        let _scope = self.live().gate.enter()?;
        let current = self.range(address)?;
        if !Arc::ptr_eq(&range.store, &current.store)
            || range.permissions != current.permissions
            || range.code_revision != current.code_revision
        {
            return None;
        }
        self.get_in(&current, address, None).ok().flatten()
    }
    /// Visit one direction with one range lookup per contiguous anonymous span.
    /// The retained frame cache releases its shard lock before calling the visitor.
    pub(super) fn retained_neighbors(
        &self,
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
            if range.permissions != permissions {
                return false;
            }
            let lo = start.max(base);
            let hi = end.min(range.end);
            let mut at = if back { hi } else { lo };
            while if back { at > lo } else { at < hi } {
                let address = if back { at - PAGE_SIZE } else { at };
                let Some(frame) = self.retained_in(&range, address) else {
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
        let range = self.range(address)?;
        Self::cached_in(&range, address)
    }
    fn cached_in(r: &Range, address: u64) -> Option<Arc<Frame>> {
        r.pages[shard(address)].inspect(|pages| pages.get(&address).cloned())
    }
    pub(super) fn get(
        &self,
        address: u64,
        access: Access,
    ) -> Result<Option<Arc<Frame>>, MemoryError> {
        self.get_inner(address, Some(access))
    }
    pub(crate) fn metadata(&self, address: u64) -> Result<Option<Arc<Frame>>, MemoryError> {
        self.get_inner(address, None)
    }
    fn get_inner(
        &self,
        address: u64,
        access: Option<Access>,
    ) -> Result<Option<Arc<Frame>>, MemoryError> {
        let base = address & !(PAGE_SIZE - 1);
        let _scope = self
            .live()
            .gate
            .enter()
            .ok_or_else(|| PageWait::resource(self.live().gate.clone()).fault(address))?;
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
            if !r.permissions.allows(access) {
                return Err(MemoryError::Permission { address, access });
            }
        }
        if let Some(mapping) = r.provider {
            return Err(self.report.demand(address, mapping));
        }
        let pages = &r.pages[shard(base)];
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
            lazy_cpu: trames_shared::Published::new(),
            write_error: None,
            fork_source: None,
            base,
            root_frame: usize::MAX,
            permissions: r.permissions,
            code_revision: r.code_revision,
            data_revision: AtomicU64::new(0),
            backing_version: AtomicU64::new(0),
            backing_domain: None,
            native_retryable: core::sync::atomic::AtomicBool::new(r.permissions.write),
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
            dynamic_code: r.permissions.execute && r.permissions.write,
            private_access: if private {
                PrivateMode::Exclusive as u8
                    | if !r.mutable_cohort {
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
                        anonymous.get(base, Access::Read).unwrap().unwrap()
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
        let index = anonymous.live().ranges.read();
        let ranges: Vec<_> = index.iter().map(|(_, range)| range).collect();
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
