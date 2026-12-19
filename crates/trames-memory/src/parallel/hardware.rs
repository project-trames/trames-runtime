// SPDX-License-Identifier: GPL-3.0-or-later
//! Hardware aliases retain the same region, atomic and dirty-byte protocol.
use super::*;

/// One resolved fault. Publish write membership before exposing the new leaf.
pub struct HardwareAdmission {
    pub owner: Arc<dyn crate::HardwareStorage>,
    pub info: HardwarePageInfo,
    pub write: Option<crate::HardwareWriteFrame>,
}

pub use trames_execution::memory::revocation::HardwareMappingReset;

impl Snapshot {
    pub(super) fn refresh_mmu_all(&mut self) {
        if self.hardware {
            return;
        }
        let addresses: Slots<_> = self.pages.keys().copied().collect();
        self.refresh_mmu(addresses);
    }
    pub(super) fn refresh_mmu(&mut self, changed: impl IntoIterator<Item = u64>) {
        if self.hardware {
            return;
        }
        let granule = self.mmu.granule();
        if granule == 0 {
            return;
        }
        let groups: BTreeSet<_> = changed
            .into_iter()
            .map(|address| address & !(granule as u64 - 1))
            .collect();
        for base in groups {
            let mut permissions = None;
            let mut physical = Vec::new();
            for at in (base..base + granule as u64).step_by(PAGE_SIZE as usize) {
                let Some(&position) = self.pages.get(&at) else {
                    break;
                };
                let frame = &self.frames[position];
                if self.backed_pages.contains(&at)
                    || frame.error.is_some()
                    || permissions.is_some_and(|p| p != frame.permissions)
                {
                    break;
                }
                let storage = if let Some(bytes) = &frame.bytes.constant {
                    bytes.physical()
                } else {
                    frame.bytes.mutable().and_then(|bytes| bytes.physical())
                };
                let Some((mapping, offset)) = storage else {
                    break;
                };
                permissions = Some(frame.permissions);
                physical.push((mapping, offset, frame.root_frame));
            }
            self.mmu.update(base, permissions, &physical);
        }
    }
}
impl View {
    #[inline]
    pub(super) fn operand_translation(
        &self,
        address: u64,
        access: Access,
    ) -> Result<Translation, MemoryError> {
        let base = address & !(PAGE_SIZE - 1);
        let entry = self.translations.entry(base).get();
        if entry.matches(base, Translation::VALID | Translation::access_bit(access)) {
            return Ok(entry);
        }
        Memory::end(address, 1)?;
        self.frame_slow(address, access)?;
        Ok(self.translations.entry(base).get())
    }
    #[inline(always)]
    pub(super) fn mmu_read_entry<const N: usize>(
        &self,
        entry: Translation,
        offset: usize,
    ) -> Option<[u8; N]> {
        if entry.cpu == 0 {
            return None;
        }
        // SAFETY: only this immutable snapshot fills this view's TLB. The caller
        // proves one-page bounds; no mapping can change during a view's lifetime.
        let frame = self.snapshot.frame_token(entry.frame);
        let _guard = frame
            .bytes
            .mutable()
            .map(|_| self.request_guard(frame, offset, N, false))
            .transpose()
            .ok()?;
        // SAFETY: mutable physical bytes retain the exact same region guard;
        // constant frames cannot be mutated through any published view.
        unsafe { entry.read(offset) }
    }
    #[inline(always)]
    pub(super) fn mmu_write_entry<const N: usize>(
        &self,
        entry: Translation,
        offset: usize,
        bytes: [u8; N],
    ) -> bool {
        if entry.cpu == 0
            || entry.tag
                & (Translation::access_bit(Access::Write)
                    | Translation::access_bit(Access::Execute)
                    | Translation::RESIDENT)
                != (Translation::access_bit(Access::Write) | Translation::RESIDENT)
        {
            return false;
        }
        // SAFETY: same retained immutable snapshot and page-contained operand.
        let frame = self.snapshot.frame_token(entry.frame);
        let Some(_) = frame.bytes.mutable() else {
            return false;
        };
        let Ok(mut guard) = self.request_guard(frame, offset, N, false) else {
            return false;
        };
        if !frame.charge.write_ready() {
            return false;
        }
        // SAFETY: same guarded physical bytes back the protected alias. A failed
        // store leaves them unchanged and the checked path supplies the errno.
        if unsafe { entry.write(offset, bytes) } {
            self.changed(frame, &mut guard, offset, N);
            true
        } else {
            false
        }
    }
    pub(crate) fn mmu_read<const N: usize>(&self, address: u64) -> Option<[u8; N]> {
        let address = address & 0x00ffffffffffffff;
        let offset = address as usize & (PAGE_SIZE as usize - 1);
        if !matches!(N, 1 | 2 | 4 | 8 | 16) || N > PAGE_SIZE as usize - offset {
            return None;
        }
        let entry = self.operand_translation(address, Access::Read).ok()?;
        self.mmu_read_entry(entry, offset)
    }
}

