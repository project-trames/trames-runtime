// SPDX-License-Identifier: GPL-3.0-or-later
//! Hardware aliases retain the same region, atomic and dirty-byte protocol.
use super::*;
use trames_execution::memory::changes::TableRefresh;

/// One resolved fault. Publish write membership before exposing the new leaf.
pub struct HardwareAdmission {
    pub owner: Arc<dyn crate::HardwareStorage>,
    pub info: HardwarePageInfo,
    pub write: Option<crate::HardwareWriteFrame>,
}

pub use trames_execution::memory::revocation::HardwareMappingReset;

/// One fault or observation. Materialized pages carry provider, COW and
/// shared write state. An anonymous PTE needs only the original resident
/// and the attributes resolved under mm admission. Neither survives here
/// beyond the call. The backend retains the actual storage until withdrawal.
enum HardwarePage<'a> {
    Materialized(&'a Frame),
    Private(crate::anonymous::Physical),
}
impl HardwarePage<'_> {
    fn charge(&self) -> &Charge {
        match self {
            Self::Materialized(frame) => &frame.charge,
            Self::Private(page) => &page.resident.charge,
        }
    }
    fn mutable(&self) -> Option<&Arc<SharedPage>> {
        match self {
            Self::Materialized(frame) => frame.bytes.mutable(),
            Self::Private(page) => Some(&page.bytes),
        }
    }
    fn permissions(&self) -> Permissions {
        match self {
            Self::Materialized(frame) => frame.permissions,
            Self::Private(page) => page.permissions,
        }
    }
    fn writable(&self) -> bool {
        self.permissions().write
            && self.charge().write_ready()
            && match self {
                Self::Materialized(frame) => frame.admits_write(),
                Self::Private(page) => !page.shared,
            }
    }
    fn describe(&self, writable: bool) -> HardwarePageInfo {
        match self {
            Self::Materialized(frame) => View::describe_hardware(frame, writable),
            Self::Private(page) => {
                let bytes = &page.bytes;
                HardwarePageInfo {
                    permissions: page.permissions,
                    storage_id: bytes.identity,
                    instruction_revision: if page.permissions.execute {
                        (page.code_revision, bytes.revision())
                    } else {
                        (0, 0)
                    },
                    backing_version: 0,
                    exclusive: bytes.has_hardware_reservations(),
                    writable,
                }
            }
        }
    }
    fn token(&self, view: &View) -> crate::HardwareWriteFrame {
        match self {
            Self::Materialized(frame) => view.write_token(frame),
            Self::Private(page) => crate::HardwareWriteFrame {
                vm: view.snapshot.identity,
                base: page.base,
                root: usize::MAX,
                storage: page.bytes.identity,
                publication: false,
                writers: None,
                epoch: None,
            },
        }
    }
    fn mark(&self, view: &View) {
        match self {
            Self::Materialized(frame) => view.mark_hardware_frame(frame),
            Self::Private(_) => view.mark_hardware_private_writes(),
        }
    }
    fn admit(
        &self,
        view: &View,
        owner: Arc<dyn crate::HardwareStorage>,
        access: Access,
    ) -> HardwareAdmission {
        // A shared read remains read-only until a writer can register the
        // publication token. Private bytes need no per-page copyback.
        let writable = self.writable()
            && (access == Access::Write
                || match self {
                    Self::Materialized(frame) => {
                        !frame.hardware_track_writes && frame.hardware_write_epoch.is_none()
                    }
                    Self::Private(_) => true,
                });
        if writable {
            self.mark(view);
        }
        HardwareAdmission {
            owner,
            info: self.describe(writable),
            write: writable.then(|| self.token(view)),
        }
    }
    fn retained(&self) -> Option<(Arc<dyn crate::HardwareStorage>, HardwarePageInfo)> {
        if !self.charge().resident() {
            return None;
        }
        let page = match self {
            Self::Materialized(frame) if frame.error.is_none() && frame.hardware_shared_export => {
                frame
                    .bytes
                    .mutable()
                    .or_else(|| frame.bytes.hardware_constant.get())?
            }
            Self::Materialized(_) => return None,
            Self::Private(page) => &page.bytes,
        };
        Some((page.retained_hardware()?, self.describe(self.writable())))
    }
}