#[cfg(test)]
impl View {
    pub(crate) fn test_operand_cpu(&self, address: u64) -> usize {
        self.operand_translation(address, Access::Read).unwrap().cpu
    }
}

impl View {
    /// Called before dispatch; frozen CPU aliases are bypassed because physical
    /// storage can be exported on demand under the original page region lock.
    pub fn execution_state<T: core::any::Any + Send + Sync>(&self) -> Option<Arc<T>> {
        let state: Arc<dyn core::any::Any + Send + Sync> =
            self.snapshot.execution_state.as_ref()?.clone();
        state.downcast().ok()
    }
    pub fn enable_hardware(&mut self) {
        self.private_mode = PrivateMode::Guarded;
        if !self.hardware_mode {
            self.clear_tlb();
        }
        self.hardware_mode = true;
    }
    /// Mapping identity is independent of ordinary data writes. The second
    /// token changes only at joined dirty publication, not at every CPU slice.
    pub fn hardware_view_version(&self) -> (u64, u64) {
        (
            self.snapshot
                .hardware_generation
                .max(self.snapshot.account.cow_epoch()),
            self.snapshot.hardware_writes.load(Ordering::Relaxed),
        )
    }
    /// Identity of frame publication words/allocation-epoch owners. Joined
    /// data commits retain it; frame membership edits advance its generation.
    /// Structural/COW mapping validation remains independent.
    pub fn hardware_publication(&self) -> crate::HardwarePublication {
        crate::HardwarePublication(self.snapshot.hardware_publication)
    }
    pub fn hardware_publication_matches(&self, token: &crate::HardwarePublication) -> bool {
        token.0 == self.snapshot.hardware_publication
    }
    /// Next mapped metadata interval, without materializing bytes or querying
    /// each page in an unmapped hole. Pure PROT_NONE reservations have no frame.
    pub fn next_mapped_range(&self, start: u64, end: u64) -> Option<core::ops::Range<u64>> {
        if start >= end {
            return None;
        }
        let anonymous = self.snapshot.anonymous.next_mapped_range(start, end);
        let mut pages = self.snapshot.pages.range((start & !(PAGE_SIZE - 1))..end);
        let Some((&base, _)) = pages.next() else {
            return anonymous;
        };
        let lo = base.max(start);
        if anonymous.as_ref().is_some_and(|r| r.start <= lo) {
            return anonymous;
        }
        let mut stop = base + PAGE_SIZE;
        for (&next, _) in pages {
            if next != stop || stop >= end {
                break;
            }
            stop += PAGE_SIZE;
        }
        Some(lo..stop.min(end))
    }
    /// Deltas after a previously observed mapping token. None means history
    /// expired or a full snapshot replacement: revalidate the cached mappings.
    pub fn hardware_mapping_changes(&self, since: u64) -> Option<impl Iterator<Item = u64> + '_> {
        Some(
            self.hardware_mapping_ranges(since)?
                .flat_map(|range| range.step_by(PAGE_SIZE as usize)),
        )
    }
    /// Bounded interval journal for hardware backends. Intersect with cached
    /// mappings rather than enumerating untouched pages in a large changed VMA.
    /// Intervals from different updates can overlap or arrive out of order.
    pub fn hardware_mapping_ranges(
        &self,
        since: u64,
    ) -> Option<impl Iterator<Item = core::ops::Range<u64>> + Clone + '_> {
        self.hardware_mapping_delta(since).ok()
    }
    /// Joined backends reconcile PTEs and writable tokens against one union.
    /// Root slots stay stable across vector compaction. A replaced publication
    /// domain, lost history or COW needs full revalidation of both indexes.
    pub fn hardware_sync_ranges(
        &self,
        since: u64,
        publication_domain: u64,
    ) -> Option<Vec<core::ops::Range<u64>>> {
        if since == u64::MAX || publication_domain != self.snapshot.hardware_publication.0 {
            return None;
        }
        let mut ranges: Vec<_> = self.hardware_mapping_ranges(since)?.collect();
        super::snapshot::merge_ranges(&mut ranges);
        Some(ranges)
    }
    /// Same journal lookup with a reason for full revalidation. Backends can
    /// attribute an existing fallback without another scan or guest query.
    pub fn hardware_mapping_delta(
        &self,
        since: u64,
    ) -> Result<impl Iterator<Item = core::ops::Range<u64>> + Clone + '_, HardwareMappingReset>
    {
        self.snapshot.hardware_changes.delta(
            since,
            self.snapshot.hardware_generation,
            self.snapshot.account.cow_epoch(),
        )
    }
    /// Persistent metadata stamp for the 2MiB chunk containing `address`.
    /// Unlike the bounded interval journal this survives arbitrarily many joined
    /// updates. None means no mapped page in the chunk. Full snapshot replacement
    /// changes every live stamp; removed chunks retain no tombstone or RAM owner.
    /// This is an invalidation hint only; page permissions/storage still come
    /// from hardware_page_info. No guest byte is loaded, allocated or charged.
    pub fn hardware_mapping_chunk_version(&self, address: u64) -> Option<u64> {
        self.mapping_chunk_version(address)
            .map(|version| version.max(self.snapshot.account.cow_epoch()))
    }
    pub(super) fn mapping_chunk_version(&self, address: u64) -> Option<u64> {
        let chunk = address / crate::HARDWARE_MAPPING_CHUNK_SIZE;
        if let Some(&version) = self.snapshot.hardware_chunks.get(&chunk) {
            return Some(version);
        }
        let cache = &self.hardware_chunks[(chunk & 15) as usize];
        let (key, version) = cache.get();
        if key == chunk {
            return Some(version);
        }
        if let Some(version) = self.snapshot.anonymous.chunk_version(chunk) {
            // Existing stamps are immutable while this View lives. First-touch
            // inserts only other entries; joined changes create fresh Views.
            // Never cache absence or the pre-materialization fallback stamp.
            cache.set((chunk, version));
            return Some(version);
        }
        let start = chunk * crate::HARDWARE_MAPPING_CHUNK_SIZE;
        self.snapshot
            .anonymous
            .overlaps(start, start + crate::HARDWARE_MAPPING_CHUNK_SIZE)
            .then_some(self.snapshot.hardware_generation)
    }
    pub(super) fn cached_hardware_frame(&self, address: u64) -> Option<&Frame> {
        if !self.hardware_mode {
            return None;
        }
        let entry = self.translations.entry(address).get();
        entry
            .matches(address, Translation::VALID)
            .then(|| self.snapshot.frame_token(entry.frame))
    }
    pub(super) fn remember_hardware_frame(&self, address: u64, frame: &Frame) {
        if !self.hardware_mode {
            return;
        }
        let permissions = frame.permissions.admitted(frame.admits_write());
        let mut entry = Translation::new(address, frame, permissions, false, 0);
        if frame.charge.write_ready() {
            entry.tag |= Translation::RESIDENT;
        }
        // Same frozen-snapshot ownership and permission bits as frame_slow.
        // Dynamic residency, code and backing versions are read from Frame.
        self.install_translation(entry);
    }
    /// Existing hardware bytes only: no source load, RAM allocation, quota charge
    /// or byte borrow. A fresh executor may prepare metadata for retained pages.
    /// The result preserves this View's permission/EOF model.
    pub fn retained_hardware_page(
        &self,
        address: u64,
    ) -> Option<(Arc<dyn crate::HardwareStorage>, HardwarePageInfo)> {
        if !self.hardware_mode {
            return None;
        }
        let frame = if let Some(frame) = self.cached_hardware_frame(address) {
            frame
        } else if let Some(&i) = self.snapshot.pages.get(&address) {
            &self.snapshot.frames[i]
        } else {
            self.pin_frame(self.snapshot.anonymous.retained(address)?)
        };
        let retained = Self::retained_frame(frame)?;
        self.remember_hardware_frame(address, frame);
        Some(retained)
    }
    fn retained_frame(
        frame: &Frame,
    ) -> Option<(Arc<dyn crate::HardwareStorage>, HardwarePageInfo)> {
        if frame.error.is_some() || !frame.charge.resident() || !frame.hardware_shared_export {
            return None;
        }
        let page = frame
            .bytes
            .mutable()
            .or_else(|| frame.bytes.hardware_constant.get())?;
        Some((page.retained_hardware()?, Self::hardware_info(frame).ok()?))
    }
    /// Retained neighbors in address order or reverse order, stopping at the
    /// first absent/changed frame. Bounds are page-aligned backend intervals.
    /// No IO, byte borrow, RAM charge or COW occurs.
    /// Explicit frames use a BTree cursor; anonymous spans resolve their range
    /// once. No range/cache lock is held across the hardware visitor.
    pub fn retained_hardware_neighbors(
        &self,
        start: u64,
        end: u64,
        back: bool,
        permissions: Permissions,
        mut visit: impl FnMut(u64, &Arc<dyn crate::HardwareStorage>, HardwarePageInfo) -> bool,
    ) {
        if !self.hardware_mode {
            return;
        }
        let mut cursor = if back { end } else { start };
        while if back { cursor > start } else { cursor < end } {
            let address = if back { cursor - PAGE_SIZE } else { cursor };
            let mut pages =
                self.snapshot
                    .pages
                    .range(if back { start..cursor } else { cursor..end });
            let mut next = if back {
                pages.next_back()
            } else {
                pages.next()
            };
            if next.is_some_and(|(&base, _)| base == address) {
                while let Some((&base, &index)) = next {
                    let expected = if back { cursor - PAGE_SIZE } else { cursor };
                    if base != expected {
                        break;
                    }
                    let frame = &self.snapshot.frames[index];
                    if frame.permissions != permissions {
                        return;
                    }
                    let Some((owner, info)) = Self::retained_frame(frame) else {
                        return;
                    };
                    self.remember_hardware_frame(base, frame);
                    if !visit(base, &owner, info) {
                        return;
                    }
                    cursor = if back { base } else { base + PAGE_SIZE };
                    next = if back {
                        pages.next_back()
                    } else {
                        pages.next()
                    };
                }
            } else {
                // Explicit frames override anonymous metadata (e.g. original
                // pins). Stop this anonymous span before the next such frame.
                let limit = next.map_or(if back { start } else { end }, |(&base, _)| {
                    if back {
                        base + PAGE_SIZE
                    } else {
                        base
                    }
                });
                let (lo, hi) = if back {
                    (limit, cursor)
                } else {
                    (cursor, limit)
                };
                if !self.snapshot.anonymous.retained_neighbors(
                    lo,
                    hi,
                    back,
                    permissions,
                    &mut |base, frame| {
                        let frame = self.pin_frame(frame);
                        let Some((owner, info)) = Self::retained_frame(frame) else {
                            return false;
                        };
                        self.remember_hardware_frame(base, frame);
                        visit(base, &owner, info)
                    },
                ) {
                    return;
                }
                cursor = limit;
            }
        }
    }
    pub fn hardware_write_frame(
        &self,
        address: u64,
    ) -> Result<crate::HardwareWriteFrame, MemoryError> {
        let frame = self.frame(address, Access::Write)?;
        if !frame.charge.write_ready() {
            return Err(MemoryError::InvalidRange);
        }
        Ok(self.write_token(frame))
    }
    fn write_token(&self, frame: &Frame) -> crate::HardwareWriteFrame {
        crate::HardwareWriteFrame {
            vm: self.snapshot.identity,
            base: frame.base,
            root: frame.root_frame,
            storage: frame
                .bytes
                .mutable()
                .map_or(frame.bytes.identity, |bytes| bytes.identity),
            publication: frame.hardware_track_writes,
            writers: if frame.hardware_writer_versions
                && !frame.bytes.executable.load(Ordering::Relaxed)
            {
                frame
                    .bytes
                    .mutable()
                    .filter(|p| !p.has_external_revision())
                    .map(|p| p.hardware_writers.get_or_publish(Default::default).clone())
            } else {
                None
            },
            epoch: frame.hardware_write_epoch.clone(),
        }
    }
    pub(crate) fn hardware_journal(&self) -> &Arc<DirtyPages> {
        &self.snapshot.dirty_pages
    }
    pub(crate) fn hardware_aliases(&self) -> bool {
        self.snapshot.has_aliases
    }
    pub(crate) fn arm_hardware_write(
        &self,
        token: &crate::HardwareWriteFrame,
    ) -> Result<(), MemoryError> {
        let position = self
            .snapshot
            .positions
            .get(token.root)
            .copied()
            .flatten()
            .ok_or(MemoryError::InvalidRange)?;
        let frame = &self.snapshot.frames[position];
        if token.vm != self.snapshot.identity
            || token.base != frame.base
            || !frame.permissions.write
            || !frame.hardware_writer_versions
            || !frame
                .bytes
                .mutable()
                .is_some_and(|p| p.identity == token.storage)
        {
            return Err(MemoryError::InvalidRange);
        }
        if let Some(error) = &frame.error {
            return Err(error.clone());
        }
        // Keep live smaps and native observers of other aliases up to date.
        frame.bytes.dirty.store(u64::MAX, Ordering::Relaxed);
        self.snapshot.dirty_pages.arm(token.root);
        Ok(())
    }
    pub fn mark_hardware_frame_write(
        &self,
        token: crate::HardwareWriteFrame,
    ) -> Result<(), MemoryError> {
        let frame = if let Some(frame) = self.cached_hardware_frame(token.base) {
            frame
        } else if token.root == usize::MAX {
            self.pin_frame(
                self.snapshot
                    .anonymous
                    .metadata(token.base)?
                    .ok_or(MemoryError::InvalidRange)?,
            )
        } else {
            let position = self
                .snapshot
                .positions
                .get(token.root)
                .copied()
                .flatten()
                .ok_or(MemoryError::InvalidRange)?;
            &self.snapshot.frames[position]
        };
        if token.vm != self.snapshot.identity
            || token.base != frame.base
            || token.storage
                != frame
                    .bytes
                    .mutable()
                    .map_or(frame.bytes.identity, |bytes| bytes.identity)
            || !frame.permissions.write
        {
            return Err(MemoryError::InvalidRange);
        }
        if let Some(error) = &frame.error {
            return Err(error.clone());
        }
        self.mark_hardware_frame(frame);
        Ok(())
    }
    /// Publish the executing CPU's current writable shared bindings in compact
    /// root-frame words. Mapping synchronization retires stale membership first.
    /// Preserve the original before-run metadata timing; no deferred bytes or
    /// whole-VM historical set. Host bounds/permissions still reject bad groups.
    pub fn mark_hardware_write_word(&self, word: usize, bits: u64) -> Result<(), MemoryError> {
        let dirty = &self.snapshot.dirty_pages;
        if word >= dirty.word_count() {
            return Err(MemoryError::InvalidRange);
        }
        struct Published<'a>(&'a DirtyPages, usize, u64);
        impl Drop for Published<'_> {
            fn drop(&mut self) {
                // Also retain an accepted prefix if a later member faults.
                self.0.mark_word(self.1, self.2);
            }
        }
        let mut published = Published(dirty, word, 0);
        let mut remaining = bits;
        while remaining != 0 {
            let bit = remaining.trailing_zeros() as usize;
            let position = self
                .snapshot
                .positions
                .get(word * 64 + bit)
                .copied()
                .flatten()
                .ok_or(MemoryError::InvalidRange)?;
            let frame = &self.snapshot.frames[position];
            if !frame.permissions.write || !frame.hardware_track_writes {
                return Err(MemoryError::InvalidRange);
            }
            if let Some(error) = &frame.error {
                return Err(error.clone());
            }
            frame.bytes.dirty.store(u64::MAX, Ordering::Relaxed);
            frame.bytes.version().fetch_add(1, Ordering::Relaxed);
            if frame.permissions.execute {
                frame.bytes.code_epoch.fetch_add(1, Ordering::Release);
            }
            published.2 |= 1 << bit;
            remaining &= remaining - 1;
        }
        Ok(())
    }
    pub fn hardware_page_info(&self, address: u64) -> Result<HardwarePageInfo, MemoryError> {
        if !address.is_multiple_of(PAGE_SIZE) {
            return Err(MemoryError::InvalidRange);
        }
        let frame = if let Some(frame) = self.cached_hardware_frame(address) {
            frame
        } else if let Some(&i) = self.snapshot.pages.get(&address) {
            &self.snapshot.frames[i]
        } else {
            self.pin_frame(
                self.snapshot
                    .anonymous
                    .metadata(address)?
                    .ok_or(MemoryError::Unmapped(address))?,
            )
        };
        let info = Self::hardware_info(frame)?;
        self.remember_hardware_frame(address, frame);
        Ok(info)
    }
    pub(super) fn hardware_info(frame: &Frame) -> Result<HardwarePageInfo, MemoryError> {
        if let Some(error) = &frame.error {
            return Err(error.clone());
        }
        if !frame.hardware_shared_export {
            return Err(MemoryError::BackingIo(95));
        }
        Ok(Self::describe_hardware(
            frame,
            Self::hardware_writable(frame),
        ))
    }
    fn describe_hardware(frame: &Frame, writable: bool) -> HardwarePageInfo {
        HardwarePageInfo {
            permissions: frame.permissions,
            storage_id: if frame.fork_source.is_some() {
                frame
                    .bytes
                    .loaded
                    .get()
                    .map_or(frame.bytes.identity, |p| p.identity)
            } else {
                frame.bytes.identity
            },
            instruction_revision: if frame.permissions.execute {
                (frame.code_revision, frame.bytes.instruction_revision())
            } else {
                (0, 0)
            },
            backing_version: frame.backing_version.load(Ordering::Relaxed),
            exclusive: frame
                .bytes
                .mutable()
                .is_some_and(|page| page.has_hardware_reservations()),
            writable,
        }
    }
    fn hardware_writable(frame: &Frame) -> bool {
        frame.permissions.write && frame.admits_write() && frame.charge.write_ready()
    }
    pub fn mark_hardware_write(&self, address: u64) -> Result<(), MemoryError> {
        let frame = self.frame(address, Access::Write)?;
        self.mark_hardware_frame(frame);
        Ok(())
    }
    /// An admitted writable private mapping may have stored directly into
    /// canonical RAM. No per-page byte/monitor counter or copyback is needed.
    /// Guest code stores retain their architectural IC/DC responsibility.
    pub fn mark_hardware_private_writes(&self) {
        // Monotonic while execution Views are live; only their joined commit
        // clears this bit. Readers need no byte fence, and the common already
        // dirty case must not bounce the snapshot's cache line between CPUs.
        let dirty = &self.snapshot.hardware_private_dirty;
        if !dirty.load(Ordering::Relaxed) {
            dirty.store(true, Ordering::Relaxed);
        }
    }
    pub(super) fn mark_hardware_frame(&self, frame: &Frame) {
        if let Some(epoch) = &frame.hardware_write_epoch {
            epoch.fetch_add(1, Ordering::Relaxed);
            self.mark_hardware_private_writes();
            return;
        }
        if !frame.hardware_track_writes {
            self.mark_hardware_private_writes();
            return;
        }
        frame.bytes.dirty.store(u64::MAX, Ordering::Relaxed);
        frame.bytes.version().fetch_add(1, Ordering::Relaxed);
        if frame.root_frame == usize::MAX {
            self.snapshot.anonymous_dirty.store(true, Ordering::Relaxed);
        } else {
            self.snapshot.dirty_pages.mark(frame.root_frame, false);
        }
        if frame.permissions.execute {
            frame.bytes.code_epoch.fetch_add(1, Ordering::Release);
        }
    }
    /// Immutable admission hint: bounded policies do no speculative range work
    /// on their existing 4KiB fault path.
    #[inline]
    pub fn hardware_ranges_enabled(&self) -> bool {
        self.snapshot.anonymous.native_allowed
    }
    /// Bind one untouched uniform anonymous chunk without creating its page
    /// graph or touching its bytes. Unlimited host-managed accounting can admit
    /// it, including cgroups without a finite ancestor limit. A returned extent
    /// is uniform private RW and belongs to the current COW epoch, so backends
    /// may install it directly as a block without a second metadata lookup.
    ///
    /// # Safety
    /// Same hardware-only View/retained-storage contract as page exports. The
    /// allocator supplies a fresh initialized demand-zero complete range.
    pub unsafe fn export_hardware_range(
        &self,
        address: u64,
        allocate: impl FnOnce() -> Result<Arc<dyn crate::HardwareRange>, MemoryError>,
    ) -> Result<Option<Arc<dyn crate::HardwareRange>>, MemoryError> {
        // SAFETY: identical admission and ownership contract.
        unsafe {
            self.export_hardware_extent(address, crate::HARDWARE_MAPPING_CHUNK_SIZE, allocate)
        }
    }
    /// Bind an aligned power-of-two run inside one mapping chunk. Backends
    /// may publish separate leaves for this owner, with the same RW/NX rights.
    ///
    /// # Safety
    /// Same as [Self::export_hardware_range]. The allocation covers exactly
    /// `len` demand-zero bytes and remains live until the last leaf retires.
    pub unsafe fn export_hardware_extent(
        &self,
        address: u64,
        len: u64,
        allocate: impl FnOnce() -> Result<Arc<dyn crate::HardwareRange>, MemoryError>,
    ) -> Result<Option<Arc<dyn crate::HardwareRange>>, MemoryError> {
        assert!(self.hardware_mode);
        if !len.is_power_of_two() || len <= PAGE_SIZE || len > crate::HARDWARE_MAPPING_CHUNK_SIZE {
            return Err(MemoryError::InvalidRange);
        }
        let base = address & !(len - 1);
        Memory::end(base, len)?;
        self.snapshot
            .anonymous
            .export_range(base, len as usize, Access::Write, allocate)
    }
    /// Retain an already admitted, uniform private RW native extent for an
    /// optional hardware block leaf. This creates/touches no guest page and
    /// refuses bounded, userfault, cgroup and post-admission COW obligations.
    pub fn hardware_block_range(&self, address: u64) -> Option<Arc<dyn crate::HardwareRange>> {
        if !self.hardware_mode || !self.hardware_ranges_enabled() {
            return None;
        }
        let len = crate::HARDWARE_MAPPING_CHUNK_SIZE;
        let base = address & !(len - 1);
        self.snapshot
            .anonymous
            .hardware_block_range(base, len as usize)
    }
    /// Export one admitted page from the same storage used by CPU/native/VFS.
    ///
    /// # Safety
    /// Every execution View of this VM uses hardware mode; coordinator mapping
    /// mutation and unpublished byte aliases are excluded until all Views join.
    /// PinnedBuffer actors retain this same SharedPage and its region/hardware gate.
    pub unsafe fn export_hardware_page(
        &self,
        address: u64,
        access: Access,
        allocate: impl FnOnce(Option<&[u8]>) -> Result<Arc<dyn crate::HardwareStorage>, MemoryError>,
    ) -> Result<(Arc<dyn crate::HardwareStorage>, HardwarePageInfo), MemoryError> {
        // SAFETY: inherited frozen-view contract; legacy callers refuse external imports.
        unsafe {
            self.export_hardware_page_with_mapping(address, access, allocate, |_| {
                Err(MemoryError::BackingIo(95))
            })
        }
    }
    /// Import stable file mappings without losing external display aliases.
    ///
    /// # Safety
    /// Same frozen-view contract as export_hardware_page; the importer retains
    /// and aliases the supplied allocation through the HardwareStorage gate.
    pub unsafe fn export_hardware_page_with_mapping(
        &self,
        address: u64,
        access: Access,
        allocate: impl FnOnce(Option<&[u8]>) -> Result<Arc<dyn crate::HardwareStorage>, MemoryError>,
        import: impl FnOnce(
            crate::SharedMapping,
        ) -> Result<Arc<dyn crate::HardwareStorage>, MemoryError>,
    ) -> Result<(Arc<dyn crate::HardwareStorage>, HardwarePageInfo), MemoryError> {
        if !address.is_multiple_of(PAGE_SIZE) {
            return Err(MemoryError::InvalidRange);
        }
        // SAFETY: inherited frozen-view and import contract.
        let admission = unsafe { self.admit_hardware_page(address, access, allocate, import) }?;
        Ok((admission.owner, admission.info))
    }
}

impl MappingRead<'_> {
    /// Split only when this is the sole active walker of the admitted mm.
    /// A sleeping task retains a View but cannot enter until withdrawal.
    /// Same-storage upgrades go through ordinary write admission instead.
    ///
    /// # Safety
    /// Every CPU must hold a mapping reader until it has detached its root.
    /// The caller owns the faulting CPU's tables. The callback must revoke
    /// dormant aliases synchronously. Replace the faulting leaf before
    /// resuming user code.
    /// allocate must return fresh, writable RAM initialized from its input.
    pub unsafe fn split_hardware_fork(
        &self,
        address: u64,
        allocate: impl FnOnce(Option<&[u8]>) -> Result<Arc<dyn crate::HardwareStorage>, MemoryError>,
        withdraw: impl FnOnce(u64),
    ) -> Result<Option<HardwareAdmission>, MemoryError> {
        if self.hardware_actors == HardwareActors::Unverified {
            return Ok(None);
        }
        let base = address & !(PAGE_SIZE - 1);
        let Some(frame) = self.cached_hardware_frame(base).or_else(|| {
            self.snapshot
                .pages
                .get(&base)
                .map(|&i| &self.snapshot.frames[i])
        }) else {
            return Ok(None);
        };
        if !frame.pending_fork()
            || frame.error.is_some()
            || frame.write_error.is_some()
            || !frame.permissions.write
        {
            return Ok(None);
        }
        let Some(source) = self.fork_write_source(frame) else {
            return Ok(None);
        };
        // Keep dormant RO leaves intact. Publish the same bytes here so
        // ordinary export can use this translation without resolving the
        // same fault, permission and original ownership a second time.
        if frame.fork_source.as_ref().unwrap().strong_count() == 1 {
            frame
                .charge
                .ensure_write()
                .map_err(|error| error.at_access(address))?;
            frame.bytes.loaded.get_or_publish(|| source.clone());
            self.remember_hardware_frame(base, frame);
            return Ok(None);
        }
        let copy = || {
            let owner = frame
                .charge
                .prepare_fork_storage(|| allocate(Some(&source.snapshot())))
                .map_err(|error| error.at_access(address))?;
            let split = Arc::new(SharedPage::from_hardware(owner.clone()));
            // A software write may have promoted the original storage if
            // the other mm exited while we acquired the physical charge.
            // Never replace that publication or expose the losing copy.
            if frame.bytes.loaded.set(split).is_err() {
                return Ok(None);
            }
            frame.bytes.dirty.store(u64::MAX, Ordering::Relaxed);
            self.snapshot.dirty_pages.mark(frame.root_frame, false);
            self.remember_hardware_frame(base, frame);
            withdraw(base);
            Ok(Some(HardwareAdmission {
                owner,
                info: View::describe_hardware(frame, true),
                write: Some(self.write_token(frame)),
            }))
        };
        if self.hardware_actors == HardwareActors::One {
            return copy();
        }
        // No other CPU can install an old leaf or reenter a dormant root
        // between publication and withdrawal. A busy reader falls back to
        // the normal mm request before either accounting or allocation.
        self.permit.try_exclusive(copy).unwrap_or(Ok(None))
    }
}