impl View {
    /// Backing format and execution are independent. Only an actor
    /// explicitly admitted here can participate in hardware COW.
    pub fn enable_hardware(&mut self) {
        self.select_hardware(false);
    }
    /// JIT fastmem shares the hardware page protocol, but still needs
    /// software operand translation for instructions outside native blocks.
    pub fn enable_fastmem(&mut self) {
        self.select_hardware(true);
    }
    fn select_hardware(&mut self, software: bool) {
        if self.hardware_mode && self.operands.is_some() == software {
            return;
        }
        if self.operands.is_some() || self.hardware_mode {
            self.clear_tlb();
        }
        self.raw_enabled = false;
        self.private_mode = PrivateMode::Guarded;
        self.hardware_mode = true;
        if software {
            // No software translation survived clear_tlb. Acquire the new
            // reader before accepting any spare fastmem translations.
            self.operands
                .get_or_insert_with(|| translation::ActiveOperands::acquire(&self.snapshot));
            self.refresh_mappings();
        } else if let Some(active) = self.operands.take() {
            self.snapshot
                .translations()
                .mapping
                .unregister(&active.actor);
        }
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
        let mut pages = self.snapshot.entries((start & !(PAGE_SIZE - 1))..end);
        let Some((base, _)) = pages.next() else {
            return anonymous;
        };
        let lo = base.max(start);
        if anonymous.as_ref().is_some_and(|r| r.start <= lo) {
            return anonymous;
        }
        let mut stop = base + PAGE_SIZE;
        for (next, _) in pages {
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
        self.joined_ranges(since, publication_domain).ok()
    }

    fn joined_ranges(
        &self,
        since: u64,
        publication_domain: u64,
    ) -> Result<Vec<core::ops::Range<u64>>, HardwareMappingReset> {
        if since == u64::MAX || publication_domain != self.snapshot.hardware_publication.0 {
            return Err(HardwareMappingReset::Snapshot);
        }
        let mut ranges: Vec<_> = self.hardware_mapping_delta(since)?.collect();
        super::snapshot::merge_ranges(&mut ranges);
        Ok(ranges)
    }

    /// Only the installed execution state receives joined edits. A replaced
    /// root, a different observer, COW or a change of block eligibility
    /// cannot rely on that table's local edit history.
    pub fn hardware_table_refresh<T: crate::ExecutionState>(
        &self,
        owner: &T,
        since: u64,
        publication_domain: u64,
        ranges_enabled: bool,
    ) -> TableRefresh {
        if ranges_enabled != self.hardware_ranges_enabled()
            || !self.mm().uses_execution_state(owner)
        {
            return TableRefresh::All;
        }
        match self.joined_ranges(since, publication_domain) {
            Ok(ranges) => TableRefresh::Ranges(ranges),
            Err(HardwareMappingReset::HistoryExpired | HardwareMappingReset::OversizedChange)
                if since < self.snapshot.hardware_generation =>
            {
                TableRefresh::Expired { since }
            }
            Err(_) => TableRefresh::All,
        }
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
    /// Test a table span without constructing the whole first contiguous run.
    /// No bytes are populated, charged, or exported.
    pub fn has_mapping_in(&self, start: u64, end: u64) -> bool {
        start < end
            && (self
                .snapshot
                .anonymous
                .next_mapped_range(start, end)
                .is_some()
                || self
                    .snapshot
                    .entries((start & !(PAGE_SIZE - 1))..end)
                    .next()
                    .is_some())
    }

    pub(super) fn cached_hardware_frame(&self, address: u64) -> Option<&Frame> {
        if !self.hardware_mode {
            return None;
        }
        let entry = self.operands.as_ref()?.entry(address).get();
        entry
            .matches(address, Translation::VALID)
            .then(|| self.snapshot.frame_token(entry.frame))
    }
    pub(super) fn remember_hardware_frame(&self, address: u64, frame: &Frame) {
        if !self.hardware_mode || self.operands.is_none() {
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
        } else if let Some(frame) = self.snapshot.explicit(address) {
            frame
        } else {
            let page = self.snapshot.anonymous.retained(self.mm(), address)?;
            return HardwarePage::Private(page).retained();
        };
        let retained = HardwarePage::Materialized(frame).retained()?;
        self.remember_hardware_frame(address, frame);
        Some(retained)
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
            let mut pages = self
                .snapshot
                .entries(if back { start..cursor } else { cursor..end });
            let mut next = if back {
                pages.next_back()
            } else {
                pages.next()
            };
            if next.is_some_and(|(base, _)| base == address) {
                while let Some((base, frame)) = next {
                    let expected = if back { cursor - PAGE_SIZE } else { cursor };
                    if base != expected {
                        break;
                    }
                    if frame.permissions != permissions {
                        return;
                    }
                    let Some((owner, info)) = HardwarePage::Materialized(frame).retained() else {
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
                let limit = next.map_or(if back { start } else { end }, |(base, _)| {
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
                    self.mm(),
                    lo,
                    hi,
                    back,
                    permissions,
                    &mut |base, page| {
                        let Some((owner, info)) = HardwarePage::Private(page).retained() else {
                            return false;
                        };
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
        let page = self.hardware_access(address, Access::Write)?;
        if !page.charge().write_ready() {
            return Err(MemoryError::InvalidRange);
        }
        Ok(page.token(self))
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
    pub(crate) fn arm_hardware_write(
        &self,
        token: &crate::HardwareWriteFrame,
    ) -> Result<(), MemoryError> {
        let frame = self
            .snapshot
            .frames
            .get(token.root)
            .ok_or(MemoryError::InvalidRange)?;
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
        if token.vm != self.snapshot.identity {
            return Err(MemoryError::InvalidRange);
        }
        if token.root == usize::MAX {
            // A retired token must not instantiate a new resident at a
            // reused address or propagate a dirty bit to a different owner.
            self.snapshot
                .anonymous
                .validate_write(self.mm(), token.base, token.storage)?;
            self.mark_hardware_private_writes();
            return Ok(());
        }
        let frame = if let Some(frame) = self.cached_hardware_frame(token.base) {
            frame
        } else {
            self.snapshot
                .frames
                .get(token.root)
                .ok_or(MemoryError::InvalidRange)?
        };
        if token.base != frame.base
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
            let frame = self
                .snapshot
                .frames
                .get(word * 64 + bit)
                .ok_or(MemoryError::InvalidRange)?;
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
    fn hardware_access(
        &self,
        address: u64,
        access: Access,
    ) -> Result<HardwarePage<'_>, MemoryError> {
        let page = self.lookup_hardware(address, access)?;
        self.check_hardware_access(&page, address, access)?;
        Ok(page)
    }

    fn lookup_hardware(
        &self,
        address: u64,
        access: Access,
    ) -> Result<HardwarePage<'_>, MemoryError> {
        // Fastmem is also a software CPU and must keep operand admission
        // and its existing alias protocol when entering or leaving a block.
        if self.operands.is_some() || !self.hardware_mode {
            return self.frame(address, access).map(HardwarePage::Materialized);
        }
        let base = address & !(PAGE_SIZE - 1);
        if let Some(frame) = self.snapshot.explicit(base) {
            return Ok(HardwarePage::Materialized(frame));
        }
        let page = self
            .snapshot
            .anonymous
            .physical(self.mm(), address, Some(access))?
            .ok_or_else(|| self.missing_access(address))?;
        if let Some(faults) = &self.snapshot.userfaults {
            faults.check(address, access)?;
        }
        Ok(HardwarePage::Private(page))
    }

    fn check_hardware_access(
        &self,
        source: &HardwarePage<'_>,
        address: u64,
        access: Access,
    ) -> Result<(), MemoryError> {
        match source {
            HardwarePage::Materialized(frame) if self.operands.is_none() && self.hardware_mode => {
                self.explicit_access(frame, address, access)?;
            }
            HardwarePage::Private(page) if access == Access::Write && page.shared => {
                page.resident.charge.ensure_write()?;
                return Err(self
                    .snapshot
                    .anonymous
                    .report
                    .request_fork_write(address, page.bytes.identity));
            }
            _ => {}
        }
        Ok(())
    }
    pub fn hardware_page_info(&self, address: u64) -> Result<HardwarePageInfo, MemoryError> {
        if !address.is_multiple_of(PAGE_SIZE) {
            return Err(MemoryError::InvalidRange);
        }
        let page = if let Some(frame) = self.cached_hardware_frame(address) {
            HardwarePage::Materialized(frame)
        } else if let Some(frame) = self.snapshot.explicit(address) {
            HardwarePage::Materialized(frame)
        } else {
            HardwarePage::Private(
                self.snapshot
                    .anonymous
                    .physical(self.mm(), address, None)?
                    .ok_or(MemoryError::Unmapped(address))?,
            )
        };
        if let HardwarePage::Materialized(frame) = &page {
            if let Some(error) = &frame.error {
                return Err(error.clone());
            }
            if !frame.hardware_shared_export {
                return Err(MemoryError::BackingIo(95));
            }
            self.remember_hardware_frame(address, frame);
        }
        Ok(page.describe(page.writable()))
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
    pub fn mark_hardware_write(&self, address: u64) -> Result<(), MemoryError> {
        self.hardware_access(address, Access::Write)?.mark(self);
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
    /// Admit one fault under the actual mapping permit. Resolve storage,
    /// permissions and the fault byte just once. Only a real first store
    /// on shared storage needs exclusive custody and a withdrawal.
    ///
    /// # Safety
    /// Hold this permit through installation. The caller owns the faulting
    /// CPU's tables. Other hardware actors must be covered by the mm's
    /// sole_hardware_user contract. Revoke dormant aliases synchronously
    /// in withdraw and replace the old leaf before resuming user code.
    /// Allocation and import obey View::admit_hardware_page.
    pub unsafe fn admit_hardware_page(
        &self,
        address: u64,
        access: Access,
        mut allocate: impl FnMut(Option<&[u8]>) -> Result<Arc<dyn crate::HardwareStorage>, MemoryError>,
        import: impl FnOnce(
            crate::SharedMapping,
        ) -> Result<Arc<dyn crate::HardwareStorage>, MemoryError>,
        withdraw: impl FnOnce(u64),
    ) -> Result<HardwareAdmission, MemoryError> {
        assert!(self.hardware_mode);
        Memory::end(address, 1)?;
        let mut source = self.lookup_hardware(address, access)?;
        if access == Access::Write
            && self.hardware_actors != HardwareActors::Unverified
            && self.operands.is_none()
            && self.snapshot.userfaults.is_none()
        {
            match &mut source {
                HardwarePage::Materialized(frame) if frame.pending_fork() => {
                    if let Some(grant) =
                        self.split_explicit(frame, address, &mut allocate, withdraw)?
                    {
                        return Ok(grant);
                    }
                }
                HardwarePage::Private(page) if !page.permissions.execute && page.can_split => {
                    let base = page.base;
                    let copied = self.with_split_custody(|| {
                        let (owner, split) = page
                            .resident
                            .charge
                            .prepare_fork_storage(|| {
                                let owner = allocate(Some(&page.bytes.snapshot()))?;
                                let bytes =
                                    crate::fork::try_arc(SharedPage::from_hardware(owner.clone()))?;
                                Ok((owner, bytes))
                            })
                            .map_err(|error| error.at_access(address))?;
                        self.snapshot.anonymous.withdraw_cached(base);
                        page.resident.split(split.clone(), || withdraw(base));
                        page.bytes = split;
                        page.shared = false;
                        page.can_split = false;
                        Ok(Some(owner))
                    })?;
                    if let Some(owner) = copied {
                        return Ok(source.admit(self, owner, access));
                    }
                }
                _ => {}
            }
        }
        self.check_hardware_access(&source, address, access)?;
        // SAFETY: the caller supplied the hardware admission contract.
        unsafe { self.export_admitted(source, address, access, allocate, import) }
    }

    fn split_explicit(
        &self,
        frame: &Frame,
        address: u64,
        allocate: impl FnOnce(Option<&[u8]>) -> Result<Arc<dyn crate::HardwareStorage>, MemoryError>,
        withdraw: impl FnOnce(u64),
    ) -> Result<Option<HardwareAdmission>, MemoryError> {
        let base = address & !(PAGE_SIZE - 1);
        if frame.error.is_some() || frame.write_error.is_some() || !frame.permissions.write {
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
        self.with_split_custody(copy)
    }

    fn with_split_custody<T>(
        &self,
        copy: impl FnOnce() -> Result<Option<T>, MemoryError>,
    ) -> Result<Option<T>, MemoryError> {
        if self.hardware_actors == HardwareActors::One {
            return copy();
        }
        // No other CPU can install an old leaf or reenter a dormant root
        // between publication and withdrawal. A busy reader falls back to
        // the normal mm request before either accounting or allocation.
        self.permit
            .try_exclusive(|| {
                if self
                    .mm()
                    .state
                    .as_ref()
                    .is_some_and(|state| !state.sole_hardware_user())
                {
                    return Ok(None);
                }
                copy()
            })
            .unwrap_or(Ok(None))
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
        let source = self.hardware_access(address, access)?;
        // SAFETY: inherited hardware admission and storage contract.
        unsafe { self.export_admitted(source, address, access, allocate, import) }
    }
    unsafe fn export_admitted(
        &self,
        source: HardwarePage<'_>,
        address: u64,
        access: Access,
        allocate: impl FnOnce(Option<&[u8]>) -> Result<Arc<dyn crate::HardwareStorage>, MemoryError>,
        import: impl FnOnce(
            crate::SharedMapping,
        ) -> Result<Arc<dyn crate::HardwareStorage>, MemoryError>,
    ) -> Result<HardwareAdmission, MemoryError> {
        // Resolve deferred provider bytes even if the charge survived.
        if let HardwarePage::Materialized(frame) = &source {
            self.load_frame(frame, address)?;
        }
        let charge = source.charge();
        if access == Access::Write {
            charge.ensure_write()?;
        } else {
            charge.ensure()?;
        }
        let page = match &source {
            HardwarePage::Materialized(frame) if !frame.hardware_shared_export => {
                return Err(MemoryError::BackingIo(95))
            }
            HardwarePage::Materialized(frame) if frame.bytes.mutable().is_none() => {
                frame.bytes.hardware_constant.get_or_publish(|| {
                    Arc::new(SharedPage::new(
                        frame.bytes.constant.as_ref().expect("constant frame")[..]
                            .try_into()
                            .unwrap(),
                    ))
                })
            }
            _ => source.mutable().expect("mutable hardware storage"),
        };
        let withdraw_code_proof = source.permissions().execute
            && source
                .mutable()
                .is_some_and(|page| page.owns_private_storage());
        // SAFETY: the installer owns the mapping read scope until PTE
        // publication. The original SharedPage guards every byte actor.
        let storage = if self.hardware_ranges_enabled() {
            unsafe {
                page.export_hardware_with_mapping(
                    |bytes| {
                        charge.promote_native()?;
                        allocate(bytes)
                    },
                    |mapping| {
                        charge.promote_native()?;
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
            self.mm().ic_epoch.fetch_add(1, Ordering::Release);
        }
        Ok(source.admit(self, storage, access))
    }
}

impl MappingRead<'_> {
    /// Pin the already exported prefix of a hardware fault-around window.
    /// One mapping loan excludes edits for the entire walk. The VMA, not
    /// a per-address publication, bounds each run of anonymous storage.
    /// Never allocate, charge, invoke a provider or resolve a COW/UFFD wait.
    ///
    /// # Safety
    /// The caller serializes installation and finishes it inside this loan.
    pub unsafe fn admit_existing_hardware_pages(
        &self,
        address: u64,
        access: Access,
        output: &mut [Option<(u64, HardwareAdmission)>],
    ) -> usize {
        if !self.hardware_mode
            || access == Access::Write
            || self.snapshot.userfaults.is_some()
            || Memory::end(address, 1).is_err()
        {
            return 0;
        }
        let mut base = address & !(PAGE_SIZE - 1);
        // Pinned and other explicit overrides take precedence even inside
        // a run. Walk their ordered positions once for the whole interval.
        let end = base
            .saturating_add((output.len() as u64).saturating_mul(PAGE_SIZE))
            .min(ADDRESS_LIMIT);
        let mut overrides = self.snapshot.entries(base..end).peekable();
        let mut range: Option<crate::anonymous::Range> = None;
        for (index, slot) in output.iter_mut().enumerate() {
            if base >= ADDRESS_LIMIT {
                return index;
            }
            let source = if let Some((_, frame)) = overrides.next_if(|(at, _)| *at == base) {
                if frame.error.is_some()
                    || !frame.hardware_shared_export
                    || (frame.bytes.source.is_some() && frame.bytes.loaded.get().is_none())
                    || !frame.charge.resident()
                {
                    return index;
                }
                HardwarePage::Materialized(frame)
            } else {
                if range.as_ref().is_none_or(|r| base >= r.end) {
                    range = self.snapshot.anonymous.index().lookup(base);
                }
                let Some(page) = range
                    .as_ref()
                    .and_then(|r| crate::anonymous::Physical::existing(base, r))
                else {
                    return index;
                };
                HardwarePage::Private(page)
            };
            if !source.permissions().allows(access) {
                return index;
            }
            let storage = match &source {
                HardwarePage::Materialized(frame) => frame
                    .bytes
                    .mutable()
                    .or_else(|| frame.bytes.hardware_constant.get())
                    .and_then(|page| page.existing_live_hardware()),
                HardwarePage::Private(page) => page.bytes.existing_live_hardware(),
            };
            let Some(storage) = storage else {
                return index;
            };
            *slot = Some((base, source.admit(self, storage, access)));
            base += PAGE_SIZE;
        }
        output.len()
    }
}