impl View {
    /// Resolve the actual fault byte once. The caller already normalized the
    /// ISA address. Keep the original offset for permission and source faults.
    ///
    /// # Safety
    /// As for export_hardware_page_with_mapping. The caller holds the mapping
    /// read scope and serializes leaf installation with competing faults.
    pub unsafe fn admit_hardware_page(
        &self,
        address: u64,
        access: Access,
        allocate: impl FnOnce(Option<&[u8]>) -> Result<Arc<dyn crate::HardwareStorage>, MemoryError>,
        import: impl FnOnce(
            crate::SharedMapping,
        ) -> Result<Arc<dyn crate::HardwareStorage>, MemoryError>,
    ) -> Result<HardwareAdmission, MemoryError> {
        assert!(self.hardware_mode);
        Memory::end(address, 1)?;
        let frame = self.frame(address, access)?;
        // A retained charge can outlive this particular deferred source.
        // Always resolve its bytes, even for an already paid translation.
        self.load_frame(frame, address)?;
        if access == Access::Write {
            // A private first write takes its COW lease directly. Do not
            // install an intermediate file read charge on a failed store.
            frame.charge.ensure_write()?;
        } else {
            // Even zero reads bind a physical slot on hardware.
            frame.charge.ensure()?;
        }
        if !frame.hardware_shared_export {
            return Err(MemoryError::BackingIo(95));
        }
        let page = if let Some(page) = frame.bytes.mutable() {
            page
        } else {
            frame.bytes.hardware_constant.get_or_publish(|| {
                Arc::new(SharedPage::new(
                    frame.bytes.constant.as_ref().expect("constant frame")[..]
                        .try_into()
                        .unwrap(),
                ))
            })
        };
        // SAFETY: hardware mode bypasses every old protected native alias and
        // retains only region-guarded byte actors for this frozen snapshot.
        let withdraw_code_proof = frame.permissions.execute
            && frame
                .bytes
                .mutable()
                .is_some_and(|page| page.owns_private_storage());
        let storage = if self.hardware_ranges_enabled() {
            unsafe {
                page.export_hardware_with_mapping(
                    |bytes| {
                        frame.charge.promote_native()?;
                        allocate(bytes)
                    },
                    |mapping| {
                        frame.charge.promote_native()?;
                        import(mapping)
                    },
                )
            }?
        } else {
            unsafe { page.export_hardware_with_mapping(allocate, import) }?
        };
        if withdraw_code_proof {
            // HardwareStorage permits host borrows outside the page's ordinary
            // byte observer. Withdraw the old VM-wide instruction proof once;
            // the JIT then checks this unobserved source without rescanning
            // unrelated proven pages on later returns.
            self.snapshot.ic_epoch.fetch_add(1, Ordering::Release);
        }
        // The same pinned frame supplies the dirty mark and the final code
        // revision. Never look the address up again after storage admission.
        // A read of a shared mapping is not a store. Keep its first leaf
        // read-only until a writer can register the publication token before
        // granting write access. Private pages need no dirty publication.
        let writable = Self::hardware_writable(frame)
            && (access == Access::Write
                || (!frame.hardware_track_writes && frame.hardware_write_epoch.is_none()));
        if writable {
            self.mark_hardware_frame(frame);
        }
        let info = Self::describe_hardware(frame, writable);
        let write = writable.then(|| self.write_token(frame));
        Ok(HardwareAdmission {
            owner: storage,
            info,
            write,
        })
    }
    /// Speculatively admit a neighbor page for hardware fault-around only if
    /// it is already loaded, charged, and exported as live `HardwareStorage`.
    /// Never allocates, charges quota, blocks on I/O, or triggers COW/UFFD.
    ///
    /// # Safety
    /// Caller holds the mapping read scope and serializes leaf installation.
    pub unsafe fn try_admit_existing_hardware_page(
        &self,
        address: u64,
        access: Access,
    ) -> Option<HardwareAdmission> {
        if !self.hardware_mode
            || access == Access::Write
            || self.snapshot.userfaults.is_some()
            || Memory::end(address, 1).is_err()
        {
            return None;
        }
        let base = address & !(PAGE_SIZE - 1);
        let anon_frame;
        let frame: &Frame = if let Some(&index) = self.snapshot.pages.get(&base) {
            &self.snapshot.frames[index]
        } else {
            anon_frame = self.snapshot.anonymous.cached(base)?;
            &anon_frame
        };
        if !frame.permissions.allows(access)
            || frame.error.is_some()
            || !frame.hardware_shared_export
            || (frame.bytes.source.is_some() && frame.bytes.loaded.get().is_none())
        {
            return None;
        }
        let storage = if let Some(page) = frame.bytes.mutable() {
            page.existing_live_hardware()?
        } else {
            frame
                .bytes
                .hardware_constant
                .get()?
                .existing_live_hardware()?
        };
        let writable = Self::hardware_writable(frame)
            && !frame.hardware_track_writes
            && frame.hardware_write_epoch.is_none();
        if writable {
            self.mark_hardware_frame(frame);
        }
        let info = Self::describe_hardware(frame, writable);
        let write = writable.then(|| self.write_token(frame));
        Some(HardwareAdmission {
            owner: storage,
            info,
            write,
        })
    }
}
