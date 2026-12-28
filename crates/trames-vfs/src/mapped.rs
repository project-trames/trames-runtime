// SPDX-License-Identifier: GPL-3.0-or-later
//! Coherent mapped pages retained by mappings, not by the inode's weak cache.
use super::*;
use crate::operation::Exclusive;
use alloc::{collections::VecDeque, sync::Arc};
use core::ops::Range;
use trames_shared::state::Slot;
#[cfg(test)]
mod concurrency;
mod pressure;
#[cfg(test)]
mod pressure_tests;
mod sync;
mod writers;
use storage::FileData;
pub(super) use sync::{DataSync, Operation as SyncOperation};
use trames_memory::{MemoryError, PageBacking, SharedPage, PAGE_SIZE};
pub(crate) use writers::Admission as WriterAdmission;
pub(crate) use writers::MountWrite;
use writers::WriteLease;
pub(super) use writers::Writers;
pub(super) struct FilePage {
    source: Source,
    offset: u64,
    state: alloc::sync::Weak<MappingState>,
    identity: u64,
    // A pin keeps the selected version alive through byte access. Only
    // first faults and pressure reclaim compete for load_admission.
    bytes: Slot<Option<PageStorage>>,
    load_admission: Exclusive,
    flush_admission: Exclusive,
    writeback: Slot<alloc::sync::Weak<sync::Ticket>>,
    dirty_resources: Slot<Option<CgroupResourceContext>>,
    reclaimed_owner: Slot<alloc::sync::Weak<trames_memory::MemoryCgroup>>,
    version: AtomicU64,
    source_generation: AtomicU64,
    invalidation_generation: AtomicU64,
    loaded_generation: AtomicU64,
}
// The immutable source also pins the original cache entry. Replacing bytes
// or truncating a file never separates its dirty bit from its physical owner.
enum Source {
    Plain {
        file: Arc<file_data::PlainFile>,
        page: Arc<file_cache::Page>,
    },
    Shared {
        file: trames_shared::SharedFile,
        cell: shared_account::Cell,
    },
    Memory(Box<file_cache::PageState>),
}
impl core::ops::Deref for FilePage {
    type Target = file_cache::PageState;
    fn deref(&self) -> &Self::Target {
        match &self.source {
            Source::Plain { page, .. } => page,
            Source::Shared { cell, .. } => cell,
            Source::Memory(state) => state,
        }
    }
}

// Only reconstructible storage needs a pin separate from the physical
// page. Reclaim checks it while aliases and the disk cache still own bytes.
struct CachePin(Arc<SharedPage>);
#[derive(Clone)]
enum PageStorage {
    Cached(Arc<CachePin>),
    Shared(Arc<SharedPage>),
}
impl core::ops::Deref for PageStorage {
    type Target = Arc<SharedPage>;
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Cached(pin) => &pin.0,
            Self::Shared(bytes) => bytes,
        }
    }
}
impl PageStorage {
    fn cached(bytes: Arc<SharedPage>) -> Self {
        Self::Cached(Arc::new(CachePin(bytes)))
    }
    fn zero() -> Self {
        Self::cached(Arc::new(SharedPage::zero()))
    }
    fn heap(bytes: Box<[u8; PAGE_SIZE as usize]>) -> Self {
        Self::cached(Arc::new(SharedPage::from_box(bytes)))
    }
    fn mapped(map: trames_shared::Mapping) -> Self {
        // SAFETY: logical truncate does not shrink the retained physical mapping.
        Self::Shared(unsafe { SharedPage::from_file_mapping(map) })
    }
    fn is_shared(&self) -> bool {
        matches!(self, Self::Shared(_))
    }
}
impl FilePage {
    fn new(bytes: PageStorage) -> Arc<Self> {
        let state = Box::<file_cache::PageState>::default();
        state.owners.bind_cache(&bytes);
        Self::from_source(Source::Memory(state), 0, Default::default(), Some(bytes))
    }
    fn from_source(
        source: Source,
        offset: u64,
        state: alloc::sync::Weak<MappingState>,
        bytes: Option<PageStorage>,
    ) -> Arc<Self> {
        let loaded_generation = if let Source::Shared { cell, .. } = &source {
            cell.generation.load(Ordering::Relaxed)
        } else {
            0
        };
        Arc::new(Self {
            source,
            offset,
            state,
            identity: trames_memory::new_backing_identity(),
            bytes: Slot::new(bytes),
            load_admission: Default::default(),
            flush_admission: Default::default(),
            writeback: Slot::default(),
            dirty_resources: Slot::default(),
            reclaimed_owner: Slot::default(),
            version: AtomicU64::new(0),
            source_generation: AtomicU64::new(0),
            invalidation_generation: AtomicU64::new(0),
            loaded_generation: AtomicU64::new(loaded_generation),
        })
    }
    fn changed(&self) {
        self.version.fetch_add(1, Ordering::Relaxed);
    }
    fn replace(&self, bytes: Option<PageStorage>) {
        let retired = self.bytes.with(|slot| {
            self.source_generation.fetch_add(1, Ordering::Relaxed);
            core::mem::replace(slot, bytes)
        });
        drop(retired);
    }
    fn deferred(&self) -> bool {
        self.bytes.with(|bytes| !self.current(bytes))
    }
    fn current(&self, bytes: &Option<PageStorage>) -> bool {
        bytes.is_some() && self.external_version() == self.loaded_generation.load(Ordering::Relaxed)
    }
    fn resident(&self) -> Option<PageStorage> {
        self.bytes.with(|slot| {
            if self.current(slot) {
                slot.clone()
            } else {
                None
            }
        })
    }
    fn resident_page(&self) -> Option<Arc<SharedPage>> {
        self.bytes.with(|slot| {
            if self.current(slot) {
                slot.as_ref().map(|bytes| Arc::clone(bytes))
            } else {
                None
            }
        })
    }
    fn external_generation(&self) -> Option<&AtomicU64> {
        match &self.source {
            Source::Shared { cell, .. } => Some(&cell.generation),
            _ => None,
        }
    }
    fn external_version(&self) -> u64 {
        self.external_generation()
            .map_or(0, |generation| generation.load(Ordering::Relaxed))
    }
    #[cfg(test)]
    fn materialize(&self) -> core::result::Result<(), MemoryError> {
        self.acquire_bytes().map(drop)
    }
    fn acquire_bytes(&self) -> core::result::Result<PageStorage, MemoryError> {
        if let Some(storage) = self.resident() {
            self.owners.publish_cache(&storage)?;
            return Ok(storage);
        }
        self.load_cold()
    }
    #[cold]
    fn load_cold(&self) -> core::result::Result<PageStorage, MemoryError> {
        self.load_from(|source| self.fetch(source))
    }
    fn load_from(
        &self,
        mut fetch: impl FnMut(&Source) -> core::result::Result<PageStorage, MemoryError>,
    ) -> core::result::Result<PageStorage, MemoryError> {
        #[cfg(not(target_os = "none"))]
        let _permit = self.load_admission.enter_blocking();
        #[cfg(target_os = "none")]
        let _permit = self
            .load_admission
            .enter()
            .map_err(|gate| trames_memory::PageWait::resource(gate).fault(0))?;
        loop {
            // A concurrent truncate can retire the original mapping. A file
            // write can also commit while an unloaded page is being read.
            // Never publish the earlier read in either case.
            let (ready, revision, version, generation) = self.bytes.with(|slot| {
                (
                    if self.current(slot) {
                        slot.clone()
                    } else {
                        None
                    },
                    self.source_generation.load(Ordering::Relaxed),
                    self.version.load(Ordering::Relaxed),
                    self.external_version(),
                )
            });
            if let Some(bytes) = ready {
                self.owners.publish_cache(&bytes)?;
                return Ok(bytes);
            }
            let scope = resource_io::Scope::enter();
            let result = fetch(&self.source);
            let result = match scope.finish() {
                Some(pending) => Err(pending.wait.fault(0)),
                None => result,
            };
            let mut retired = None;
            let valid = self.bytes.with(|current| {
                if self.source_generation.load(Ordering::Relaxed) != revision {
                    return false;
                }
                // A failed shmem map may itself revoke provisional extents,
                // advancing the generation. Preserve its wait/error rather
                // than immediately replaying the same failed allocation.
                let Ok(next) = &result else {
                    return true;
                };
                if self.version.load(Ordering::Relaxed) != version
                    || self.external_version() != generation
                {
                    return false;
                }
                self.loaded_generation.store(generation, Ordering::Relaxed);
                if matches!(self.source, Source::Plain { .. }) {
                    self.changed();
                }
                retired = current.replace(next.clone());
                true
            });
            drop(retired);
            if !valid {
                continue;
            }
            drop(_permit);
            let next = result?;
            if let Some(state) = self.state.upgrade() {
                state.admitted(self.offset..self.offset.saturating_add(PAGE_SIZE));
            }
            return Ok(next);
        }
    }
    fn fetch(&self, source: &Source) -> core::result::Result<PageStorage, MemoryError> {
        let offset = self.offset;
        let source = match source {
            Source::Shared { file, cell } => {
                if offset / PAGE_SIZE >= (file.len() as u64).div_ceil(PAGE_SIZE) {
                    return Err(MemoryError::Bus(offset));
                }
                return cell
                    .load(file, offset)
                    .map(PageStorage::Shared)
                    .map_err(|error| {
                        if error == Errno(12) {
                            MemoryError::Limit
                        } else {
                            MemoryError::BackingIo(error.0)
                        }
                    });
            }
            Source::Plain { file, .. } => file,
            Source::Memory(_) => unreachable!("in-memory storage has no cold source"),
        };
        self.owners.reserve_cache()?;
        let page_error = |error: Errno| {
            if error == Errno(28) {
                MemoryError::Bus(offset)
            } else if error == Errno(12) {
                MemoryError::Limit
            } else {
                MemoryError::BackingIo(error.0)
            }
        };
        let cached = source.cached_fault(offset);
        let published = if let Some(cached) = cached {
            let bytes = cached.map_err(page_error)?;
            if source.tmpfs {
                PageStorage::Shared(bytes)
            } else {
                PageStorage::cached(bytes)
            }
        } else {
            let data = source.fault_read(offset).map_err(page_error)?;
            if data.is_empty() {
                PageStorage::zero()
            } else {
                let mut bytes = Box::new([0; PAGE_SIZE as usize]);
                bytes[..data.len()].copy_from_slice(&data);
                PageStorage::heap(bytes)
            }
        };
        self.owners.bind_cache(&published);
        self.owners.publish_cache(&published)?;
        Ok(published)
    }
    fn load_page(&self) -> core::result::Result<Arc<SharedPage>, MemoryError> {
        match self.acquire_bytes()? {
            PageStorage::Cached(pin) => Ok(pin.0.clone()),
            PageStorage::Shared(bytes) => Ok(bytes),
        }
    }
    fn with_bytes<T>(
        &self,
        f: impl FnOnce(&PageStorage) -> T,
    ) -> core::result::Result<T, MemoryError> {
        Ok(f(&self.acquire_bytes()?))
    }
}
impl trames_memory::PageSource for FilePage {
    fn instruction_revision(&self) -> u64 {
        self.version
            .load(Ordering::Relaxed)
            .wrapping_add(self.external_version())
    }
    fn requires_io(&self) -> bool {
        matches!(&self.source, Source::Plain{file,..} if self.deferred() && file.fault_requires_io(self.offset))
    }
    fn generation(&self) -> u64 {
        self.source_generation
            .load(Ordering::Relaxed)
            .wrapping_add(self.invalidation_generation.load(Ordering::Relaxed))
            .wrapping_add(self.external_version())
    }
    fn load(&self) -> core::result::Result<Arc<SharedPage>, MemoryError> {
        self.load_page()
    }
}
// The live length is a capability to the actual storage, never a cached length
// sampled at mmap. PlainFile and SharedFile already publish it atomically.
// Overlay Lower and volatile files retain an inode's live scalar dependency,
// including when that inode changes its storage representation.
enum LiveLength {
    Plain(Arc<file_data::PlainFile>),
    Shared(trames_shared::SharedFile),
    Inode(trames_shared::LogicalSize),
}
// Owner-side invalidation history, not software byte coherence. Repeated
// identical ranges coalesce; expired history falls back to full-domain checks.
struct RangeChange {
    before: u64,
    after: u64,
    bytes: Range<u64>,
}
#[derive(Default)]
struct MappingHistory {
    ranges: VecDeque<RangeChange>,
    code: Vec<CodeObserver>,
}
struct CodeObserver {
    epoch: alloc::sync::Weak<AtomicU64>,
    // A conservative span per observer. Gaps or retired mappings may
    // cause extra checks, but a known disjoint data write can be ignored.
    span: Range<u64>,
}
pub(super) struct MappingState {
    shared_offsets: AtomicU64,
    observing_shared: core::sync::atomic::AtomicBool,
    identity: u64,
    generation: AtomicU64,
    metadata_identity: u64,
    metadata_generation: AtomicU64,
    metadata_length: trames_shared::LogicalSize,
    length: LiveLength,
    stable: bool,
    // Independent mms register executable epochs and publish changes on
    // different CPUs. Both the range log and observers belong to this inode.
    changes: MetadataCell<MappingHistory>,
}
impl trames_memory::WriteDomain for MappingState {
    fn changed_range(&self, bytes: Range<u64>) {
        self.changed(Some(bytes));
    }
}
impl MappingState {
    fn new(data: &FileData, stable: bool, inode: Option<trames_shared::LogicalSize>) -> Arc<Self> {
        let metadata_length = data.logical_size();
        metadata_length.on_change(trames_memory::backing_changed);
        Arc::new(Self {
            shared_offsets: AtomicU64::new(0),
            observing_shared: core::sync::atomic::AtomicBool::new(false),
            identity: trames_memory::new_backing_identity(),
            generation: AtomicU64::new(0),
            metadata_identity: trames_memory::new_backing_identity(),
            metadata_generation: AtomicU64::new(0),
            metadata_length,
            stable,
            changes: MetadataCell::default(),
            length: match data {
                _ if !stable => {
                    LiveLength::Inode(inode.clone().unwrap_or_else(|| data.logical_size()))
                }
                FileData::Plain(data) => LiveLength::Plain(data.clone()),
                FileData::Shared(file) => LiveLength::Shared(file.clone()),
                _ => LiveLength::Inode(inode.clone().unwrap_or_else(|| data.logical_size())),
            },
        })
    }
    fn len(&self) -> u64 {
        match &self.length {
            LiveLength::Plain(data) => data.len(),
            LiveLength::Shared(file) => file.len() as u64,
            LiveLength::Inode(size) => size.load(Ordering::Relaxed),
        }
    }
    fn domain(&self) -> (u64, u64) {
        (
            self.identity,
            self.generation
                .load(Ordering::Relaxed)
                .wrapping_add(match &self.length {
                    LiveLength::Inode(size) => size.revision(),
                    _ => self.metadata_length.revision(),
                }),
        )
    }
    pub(super) fn changed(&self, bytes: Option<Range<u64>>) {
        self.record_change(bytes, true);
    }
    pub(super) fn replaced(&self, bytes: Range<u64>) {
        self.metadata_generation.fetch_add(1, Ordering::Relaxed);
        self.metadata_length.changes().notify_range(bytes.clone());
        self.changed(Some(bytes));
    }
    fn resized(&self, old: u64, new: u64) {
        // Some live lower projections have an independent size source.
        // Notify it even when changing the underlying file did not update
        // the scalar observed by this particular projection.
        if old != new {
            self.metadata_generation.fetch_add(1, Ordering::Relaxed);
            self.metadata_length.changes().resized(old, new);
            self.changed(Some(old.min(new)..old.max(new)));
        }
    }
    // Only software projections cache whether native bytes are available.
    // Never signal the physical mapping source for first residency.
    fn admitted(&self, bytes: Range<u64>) {
        self.record_change(Some(bytes), false);
    }
    fn record_change(&self, bytes: Option<Range<u64>>, code_changed: bool) {
        // Generation and interval history form one metadata transaction. A
        // second publisher must not attach its range to another writer's token.
        let mut history = self.changes.borrow_mut();
        let changes = &mut history.ranges;
        if bytes.is_none() {
            self.metadata_generation.fetch_add(1, Ordering::Relaxed);
            self.metadata_length.changes().notify();
        }
        // Only metadata publication uses this object lock. CPU/native ordinary
        // stores keep their original byte-access path and hardware ordering.
        let before = self.domain().1;
        self.generation.fetch_add(1, Ordering::Relaxed);
        let after = self.domain().1;
        let changed = bytes.filter(|r| r.start < r.end);
        if let Some(bytes) = changed.clone() {
            if let Some(last) = changes
                .back_mut()
                .filter(|last| last.after == before && bytes == last.bytes)
            {
                last.after = after;
            } else {
                changes.push_back(RangeChange {
                    before,
                    after,
                    bytes,
                });
                if changes.len() > 128 {
                    changes.pop_front();
                }
            }
        } else {
            changes.clear(); // layout/EOF/source changes never use a range hint
        }
        // Original file IO can change canonical executable bytes while a CPU
        // retains its current View. Reuse the file's metadata transaction and
        // the CPU's existing code counter; no global file-write invalidation,
        // additional byte lock or per-access observer is needed.
        if code_changed {
            history.code.retain(|observer| {
                if let Some(epoch) = observer.epoch.upgrade() {
                    if changed
                        .as_ref()
                        .is_none_or(|r| r.start < observer.span.end && observer.span.start < r.end)
                    {
                        epoch.fetch_add(1, Ordering::Release);
                    }
                    true
                } else {
                    false
                }
            });
        }
        trames_memory::backing_changed();
    }
    fn changes_since(&self, generation: u64) -> Option<Vec<Range<u64>>> {
        let current = self.domain().1;
        if generation == current {
            return Some(Vec::new());
        }
        let history = self.changes.borrow();
        let changes = &history.ranges;
        // A snapshot may have observed a generation inside a coalesced range.
        // Returning that whole range is conservative. Token gaps (including
        // inode-source changes outside this log) require a full refresh.
        let start = changes.iter().position(|change| {
            generation.wrapping_sub(change.before) < change.after.wrapping_sub(change.before)
        })?;
        let mut expected = changes[start].before;
        let mut ranges = Vec::new();
        for change in changes.iter().skip(start) {
            if change.before != expected {
                return None;
            }
            expected = change.after;
            ranges.push(change.bytes.clone());
        }
        (expected == current).then_some(ranges)
    }
}
type FilePages = MetadataCell<BTreeMap<u64, alloc::sync::Weak<FilePage>>>;
#[cfg(any(target_os = "none", test))]
pub(crate) struct WriteTarget {
    pages: Arc<FilePages>,
    state: Arc<MappingState>,
    before: u64,
}
#[cfg(any(target_os = "none", test))]
impl WriteTarget {
    pub(crate) fn publish(
        self,
        offset: u64,
        input: &[u8],
        length: u64,
        source: Option<&SharedPage>,
    ) {
        MappedData::publish(
            &self.pages,
            &self.state,
            offset,
            input,
            self.before,
            length,
            source,
        )
    }
}
pub(super) struct MappedData {
    state: Arc<MappingState>,
    // Mapping installs the backing once. PlainFile, SharedFile and the
    // overlay provider already serialize byte changes and transactions.
    // A metadata lookup must never borrow a second, exclusive I/O gate.
    data: Arc<FileData>,
    pages: Arc<FilePages>,
    pressure: trames_shared::Published<Arc<pressure::Provider>>,
    writers: Arc<Writers>,
}
impl MappedData {
    #[cfg(test)]
    pub(super) fn new(data: FileData, stable: bool) -> Self {
        if let FileData::Plain(plain) = &data {
            plain.mark_mapped().unwrap();
        }
        Self::with_inode(data, stable, None)
    }
    // Publish the loss of direct byte authority before replacing the inode
    // contents. A parked admission leaves the original provider installed.
    fn install(data: &mut FileData, stable: bool, inode: trames_shared::LogicalSize) -> Result<()> {
        if matches!(data, FileData::Mapped(_)) {
            return Ok(());
        }
        if let FileData::Plain(plain) = data {
            plain.mark_mapped()?;
        }
        let original = core::mem::replace(data, FileData::memory(Vec::new()));
        *data = FileData::Mapped(Box::new(Self::with_inode(original, stable, Some(inode))));
        Ok(())
    }
    fn with_inode(data: FileData, stable: bool, inode: Option<trames_shared::LogicalSize>) -> Self {
        Self {
            state: MappingState::new(&data, stable, inode),
            data: Arc::new(data),
            pages: Arc::new(MetadataCell::new(BTreeMap::new())),
            pressure: trames_shared::Published::new(),
            writers: Arc::default(),
        }
    }
    pub(super) fn lower_links(&self) -> Option<u32> {
        self.data.lower_links()
    }
    pub(super) fn source_node(&self) -> Option<NodeRef> {
        self.data.source_node()
    }
    pub(super) fn layer_mount(&self) -> Option<Arc<mounts::MountIdentity>> {
        self.data.layer_mount()
    }
    pub(super) fn capabilities(&self) -> Result<Option<file_caps::FileCaps>> {
        self.data.capabilities()
    }
    pub(super) fn projection_caps(
        &self,
        caps: Option<file_caps::FileCaps>,
    ) -> Result<(Arc<file_data::PlainFile>, Option<file_caps::FileCaps>)> {
        self.data.projection_caps(caps)
    }
    pub(super) fn edit_capabilities(
        &self,
        caps: Option<file_caps::FileCaps>,
        flags: u32,
    ) -> Result<()> {
        if caps.is_some() {
            if self.has_writers() {
                return Err(Errno(16));
            }
            self.sync(false)?;
        }
        self.edit_capabilities_after_sync(caps, flags)
    }
    pub(super) fn has_writable_mappings(&self) -> bool {
        self.has_writers() || self.data.has_writable_mappings()
    }
    pub(super) fn edit_capabilities_after_sync(
        &self,
        caps: Option<file_caps::FileCaps>,
        flags: u32,
    ) -> Result<()> {
        if caps.is_some() && self.has_writers() {
            return Err(Errno(16));
        }
        self.data.edit_capabilities_after_sync(caps, flags)
    }
    pub(super) fn metadata(&self) -> Option<file_data::FileMeta> {
        self.data.metadata()
    }
    pub(super) fn activate_metadata(&self, meta: file_data::FileMeta) {
        self.data.activate_metadata(meta);
    }
    pub(super) fn patch_metadata(&self, before: file_data::FileMeta, after: file_data::FileMeta) {
        self.data.patch_metadata(before, after);
    }
    pub(super) fn logical_size(&self) -> trames_shared::LogicalSize {
        self.data.logical_size()
    }
    pub(super) fn bind_quota(&self, quota: &Arc<file_accounting::FileQuota>) -> Result<()> {
        self.data.bind_quota(quota)
    }
    pub(super) fn register_storage(&self) {
        self.data.register_storage();
    }
    pub(super) fn private_lease(&self, write: bool) -> Result<Option<storage::DiskLease>> {
        self.data.private_lease(write)
    }
    pub(super) fn len(&self) -> u64 {
        self.data.len()
    }
    pub(super) fn begin_validation(
        &self,
    ) -> Result<core::result::Result<storage::Validation, Arc<dyn trames_shared::ResourceWait>>>
    {
        let mut validation = match self.data.begin_validation()? {
            Ok(validation) => validation,
            Err(wait) => return Ok(Err(wait)),
        };
        validation.version =
            storage::DataVersion::Mapped(self.state.domain(), Box::new(validation.version));
        Ok(Ok(validation))
    }
    pub(super) fn matches_validation(
        &self,
        token: (u64, u64),
        source: &storage::DataVersion,
    ) -> Result<bool> {
        Ok(token == self.state.domain() && source.matches(&self.data)?)
    }
    pub(super) fn epoch_io_safe(&self, write: bool) -> bool {
        // FileMapping owns these pages across all VMs, hard links and retained
        // open descriptions. Bytes are shared with workers; dirty metadata and
        // persistence hooks still require a joined checkpoint.
        let conflict = if write {
            self.has_writers() || self.has_live_pages()
        } else {
            // Private COW never publishes to FileMapping; read-only mappings
            // cannot dirty the inode. Only possible shared writers conflict.
            self.has_writers()
        };
        !conflict && self.data.epoch_io_safe(write)
    }
    pub(super) fn inode(&self) -> Option<u64> {
        self.data.inode()
    }
    pub(super) fn allocation(&self) -> Result<storage::Blocks> {
        self.data.allocation()
    }
    pub(super) fn orphan(&self, value: bool) {
        self.data.orphan(value);
    }
    pub(super) fn plain_file(&self) -> Option<Arc<file_data::PlainFile>> {
        match self.data.as_ref() {
            FileData::Plain(p) => Some(p.clone()),
            _ => None,
        }
    }
    pub(super) fn tmpfs_file(&self) -> Option<Arc<file_data::PlainFile>> {
        self.data.tmpfs_file()
    }
    pub(super) fn shared_file(&self) -> Option<trames_shared::SharedFile> {
        self.data.shared_file()
    }
    // Pin the affected pages before mapping, writeback or invalidation.
    // Never hold the weak index across provider calls.
    fn live_pages(&self, start: u64, end: u64) -> Vec<(u64, Arc<FilePage>)> {
        self.pages
            .borrow()
            .range(start..=end)
            .filter_map(|(&at, weak)| Some((at, weak.upgrade()?)))
            .collect()
    }
    fn refresh_shared_pages(&self, start: u64, end: u64) {
        let Some(file) = self.shared_file() else {
            return;
        };
        if file.accounting::<shared_account::Account>().is_some() {
            // Resource-backed pages fault lazily and observe the original
            // shared inode's generation; writes must not map untouched holes.
            return;
        }
        for (offset, page) in self.live_pages(start, end) {
            if !page.dirty.load(Ordering::Relaxed)
                && !page
                    .bytes
                    .with(|p| p.as_ref().is_some_and(PageStorage::is_shared))
            {
                // This optional upgrade must not displace a newer dirty prefix
                // or leak a failed mapping's wait into the enclosing mutation.
                let scope = resource_io::Scope::enter();
                let mapped = file.map(offset as usize, PAGE_SIZE as usize);
                let _pending = scope.finish();
                if let Ok(map) = mapped {
                    page.owners.invalidate_cache();
                    let bytes = PageStorage::mapped(map);
                    page.owners.bind_cache(&bytes);
                    page.replace(Some(bytes));
                    self.state
                        .replaced(offset..offset.saturating_add(PAGE_SIZE));
                    // Snapshot versions cover physical identity, including
                    // untouched pages upgraded when an inode gains SHM storage.
                    page.changed();
                }
            }
        }
    }
    fn page(&self, offset: u64) -> Result<Arc<FilePage>> {
        if let Some(p) = self
            .pages
            .borrow()
            .get(&offset)
            .and_then(alloc::sync::Weak::upgrade)
        {
            return Ok(p);
        }
        let page = if let Some(file) = self.plain_file() {
            let page = file
                .cache_page(offset)?
                .unwrap_or_else(|| file_cache::Page::new(trames_memory::CgroupMemoryKind::File));
            FilePage::from_source(
                Source::Plain { file, page },
                offset,
                Arc::downgrade(&self.state),
                None,
            )
        } else if let Some(file) = self.shared_file() {
            shared_account::install(&file, true)?;
            // This inode's source is fixed for the lifetime of MappingState.
            // Publish registration before admitting the first offset. Two
            // racing first faults may insert the same weak identity.
            if !self.state.observing_shared.load(Ordering::Acquire) {
                file.accounting::<shared_account::Account>()
                    .expect("shared accounting installed")
                    .observe(&self.state);
                self.state.observing_shared.store(true, Ordering::Release);
            }
            let cell = shared_account::cell(&file, offset)?;
            FilePage::from_source(
                Source::Shared { file, cell },
                offset,
                Arc::downgrade(&self.state),
                None,
            )
        } else {
            let data = self.data.read_at(offset, PAGE_SIZE as usize)?;
            FilePage::new(if data.is_empty() {
                PageStorage::zero()
            } else {
                let mut bytes = Box::new([0; PAGE_SIZE as usize]);
                bytes[..data.len()].copy_from_slice(&data);
                PageStorage::heap(bytes)
            })
        };
        let mut pages = self.pages.borrow_mut();
        if let Some(existing) = pages.get(&offset).and_then(alloc::sync::Weak::upgrade) {
            return Ok(existing);
        }
        pages.insert(offset, Arc::downgrade(&page));
        Ok(page)
    }
    fn batch(&self, offset: u64, len: u64) -> Result<Vec<Arc<FilePage>>> {
        (offset..offset + len)
            .step_by(PAGE_SIZE as usize)
            .map(|at| self.page(at))
            .collect()
    }
    pub(super) fn read_at(&self, offset: u64, count: usize) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        self.read_into(offset, count, &mut out)?;
        Ok(out)
    }
    pub(super) fn read_into(&self, offset: u64, count: usize, out: &mut Vec<u8>) -> Result<()> {
        let before = out.len();
        let result = self.data.read_into(offset, count, out);
        let end = offset + (out.len() - before) as u64;
        for (&base, p) in self.pages.borrow().range((offset & !(PAGE_SIZE - 1))..end) {
            if let Some(storage) = p.upgrade().and_then(|page| page.resident()) {
                let start = base.max(offset);
                let to = (base + PAGE_SIZE).min(end);
                storage.copy_read(
                    (start - base) as usize,
                    &mut out[before + (start - offset) as usize..before + (to - offset) as usize],
                );
            }
        }
        result
    }
    #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
    pub(super) fn append_host(&self, previous: u64, bytes: &[u8]) -> Option<Result<(usize, u64)>> {
        // The native append chooses its actual position atomically, even
        // when another caller advanced EOF after the guest stat.
        let result = self.data.append_host(previous, bytes)?;
        if let Ok((count, end)) = result {
            if count != 0 {
                Self::publish(
                    &self.pages,
                    &self.state,
                    end - count as u64,
                    &bytes[..count],
                    previous,
                    end,
                    None,
                );
            }
        }
        Some(result)
    }
    pub(super) fn write_at(&self, offset: u64, bytes: &[u8]) -> Result<usize> {
        let old_len = self.len();
        let count = self.data.write_at(offset, bytes)?;
        if count == 0 {
            return Ok(0);
        }
        let end = offset + count as u64;
        self.refresh_shared_pages(offset & !(PAGE_SIZE - 1), end - 1);
        Self::publish(
            &self.pages,
            &self.state,
            offset,
            &bytes[..count],
            old_len,
            self.len(),
            None,
        );
        Ok(count)
    }
    #[cfg(any(target_os = "none", test))]
    pub(crate) fn submit_through(
        &self,
        offset: u64,
        bytes: &[u8],
        user: file_data::DeviceWrite<'_>,
        mut projections: Vec<WriteTarget>,
    ) -> Result<Option<file_data::Issued>> {
        projections.push(WriteTarget {
            state: self.state.clone(),
            pages: self.pages.clone(),
            before: self.len(),
        });
        self.data.submit_through(offset, bytes, user, projections)
    }
    fn publish(
        pages: &FilePages,
        state: &MappingState,
        offset: u64,
        bytes: &[u8],
        old_len: u64,
        length: u64,
        source: Option<&SharedPage>,
    ) {
        let end = offset + bytes.len() as u64;
        for (&base, p) in pages.borrow().range((offset & !(PAGE_SIZE - 1))..end) {
            if let Some(p) = p.upgrade() {
                let start = base.max(offset);
                let to = (base + PAGE_SIZE).min(end);
                // Serialize an unloaded-page update with cold publication.
                // A resident page already has its own physical byte guards.
                let storage = p.bytes.with(|storage| {
                    if p.current(storage) {
                        storage.clone()
                    } else {
                        p.changed();
                        None
                    }
                });
                let Some(storage) = storage else {
                    continue;
                };
                if !storage.is_shared()
                    && !source.is_some_and(|page| core::ptr::eq(page, &**storage))
                {
                    storage.copy_write(
                        (start - base) as usize,
                        &bytes[(start - offset) as usize..(to - offset) as usize],
                    );
                }
                p.changed();
            }
        }
        if let LiveLength::Shared(file) = &state.length {
            if let Some(account) = file.accounting::<shared_account::Account>() {
                account.modified(offset, end);
            }
        }
        state.resized(old_len, length);
        state.changed(Some(offset..end));
    }
    pub(super) fn flush(&self, offset: u64, page: &FilePage) -> Result<()> {
        if !page.dirty.load(Ordering::Relaxed) {
            return Ok(());
        }
        // Serialize persistence of this page, not guest byte access. Otherwise
        // two snapshots could reach disk in reverse order and lose the latest
        // write. Clear before copying so later publications keep the page dirty.
        let _writeback = page.flush_admission.for_caller()?;
        if let Some(ticket) = page
            .writeback
            .with(|owner| owner.upgrade())
            .filter(|ticket| !ticket.ready())
        {
            return Err(resource_io::memory_error(
                trames_memory::PageWait::resource(ticket).fault(0),
            ));
        }
        if !page.dirty.swap(false, Ordering::Relaxed) {
            return Ok(());
        }
        let Some(storage) = page.resident().filter(|bytes| !bytes.is_shared()) else {
            return Ok(());
        };
        let count = self.len().saturating_sub(offset).min(PAGE_SIZE) as usize;
        if count != 0 {
            // The file syscall consumes owned host bytes, never a reference
            // into concurrently executable guest RAM or a held byte guard.
            let mut bytes = [0; PAGE_SIZE as usize];
            storage.copy_read(0, &mut bytes[..count]);
            let written = match self.data.write_at(offset, &bytes[..count]) {
                Ok(written) => written,
                Err(error) => {
                    page.dirty.store(true, Ordering::Relaxed);
                    return Err(error);
                }
            };
            if written != count {
                page.dirty.store(true, Ordering::Relaxed);
                return Err(Errno(5));
            }
        }
        Ok(())
    }
    pub(super) fn layout_domains(&self) -> [u64; 2] {
        [self.state.identity, self.state.metadata_identity]
    }
    pub(super) fn has_live_pages(&self) -> bool {
        self.state.shared_offsets.load(Ordering::Relaxed) != 0
            || self.pages.borrow().values().any(|p| p.strong_count() != 0)
    }
    pub(super) fn has_writers(&self) -> bool {
        self.writers.active()
    }
    pub(super) fn sync(&self, data_only: bool) -> Result<()> {
        self.flush_range(0, u64::MAX)?;
        self.data.sync(data_only)
    }
    fn clean_shared(&self, start: u64, end: u64) {
        if let LiveLength::Shared(file) = &self.state.length {
            if let Some(owner) = file.accounting::<shared_account::Account>() {
                owner.clean(start, end);
            }
        }
    }
    fn prepare_sync_operation(
        &self,
        operation: SyncOperation,
    ) -> trames_shared::collections::PageQueue<(u64, Arc<FilePage>)> {
        let (start, end, write) = match operation {
            SyncOperation::File(_) | SyncOperation::Dirty => (0, u64::MAX, true),
            SyncOperation::Range {
                offset,
                length,
                flags,
            } => (
                offset & !(PAGE_SIZE - 1),
                if length == 0 {
                    u64::MAX
                } else {
                    offset + length - 1
                },
                flags & 2 != 0,
            ),
        };
        if write {
            self.clean_shared(start, end);
        }
        self.pages
            .borrow()
            .range(start..=end)
            .filter_map(|(&offset, page)| {
                let page = page.upgrade()?;
                if write && self.has_writers() && !page.deferred() {
                    page.dirty.store(true, Ordering::Relaxed);
                }
                let writing = page.flush_admission.busy()
                    || page
                        .writeback
                        .with(|owner| owner.upgrade())
                        .is_some_and(|ticket| !ticket.ready());
                (write && page.dirty.load(Ordering::Relaxed) || writing).then_some((offset, page))
            })
            .collect()
    }
    pub(super) fn sync_range(&self, offset: u64, length: u64, flags: u32) -> Result<()> {
        self.flush_requested_range(offset, length, flags)?;
        self.data.sync_range(offset, length, flags)
    }
    pub(super) fn flush_requested_range(&self, offset: u64, length: u64, flags: u32) -> Result<()> {
        if flags & 2 != 0 {
            let end = if length == 0 {
                u64::MAX
            } else {
                offset + length - 1
            };
            self.flush_range(offset, end)?;
        }
        Ok(())
    }
    pub(super) fn flush_range(&self, start: u64, end: u64) -> Result<()> {
        self.clean_shared(start, end);
        for (base, page) in self.live_pages(start & !(PAGE_SIZE - 1), end) {
            if self.has_writers() && !page.deferred() {
                page.dirty.store(true, Ordering::Relaxed);
            }
            self.flush(base, &page)?;
        }
        Ok(())
    }
    pub(super) fn truncate(&self, length: u64) -> Result<()> {
        if length == self.len() && !self.has_allocated_after(length)? {
            return Ok(());
        }
        self.sync(false)?;
        self.truncate_after_sync(length)
    }
    pub(super) fn punch_hole(&self, offset: u64, end: u64) -> Result<()> {
        self.data.punch_hole(offset, end)?;
        let first = offset.next_multiple_of(PAGE_SIZE);
        let last = end & !(PAGE_SIZE - 1);
        // A shared resource notifies every observing inode in one transaction.
        // A plain tmpfs mapping owns the weak file cache locally instead.
        let shared = self
            .shared_file()
            .is_some_and(|f| f.accounting::<shared_account::Account>().is_some());
        if !shared && first < last {
            trames_memory::backing_invalidated();
            self.state.replaced(first..last);
        }
        for (base, page) in self.live_pages(offset & !(PAGE_SIZE - 1), end - 1) {
            if base >= first && base < last {
                page.owners.invalidate_cache();
                page.replace(None);
                page.dirty.store(false, Ordering::Relaxed);
            }
            page.changed();
        }
        if offset < first {
            self.state.changed(Some(offset..end.min(first)));
        }
        if last < end && last >= first {
            self.state.changed(Some(last..end));
        }
        Ok(())
    }
    pub(super) fn truncate_after_sync(&self, length: u64) -> Result<()> {
        if length == self.len() && !self.has_allocated_after(length)? {
            return Ok(());
        }
        let previous_length = self.len();
        self.data.truncate_after_sync(length)?;
        if length < previous_length {
            trames_memory::backing_invalidated();
        }
        // No fallible page-in follows the EOF change. Writeback preserved the
        // existing prefix; resize only clears bytes which no longer exist.
        self.state.resized(previous_length, length);
        let first = length.min(previous_length) & !(PAGE_SIZE - 1);
        self.refresh_shared_pages(first, u64::MAX);
        for (base, page) in self.live_pages(first, u64::MAX) {
            if length < previous_length && base / PAGE_SIZE >= length.div_ceil(PAGE_SIZE) {
                page.owners.invalidate_cache();
                page.invalidation_generation.fetch_add(1, Ordering::Relaxed);
            }
            if base >= length && matches!(page.source, Source::Plain { .. }) {
                page.owners.invalidate_cache();
                page.replace(None);
                page.dirty.store(false, Ordering::Relaxed);
            } else if let Some(content) = page.resident().filter(|bytes| !bytes.is_shared()) {
                if base >= length {
                    page.replace(Some(PageStorage::zero()));
                } else if length - base < PAGE_SIZE {
                    let keep = (length - base) as usize;
                    content.with_write(keep, PAGE_SIZE as usize - keep, |out| out.fill(0));
                }
                // A store while the accepted writeback was parked still
                // owns its dirty prefix. Only pages wholly beyond EOF may
                // discard that publication after layout is reacquired.
                if base >= length {
                    page.dirty.store(false, Ordering::Relaxed);
                }
            }
            page.changed();
        }
        Ok(())
    }
    pub(super) fn has_allocated_after(&self, length: u64) -> Result<bool> {
        self.data.has_allocated_after(length)
    }
    pub(super) fn begin_transaction(
        &self,
    ) -> Result<
        core::result::Result<
            Option<trames_shared::FileTransactionLease>,
            Arc<dyn trames_shared::ResourceWait>,
        >,
    > {
        self.data.begin_transaction()
    }
}
#[derive(Clone)]
struct MappingMount(Arc<mounts::MountIdentity>);
impl MappingMount {
    fn new(mount: &OpenMount) -> Self {
        Self(mount.identity.clone())
    }
    fn identity(&self) -> &Arc<mounts::MountIdentity> {
        &self.0
    }
}
#[derive(Clone)]
struct MappingWriter {
    _lease: WriteLease,
}
impl MappingWriter {
    fn new(
        open: &Arc<SharedOpenDescription>,
        node: &NodeRef,
        writers: &Arc<Writers>,
        mount: Option<&MappingMount>,
    ) -> Result<Self> {
        let _super_admission = mount
            .map(|mount| mount.identity().fs.write_admission.for_caller())
            .transpose()?;
        let _admission = if let Some(mount) = mount {
            let mount = mount.identity();
            let guard = mount.writer_admission.for_caller()?;
            if mount.flags.get() & mounts::MS_RDONLY != 0 {
                return Err(Errno(30));
            }
            Some(guard)
        } else {
            None
        };
        let inode = node.borrow();
        inode.revoke_file_caps()?;
        Ok(Self {
            _lease: WriteLease::new(node, writers, mount.map(MappingMount::identity), Some(open)),
        })
    }
    #[cfg(test)]
    fn shared(&self) -> Option<WriteLease> {
        Some(self._lease.clone())
    }
}
#[derive(Clone)]
enum MappingOpen {
    Descriptor(Arc<SharedOpenDescription>),
    Image(Arc<ExecutableFile>),
}
impl MappingOpen {
    // Writeback only needs to pin the original open, never to exercise
    // descriptor rights on behalf of an executable.
    fn pin(&self) -> Arc<dyn Send + Sync> {
        match self {
            Self::Descriptor(open) => open.clone(),
            Self::Image(file) => file.clone(),
        }
    }
}
pub(super) fn executable_page(
    file: Arc<ExecutableFile>,
    offset: u64,
) -> Result<Option<Arc<dyn PageBacking>>> {
    let node = overlay::mapping_node(file.node.clone());
    {
        let mut n = node.borrow_mut();
        if n.volatile {
            return Ok(None);
        }
        let length = node.length_for(&n);
        let Content::File(data) = &mut n.content else {
            return Ok(None);
        };
        MappedData::install(data, true, length)?;
    }
    let mount = file
        .mount
        .as_ref()
        .map(|m| MappingMount(m.identity.clone()));
    Ok(Some(FileMapping::resolve(
        MappingOpen::Image(file),
        node,
        mount,
        offset,
        false,
        true,
        None,
    )?))
}
struct FileMapping {
    // Release the page before the lease in the ordinary (unpublished) case.
    // Pending writes retain only this page, never the OFD or write admission.
    cached: Arc<Offset>,
    // The VMA pins its original OFD even after private COW. Page bytes alone
    // cannot preserve flock, close notification or owner-control lifetime.
    open: MappingOpen,
    // Retain the original mount identity/flags, not an owner topology projection.
    mount: Option<MappingMount>,
    writable: bool,
    writer: Option<MappingWriter>,
    executable: bool,
}
// Only the offset, independent of the open description, is retained by
// pending writes and shared across aliases. Shmem has no writeback object.
pub(super) struct Offset {
    node: NodeRef,
    page: OffsetPage,
    state: Arc<MappingState>,
    offset: u64,
}
enum OffsetPage {
    Cached(Arc<FilePage>),
    Shared {
        cell: shared_account::Cell,
        identity: u64,
        pin: Slot<Option<(u64, Arc<SharedPage>)>>,
    },
}
impl core::ops::Deref for OffsetPage {
    type Target = file_cache::PageState;
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Cached(page) => page,
            Self::Shared { cell, .. } => cell,
        }
    }
}
impl core::ops::Deref for FileMapping {
    type Target = Offset;
    fn deref(&self) -> &Self::Target {
        &self.cached
    }
}
impl trames_memory::FilePublication for Offset {
    fn dirty(&self, batch: &mut trames_memory::JoinedWrites) {
        self.changed_page();
        batch.append(self.state.clone(), self.file_range());
    }
}

impl Offset {
    fn shared(
        node: NodeRef,
        state: Arc<MappingState>,
        offset: u64,
        file: &trames_shared::SharedFile,
    ) -> Result<Arc<Self>> {
        if !state.observing_shared.load(Ordering::Acquire) {
            shared_account::install(file, true)?;
            file.accounting::<shared_account::Account>()
                .expect("installed account")
                .observe(&state);
            state.observing_shared.store(true, Ordering::Release);
        }
        // Resolving an existing mapping must not wait for an unrelated
        // allocation in this file. Only a new cell needs registration.
        if let Some(pin) = file
            .accounting::<shared_account::Account>()
            .and_then(|account| account.offset(offset))
            .filter(|pin| Arc::ptr_eq(&pin.state, &state))
        {
            return Ok(pin);
        }
        let cell = shared_account::cell(file, offset)?;
        state.shared_offsets.fetch_add(1, Ordering::Relaxed);
        let pin = Arc::new(Self {
            node,
            state,
            offset,
            page: OffsetPage::Shared {
                cell,
                identity: trames_memory::new_backing_identity(),
                pin: Slot::default(),
            },
        });
        let OffsetPage::Shared { cell, .. } = &pin.page else {
            unreachable!()
        };
        while !cell.publication.bind_if_expired(&pin) {
            if let Some(old) = cell.publication.upgrade() {
                // Distinct inode projections share physical bytes and
                // accounting, but publish into their own change domains.
                if Arc::ptr_eq(&old.state, &pin.state) {
                    return Ok(old);
                }
                break;
            }
            // The last alias retired between bind and upgrade.
        }
        Ok(pin)
    }
    fn resident(&self) -> Option<Arc<SharedPage>> {
        match &self.page {
            OffsetPage::Cached(page) => page.resident_page(),
            OffsetPage::Shared { cell, pin, .. } => pin.with(|s| {
                let (generation, bytes) = s.as_ref()?;
                (*generation == cell.generation.load(Ordering::Relaxed)).then(|| bytes.clone())
            }),
        }
    }
    pub(super) fn retire_shared(&self) {
        if let OffsetPage::Shared { pin, .. } = &self.page {
            drop(pin.replace(None));
        }
    }
    fn load_shared(&self) -> core::result::Result<Arc<SharedPage>, MemoryError> {
        let OffsetPage::Shared { cell, pin, .. } = &self.page else {
            unreachable!()
        };
        let LiveLength::Shared(file) = &self.state.length else {
            unreachable!()
        };
        loop {
            if let Some(bytes) = self.resident() {
                return Ok(bytes);
            }
            let generation = cell.generation.load(Ordering::Relaxed);
            if self.offset / PAGE_SIZE >= self.state.len().div_ceil(PAGE_SIZE) {
                return Err(MemoryError::Bus(self.offset));
            }
            let scope = resource_io::Scope::enter();
            let loaded = cell.load(file, self.offset);
            let bytes = match scope.finish() {
                Some(pending) => return Err(pending.wait.fault(0)),
                None => loaded.map_err(|e| {
                    if e == Errno(12) {
                        MemoryError::Limit
                    } else {
                        MemoryError::BackingIo(e.0)
                    }
                })?,
            };
            // Commit under the pin lock only if truncate did not retire
            // this allocation. Release the previous physical pin outside it.
            let mut old = None;
            if pin.with(|slot| {
                if generation != cell.generation.load(Ordering::Relaxed) {
                    return false;
                }
                old = slot.replace((generation, bytes.clone()));
                true
            }) {
                drop(old);
                self.state.admitted(self.file_range());
                return Ok(bytes);
            }
        }
    }
    fn metadata_resident(&self) -> bool {
        match &self.page {
            OffsetPage::Cached(p) => !p.deferred() || p.external_generation().is_some(),
            OffsetPage::Shared { .. } => true,
        }
    }
    fn with_bytes<T>(
        &self,
        f: impl FnOnce(&PageStorage) -> T,
    ) -> core::result::Result<T, MemoryError> {
        match &self.page {
            OffsetPage::Cached(page) => page.with_bytes(f),
            OffsetPage::Shared { .. } => Ok(f(&PageStorage::Shared(self.load_shared()?))),
        }
    }

    fn changed(&self) {
        self.changed_page();
        self.state.changed(Some(self.file_range()));
    }
    fn file_range(&self) -> Range<u64> {
        self.offset..self.offset.saturating_add(PAGE_SIZE)
    }
    fn changed_page(&self) {
        // Like the first writable fault of a dirty mmap interval, update mtime
        // once until writeback/truncate cleans this page. Repeated CPU/native
        // stores must not acquire inode metadata or read the host clock. Page
        // and backing generations still change on EVERY write, for executable
        // aliases, exclusive monitors and incremental worker snapshots.
        match &self.page {
            OffsetPage::Shared { cell, .. } => {
                if cell.changed() {
                    self.node.borrow_mut().times[1] = storage::Timestamp::now();
                }
            }
            OffsetPage::Cached(page) => {
                if !page.dirty.load(Ordering::Relaxed) {
                    let mut resources = Some(CgroupResourceContext::capture());
                    let first = page.dirty_resources.with(|origin| {
                        if page.dirty.swap(true, Ordering::Relaxed) {
                            return false;
                        }
                        core::mem::swap(origin, &mut resources);
                        true
                    });
                    drop(resources);
                    if first {
                        self.node.borrow_mut().times[1] = storage::Timestamp::now();
                    }
                }
                page.changed();
            }
        }
    }
}
impl trames_memory::PageSource for Offset {
    fn instruction_revision(&self) -> u64 {
        match &self.page {
            OffsetPage::Shared { cell, .. } => cell
                .version()
                .wrapping_add(cell.generation.load(Ordering::Relaxed)),
            OffsetPage::Cached(page) => page.instruction_revision(),
        }
    }
    fn generation(&self) -> u64 {
        match &self.page {
            OffsetPage::Shared { cell, .. } => cell.generation.load(Ordering::Relaxed),
            OffsetPage::Cached(page) => page.generation(),
        }
    }
    fn requires_io(&self) -> bool {
        matches!(&self.page,OffsetPage::Cached(p) if p.requires_io())
    }
    fn load(&self) -> core::result::Result<Arc<SharedPage>, MemoryError> {
        match &self.page {
            OffsetPage::Shared { .. } => self.load_shared(),
            OffsetPage::Cached(page) => page.load(),
        }
    }
}
impl FileMapping {
    #[cfg(test)]
    fn create(
        open: OpenHandle,
        node: NodeRef,
        mount: Option<MappingMount>,
        offset: u64,
        writable: bool,
        executable: bool,
    ) -> Result<Arc<Self>> {
        Self::resolve(
            MappingOpen::Descriptor(open.borrow().shared.clone()),
            node,
            mount,
            offset,
            writable,
            executable,
            None,
        )
    }
    fn resolve(
        open: MappingOpen,
        node: NodeRef,
        mount: Option<MappingMount>,
        offset: u64,
        writable: bool,
        executable: bool,
        retained: Option<&MappingWriter>,
    ) -> Result<Arc<Self>> {
        let (cached, writers) =
            if let Content::File(FileData::Mapped(data)) = &node.borrow().content {
                let state = data.state.clone();
                let cached = if let LiveLength::Shared(file) = &state.length {
                    Offset::shared(node.clone(), state.clone(), offset, file)?
                } else {
                    let pressure = data
                        .pressure
                        .get_or_publish(|| pressure::Provider::new(data, &node));
                    pressure.observe(open.pin());
                    let resource: Arc<dyn trames_memory::CgroupReclaim> = pressure.clone();
                    let page = data.page(offset)?;
                    page.owners.register_reclaimer(&resource);
                    Arc::new(Offset {
                        node: node.clone(),
                        page: OffsetPage::Cached(page),
                        state,
                        offset,
                    })
                };
                (cached, data.writers.clone())
            } else {
                return Err(Errno(19));
            };
        // Faults, aliases and mremap retain the original write admission.
        // Never repeat the mmap-time capability mutation on a page fault.
        let writer = match retained {
            Some(writer) => Some(writer.clone()),
            None if writable => {
                let MappingOpen::Descriptor(description) = &open else {
                    return Err(Errno(13));
                };
                Some(MappingWriter::new(
                    description,
                    &node,
                    &writers,
                    mount.as_ref(),
                )?)
            }
            None => None,
        };
        Ok(Arc::new(Self {
            open,
            mount,
            cached,
            writable,
            writer,
            executable,
        }))
    }
}
impl trames_memory::shmem::ShmemMapping for FileMapping {
    fn file(&self) -> &trames_shared::SharedFile {
        let LiveLength::Shared(file) = &self.state.length else {
            unreachable!()
        };
        file
    }
    fn writable(&self) -> bool {
        self.writable
    }
    fn allocated(&self, offset: u64, count: usize) -> usize {
        self.file()
            .accounting::<shared_account::Account>()
            .map_or(0, |a| a.allocated(offset, count))
    }
    fn cold_residents(&self, offset: u64) -> usize {
        self.file()
            .accounting::<shared_account::Account>()
            .map_or(0, |a| a.cold_residents(offset))
    }
    fn window(
        &self,
        offset: u64,
    ) -> core::result::Result<trames_memory::shmem::WindowPin, MemoryError> {
        let scope = resource_io::Scope::enter();
        let result = shared_account::window(self.file(), offset);
        if let Some(pending) = scope.finish() {
            return Err(pending.wait.fault(0));
        }
        result.map_err(|e| MemoryError::BackingIo(e.0))
    }
    fn publish(
        &self,
        base: u64,
        mut bits: u64,
        first: bool,
        batch: &mut trames_memory::JoinedWrites,
    ) {
        if first {
            self.node.borrow_mut().times[1] = storage::Timestamp::now();
        }
        // Hand adjacent dirty pages to the original inode history together.
        // A clean gap (including one in a different alias) remains clean.
        while bits != 0 {
            let lo = bits.trailing_zeros();
            let n = (bits >> lo).trailing_ones();
            let start = base + u64::from(lo) * PAGE_SIZE;
            batch.append(self.state.clone(), start..start + u64::from(n) * PAGE_SIZE);
            bits &= !(u64::MAX >> (64 - n) << lo);
        }
    }
}

impl PageBacking for FileMapping {
    fn shmem(&self) -> Option<&dyn trames_memory::shmem::ShmemMapping> {
        (self.state.stable
            && matches!(self.state.length, LiveLength::Shared(_))
            && matches!(self.page, OffsetPage::Shared { .. }))
        .then_some(self)
    }
    fn watch_instruction_epoch(&self, epoch: &Arc<AtomicU64>) {
        let observer = Arc::downgrade(epoch);
        let mut history = self.state.changes.borrow_mut();
        history.code.retain(|entry| entry.epoch.strong_count() != 0);
        let end = self.offset.saturating_add(PAGE_SIZE);
        if let Some(entry) = history
            .code
            .iter_mut()
            .find(|entry| entry.epoch.ptr_eq(&observer))
        {
            entry.span.start = entry.span.start.min(self.offset);
            entry.span.end = entry.span.end.max(end);
        } else {
            history.code.push(CodeObserver {
                epoch: observer,
                span: self.offset..end,
            });
        }
    }
    fn refault_extent(&self) -> Option<(u64, u64)> {
        self.state
            .stable
            .then_some((self.state.identity, self.offset))
    }
    fn reclaimed(&self, group: &trames_memory::MemoryCgroup) -> bool {
        matches!(&self.page,OffsetPage::Cached(p) if p.reclaimed_owner.with(|owner|owner.upgrade()).is_some_and(|owner|owner.is_within(group)))
    }
    fn invalidation_generation(&self) -> u64 {
        match &self.page {
            OffsetPage::Shared { cell, .. } => cell.truncation.load(Ordering::Relaxed),
            OffsetPage::Cached(p) => p
                .invalidation_generation
                .load(Ordering::Relaxed)
                .wrapping_add(p.external_version()),
        }
    }
    fn mapped_residents(&self) -> Option<&trames_memory::MappedResidents> {
        Some(&self.page.owners)
    }
    fn proc_dirty(&self) -> bool {
        match &self.page {
            OffsetPage::Shared { cell, .. } => cell.dirty(),
            OffsetPage::Cached(page) => page.dirty.load(Ordering::Relaxed),
        }
    }
    fn range_residents(&self) -> usize {
        match &self.page {
            OffsetPage::Shared { cell, .. } => cell.range_residents(),
            OffsetPage::Cached(_) => 0,
        }
    }
    fn proc_file(&self) -> Option<trames_memory::MappingFileInfo> {
        // ELF records its resolved path, device and inode for the complete
        // segment (including the zero-padded final page) in record_image_file.
        let MappingOpen::Descriptor(open) = &self.open else {
            return None;
        };
        let FdKind::Node(path) = &open.kind else {
            return None;
        };
        let (path_mount, mut path) = open
            .mount_resource
            .get()
            .and_then(|m| mounts::mapping_path(m, path))
            .map_or_else(
                || (self.mount.as_ref().map(|m| m.identity().id), path.clone()),
                |(id, path)| (Some(id), path),
            );
        let node = self.node.borrow();
        let device = self
            .mount
            .as_ref()
            .filter(|m| m.0.kind == mounts::Kind::Overlay)
            .map_or(node.device, |m| m.0.device);
        if node.links == 0 {
            path.extend_from_slice(b" (deleted)");
        }
        Some(trames_memory::MappingFileInfo {
            device,
            inode: node.inode,
            path: path.into(),
            path_mount,
        })
    }
    fn layout(&self) -> Option<Arc<trames_memory::layout::Layout>> {
        Some(self.node.layout.get_or_publish(Default::default).clone())
    }
    fn parallel_versioned(&self) -> bool {
        true
    }
    fn parallel_change_domain(&self) -> Option<(u64, u64)> {
        // Pseudo inodes can replace their entire content when refreshed. Lower
        // projections also retain their original owner-based change domain.
        if matches!(self.state.length, LiveLength::Inode(_)) {
            return match &self.node.borrow().content {
                Content::File(FileData::Mapped(data)) => Some(data.state.domain()),
                _ => None,
            };
        }
        Some(self.state.domain())
    }
    fn mapping_events(&self) -> Option<(u64, &trames_shared::ChangeSource)> {
        self.state.stable.then(|| {
            (
                self.state.metadata_identity,
                self.state.metadata_length.changes(),
            )
        })
    }
    fn parallel_metadata_domain(&self) -> Option<(u64, u64)> {
        if self.state.stable && self.metadata_resident() {
            // Resident data already shares its canonical physical bytes. Only
            // EOF/source/layout changes require another mapping preparation.
            // A distinct identity keeps executable aliases on byte versions.
            Some((
                self.state.metadata_identity,
                self.state
                    .metadata_generation
                    .load(Ordering::Relaxed)
                    .wrapping_add(self.state.metadata_length.revision()),
            ))
        } else {
            self.parallel_change_domain()
        }
    }
    fn parallel_metadata_changes_since(&self, generation: u64) -> Option<Vec<Range<u64>>> {
        if self.state.stable && self.metadata_resident() {
            None // rare EOF/layout changes revisit every alias, including COW
        } else {
            self.parallel_changes_since(generation)
        }
    }
    fn parallel_commit_isolated(&self) -> bool {
        // Providers retain synchronized original resources. Published bytes use
        // SharedPage ownership/gates; writeback/drop use the same guards. Local VM
        // calls cannot truncate/replace another View's allocation. Volatile
        // inode projections keep the conservative owner boundary.
        self.state.stable
    }
    fn parallel_domain_offset(&self) -> Option<u64> {
        Some(self.offset)
    }
    fn parallel_changes_since(&self, generation: u64) -> Option<Vec<Range<u64>>> {
        if matches!(self.state.length, LiveLength::Inode(_)) {
            let node = self.node.borrow();
            let Content::File(FileData::Mapped(data)) = &node.content else {
                return None;
            };
            if !Arc::ptr_eq(&data.state, &self.state) {
                return None;
            }
        }
        self.state.changes_since(generation)
    }
    fn cpu_borrow_safe(&self) -> bool {
        // CPU and native-span methods inspect resident file bytes/metadata
        // only; they cannot re-enter the containing VM. Span callbacks invoke
        // only the supplied memory operation, without yielding to guest code.
        true
    }
    fn native_resident(&self) -> bool {
        self.resident().is_some()
    }
    fn write_tracking(&self) -> trames_memory::WriteTracking {
        trames_memory::WriteTracking::File
    }
    fn parallel_key(&self) -> Option<(u64, u64)> {
        Some((
            match &self.page {
                OffsetPage::Cached(p) => p.identity,
                OffsetPage::Shared { identity, .. } => *identity,
            },
            0,
        ))
    }
    fn shared_page(&self) -> Option<Arc<SharedPage>> {
        self.resident()
    }
    fn page_source(&self) -> Option<Arc<dyn trames_memory::PageSource>> {
        Some(match &self.page {
            OffsetPage::Cached(page) => page.clone() as Arc<dyn trames_memory::PageSource>,
            OffsetPage::Shared { .. } => self.cached.clone(),
        })
    }
    fn file_publication(&self) -> Option<alloc::sync::Weak<dyn trames_memory::FilePublication>> {
        if self.writable {
            Some(Arc::downgrade(&self.cached)
                as alloc::sync::Weak<dyn trames_memory::FilePublication>)
        } else {
            None
        }
    }
    fn publish_joined_write(
        &self,
        _: usize,
        _: usize,
        batch: &mut trames_memory::JoinedWrites,
    ) -> core::result::Result<(), MemoryError> {
        if !self.writable {
            return Err(MemoryError::BackingIo(13));
        }
        trames_memory::FilePublication::dirty(&*self.cached, batch);
        Ok(())
    }
    fn publish_write(&self, _: usize, _: usize) -> core::result::Result<(), MemoryError> {
        if !self.writable {
            return Err(MemoryError::BackingIo(13));
        }
        self.changed();
        Ok(())
    }
    fn check(&self, address: u64) -> core::result::Result<(), MemoryError> {
        let length = self.state.len();
        if self.offset / PAGE_SIZE >= length.div_ceil(PAGE_SIZE) {
            return Err(MemoryError::Bus(address));
        }
        Ok(())
    }
    fn read(&self, offset: usize, out: &mut [u8]) -> core::result::Result<(), MemoryError> {
        self.with_bytes(|storage| storage.copy_read(offset, out))?;
        Ok(())
    }
    fn write(&self, offset: usize, bytes: &[u8]) -> core::result::Result<(), MemoryError> {
        if !self.writable {
            return Err(MemoryError::BackingIo(13));
        }
        self.with_bytes(|storage| storage.copy_write(offset, bytes))?;
        self.changed();
        Ok(())
    }
    fn with_read(
        &self,
        offset: usize,
        len: usize,
        f: &mut dyn FnMut(&[u8]),
    ) -> core::result::Result<bool, MemoryError> {
        self.with_bytes(|storage| storage.with_read(offset, len, f))?;
        Ok(true)
    }
    fn with_write(
        &self,
        offset: usize,
        len: usize,
        f: &mut dyn FnMut(&mut [u8]),
    ) -> core::result::Result<bool, MemoryError> {
        if !self.writable {
            return Err(MemoryError::BackingIo(13));
        }
        self.with_bytes(|storage| storage.with_write(offset, len, f))?;
        self.changed();
        Ok(true)
    }
    fn sync(&self) -> core::result::Result<(), MemoryError> {
        let scope = resource_io::Scope::enter();
        let node = self.node.borrow();
        let result = if let Content::File(FileData::Mapped(data)) = &node.content {
            data.sync(false)
        } else {
            Ok(())
        };
        resource_io::memory_result(scope.finish(), result)
    }
    fn sync_resource(
        &self,
    ) -> Option<core::result::Result<Arc<dyn trames_memory::SyncResource>, MemoryError>> {
        Some(
            sync::Resource::capture(self)
                .map(|resource| Arc::new(resource) as Arc<dyn trames_memory::SyncResource>)
                .map_err(|error| MemoryError::BackingIo(error.0)),
        )
    }
    fn sync_key(&self) -> Option<u64> {
        Some(self.node.identity)
    }
    fn version(&self) -> u64 {
        trames_memory::PageSource::instruction_revision(&*self.cached)
            .wrapping_add(self.resident().map_or(0, |p| p.revision()))
    }
    fn executable(&self) -> bool {
        self.executable
    }
    fn writable(&self) -> bool {
        self.writable
    }
    fn linear_mapping(&self) -> bool {
        true
    }
    fn shared_dirty_tracking(&self) -> bool {
        self.writable
            && self.state.stable
            && match &self.page {
                OffsetPage::Shared { .. } => self.resident().is_some(),
                OffsetPage::Cached(p) => p.resident().is_some_and(|s| s.is_shared()),
            }
    }
    fn prepaid_shmem(&self, offset: u64) -> bool {
        self.state.stable
            && offset
                .checked_add(PAGE_SIZE)
                .is_some_and(|end| end <= self.state.len())
            && matches!(&self.state.length, LiveLength::Shared(file) if shared_account::prepaid(file, offset))
    }
    fn resident_alias(&self, offset: u64) -> Option<Arc<dyn PageBacking>> {
        if !self.state.stable || offset >= self.state.len() {
            return None;
        }
        let LiveLength::Shared(file) = &self.state.length else {
            return None;
        };
        let cached = file
            .accounting::<shared_account::Account>()?
            .offset(offset)?;
        if !Arc::ptr_eq(&cached.state, &self.state) {
            return None;
        }
        cached.resident()?;
        Some(Arc::new(Self {
            cached,
            open: self.open.clone(),
            mount: self.mount.clone(),
            writable: self.writable,
            writer: self.writer.clone(),
            executable: self.executable,
        }))
    }
    fn next_page(&self, pages: u64) -> core::result::Result<Arc<dyn PageBacking>, MemoryError> {
        let offset = self
            .offset
            .checked_add(
                pages
                    .checked_mul(PAGE_SIZE)
                    .ok_or(MemoryError::InvalidRange)?,
            )
            .ok_or(MemoryError::InvalidRange)?;
        // Resolving a shmem offset can wait for the allocation owner even
        // before FilePage::load_from. Keep that wait attached to this fault.
        let scope = resource_io::Scope::enter();
        if let LiveLength::Shared(file) = &self.state.length {
            let page = Offset::shared(self.node.clone(), self.state.clone(), offset, file);
            let cached = resource_io::memory_result(scope.finish(), page)?;
            return Ok(Arc::new(Self {
                cached,
                open: self.open.clone(),
                mount: self.mount.clone(),
                writable: self.writable,
                writer: self.writer.clone(),
                executable: self.executable,
            }));
        }
        let page = Self::resolve(
            self.open.clone(),
            self.node.clone(),
            self.mount.clone(),
            offset,
            self.writable,
            self.executable,
            self.writer.as_ref(),
        );
        resource_io::memory_result(scope.finish(), page).map(|page| page as Arc<dyn PageBacking>)
    }
}
impl Drop for Offset {
    fn drop(&mut self) {
        let OffsetPage::Cached(page) = &self.page else {
            self.state.shared_offsets.fetch_sub(1, Ordering::Relaxed);
            return;
        };
        // Closing the descriptor/unlinking the path never invalidates this inode.
        if let Content::File(FileData::Mapped(data)) = &self.node.borrow().content {
            let _ = data.flush(self.offset, page);
            let mut pages = data.pages.borrow_mut();
            if Arc::strong_count(page) == 1 {
                pages.remove(&self.offset);
            }
        }
    }
}
pub(crate) struct UringPages {
    pub pages: Vec<Arc<FilePage>>,
    pub bytes: Vec<Arc<SharedPage>>,
    pub wait: Option<Arc<trames_memory::PageWait>>,
}
impl UringPages {
    pub fn progress(&mut self) -> Result<bool> {
        if self.wait.as_ref().is_some_and(|wait| !wait.ready()) {
            return Ok(false);
        }
        let _resumed = self.wait.take();
        while self.bytes.len() < self.pages.len() {
            let page = &self.pages[self.bytes.len()];
            match page.load_page() {
                Ok(bytes) => self.bytes.push(bytes),
                Err(MemoryError::Pending(fault)) => {
                    self.wait = Some(fault.wait);
                    return Ok(false);
                }
                Err(error) => return Err(resource_io::memory_error(error)),
            }
        }
        Ok(true)
    }
}

/// Pin the original mapped page objects before publishing an io_uring OFD.
/// Kernel queue access and guest mappings therefore use the same byte domain.
pub(super) fn uring_pages(budget: trames_shared::SharedBudget, length: u64) -> Result<UringPages> {
    let backing = trames_memory::anonymous_file(budget).map_err(storage::host_errno)?;
    shared_account::install(&backing, false)?;
    backing
        .set_len(length as usize)
        .map_err(storage::host_errno)?;
    let data = MappedData::with_inode(FileData::Shared(backing), true, None);
    let pages = data.batch(0, length)?;
    Ok(UringPages {
        pages,
        bytes: Vec::new(),
        wait: None,
    })
}
/// Original mmap open description. Retain before yielding for file layout
/// admission; descriptor close/reuse cannot redirect the accepted mapping.
#[derive(Clone)]
pub struct MappingFile(Descriptor, Option<perf::Policy>);
impl MappingFile {
    /// Device mappings (including Binder) can depend on the final address.
    pub fn is_regular_mapping(&self) -> bool {
        let open = self.0.open.borrow();
        open.native_image.is_none()
            && open.anonymous.is_none()
            && open.socket.is_none()
            && open.control.is_none()
            && open
                .data_node()
                .is_some_and(|node| matches!(node.borrow().content, Content::File(_)))
    }
    pub fn accepts_hint(&self) -> bool {
        !matches!(
            self.0.open.borrow().anonymous,
            Some(events::Anonymous::Uring(_))
        )
    }
    /// /dev/zero becomes anonymous storage, but a shared mapping retains
    /// the open description's write ceiling even after close.
    pub fn zero_mapping_may_write(&self, shared: bool, writable: bool) -> Result<Option<bool>> {
        let o = self.0.open.borrow();
        if !o
            .node
            .as_ref()
            .is_some_and(|n| n.simple_device == Some(simple_device::Kind::Zero))
        {
            return Ok(None);
        }
        if o.flags.get() & O_PATH != 0 {
            return Err(Errno(9));
        }
        let may_write = !shared || o.flags.get() & 3 == 2;
        if !fd_can_read(o.flags.get()) || writable && !may_write {
            return Err(Errno(13));
        }
        Ok(Some(may_write))
    }
    /// Binder receive mappings carry their selected original-mm address. Other
    /// files keep the ordinary offset-only mapping path unchanged.
    pub fn binder_source(
        &self,
        address: u64,
        offset: u64,
        len: u64,
        writable: bool,
    ) -> Option<Result<Arc<dyn PageBacking>>> {
        let open = self.0.open.borrow();
        let events::SharedControl::Binder(process) = open.control.as_ref()? else {
            return None;
        };
        Some(if open.flags.get() & O_PATH != 0 {
            Err(Errno(9))
        } else {
            process.mapping(address, offset, len, writable)
        })
    }
    pub fn layout(&self) -> Option<Arc<trames_memory::layout::Layout>> {
        let node = self.0.open.borrow().data_node()?;
        Some(node.layout.get_or_publish(Default::default).clone())
    }
    pub fn executable(&self) -> bool {
        let open = self.0.open.borrow();
        open.native_image.is_none()
            && open.socket.is_none()
            && !matches!(
                open.anonymous,
                Some(events::Anonymous::Uring(_) | events::Anonymous::Perf(_))
            )
            && !matches!(open.control, Some(events::SharedControl::Binder(_)))
            && open
                .mount
                .as_ref()
                .is_none_or(|m| m.flags.get() & mounts::MS_NOEXEC == 0)
    }
    pub fn pages(
        &self,
        offset: u64,
        len: u64,
        shared: bool,
        writable: bool,
    ) -> Result<Vec<Arc<dyn PageBacking>>> {
        self.source(offset, len, shared, writable, None)?
            .pages(len)
            .map_err(resource_io::memory_error)
    }
    /// Admit the entire VMA once. Even fixed device pages are resolved by
    /// offset from the exact region selected here, never by a later fd lookup.
    pub fn source_for_memory(
        &self,
        offset: u64,
        len: u64,
        shared: bool,
        writable: bool,
        memory: &trames_memory::Memory,
    ) -> Result<Arc<dyn PageBacking>> {
        use trames_memory::CpuMemory;
        let context = self.1.as_ref().and_then(|_| memory.proc_address_space());
        self.source(offset, len, shared, writable, context)
    }
    fn source(
        &self,
        offset: u64,
        len: u64,
        shared: bool,
        writable: bool,
        context: Option<u64>,
    ) -> Result<Arc<dyn PageBacking>> {
        let o = self.0.open.borrow();
        if o.flags.get() & O_PATH != 0 {
            return Err(Errno(9));
        }
        if !fd_can_read(o.flags.get()) {
            return Err(Errno(13));
        }
        if let Some(events::Anonymous::Uring(ring)) = &o.anonymous {
            let ring = ring.clone();
            let open = o.shared.clone();
            drop(o);
            if let Some(id) = trames_kernel_files::uring::buffers::mapping_id(offset)? {
                return ring.descriptor_source(open, id, len);
            }
            return ring.queue_source(open, offset, len, shared);
        }
        if let Some(events::SharedControl::Perf(event)) = &o.control {
            return event.source(
                o.shared.clone(),
                (offset, len),
                shared,
                writable,
                self.1.as_ref().ok_or(Errno(22))?,
                context.ok_or(Errno(22))?,
            );
        }
        if shared && writable && o.flags.get() & 3 != 2 {
            return Err(Errno(13));
        }
        if let Some(socket) = &o.socket {
            return socket
                .packet_ring_source(o.shared.clone(), offset, len, shared)
                .map_err(|e| Errno(e.0));
        }
        if o.oom.is_some()
            || o.mount
                .as_ref()
                .is_some_and(|m| m.kind == mounts::Kind::Cgroup)
        {
            return Err(Errno(19));
        }
        if let Some(image) = &o.native_image {
            return image
                .cpu_source(offset, len)
                .map_err(|e| Errno(e.raw_os_error().unwrap_or(5) as u32));
        }
        if let Some(events::SharedControl::FuseFile(file)) = &o.control {
            let file = file.clone();
            let original = SharedFd {
                open: o.shared.clone(),
            };
            drop(o);
            return file.mapping_source(original, offset, len, shared, writable);
        }
        let node = overlay::mapping_node(o.data_node().ok_or(Errno(19))?);
        let readonly = o.mount.as_ref().is_some_and(|m| m.readonly());
        if shared && writable && readonly {
            return Err(Errno(30));
        }
        let sealed = node
            .borrow()
            .seals
            .is_some_and(trames_kernel_files::memfd::denies_write);
        if shared && writable && sealed {
            return Err(Errno(1));
        }
        #[cfg(all(feature = "hostfs", unix))]
        // Leave private-only native files on their demand-read path. Once
        // the inode has shared pages, subsequent private mappings must also
        // fault from the same bytes until the guest makes a COW copy.
        if let Some(file) = o.host_file.as_ref().filter(|_| {
            !shared && !matches!(node.borrow().content, Content::File(FileData::Mapped(_)))
        }) {
            let executable = o
                .mount
                .as_ref()
                .is_none_or(|m| m.flags.get() & mounts::MS_NOEXEC == 0);
            let host = node.host.get().ok_or(Errno(19))?.clone();
            return hostfs::private_source(
                o.shared.clone(),
                file.clone(),
                host,
                node.layout.get_or_publish(Default::default).clone(),
                offset,
                len,
                executable,
            );
        }
        let may_write =
            !readonly && shared && o.flags.get() & 3 == 2 && !sealed && !node.borrow().volatile;
        let mut n = node.borrow_mut();
        let length = node.length_for(&n);
        let stable = !n.volatile;
        let Content::File(data) = &mut n.content else {
            return Err(Errno(19));
        };
        MappedData::install(data, stable, length)?;
        offset.checked_add(len).ok_or(Errno(22))?;
        drop(n);
        let mount = o.mount.as_ref().map(MappingMount::new);
        let executable = mount
            .as_ref()
            .is_none_or(|m| m.identity().flags.get() & mounts::MS_NOEXEC == 0);
        let open = MappingOpen::Descriptor(o.shared.clone());
        drop(o);
        Ok(FileMapping::resolve(
            open, node, mount, offset, may_write, executable, None,
        )?)
    }
}
impl Vfs {
    pub fn mapping_file(&self, fd: u32) -> Result<MappingFile> {
        self.descriptor(fd).map(|descriptor| {
            let policy = matches!(
                descriptor.open.borrow().control,
                Some(events::SharedControl::Perf(_))
            )
            .then(|| perf::Policy::new(self));
            MappingFile(descriptor, policy)
        })
    }
    pub fn mapping_pages(
        &self,
        fd: u32,
        offset: u64,
        len: u64,
        shared: bool,
        writable: bool,
    ) -> Result<Vec<Arc<dyn PageBacking>>> {
        self.mapping_file(fd)?.pages(offset, len, shared, writable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mapped_writeback_does_not_merge_equal_reported_inodes_from_distinct_filesystems() {
        use trames_memory::{Memory, Permissions};
        let mut first = Vfs::default();
        let mut second = Vfs::default();
        let mut memory = Memory::default();
        for (vfs, base, byte) in [(&mut first, 0x1000, 41), (&mut second, 0x2000, 42)] {
            vfs.import_file(b"/file", vec![7; PAGE_SIZE as usize])
                .unwrap();
            let fd = vfs.open_at(AT_FDCWD, b"/file", 2, 0).unwrap();
            memory
                .map_backed(
                    base,
                    vfs.mapping_pages(fd, 0, PAGE_SIZE, true, true).unwrap(),
                    true,
                    Permissions::RW,
                    false,
                )
                .unwrap();
            memory.write(base, &[byte]).unwrap();
        }
        let a = first.node(b"/file").unwrap();
        let b = second.node(b"/file").unwrap();
        assert_eq!(
            a.borrow().inode,
            b.borrow().inode,
            "valid inode numbers are local to each filesystem"
        );
        memory.sync_range(0x1000, 2 * PAGE_SIZE).unwrap();
        for (node, expected) in [(a, 41), (b, 42)] {
            let node = node.borrow();
            let Content::File(FileData::Mapped(data)) = &node.content else {
                panic!("mapped original file")
            };
            // Read original storage below its coherent mapping cache, before
            // VFS drop/sync could accidentally hide a missed writeback.
            assert_eq!(data.data.read_at(0, 1).unwrap(), vec![expected]);
        }
    }
    #[test]
    fn page_storage_is_send_sync_and_last_worker_release_retires_the_allocation() {
        fn send_sync<T: Send + Sync>() {}
        send_sync::<FilePage>();
        let page = FilePage::new(PageStorage::zero());
        let weak = Arc::downgrade(&page);
        let (release, wait) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            wait.recv().unwrap();
            drop(page);
        });
        assert!(weak.upgrade().is_some());
        release.send(()).unwrap();
        worker.join().unwrap();
        assert!(weak.upgrade().is_none());
    }
    #[test]
    fn cached_mapping_refreshes_after_storage_replacement_and_preserves_live_eof() {
        let mut v = Vfs::default();
        let fd = v.open_at(AT_FDCWD, b"/cached-page", 0x42, 0o600).unwrap();
        v.truncate_fd(fd, PAGE_SIZE).unwrap();
        let mut m = trames_memory::Memory::default();
        mapped(
            &v,
            &mut m,
            fd,
            0x40000,
            PAGE_SIZE,
            true,
            trames_memory::Permissions::RW,
        );
        m.write_array(0x40008, *b"before!!").unwrap();
        assert_eq!(m.read_array::<8>(0x40008).unwrap(), *b"before!!");
        v.truncate_fd(fd, 0).unwrap();
        assert_eq!(m.read_array::<8>(0x40008), Err(MemoryError::Bus(0x40008)));
        v.truncate_fd(fd, PAGE_SIZE).unwrap();
        assert_eq!(m.read_array::<8>(0x40008).unwrap(), [0; 8]);
        m.write_array(0x40008, *b"after!!!").unwrap();
        m.sync_range(0x40000, PAGE_SIZE).unwrap();
        v.seek(fd, 8, 0).unwrap();
        assert_eq!(v.read(fd, 8).unwrap(), b"after!!!");
    }
    use trames_memory::{Access, Memory, Permissions};
    #[test]
    fn mappings_keep_original_ofd_through_cow_fork_discard_remap_and_final_unmap() {
        use trames_memory::parallel::Registry;
        for (shared, permissions) in [
            (false, Permissions::RW),
            (true, Permissions::RW),
            (false, Permissions::R),
        ] {
            let mut v = Vfs::default();
            let fd = v.open_at(AT_FDCWD, b"/mapped-ofd", 0x42, 0o600).unwrap();
            v.truncate_fd(fd, PAGE_SIZE * 4).unwrap();
            let contender = v.open_at(AT_FDCWD, b"/mapped-ofd", 2, 0).unwrap();
            v.flock(fd, 6).unwrap();
            let notify = v.inotify_init(O_NONBLOCK).unwrap();
            v.inotify_add(notify, b"/mapped-ofd", 8).unwrap();
            let mut m = Memory::default();
            mapped(&v, &mut m, fd, 0x40000, PAGE_SIZE * 2, shared, permissions);
            if permissions.write {
                m.write_array(0x40000, [7; 8]).unwrap();
            }
            let mut child = m.clone();
            if permissions.write {
                child.write_array(0x41000, [9; 8]).unwrap();
            }
            v.close(fd).unwrap();
            assert_eq!(v.flock(contender, 6), Err(Errno(11)));
            assert_eq!(v.read(notify, 4096), Err(Errno(11)));
            m.discard(0x40000, PAGE_SIZE * 2).unwrap();
            assert_eq!(
                m.read_array::<8>(0x40000).unwrap(),
                [if shared { 7 } else { 0 }; 8]
            );
            m.unmap(0x40000, PAGE_SIZE).unwrap();
            m.remap(0x41000, PAGE_SIZE, 0x80000, PAGE_SIZE * 2, false)
                .unwrap();
            assert_eq!(m.read_array::<8>(0x81000).unwrap(), [0; 8]);
            m.protect(0x80000, PAGE_SIZE * 2, Permissions::R).unwrap();
            let mut registry = Registry::default();
            drop(m.parallel_view(&mut registry).unwrap());
            drop(child);
            assert_eq!(v.flock(contender, 6), Err(Errno(11)));
            m.map_fixed(0x80000, PAGE_SIZE, Permissions::RW).unwrap();
            assert_eq!(v.flock(contender, 6), Err(Errno(11)));
            assert_eq!(v.read(notify, 4096), Err(Errno(11)));
            // The cached parallel byte snapshot can outlive the provider. It
            // must neither discard an active VMA pin nor delay final OFD close.
            m.unmap(0x81000, PAGE_SIZE).unwrap();
            v.flock(contender, 6).unwrap();
            let event = v.read(notify, 4096).unwrap();
            assert_eq!(event.len(), 16);
            assert_eq!(u32::from_le_bytes(event[4..8].try_into().unwrap()), 8);
            assert_eq!(v.read(notify, 4096), Err(Errno(11)));
        }
    }
    #[test]
    fn live_mapping_state_is_shared_without_sampling_or_retaining_inode() {
        fn send_sync<T: Send + Sync>() {}
        send_sync::<MappingState>();
        for shared in [false, true] {
            let mut v = Vfs::default();
            let fd = if shared {
                v.memfd_create(b"mapping-state", 0).unwrap()
            } else {
                v.open_at(AT_FDCWD, b"/mapping-state", 0x42, 0o600).unwrap()
            };
            v.truncate_fd(fd, PAGE_SIZE).unwrap();
            let maps = v.mapping_pages(fd, 0, PAGE_SIZE, true, true).unwrap();
            let node = v
                .descriptor(fd)
                .unwrap()
                .open
                .borrow()
                .node
                .clone()
                .unwrap();
            let state = match &node.borrow().content {
                Content::File(FileData::Mapped(data)) => data.state.clone(),
                _ => unreachable!(),
            };
            let weak_node = Arc::downgrade(&node);
            let domain = state.domain();
            let (tx, rx) = std::sync::mpsc::channel();
            let (answer, result) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                for () in rx {
                    answer.send((state.len(), state.domain())).unwrap();
                }
                state
            });
            for length in [PAGE_SIZE * 2, 0, PAGE_SIZE + 1] {
                v.truncate_fd(fd, length).unwrap();
                tx.send(()).unwrap();
                let (live, changed) = result
                    .recv_timeout(core::time::Duration::from_secs(5))
                    .unwrap();
                assert_eq!(live, length);
                assert_eq!(changed.0, domain.0);
                assert_ne!(changed.1, domain.1);
            }
            drop(node);
            if !shared {
                v.unlink_at(AT_FDCWD, b"/mapping-state", false).unwrap();
            }
            v.close(fd).unwrap();
            drop(maps);
            assert!(weak_node.upgrade().is_none());
            drop(tx);
            let state = worker.join().unwrap();
            assert_eq!(state.len(), PAGE_SIZE + 1);
        }
    }
    #[test]
    fn joined_mapping_coalesces_adjacent_pages_but_preserves_holes() {
        let mut v = Vfs::default();
        let fd = v.memfd_create(b"join", 0).unwrap();
        v.truncate_fd(fd, 4 * PAGE_SIZE).unwrap();
        let maps = v.mapping_pages(fd, 0, 4 * PAGE_SIZE, true, true).unwrap();
        for page in &maps {
            page.write(0, b"x").unwrap();
        }
        let versions: Vec<_> = maps.iter().map(|page| page.version()).collect();
        let start = maps[0].parallel_change_domain().unwrap();
        {
            let mut batch = trames_memory::JoinedWrites::default();
            for i in [0, 1, 3] {
                maps[i].publish_joined_write(0, 4096, &mut batch).unwrap();
            }
        }
        let end = maps[0].parallel_change_domain().unwrap();
        assert_eq!(end, (start.0, start.1 + 2));
        assert_eq!(
            maps[0].parallel_changes_since(start.1).unwrap(),
            [0..2 * PAGE_SIZE, 3 * PAGE_SIZE..4 * PAGE_SIZE]
        );
        for i in 0..4 {
            assert_eq!(maps[i].version(), versions[i] + u64::from(i != 2));
        }
    }
    #[test]
    fn dirty_mapping_access_avoids_inode_and_clock_but_versions_every_write() {
        for shared in [false, true] {
            let mut v = Vfs::default();
            let fd = if shared {
                v.memfd_create(b"mapping-hot", 0).unwrap()
            } else {
                v.open_at(AT_FDCWD, b"/mapping-hot", 0x42, 0o600).unwrap()
            };
            v.truncate_fd(fd, PAGE_SIZE).unwrap();
            let maps = v.mapping_pages(fd, 0, PAGE_SIZE, true, true).unwrap();
            let node = v
                .descriptor(fd)
                .unwrap()
                .open
                .borrow()
                .node
                .clone()
                .unwrap();
            node.borrow_mut().times[1] = storage::Timestamp::default();
            maps[0].write(0, b"first").unwrap();
            let first = node.borrow().times[1];
            assert_ne!(first, storage::Timestamp::default());
            let mut version = maps[0].version();
            let mut domain = maps[0].parallel_change_domain().unwrap();
            // A real outstanding exclusive inode borrow makes any accidental
            // metadata access panic, without adding instrumentation to hot code.
            let guard = node.borrow_mut();
            for native in [false, true] {
                maps[0].check(0x1000).unwrap();
                if native {
                    assert!(maps[0]
                        .with_write(0, 5, &mut |b| b.copy_from_slice(b"again"))
                        .unwrap());
                } else {
                    maps[0].write(0, b"again").unwrap();
                }
                let mut bytes = [0; 5];
                maps[0].read(0, &mut bytes).unwrap();
                assert_eq!(&bytes, b"again");
                assert_ne!(maps[0].version(), version);
                assert_ne!(maps[0].parallel_change_domain().unwrap(), domain);
                version = maps[0].version();
                domain = maps[0].parallel_change_domain().unwrap();
            }
            maps[0].publish_write(0, 5).unwrap();
            assert_ne!(maps[0].version(), version);
            assert_eq!(guard.times[1], first);
            drop(guard);
            // Successful sync starts a new dirty interval. Explicit timestamps
            // are not used as a cache key; the next dirtying updates them again.
            maps[0].sync().unwrap();
            v.set_times(fd as i32, None, Some([[1, 0], [2, 0]]))
                .unwrap();
            maps[0]
                .with_write(0, 5, &mut |b| b.copy_from_slice(b"after"))
                .unwrap();
            assert_ne!(node.borrow().times[1].seconds, 2);
            assert_eq!(v.read(fd, 5).unwrap(), b"after");
        }
    }
    #[test]
    fn lower_mapping_length_follows_shared_inode_identity() {
        let mut v = Vfs::default();
        let lower = v.open_at(AT_FDCWD, b"/lower-state", 0x42, 0o600).unwrap();
        let alias = v.open_at(AT_FDCWD, b"/alias-state", 0x42, 0o600).unwrap();
        v.truncate_fd(lower, PAGE_SIZE).unwrap();
        let source = v
            .descriptor(lower)
            .unwrap()
            .open
            .borrow()
            .node
            .clone()
            .unwrap();
        let node = v
            .descriptor(alias)
            .unwrap()
            .open
            .borrow()
            .node
            .clone()
            .unwrap();
        node.borrow_mut().content = Content::File(FileData::Lower(source.clone()));
        let maps = v.mapping_pages(alias, 0, PAGE_SIZE, false, false).unwrap();
        let guard = node.borrow();
        let Content::File(FileData::Mapped(data)) = &guard.content else {
            unreachable!()
        };
        assert_eq!(data.state.len(), PAGE_SIZE);
        drop(guard);
        // EOF admission is a scalar capability. It must neither reacquire the
        // projection's metadata nor enter the source inode during a resize.
        let source_guard = source.borrow_mut();
        let alias_guard = node.borrow_mut();
        maps[0].check(0x9000).unwrap();
        let Content::File(FileData::Plain(bytes)) = &source_guard.content else {
            unreachable!()
        };
        bytes.truncate(0).unwrap();
        assert_eq!(maps[0].check(0x9000), Err(MemoryError::Bus(0x9000)));
        bytes.truncate(PAGE_SIZE).unwrap();
        maps[0].check(0x9000).unwrap();
        drop(alias_guard);
        drop(source_guard);
        maps[0].check(0x9000).unwrap();
        v.truncate_fd(lower, 0).unwrap();
        assert_eq!(maps[0].check(0x9000), Err(MemoryError::Bus(0x9000)));
        v.truncate_fd(lower, 1).unwrap();
        maps[0].check(0x9000).unwrap();
    }
    #[test]
    fn volatile_mapping_refresh_keeps_live_eof_and_change_domain() {
        let mut v = Vfs::default();
        let fd = v
            .open_at(AT_FDCWD, b"/volatile-state", 0x42, 0o600)
            .unwrap();
        v.truncate_fd(fd, PAGE_SIZE).unwrap();
        let node = v
            .descriptor(fd)
            .unwrap()
            .open
            .borrow()
            .node
            .clone()
            .unwrap();
        node.borrow_mut().volatile = true;
        let maps = v.mapping_pages(fd, 0, PAGE_SIZE, false, false).unwrap();
        maps[0].check(0x1000).unwrap();
        assert!(maps[0].parallel_change_domain().is_some());
        // The same replacement used by PseudoFs::cache. A saved PlainFile
        // capability here would incorrectly continue to allow the old EOF.
        node.borrow_mut().content = Content::File(FileData::memory(Vec::new()));
        assert_eq!(maps[0].check(0x1000), Err(MemoryError::Bus(0x1000)));
        assert_eq!(maps[0].parallel_change_domain(), None);
    }
    #[test]
    fn proc_mapping_names_include_mountpoint_and_bind_root() {
        let mut v = Vfs::default();
        v.mkdir_at(AT_FDCWD, b"/scratch", 0o755).unwrap();
        v.mkdir_at(AT_FDCWD, b"/alias", 0o755).unwrap();
        v.mount(Some(b"tmpfs"), b"/scratch", Some(b"tmpfs"), 0, None)
            .unwrap();
        v.mkdir_at(AT_FDCWD, b"/scratch/sub", 0o755).unwrap();
        v.mount(Some(b"/scratch/sub"), b"/alias", None, 4096, None)
            .unwrap();
        for name in [b"/scratch/sub/data".as_slice(), b"/alias/data"] {
            let fd = v.open_at(AT_FDCWD, name, 0x42, 0o600).unwrap();
            v.truncate_fd(fd, PAGE_SIZE).unwrap();
            let pages = v.mapping_pages(fd, 0, PAGE_SIZE, false, false).unwrap();
            assert_eq!(pages[0].proc_file().unwrap().path.as_ref(), name);
            v.close(fd).unwrap();
        }
    }

    #[test]
    fn retained_writer_blocks_file_io_and_readonly_remount_without_owner_cache_updates() {
        let mut v = Vfs::default();
        v.mkdir_at(AT_FDCWD, b"/mapped-mount", 0o755).unwrap();
        v.mount(Some(b"tmpfs"), b"/mapped-mount", Some(b"tmpfs"), 0, None)
            .unwrap();
        let fd = v
            .open_at(AT_FDCWD, b"/mapped-mount/file", 0x42, 0o600)
            .unwrap();
        v.truncate_fd(fd, PAGE_SIZE).unwrap();
        let maps = v.mapping_pages(fd, 0, PAGE_SIZE, true, true).unwrap();
        let (node, mount) = {
            let descriptor = v.descriptor(fd).unwrap();
            let open = descriptor.open.borrow();
            (
                open.node.clone().unwrap(),
                open.mount.as_ref().map(MappingMount::new),
            )
        };
        drop(maps);
        assert!(v.epoch_file_io(fd, false));
        let mapping =
            FileMapping::create(v.descriptor(fd).unwrap().open, node, mount, 0, true, false)
                .unwrap();
        mapping.write(0, b"written").unwrap();
        let retained = mapping.writer.as_ref().unwrap().shared().unwrap();
        let alias = mapping.clone();
        drop(mapping);
        assert!(!v.epoch_file_io(fd, false));
        drop(alias);
        assert_eq!(v.pread(fd, 7, 0).unwrap(), b"written");
        // The page cache is empty now, but an accepted writable operation still
        // owns this inode/mount. No owner scan may report it as read-only-safe.
        assert!(!v.epoch_file_io(fd, false));
        assert!(!v.epoch_file_io(fd, true));
        assert_eq!(
            v.mount(None, b"/mapped-mount", None, 32 | mounts::MS_RDONLY, None),
            Err(Errno(16))
        );
        std::thread::spawn(move || drop(retained)).join().unwrap();
        assert!(v.epoch_file_io(fd, false));
        assert!(v.epoch_file_io(fd, true));
        assert_eq!(
            v.mount(None, b"/mapped-mount", None, 32 | mounts::MS_RDONLY, None),
            Err(Errno(16))
        );
        v.close(fd).unwrap();
        v.mount(None, b"/mapped-mount", None, 32 | mounts::MS_RDONLY, None)
            .unwrap();
        assert_eq!(
            v.open_at(AT_FDCWD, b"/mapped-mount/file", 2, 0),
            Err(Errno(30))
        );
    }
    #[test]
    fn retained_writer_keeps_original_ofd_after_last_mapping_provider_is_retired() {
        let mut v = Vfs::default();
        let fd = v
            .open_at(AT_FDCWD, b"/retained-write-ofd", 0x42, 0o600)
            .unwrap();
        v.truncate_fd(fd, PAGE_SIZE).unwrap();
        let contender = v.open_at(AT_FDCWD, b"/retained-write-ofd", 2, 0).unwrap();
        v.flock(fd, 6).unwrap();
        let notify = v.inotify_init(O_NONBLOCK).unwrap();
        v.inotify_add(notify, b"/retained-write-ofd", 8).unwrap();
        drop(v.mapping_pages(fd, 0, PAGE_SIZE, true, true).unwrap());
        let descriptor = v.descriptor(fd).unwrap();
        let (node, mount) = {
            let open = descriptor.open.borrow();
            (
                open.node.clone().unwrap(),
                open.mount.as_ref().map(MappingMount::new),
            )
        };
        let mapping = FileMapping::create(descriptor.open, node, mount, 0, true, false).unwrap();
        let retained = mapping.writer.as_ref().unwrap().shared().unwrap();
        v.close(fd).unwrap();
        drop(mapping);
        assert_eq!(v.flock(contender, 6), Err(Errno(11)));
        assert_eq!(v.read(notify, 4096), Err(Errno(11)));
        std::thread::spawn(move || drop(retained)).join().unwrap();
        v.flock(contender, 6).unwrap();
        let event = v.read(notify, 4096).unwrap();
        assert_eq!(event.len(), 16);
        assert_eq!(u32::from_le_bytes(event[4..8].try_into().unwrap()), 8);
        assert_eq!(v.read(notify, 4096), Err(Errno(11)));
    }
    #[test]
    fn retained_writer_pins_resources_without_retaining_detached_owner_topology() {
        for lazy in [false, true] {
            let mut v = Vfs::default();
            v.mkdir_at(AT_FDCWD, b"/pinned-mount", 0o755).unwrap();
            v.mount(Some(b"tmpfs"), b"/pinned-mount", Some(b"tmpfs"), 0, None)
                .unwrap();
            let fd = v
                .open_at(AT_FDCWD, b"/pinned-mount/file", 0x42, 0o600)
                .unwrap();
            v.truncate_fd(fd, PAGE_SIZE).unwrap();
            drop(v.mapping_pages(fd, 0, PAGE_SIZE, true, true).unwrap());
            let (node, mount) = {
                let descriptor = v.descriptor(fd).unwrap();
                let open = descriptor.open.borrow();
                (open.node.clone().unwrap(), open.mount.clone())
            };
            let weak = Arc::downgrade(&v.mount_for_path(mount.as_ref()).unwrap());
            let resource = Arc::downgrade(&mount.as_ref().unwrap().identity);
            let mapping = FileMapping::create(
                v.descriptor(fd).unwrap().open,
                node,
                mount.as_ref().map(MappingMount::new),
                0,
                true,
                false,
            )
            .unwrap();
            drop(mount);
            let retained = mapping.writer.as_ref().unwrap().shared().unwrap();
            v.close(fd).unwrap();
            drop(mapping);
            assert_eq!(v.umount(b"/pinned-mount", 0), Err(Errno(16)));
            if lazy {
                v.umount(b"/pinned-mount", 2).unwrap();
                assert!(v.detached_mounts.is_empty());
                assert!(weak.upgrade().is_none());
                assert!(resource.upgrade().is_some());
            }
            std::thread::spawn(move || drop(retained)).join().unwrap();
            if !lazy {
                v.umount(b"/pinned-mount", 0).unwrap();
            }
            assert!(weak.upgrade().is_none());
            assert!(resource.upgrade().is_none());
        }
    }
    #[test]
    fn retained_writer_releases_real_inode_filesystem_and_mount_on_last_worker_drop() {
        let mut v = Vfs::default();
        v.mkdir_at(AT_FDCWD, b"/writer-lifetime", 0o755).unwrap();
        v.mount(Some(b"tmpfs"), b"/writer-lifetime", Some(b"tmpfs"), 0, None)
            .unwrap();
        let fd = v
            .open_at(AT_FDCWD, b"/writer-lifetime/file", 0x42, 0o600)
            .unwrap();
        v.truncate_fd(fd, PAGE_SIZE).unwrap();
        drop(v.mapping_pages(fd, 0, PAGE_SIZE, true, true).unwrap());
        let (node, mount) = {
            let descriptor = v.descriptor(fd).unwrap();
            let open = descriptor.open.borrow();
            (
                open.node.clone().unwrap(),
                open.mount.as_ref().unwrap().identity.clone(),
            )
        };
        let inode = Arc::downgrade(&node);
        let filesystem = Arc::downgrade(&mount.fs.shared);
        let resource = Arc::downgrade(&mount);
        let mapping = FileMapping::create(
            v.descriptor(fd).unwrap().open,
            node,
            Some(MappingMount(mount)),
            0,
            true,
            false,
        )
        .unwrap();
        mapping.write(0, b"retained bytes").unwrap();
        let retained = mapping.writer.as_ref().unwrap().shared().unwrap();
        let aliases: Vec<_> = (0..8).map(|_| retained.clone()).collect();
        v.close(fd).unwrap();
        drop(mapping);
        v.umount(b"/writer-lifetime", 2).unwrap();
        assert!(v.detached_mounts.is_empty());
        drop(v);
        assert!(resource.upgrade().is_some());
        assert!(filesystem.upgrade().is_some());
        std::thread::spawn(move || {
            drop(aliases);
            let node = inode.upgrade().unwrap();
            let n = node.borrow();
            let Content::File(data) = &n.content else {
                panic!("retained file")
            };
            assert_eq!(data.read_at(0, 14).unwrap(), b"retained bytes");
            drop(n);
            drop(node);
            drop(retained);
            assert!(inode.upgrade().is_none());
        })
        .join()
        .unwrap();
        assert!(filesystem.upgrade().is_none());
        assert!(resource.upgrade().is_none());
    }
    #[test]
    fn mapping_under_namespace_control_retains_original_shared_authority() {
        let mut v = Vfs::default();
        v.set_runtime_info(
            1,
            RuntimeInfo {
                processes: vec![ProcessInfo {
                    pid: 1,
                    tgid: 1,
                    namespaces: v.namespace_snapshot(),
                    ..ProcessInfo::default()
                }],
                ..RuntimeInfo::default()
            },
        );
        let control = Arc::downgrade(&v.root_network);
        v.import_file(b"/namespace", vec![]).unwrap();
        v.import_file(b"/data", vec![0; PAGE_SIZE as usize])
            .unwrap();
        v.mount(Some(b"/proc/self/ns/net"), b"/namespace", None, 4096, None)
            .unwrap();
        v.mount(Some(b"/data"), b"/namespace", None, 4096, None)
            .unwrap();
        let fd = v.open_at(AT_FDCWD, b"/namespace", 2, 0).unwrap();
        assert!(v.shared_files().lookup(fd).is_some());
        drop(v.mapping_pages(fd, 0, PAGE_SIZE, true, true).unwrap());
        let (node, mount) = {
            let descriptor = v.descriptor(fd).unwrap();
            let open = descriptor.open.borrow();
            (
                open.node.clone().unwrap(),
                MappingMount::new(open.mount.as_ref().unwrap()),
            )
        };
        assert!(matches!(mount, MappingMount(_)));
        let mapping = FileMapping::create(
            v.descriptor(fd).unwrap().open,
            node,
            Some(mount),
            0,
            true,
            false,
        )
        .unwrap();
        assert!(mapping.writer.as_ref().unwrap().shared().is_some());
        v.close(fd).unwrap();
        drop(v);
        assert!(control.upgrade().is_some());
        mapping.write(0, b"owner-bound").unwrap();
        let mut bytes = [0; 11];
        mapping.read(0, &mut bytes).unwrap();
        assert_eq!(&bytes, b"owner-bound");
        drop(mapping);
        assert!(control.upgrade().is_none());
    }
    #[test]
    fn serial_private_file_atomics_detach_without_modifying_file_or_peer() {
        use trames_memory::CpuMemory;
        for exclusive in [false, true] {
            let mut v = Vfs::default();
            let fd = v.memfd_create(b"private-atomic", 0).unwrap();
            v.truncate_fd(fd, PAGE_SIZE).unwrap();
            let mut memory = Memory::default();
            for base in [0x40000, 0x50000] {
                mapped(&v, &mut memory, fd, base, PAGE_SIZE, false, Permissions::RW);
            }
            if exclusive {
                let mut old = [0; 8];
                let token = memory.exclusive_read(0x40000, &mut old).unwrap();
                assert!(memory
                    .exclusive_write(0x40000, &[7; 8], Some(token))
                    .unwrap());
            } else {
                memory
                    .atomic_update(0x40000, 8, |b| {
                        b.fill(7);
                        ((), true)
                    })
                    .unwrap();
            }
            assert_eq!(memory.read_array::<8>(0x40000), Ok([7; 8]));
            assert_eq!(memory.read_array::<8>(0x50000), Ok([0; 8]));
            v.seek(fd, 0, 0).unwrap();
            assert_eq!(v.read(fd, 8).unwrap(), [0; 8]);
        }
    }
    #[test]
    fn changed_ranges_visit_only_touched_offsets_and_all_their_aliases() {
        use trames_memory::{parallel::Registry, CpuMemory};
        for (pages, executable) in [8, 256, 1024]
            .into_iter()
            .flat_map(|n| [(n, false), (n, true)])
        {
            let mut v = Vfs::default();
            let fd = v.memfd_create(b"large-mapped-buffer", 0).unwrap();
            v.truncate_fd(fd, PAGE_SIZE * pages).unwrap();
            // A previous whole-file write must not make later single-page
            // changes inherit its range indefinitely.
            v.write(fd, &vec![0; (PAGE_SIZE * pages) as usize]).unwrap();
            let mut m = Memory::default();
            let permissions = Permissions {
                execute: executable,
                ..Permissions::RW
            };
            mapped(
                &v,
                &mut m,
                fd,
                0x1000000,
                PAGE_SIZE * pages,
                true,
                permissions,
            );
            let aliases = v
                .mapping_pages(fd, 3 * PAGE_SIZE, PAGE_SIZE, true, true)
                .unwrap();
            m.map_backed(0x2000000, aliases, true, permissions, false)
                .unwrap();
            let cow = v
                .mapping_pages(fd, 3 * PAGE_SIZE, PAGE_SIZE, false, false)
                .unwrap();
            m.map_backed(0x3000000, cow, false, permissions, false)
                .unwrap();
            m.write_array(0x3000000, [99u8]).unwrap();
            let mut registry = Registry::default();
            drop(m.parallel_view(&mut registry).unwrap());
            let before = registry.metrics.backing_page_checks;
            v.seek(fd, (3 * PAGE_SIZE) as i64, 0).unwrap();
            v.write(fd, &[42]).unwrap();
            let view = m.parallel_view(&mut registry).unwrap();
            assert_eq!(view.read_array::<1>(0x1000000 + 3 * PAGE_SIZE), Ok([42]));
            assert_eq!(view.read_array::<1>(0x2000000), Ok([42]));
            assert_eq!(view.read_array::<1>(0x3000000), Ok([99]));
            assert_eq!(
                registry.metrics.backing_page_checks - before,
                if executable { 3 } else { 0 },
                "mapped pages={pages}, executable={executable}"
            );
            assert_eq!(registry.metrics.full_rebuilds, 1);
            assert!(view.commit_domains().is_empty());
            drop(view);
            // EOF changes must revisit every alias, including detached COW.
            v.truncate_fd(fd, PAGE_SIZE).unwrap();
            let before = registry.metrics.backing_page_checks;
            let view = m.parallel_view(&mut registry).unwrap();
            assert_eq!(
                view.read_array::<1>(0x2000000),
                Err(MemoryError::Bus(0x2000000))
            );
            assert_eq!(
                view.read_array::<1>(0x3000000),
                Err(MemoryError::Bus(0x3000000))
            );
            assert!(
                registry.metrics.backing_page_checks - before <= pages + 2,
                "EOF refresh must visit at most all mapped aliases"
            );
        }
    }
    #[test]
    fn range_history_coalesces_but_falls_back_on_gaps_layout_and_expiry() {
        let data = FileData::memory(vec![0; 512 * PAGE_SIZE as usize]);
        let state = MappingState::new(&data, true, None);
        let initial = state.domain().1;
        state.changed(Some(0..PAGE_SIZE));
        let middle = state.domain().1;
        state.changed(Some(0..PAGE_SIZE));
        assert_eq!(
            state.changes_since(initial),
            Some(core::iter::once(0..PAGE_SIZE).collect())
        );
        assert_eq!(
            state.changes_since(middle),
            Some(core::iter::once(0..PAGE_SIZE).collect())
        );
        assert_eq!(state.changes_since(state.domain().1), Some(Vec::new()));
        state.changed(None);
        assert!(state.changes_since(initial).is_none());
        let after_layout = state.domain().1;
        for page in 0..130 {
            state.changed(Some(page * PAGE_SIZE * 2..page * PAGE_SIZE * 2 + PAGE_SIZE));
        }
        assert_eq!(state.changes.borrow().ranges.len(), 128);
        assert!(state.changes_since(after_layout).is_none());
        let state = MappingState::new(&data, false, None);
        let before_gap = state.domain().1;
        if let LiveLength::Inode(size) = &state.length {
            size.store(1, Ordering::Relaxed);
        }
        state.changed(Some(0..PAGE_SIZE));
        assert!(state.changes_since(before_gap).is_none());
    }
    #[test]
    fn file_writes_invalidate_code_in_an_already_borrowed_cpu_view() {
        use trames_memory::{parallel::Registry, CpuMemory};
        let mut v = Vfs::default();
        let fd = v.memfd_create(b"live-code", 0).unwrap();
        let data = v.memfd_create(b"unrelated-data", 0).unwrap();
        v.truncate_fd(fd, PAGE_SIZE).unwrap();
        v.write(fd, &0xd2800020u32.to_le_bytes()).unwrap();
        let mut memory = Memory::default();
        mapped(
            &v,
            &mut memory,
            fd,
            0x10000,
            PAGE_SIZE,
            true,
            Permissions::RX,
        );
        let mut registry = Registry::default();
        let view = memory.parallel_view(&mut registry).unwrap();
        // Another executable file on the same worker registry has an
        // independent change stream, even while both Views are borrowed.
        let other_fd = v.memfd_create(b"other-code", 0).unwrap();
        v.truncate_fd(other_fd, PAGE_SIZE).unwrap();
        let mut other = Memory::default();
        mapped(
            &v,
            &mut other,
            other_fd,
            0x10000,
            PAGE_SIZE,
            true,
            Permissions::RX,
        );
        let peer = other.parallel_view(&mut registry).unwrap();
        let unrelated = peer.instruction_identity();
        let before = view.instruction_identity();
        assert_eq!(view.fetch_u32(0x10000).unwrap(), 0xd2800020);
        let page_before = view.instruction_page_identity(0x10000).unwrap();
        v.write(data, b"data-only IO must not discard unrelated code")
            .unwrap();
        assert_eq!(view.instruction_identity(), before);
        v.seek(fd, 0, 0).unwrap();
        v.write(fd, &0xd2800060u32.to_le_bytes()).unwrap();
        assert_eq!(view.fetch_u32(0x10000).unwrap(), 0xd2800060);
        assert_eq!(peer.instruction_identity(), unrelated);
        assert_ne!(view.instruction_identity(), before);
        assert_ne!(
            view.instruction_page_identity(0x10000).unwrap(),
            page_before
        );
    }
    #[test]
    fn backing_epochs_rebuild_only_changed_file_pages_and_still_check_eof_and_cow() {
        use trames_memory::{parallel::Registry, CpuMemory};
        let mut v = Vfs::default();
        let cold = v.open_at(AT_FDCWD, b"/elf-text", 0x42, 0o600).unwrap();
        let hot = v.memfd_create(b"display-buffer", 0).unwrap();
        v.truncate_fd(cold, PAGE_SIZE * 256).unwrap();
        v.truncate_fd(hot, PAGE_SIZE).unwrap();
        let mut m = Memory::default();
        mapped(
            &v,
            &mut m,
            cold,
            0x100000,
            PAGE_SIZE * 256,
            false,
            Permissions::RX,
        );
        mapped(
            &v,
            &mut m,
            cold,
            0x400000,
            PAGE_SIZE,
            false,
            Permissions::RW,
        );
        mapped(&v, &mut m, hot, 0x500000, PAGE_SIZE, true, Permissions::RW);
        m.write_array(0x400000, [88]).unwrap();
        let mut registry = Registry::default();
        let view = m.parallel_view(&mut registry).unwrap();
        let code = view.instruction_identity();
        drop(view);
        for value in 1..=8u8 {
            v.seek(hot, 0, 0).unwrap();
            v.write(hot, &[value]).unwrap();
            let view = m.parallel_view(&mut registry).unwrap();
            assert_eq!(view.instruction_identity(), code);
            assert_eq!(view.read_array::<1>(0x500000).unwrap(), [value]);
            assert_eq!(view.fetch_u32(0x100000).unwrap(), 0);
            assert_eq!(view.read_array::<1>(0x400000).unwrap(), [88]);
            drop(view);
        }
        assert_eq!(registry.metrics.full_rebuilds, 1);
        assert_eq!(registry.metrics.incremental_pages, 0);
        // Display-buffer writes must not revisit all 257 unrelated ELF/COW
        // mappings. File versions and EOF checks remain live for changed files.
        assert_eq!(registry.metrics.backing_page_checks, 0);
        v.seek(cold, 0, 0).unwrap();
        v.write(cold, &0xd503201fu32.to_le_bytes()).unwrap();
        let view = m.parallel_view(&mut registry).unwrap();
        assert_ne!(view.instruction_identity(), code);
        assert_eq!(view.fetch_u32(0x100000).unwrap(), 0xd503201f);
        assert_eq!(view.read_array::<1>(0x400000).unwrap(), [88]);
        drop(view);
        v.truncate_fd(cold, 0).unwrap();
        let view = m.parallel_view(&mut registry).unwrap();
        assert_eq!(view.fetch_u32(0x100000), Err(MemoryError::Bus(0x100000)));
        assert_eq!(
            view.read_array::<1>(0x400000),
            Err(MemoryError::Bus(0x400000))
        );
        drop(view);
        v.truncate_fd(cold, PAGE_SIZE * 256).unwrap();
        let view = m.parallel_view(&mut registry).unwrap();
        assert_eq!(view.fetch_u32(0x100000).unwrap(), 0);
        assert_eq!(view.read_array::<1>(0x400000).unwrap(), [0]);
    }
    #[test]
    fn file_change_domains_survive_mapping_replacement_and_retained_views() {
        use trames_memory::{parallel::Registry, CpuMemory};
        let mut v = Vfs::default();
        let a = v.open_at(AT_FDCWD, b"/a", 0x42, 0o600).unwrap();
        let b = v.open_at(AT_FDCWD, b"/b", 0x42, 0o600).unwrap();
        v.truncate_fd(a, 2 * PAGE_SIZE).unwrap();
        v.write(b, &[2]).unwrap();
        let mut m = Memory::default();
        mapped(&v, &mut m, a, 0x10000, 2 * PAGE_SIZE, true, Permissions::R);
        mapped(&v, &mut m, b, 0x20000, PAGE_SIZE, true, Permissions::R);
        let mut registry = Registry::default();
        drop(m.parallel_view(&mut registry).unwrap());

        // Remove the old representative, reuse its root slot with another
        // file, and add a fresh alias after changing a surviving old page.
        m.unmap(0x10000, PAGE_SIZE).unwrap();
        v.seek(a, PAGE_SIZE as i64, 0).unwrap();
        v.write(a, &[11]).unwrap();
        mapped(&v, &mut m, b, 0x10000, PAGE_SIZE, true, Permissions::R);
        mapped(&v, &mut m, a, 0x30000, PAGE_SIZE, true, Permissions::R);
        let view = m.parallel_view(&mut registry).unwrap();
        assert_eq!(view.read_array::<1>(0x11000), Ok([11]));
        assert_eq!(view.read_array::<1>(0x10000), Ok([2]));
        assert_eq!(view.read_array::<1>(0x30000), Ok([0]));
        drop(view);

        // EOF must still invalidate every alias even when another member is
        // simultaneously unmapped. Then remove the last member of the domain.
        v.truncate_fd(a, 0).unwrap();
        m.unmap(0x11000, PAGE_SIZE).unwrap();
        let view = m.parallel_view(&mut registry).unwrap();
        assert_eq!(
            view.read_array::<1>(0x30000),
            Err(MemoryError::Bus(0x30000))
        );
        drop(view);
        m.unmap(0x30000, PAGE_SIZE).unwrap();
        drop(m.parallel_view(&mut registry).unwrap());
        v.truncate_fd(a, PAGE_SIZE).unwrap();
        mapped(&v, &mut m, a, 0x40000, PAGE_SIZE, true, Permissions::R);
        let old = m.parallel_view(&mut registry).unwrap();
        assert_eq!(old.read_array::<1>(0x40000), Ok([0]));

        // An externally retained View takes the full snapshot path. Its address
        // table stays frozen, and shared file bytes remain coherent in both.
        v.seek(b, 0, 0).unwrap();
        v.write(b, &[9]).unwrap();
        m.unmap(0x10000, PAGE_SIZE).unwrap();
        let new = m.parallel_view(&mut registry).unwrap();
        assert_eq!(old.read_array::<1>(0x10000), Ok([9]));
        assert_eq!(
            new.read_array::<1>(0x10000),
            Err(MemoryError::Unmapped(0x10000))
        );
        assert_eq!(new.read_array::<1>(0x20000), Ok([9]));
        assert_eq!(registry.metrics.full_rebuilds, 2);
    }
    #[test]
    fn workers_share_file_and_memfd_bytes_without_a_publication_copy() {
        use trames_memory::{parallel::Registry, CpuMemory, NativeMemory};
        for memfd in [false, true] {
            let mut v = Vfs::default();
            let fd = if memfd {
                v.memfd_create(b"shared-page", 0).unwrap()
            } else {
                v.open_at(AT_FDCWD, b"/shared-page", 0x42, 0o600).unwrap()
            };
            v.truncate_fd(fd, PAGE_SIZE).unwrap();
            let mut memory = Memory::default();
            mapped(
                &v,
                &mut memory,
                fd,
                0x40000,
                PAGE_SIZE,
                true,
                Permissions::RW,
            );
            mapped(
                &v,
                &mut memory,
                fd,
                0x50000,
                PAGE_SIZE,
                false,
                Permissions::RX,
            );
            assert_eq!(memory.read_array::<8>(0x40008).unwrap(), [0; 8]);
            assert_eq!(memory.read_array::<8>(0x50008).unwrap(), [0; 8]);
            let mut registry = Registry::default();
            let mut view = memory.parallel_view(&mut registry).unwrap();
            assert_eq!(registry.metrics.copied_publish_bytes, 0);
            let code_epoch = view.instruction_identity();
            let code_page = memory.instruction_page_identity(0x50008).unwrap();
            view.write_array(0x40008, *b"worker!!").unwrap();
            assert_ne!(code_epoch, view.instruction_identity());
            assert_ne!(
                code_page,
                memory.instruction_page_identity(0x50008).unwrap()
            );
            // File I/O and a private read-only alias read the same physical bytes
            // even before metadata/persistence commit.
            v.seek(fd, 8, 0).unwrap();
            assert_eq!(v.read(fd, 8).unwrap(), b"worker!!");
            assert_eq!(memory.read_array::<8>(0x50008).unwrap(), *b"worker!!");
            let pair =
                NativeMemory::with_read_pair(&memory, 0x40008, 0x50008, 8, |a, b| a == b).unwrap();
            assert_eq!(pair, (true, true, true));
            let mut old = [0; 8];
            let token = view.exclusive_read(0x40008, &mut old).unwrap();
            memory
                .with_write_chunk(0x40008, 8, |bytes| bytes.copy_from_slice(b"native!!"))
                .unwrap();
            assert!(!view
                .exclusive_write(0x40008, b"stale!!!", Some(token))
                .unwrap());
            assert_eq!(view.read_array::<8>(0x50008).unwrap(), *b"native!!");
            drop(view);
            memory.publish_joined().unwrap();
            drop(memory.parallel_view(&mut registry).unwrap());
            assert_eq!(registry.metrics.copied_publish_bytes, 0);
            memory.sync_range(0x40000, PAGE_SIZE).unwrap();
            v.seek(fd, 8, 0).unwrap();
            assert_eq!(v.read(fd, 8).unwrap(), b"native!!");
        }
    }
    #[test]
    fn eof_placeholders_stay_zero_and_growth_updates_existing_mappings() {
        let data = MappedData::new(FileData::memory(vec![17; 10]), true);
        let pages = data.batch(0, 32 * PAGE_SIZE).unwrap();
        pages[0].materialize().unwrap();
        assert!(!pages[0]
            .resident()
            .unwrap()
            .with_read(0, 10, |bytes| bytes.iter().all(|&b| b == 0)));
        assert!(pages[1..].iter().all(|p| p.deferred()
            || p.resident()
                .is_some_and(|bytes| bytes.unmaterialized_zero())));
        data.truncate(4 * PAGE_SIZE).unwrap();
        data.write_at(3 * PAGE_SIZE + 8, b"grown").unwrap();
        pages[3].materialize().unwrap();
        assert_eq!(
            pages[3]
                .resident()
                .unwrap()
                .with_read(8, 5, |bytes| bytes.to_vec()),
            b"grown"
        );
        assert!(
            pages[31].deferred()
                || pages[31]
                    .resident()
                    .is_some_and(|bytes| bytes.unmaterialized_zero())
        );
        data.truncate(0).unwrap();
        assert!(pages.iter().all(|p| p.deferred()
            || p.resident()
                .is_some_and(|bytes| bytes.unmaterialized_zero())));

        use trames_memory::{parallel::Registry, CpuMemory};
        let mut v = Vfs::default();
        let fd = v.open_at(AT_FDCWD, b"/grow-eof", 0x42, 0o600).unwrap();
        v.write(fd, b"x").unwrap();
        let mut m = Memory::default();
        mapped(
            &v,
            &mut m,
            fd,
            0x10000,
            4 * PAGE_SIZE,
            true,
            Permissions::RW,
        );
        let mut registry = Registry::default();
        let mut before = m.parallel_view(&mut registry).unwrap();
        assert_eq!(
            before.read_array::<1>(0x13000),
            Err(MemoryError::Bus(0x13000))
        );
        assert_eq!(
            before.write_array(0x13000, [42u8]),
            Err(MemoryError::Bus(0x13000))
        );
        drop(before);
        v.truncate_fd(fd, 4 * PAGE_SIZE).unwrap();
        v.seek(fd, (3 * PAGE_SIZE) as i64, 0).unwrap();
        v.write(fd, b"z").unwrap();
        let mut grown = m.parallel_view(&mut registry).unwrap();
        assert_eq!(grown.read_array::<1>(0x13000), Ok(*b"z"));
        grown.write_array(0x13000, *b"!").unwrap();
        drop(grown);
        m.publish_joined().unwrap();
        v.seek(fd, (3 * PAGE_SIZE) as i64, 0).unwrap();
        assert_eq!(v.read(fd, 1).unwrap(), b"!");
    }
    #[test]
    fn epoch_file_io_checks_live_inode_aliases_in_any_vm_not_the_cached_fd_mask() {
        let mut v = Vfs::default();
        v.import_file(b"/original", b"abcdefgh".to_vec()).unwrap();
        v.link_at(AT_FDCWD, b"/original", AT_FDCWD, b"/alias")
            .unwrap();
        let fd = v.open_at(AT_FDCWD, b"/original", 2, 0).unwrap();
        let alias = v.open_at(AT_FDCWD, b"/alias", 2, 0).unwrap();
        let candidate = v.file_descriptors();
        assert!(v.epoch_file_io(alias, false));
        assert!(v.epoch_file_io(alias, true));
        let mut other_vm = Memory::default();
        let pages = v.mapping_pages(fd, 0, PAGE_SIZE, false, false).unwrap();
        other_vm
            .map_backed(0x8000, pages, false, Permissions::R, false)
            .unwrap();
        assert_eq!(v.file_descriptors(), candidate);
        assert!(v.epoch_file_io(alias, false));
        assert!(!v.epoch_file_io(alias, true));
        let shared = v.mapping_pages(fd, 0, PAGE_SIZE, true, true).unwrap();
        other_vm
            .map_backed(0x9000, shared, true, Permissions::RW, false)
            .unwrap();
        assert!(!v.epoch_file_io(alias, false));
        v.rename_at(AT_FDCWD, b"/alias", AT_FDCWD, b"/moved", 0)
            .unwrap();
        v.unlink_at(AT_FDCWD, b"/original", false).unwrap();
        assert!(!v.epoch_file_io(alias, false));
        // A pathname replacement is a different inode; it remains eligible.
        v.import_file(b"/original", b"replacement".to_vec())
            .unwrap();
        let replacement = v.open_at(AT_FDCWD, b"/original", 0, 0).unwrap();
        assert!(v.epoch_file_io(replacement, false));
        other_vm.unmap(0x8000, PAGE_SIZE).unwrap();
        assert!(!v.epoch_file_io(alias, false));
        other_vm.unmap(0x9000, PAGE_SIZE).unwrap();
        assert!(v.epoch_file_io(alias, false));
        assert!(v.epoch_file_io(alias, true));
        let host_shared = v.memfd_create(b"host-display", 0).unwrap();
        assert!(!v.epoch_file_io(host_shared, false));
        v.set_runtime_info(1, RuntimeInfo::default());
        let dynamic = v.open_at(AT_FDCWD, b"/proc/stat", 0, 0).unwrap();
        assert!(!v.epoch_file_io(dynamic, false));
        let _ = v.file_descriptors();
        v.close(replacement).unwrap();
        assert_eq!(
            v.file_descriptors()[replacement as usize / 64] & (1 << (replacement % 64)),
            0
        );
    }
    #[test]
    fn memfd_native_views_share_guest_pages_and_keep_physical_budget_until_last_lease() {
        let mut v = Vfs::default();
        let before = v.memfd_available();
        let fd = v.memfd_create(b"wayland-pool", 0).unwrap();
        v.truncate_fd(fd, PAGE_SIZE * 2).unwrap();
        let file = v.shared_file(fd).unwrap();
        let native = file.map(0, (PAGE_SIZE * 2) as usize).unwrap();
        let mut m = Memory::default();
        mapped(
            &v,
            &mut m,
            fd,
            0x40000,
            PAGE_SIZE * 2,
            true,
            Permissions::RW,
        );
        m.write_array(0x41008, *b"pixels!!").unwrap();
        // SAFETY: no guest CPU runs while this coordinator test reads the view.
        unsafe {
            native.with_read(4104, 8, |b| assert_eq!(b, b"pixels!!"));
        }
        file.write_at(8, b"native!!").unwrap();
        assert_eq!(m.read_array::<8>(0x40008).unwrap(), *b"native!!");
        let charged = before - file.capacity() as u64;
        v.close(fd).unwrap();
        drop(m);
        drop(file);
        assert_eq!(v.memfd_available(), charged);
        drop(native);
        assert_eq!(v.memfd_available(), before);
    }

    #[test]
    fn direct_file_borrows_dirty_writeback_alias_tokens_and_live_eof() {
        let mut v = Vfs::default();
        let fd = v.open_at(-100, b"/native-mapped", 0x42, 0o600).unwrap();
        v.truncate_fd(fd, PAGE_SIZE * 2).unwrap();
        let mut m = Memory::default();
        mapped(&v, &mut m, fd, 0x1000, PAGE_SIZE * 2, true, Permissions::RW);
        mapped(&v, &mut m, fd, 0x5000, PAGE_SIZE * 2, true, Permissions::RX);
        let token = m.instruction_page_identity(0x5000).unwrap();
        assert_eq!(
            m.fill_with(0x1ffe, 8, |b| b.fill(91)).unwrap().direct_write,
            8
        );
        assert_eq!(
            m.with_read_chunk(0x5ffe, 2, |b| b.to_vec()).unwrap(),
            (vec![91; 2], true)
        );
        assert_ne!(token, m.instruction_page_identity(0x5000).unwrap());
        m.sync_range(0x1000, PAGE_SIZE * 2).unwrap();
        v.seek(fd, 4094, 0).unwrap();
        assert_eq!(v.read(fd, 8).unwrap(), vec![91; 8]);
        v.truncate_fd(fd, PAGE_SIZE).unwrap();
        assert_eq!(
            m.with_read_chunk(0x6000, 1, |b| b[0]),
            Err(MemoryError::Bus(0x6000))
        );
        assert!(m.fill_with(0x1fff, 2, |b| b.fill(0)).is_err());
        assert_eq!(m.read_array::<1>(0x1fff).unwrap(), [91]);
    }

    #[test]
    fn smaps_accounts_for_live_file_alias_writes_before_worker_commit() {
        use trames_memory::{parallel::Registry, CpuMemory};
        let mut v = Vfs::default();
        let fd = v.open_at(-100, b"/accounted", 0x42, 0o600).unwrap();
        v.truncate_fd(fd, PAGE_SIZE).unwrap();
        let mut mm = Memory::default();
        mapped(&v, &mut mm, fd, 0x1000, PAGE_SIZE, true, Permissions::RW);
        mapped(&v, &mut mm, fd, 0x5000, PAGE_SIZE, true, Permissions::R);
        let mut view = mm.parallel_view(&mut Registry::default()).unwrap();
        view.write(0x1000, b"x").unwrap();
        let mut value = [0];
        view.read(0x5000, &mut value).unwrap();
        assert_eq!(value, [b'x']);
        let body = mm.smaps(false).unwrap();
        let text = core::str::from_utf8(&body).unwrap();
        assert_eq!(text.lines().filter(|l| *l == "Pss: 2 kB").count(), 2);
        assert_eq!(
            text.lines().filter(|l| *l == "Shared_Dirty: 4 kB").count(),
            2
        );
    }

    #[test]
    fn parallel_readonly_alias_dirty_fragments_private_refresh_and_live_eof() {
        use trames_memory::{parallel::Registry, CpuMemory};
        let mut v = Vfs::default();
        let fd = v.open_at(-100, b"/parallel-mapped", 0x42, 0o600).unwrap();
        v.truncate_fd(fd, PAGE_SIZE).unwrap();
        let mut memory = Memory::default();
        mapped(&v, &mut memory, fd, 0x1000, PAGE_SIZE, true, Permissions::R);
        mapped(
            &v,
            &mut memory,
            fd,
            0x5000,
            PAGE_SIZE,
            true,
            Permissions::RW,
        );
        let mut child = memory.clone();
        let mut registry = Registry::default();
        let reader = memory.parallel_view(&mut registry).unwrap();
        let mut writer = child.parallel_view(&mut registry).unwrap();
        writer.write_array(0x5008, 42u64.to_le_bytes()).unwrap();
        assert_eq!(reader.read_u64(0x1008).unwrap(), 42);
        drop((reader, writer));
        memory.publish_joined().unwrap();
        child.publish_joined().unwrap();
        assert_eq!(memory.read_u64(0x1008).unwrap(), 42);
        v.seek(fd, 0, 0).unwrap();
        assert_eq!(
            u64::from_le_bytes(v.read(fd, 16).unwrap()[8..16].try_into().unwrap()),
            42
        );
        // An undetached private snapshot must refresh after fd writes and must
        // still check EOF; it cannot become an authoritative detached file copy.
        mapped(
            &v,
            &mut memory,
            fd,
            0x9000,
            PAGE_SIZE,
            false,
            Permissions::RX,
        );
        let reader = memory.parallel_view(&mut registry).unwrap();
        assert_eq!(reader.read_u64(0x9008).unwrap(), 42);
        let old_global = reader.instruction_identity();
        let old_page = reader.instruction_page_identity(0x9000).unwrap();
        drop(reader);
        v.seek(fd, 8, 0).unwrap();
        v.write(fd, &99u64.to_le_bytes()).unwrap();
        let reader = memory.parallel_view(&mut registry).unwrap();
        assert_eq!(reader.read_u64(0x9008).unwrap(), 99);
        assert_ne!(reader.instruction_identity(), old_global);
        assert_ne!(reader.instruction_page_identity(0x9000).unwrap(), old_page);
        drop(reader);
        v.truncate_fd(fd, 0).unwrap();
        let reader = memory.parallel_view(&mut registry).unwrap();
        assert!(matches!(
            reader.read_u64(0x9008),
            Err(MemoryError::Bus(0x9008))
        ));
    }
    fn mapped(v: &Vfs, m: &mut Memory, fd: u32, at: u64, len: u64, shared: bool, p: Permissions) {
        m.map_backed(
            at,
            v.mapping_pages(fd, 0, len, shared, p.write).unwrap(),
            shared,
            p,
            false,
        )
        .unwrap();
    }
    #[test]
    fn alias_fd_io_cow_truncate_permissions_and_unlinked_lifetime() {
        let mut v = Vfs::default();
        let mut m = Memory::default();
        let fd = v.open_at(-100, b"/mapped", 0x42, 0o600).unwrap();
        v.truncate_fd(fd, PAGE_SIZE + 2).unwrap();
        mapped(&v, &mut m, fd, 0x1000, PAGE_SIZE * 2, true, Permissions::RW);
        mapped(&v, &mut m, fd, 0x4000, PAGE_SIZE, false, Permissions::RW);
        m.write_array(0x1000, [1, 2, 3, 4]).unwrap();
        assert_eq!(v.pread(fd, 4, 0).unwrap(), [1, 2, 3, 4]);
        v.pwrite(fd, &[5], 1).unwrap();
        assert_eq!(m.read_array::<4>(0x1000).unwrap(), [1, 5, 3, 4]);
        m.write_array(0x4000, [9; 4]).unwrap();
        v.pwrite(fd, &[7], 0).unwrap();
        assert_eq!(m.read_array::<4>(0x4000).unwrap(), [9; 4]);
        m.discard(0x4000, PAGE_SIZE).unwrap();
        assert_eq!(m.read_array::<4>(0x4000).unwrap(), [7, 5, 3, 4]);
        m.write_array(0x2003, [8]).unwrap();
        assert_eq!(
            v.stat_fd(fd).unwrap()[48..56],
            (PAGE_SIZE + 2).to_le_bytes()
        );
        v.truncate_fd(fd, 1).unwrap();
        assert_eq!(m.read_array::<1>(0x2000), Err(MemoryError::Bus(0x2000)));
        m.protect(
            0x2000,
            PAGE_SIZE,
            Permissions {
                read: false,
                write: false,
                execute: false,
            },
        )
        .unwrap();
        assert!(matches!(
            m.read_array::<1>(0x2000),
            Err(MemoryError::Permission { .. })
        ));
        v.truncate_fd(fd, PAGE_SIZE * 2).unwrap();
        m.protect(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
        assert_eq!(m.read_array::<1>(0x2003).unwrap(), [0]);
        v.close(fd).unwrap();
        v.unlink_at(-100, b"/mapped", false).unwrap();
        m.write_array(0x1000, [6]).unwrap();
        assert_eq!(m.read_array::<1>(0x1000).unwrap(), [6]);
        m.unmap(0x1000, PAGE_SIZE * 2).unwrap();
        m.unmap(0x4000, PAGE_SIZE).unwrap();
        assert_eq!(v.allocated_bytes(), 0);
    }
    #[test]
    fn shared_offsets_observe_layout_and_range_sync_without_disk_pages() {
        let mut v = Vfs::default();
        let fd = v.memfd_create(b"offsets", 2).unwrap();
        v.truncate_fd(fd, 66 * PAGE_SIZE).unwrap();
        let node = v
            .descriptor(fd)
            .unwrap()
            .open
            .borrow()
            .node
            .clone()
            .unwrap();
        let mapping = v.mapping_file(fd).unwrap();
        let memory = Memory::unprojected(1 << 26);
        let head = mapping
            .source_for_memory(0, 66 * PAGE_SIZE, true, true, &memory)
            .unwrap();
        let tail = head.next_page(65).unwrap();
        head.write(0, b"first").unwrap();
        tail.write(0, b"last").unwrap();
        // An in-flight allocation owns the file admission. Another alias
        // of an existing offset still resolves against the original pin.
        let file = v.shared_file(fd).unwrap();
        std::thread::scope(|scope| {
            let head_ref = &head;
            let (send, recv) = std::sync::mpsc::channel();
            file.with_accounting::<shared_account::Account, _>(|_| {
                scope.spawn(move || send.send(head_ref.next_page(65)).unwrap());
                let alias = recv
                    .recv_timeout(core::time::Duration::from_secs(5))
                    .unwrap()
                    .unwrap();
                assert_eq!(alias.parallel_key(), tail.parallel_key());
                assert!(Arc::ptr_eq(
                    &alias.shared_page().unwrap(),
                    &tail.shared_page().unwrap()
                ));
            })
            .unwrap()
            .unwrap();
        });
        let inspect = |active| {
            let inode = node.borrow();
            let Content::File(FileData::Mapped(data)) = &inode.content else {
                panic!()
            };
            assert!(data.pages.borrow().is_empty());
            assert_eq!(data.has_live_pages(), active);
            data.flush_requested_range(0, PAGE_SIZE, 2).unwrap();
        };
        inspect(true);
        assert!(!head.proc_dirty());
        assert!(tail.proc_dirty());
        drop(head);
        inspect(true);
        drop(tail);
        inspect(false);
    }
    #[test]
    fn memfd_aliases_share_resident_contents_without_materializing_holes() {
        let mut v = Vfs::default();
        let fd = v.memfd_create(b"resident-alias", 2).unwrap();
        v.truncate_fd(fd, 3 * PAGE_SIZE).unwrap();
        let file = v.mapping_file(fd).unwrap();
        let mm = Memory::unprojected(1 << 26);
        let source = file
            .source_for_memory(0, 3 * PAGE_SIZE, true, true, &mm)
            .unwrap();
        let middle = source.next_page(1).unwrap();
        assert!(source.resident_alias(PAGE_SIZE).is_none());
        middle.write(0, b"abc").unwrap();
        let version = middle.version();
        let alias = source.resident_alias(PAGE_SIZE).expect("hot offset");
        assert!(alias.shared_dirty_tracking());
        assert!(Arc::ptr_eq(
            &middle.shared_page().unwrap(),
            &alias.shared_page().unwrap()
        ));
        assert!(middle
            .file_publication()
            .unwrap()
            .ptr_eq(&alias.file_publication().unwrap()));
        assert_eq!(version, alias.version());
        assert!(source.resident_alias(PAGE_SIZE * 2).is_none());
        let mut bytes = [0; 3];
        drop(middle);
        alias.read(0, &mut bytes).unwrap();
        assert_eq!(bytes, *b"abc");
        v.truncate_fd(fd, PAGE_SIZE).unwrap();
        assert!(source.resident_alias(PAGE_SIZE).is_none());
        assert_eq!(alias.check(0x3000), Err(MemoryError::Bus(0x3000)));
    }
    #[test]
    fn read_only_shared_mapping_cannot_gain_write_access() {
        let mut v = Vfs::default();
        v.import_file(b"/file", vec![1; 4096]).unwrap();
        let fd = v.open_at(-100, b"/file", 0, 0).unwrap();
        let mut m = Memory::default();
        mapped(&v, &mut m, fd, 0x1000, PAGE_SIZE, true, Permissions::R);
        assert_eq!(
            m.protect(0x1000, PAGE_SIZE, Permissions::RW),
            Err(MemoryError::Permission {
                address: 0x1000,
                access: Access::Write
            })
        );
        assert_eq!(m.read_array::<1>(0x1000).unwrap(), [1]);
    }
    #[test]
    fn mapped_code_aliases_and_fd_writes_change_decoder_tokens() {
        let mut v = Vfs::default();
        let fd = v.open_at(-100, b"/code", 0x42, 0o600).unwrap();
        v.truncate_fd(fd, PAGE_SIZE).unwrap();
        let mut m = Memory::default();
        mapped(&v, &mut m, fd, 0x1000, PAGE_SIZE, true, Permissions::RW);
        mapped(&v, &mut m, fd, 0x3000, PAGE_SIZE, true, Permissions::RX);
        m.write_array(0x1000, 0xd2800020u32.to_le_bytes()).unwrap();
        let before = m.instruction_page_identity(0x3000).unwrap();
        let epoch = m.instruction_identity();
        v.pwrite(fd, &0xd2800040u32.to_le_bytes(), 0).unwrap();
        assert_ne!(epoch, m.instruction_identity());
        assert_ne!(before, m.instruction_page_identity(0x3000).unwrap());
        assert_eq!(m.fetch_u32(0x3000).unwrap(), 0xd2800040);
        m.unmap(0x1000, PAGE_SIZE).unwrap();
        m.unmap(0x3000, PAGE_SIZE).unwrap();
        let n = v
            .descriptor(fd)
            .unwrap()
            .open
            .borrow()
            .node
            .clone()
            .unwrap();
        if let Content::File(FileData::Mapped(data)) = &n.borrow().content {
            assert!(data.pages.borrow().is_empty());
        };
    }
    #[test]
    fn retiring_sparse_file_writes_do_not_extend_memfd_write_admission() {
        for pages in [1, 257] {
            check_file_retirement(None, pages);
            check_file_retirement(Some(Arc::new(trames_memory::PageWait::default())), pages);
        }
    }

    fn check_file_retirement(wait: Option<Arc<trames_memory::PageWait>>, pages: u64) {
        use trames_memory::{
            AnonymousEdit, CpuMemory, ExecutionState, HardwareWrites, MappingProgress,
            MappingWithdrawal,
        };
        struct Backend(
            std::sync::Mutex<HardwareWrites>,
            Option<Arc<trames_memory::PageWait>>,
        );
        impl ExecutionState for Backend {
            fn invalidate_instructions(&self) {}
            fn concurrent_mappings(&self) -> bool {
                true
            }
            fn invalidate_mappings(
                &self,
                ranges: &[Range<u64>],
            ) -> core::result::Result<MappingWithdrawal, MemoryError> {
                let mut writes = self.0.lock().unwrap();
                for range in ranges {
                    writes.withdraw_conservative(range.clone())?;
                }
                Ok(MappingWithdrawal {
                    generation: 1,
                    wait: self.1.clone(),
                })
            }
            fn complete_mapping_edit(&self, _: u64) -> core::result::Result<(), MemoryError> {
                Ok(())
            }
        }

        let mut v = Vfs::default();
        let fd = v.memfd_create(b"dirty-after-unmap", 2).unwrap();
        let len = pages * PAGE_SIZE;
        v.truncate_fd(fd, len).unwrap();
        let mut mm = Memory::unprojected(1 << 26);
        let backend = mm
            .get_or_init_execution_state(|| Ok(Arc::new(Backend(Default::default(), wait.clone()))))
            .unwrap();
        let aliases = [0x1000, 0x401000];
        let mut publications = Vec::new();
        for va in aliases {
            let file = v
                .mapping_file(fd)
                .unwrap()
                .source_for_memory(0, len, true, true, &mm)
                .unwrap();
            publications.push(file.file_publication().unwrap());
            mm.map_linear(va, len, file, true, Permissions::RW, false)
                .unwrap();
        }
        let mut task = mm.task_memory().unwrap();
        for (i, va) in aliases.into_iter().enumerate() {
            for page in 0..pages {
                let at = va + page * PAGE_SIZE;
                task.write_array(at + i as u64, [65 + i as u8]).unwrap();
                let grant = task.mm().hosted_root().hardware_write_frame(at).unwrap();
                backend.0.lock().unwrap().replace(at, Some(grant));
            }
        }
        if pages > 2 {
            let hole = aliases[0] + PAGE_SIZE;
            assert!(matches!(
                mm.edit_anonymous_live(hole, len - 2 * PAGE_SIZE, AnonymousEdit::Unmap),
                Some(Ok(MappingProgress::Committed { .. }))
            ));
            assert_eq!(
                backend.0.lock().unwrap().addresses().len(),
                pages as usize + 2
            );
            assert_eq!(task.read_array::<2>(aliases[0]), Ok(*b"AB"));
            assert_eq!(
                task.read_array::<2>(aliases[0] + len - PAGE_SIZE),
                Ok(*b"AB")
            );
            assert!(matches!(
                task.read_array::<2>(hole),
                Err(MemoryError::Unmapped(_))
            ));
            assert_eq!(task.read_array::<2>(aliases[1] + PAGE_SIZE), Ok(*b"AB"));
        }
        for va in aliases {
            assert_eq!(v.seals(fd, Some(8)), Err(Errno(16)));
            assert!(matches!(
                mm.edit_anonymous_live(va, len, AnonymousEdit::Unmap),
                Some(Ok(MappingProgress::Committed {
                    completion,
                    ..
                })) if completion.is_some() == wait.is_some()
            ));
        }
        assert!(backend.0.lock().unwrap().is_empty());
        // A peer with a stale translation retains publication until join.
        // An unrelated live task alone must not pin this page. In both
        // cases the fd owns the bytes and no write lease survives.
        if let Some(wait) = wait {
            assert!(publications.iter().all(|p| p.upgrade().is_some()));
            wait.finish();
        } else {
            assert!(publications.iter().all(|p| p.upgrade().is_none()));
        }
        assert_eq!(v.seals(fd, Some(8)), Ok(0));
        assert_eq!(v.pread(fd, 2, 0).unwrap(), b"AB");
        assert!(matches!(
            v.mapping_pages(fd, 0, PAGE_SIZE, true, true),
            Err(Errno(1))
        ));
        drop(task);
        mm.publish_joined().unwrap();
        assert!(publications.iter().all(|p| p.upgrade().is_none()));
        assert_eq!(v.pread(fd, 2, 0).unwrap(), b"AB");
    }

    #[test]
    fn hardware_memfd_versions_reach_late_executable_peers_and_reject_reused_slots() {
        use trames_memory::{CpuMemory, HardwareWrites};
        let mut v = Vfs::default();
        let fd = v.memfd_create(b"hardware-alias", 0).unwrap();
        v.truncate_fd(fd, PAGE_SIZE).unwrap();
        let mut writer = Memory::default();
        mapped(
            &v,
            &mut writer,
            fd,
            0x1000,
            PAGE_SIZE,
            true,
            Permissions::RW,
        );
        writer.prepare_hardware().unwrap();

        let mut view = writer.task_memory().unwrap();
        view.write_array(0x1000, [71]).unwrap();
        let mut writes = HardwareWrites::default();
        writes.replace(
            0x1000,
            Some(
                view.mm()
                    .hosted_root()
                    .hardware_write_frame(0x1000)
                    .unwrap(),
            ),
        );
        let mut peer = Memory::default();
        mapped(&v, &mut peer, fd, 0x9000, PAGE_SIZE, true, Permissions::RX);
        let code = peer.task_memory().unwrap();
        assert_eq!(code.fetch_u32(0x9000).unwrap(), 71);
        for _ in 0..2 {
            let old = code.instruction_page_identity(0x9000).unwrap();
            writes.publish(view.mm()).unwrap();
            assert_ne!(old, code.instruction_page_identity(0x9000).unwrap());
        }
        drop(view);
        writer.publish_joined().unwrap();
        writer.unmap(0x1000, PAGE_SIZE).unwrap();
        writer.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        writer.write_array(0x1000, [99]).unwrap();
        let view = writer.task_memory().unwrap();
        assert!(writes.publish(view.mm()).is_err());
        drop(view);
        writer.publish_joined().unwrap();
        assert_eq!(writer.read_array::<1>(0x1000).unwrap(), [99]);
        assert_eq!(v.pread(fd, 1, 0).unwrap(), [71]);
    }

    #[test]
    fn hardware_publication_keeps_resident_source_across_registry_rebuild() {
        use trames_memory::CpuMemory;
        let mut v = Vfs::default();
        let fd = v.memfd_create(b"retained-hardware-source", 0).unwrap();
        v.truncate_fd(fd, PAGE_SIZE).unwrap();
        let mut memory = Memory::default();
        mapped(
            &v,
            &mut memory,
            fd,
            0x10000,
            PAGE_SIZE,
            true,
            Permissions::RW,
        );
        memory.prepare_hardware().unwrap();

        let mut view = memory.task_memory().unwrap();
        view.write_array(0x10000, [71]).unwrap();
        let retained = view
            .mm()
            .hosted_root()
            .hardware_write_frame(0x10000)
            .unwrap();
        assert!(retained.needs_publication());
        drop(view);
        memory.publish_joined().unwrap();
        // A parked hardware executor can retain its physical mapping while a
        // fresh registry replaces the old ConcurrentPage metadata. Publishing
        // that retained PTE must not require a new byte read/first-touch fault.

        let view = memory.task_memory().unwrap();
        view.mm().hosted_root().publish_dirty(&retained).unwrap();
        drop(view);
        memory.publish_joined().unwrap();
        assert_eq!(memory.read_array::<1>(0x10000).unwrap(), [71]);
        assert_eq!(v.pread(fd, 1, 0).unwrap(), [71]);
    }

    #[test]
    fn relocated_cow_tracks_its_original_file_offset_without_a_destination_fault() {
        use trames_memory::CpuMemory;
        let mut vfs = Vfs::default();
        let fd = vfs.memfd_create(b"moved-cow", 0).unwrap();
        let p = PAGE_SIZE;
        for (source, dest) in [(16 * p, 8 * p), (16 * p, 16 * p), (16 * p, 32 * p)] {
            vfs.truncate_fd(fd, 5 * p).unwrap();
            let mut memory = Memory::unprojected(1 << 26);
            let page = vfs
                .mapping_pages(fd, p, p, false, true)
                .unwrap()
                .pop()
                .unwrap();
            memory
                .map_linear(source, 4 * p, page, false, Permissions::RW, false)
                .unwrap();
            let mut task = memory.task_memory().unwrap();
            task.write_array(source + p, [63]).unwrap();
            task.write_array(source + 3 * p, [52]).unwrap();
            drop(task);
            memory.publish_joined().unwrap();
            memory
                .remap(source + p, 3 * p, dest + p, 4 * p, false)
                .unwrap();
            // The relocation must preserve the registration even while no
            // task owns a hardware translation at the destination.
            vfs.truncate_fd(fd, 4 * p).unwrap();
            vfs.truncate_fd(fd, 6 * p).unwrap();
            let task = memory.task_memory().unwrap();
            assert_eq!(task.read_array::<1>(dest + p), Ok([63]));
            assert_eq!(task.read_array::<1>(dest + 3 * p), Ok([0]));
            assert_eq!(task.read_array::<1>(dest + 4 * p), Ok([0]));
        }
    }

    #[test]
    fn linear_file_writes_preserve_unaffected_aliases_and_fork_invalidates_private_copies() {
        use trames_memory::CpuMemory;
        let mut v = Vfs::default();
        let fd = v.memfd_create(b"linear-alias", 0).unwrap();
        v.truncate_fd(fd, 4 * PAGE_SIZE).unwrap();
        let mut m = Memory::unprojected(1 << 26);
        for (address, offset, shared) in [
            (0x10000, 0, true),
            (0x20000, PAGE_SIZE, true),
            (0x30000, PAGE_SIZE, false),
        ] {
            let first = v
                .mapping_pages(fd, offset, PAGE_SIZE, shared, true)
                .unwrap()
                .pop()
                .unwrap();
            m.map_linear(
                address,
                PAGE_SIZE * 3,
                first,
                shared,
                Permissions::RW,
                false,
            )
            .unwrap();
        }
        let mut t = m.task_memory().unwrap();
        for (address, byte) in [(0x10000, 41), (0x12000, 42), (0x22000, 43)] {
            t.write_array(address, [byte]).unwrap();
        }
        assert_eq!(t.read_array::<1>(0x21000), Ok([42]));
        assert_eq!(t.read_array::<1>(0x31000), Ok([42]));
        t.write_array(0x31000, [51]).unwrap();
        t.write_array(0x32000, [52]).unwrap();
        drop(t);
        m.publish_joined().unwrap();
        assert_eq!(v.pread(fd, 1, PAGE_SIZE * 2).unwrap(), [42]);
        let mut child = m.try_fork().unwrap();
        // Evicting the underlying file page changes the shared loan only.
        // The child's private copy has no active CPU to register it again.
        let generation = m.task_memory().unwrap().mm().hardware_generation();
        let source = v
            .mapping_pages(fd, PAGE_SIZE * 3, PAGE_SIZE, true, true)
            .unwrap()
            .pop()
            .unwrap();
        source
            .mapping_events()
            .unwrap()
            .1
            .notify_range(PAGE_SIZE * 3..PAGE_SIZE * 4);
        child.reclaim_unused();
        let task = m.task_memory().unwrap();
        assert_eq!(
            task.mm()
                .hardware_mapping_changes(generation)
                .unwrap()
                .collect::<Vec<_>>(),
            [0x22000]
        );
        assert_eq!(task.read_array::<1>(0x22000), Ok([43]));
        drop(task);
        let before = m.task_memory().unwrap().mm().hardware_generation();
        v.truncate_fd(fd, 5 * PAGE_SIZE).unwrap();
        let t = m.task_memory().unwrap();
        assert_eq!(
            t.mm().hardware_generation(),
            before,
            "no reached page was replaced"
        );
        drop(t);
        v.truncate_fd(fd, 3 * PAGE_SIZE).unwrap();
        let t = m.task_memory().unwrap();
        assert_eq!(
            t.mm()
                .hardware_mapping_changes(before)
                .unwrap()
                .collect::<Vec<_>>(),
            [0x22000, 0x32000]
        );
        assert_eq!(t.read_array::<1>(0x31000), Ok([51]));
        assert_eq!(t.read_array::<1>(0x10000), Ok([41]));
        assert_eq!(t.read_array::<1>(0x22000), Err(MemoryError::Bus(0x22000)));
        drop(t);
        let charged = child.resident_bytes();
        child.reclaim_unused();
        assert!(child.resident_bytes() < charged);
        v.truncate_fd(fd, 4 * PAGE_SIZE).unwrap();
        let mut c = child.task_memory().unwrap();
        assert_eq!(c.read_array::<1>(0x32000), Ok([0]));
        assert_eq!(c.read_array::<1>(0x31000), Ok([51]));
        c.write_array(0x31000, [81]).unwrap();
        drop(c);
        child.publish_joined().unwrap();
        let parent = m.task_memory().unwrap();
        assert_eq!(parent.read_array::<1>(0x31000), Ok([51]));
        assert_eq!(parent.read_array::<1>(0x32000), Ok([0]));
        assert_eq!(v.pread(fd, 1, PAGE_SIZE * 2).unwrap(), [42]);
    }

    #[test]
    fn direct_content_refresh_keeps_mapping_generation_but_eof_and_cow_still_change() {
        use trames_memory::CpuMemory;
        let mut v = Vfs::default();
        let fd = v.memfd_create(b"direct-refresh", 0).unwrap();
        v.truncate_fd(fd, PAGE_SIZE * 2).unwrap();
        let mut memory = Memory::default();
        mapped(
            &v,
            &mut memory,
            fd,
            0x10000,
            PAGE_SIZE * 2,
            true,
            Permissions::RW,
        );

        memory.prepare_hardware().unwrap();
        let view = memory.task_memory().unwrap();
        let original = view.mm().hardware_generation();
        assert_eq!(view.read_array::<1>(0x10000).unwrap(), [0]);
        drop(view);
        for value in 1..=8u8 {
            v.pwrite(fd, &[value], 0).unwrap();
            let view = memory.task_memory().unwrap();
            assert_eq!(
                view.mm().hardware_generation(),
                original,
                "content publication cannot rebuild translations"
            );
            assert_eq!(view.read_array::<1>(0x10000).unwrap(), [value]);
            drop(view);
        }
        assert!(!memory.has_software_translations());
        v.truncate_fd(fd, 0).unwrap();
        let view = memory.task_memory().unwrap();
        assert_ne!(view.mm().hardware_generation(), original);
        assert!(matches!(
            view.read_array::<1>(0x10000),
            Err(MemoryError::Bus(_))
        ));
        drop(view);
        v.truncate_fd(fd, PAGE_SIZE * 2).unwrap();
        mapped(
            &v,
            &mut memory,
            fd,
            0x20000,
            PAGE_SIZE,
            false,
            Permissions::RW,
        );
        let mut view = memory.task_memory().unwrap();
        assert_eq!(view.read_array::<1>(0x10000).unwrap(), [0]);
        view.write_array(0x20000, [71]).unwrap();
        drop(view);
        memory.publish_joined().unwrap();
        v.pwrite(fd, &[99], 0).unwrap();
        let view = memory.task_memory().unwrap();
        assert_eq!(view.read_array::<1>(0x10000).unwrap(), [99]);
        assert_eq!(view.read_array::<1>(0x20000).unwrap(), [71]);
    }
    #[test]
    fn resident_metadata_domain_observes_external_shared_file_eof() {
        use trames_memory::{parallel::Registry, CpuMemory};
        let mut v = Vfs::default();
        let fd = v.memfd_create(b"external-eof", 0).unwrap();
        v.truncate_fd(fd, PAGE_SIZE * 2).unwrap();
        let file = v.shared_file(fd).unwrap();
        let mut memory = Memory::default();
        mapped(
            &v,
            &mut memory,
            fd,
            0x10000,
            PAGE_SIZE * 2,
            true,
            Permissions::RW,
        );
        let mut registry = Registry::default();
        drop(memory.parallel_view(&mut registry).unwrap());
        file.write_at(0, b"live").unwrap();
        let view = memory.parallel_view(&mut registry).unwrap();
        assert_eq!(view.read_array::<4>(0x10000), Ok(*b"live"));
        assert_eq!(registry.metrics.backing_page_checks, 0);
        drop(view);
        // Bypass MappedData::truncate: the retained size capability itself
        // invalidates EOF metadata; ordinary writes above needed no refresh.
        file.set_len(0).unwrap();
        let view = memory.parallel_view(&mut registry).unwrap();
        assert_eq!(
            view.read_array::<1>(0x10000),
            Err(MemoryError::Bus(0x10000))
        );
        drop(view);
        file.set_len((PAGE_SIZE * 2) as usize).unwrap();
        let view = memory.parallel_view(&mut registry).unwrap();
        assert_eq!(view.read_array::<1>(0x10000), Ok([0]));
    }
}

#[cfg(test)]
mod demand_page_tests {
    use super::*;
    use trames_memory::{parallel::Registry, Access, CpuMemory, Memory, Permissions};
    #[test]
    fn unused_file_vmas_and_queries_do_not_load_or_charge_pages() {
        let mut vfs = Vfs::default();
        let fd = vfs
            .open_at(AT_FDCWD, b"/demand-pages", 0x42, 0o600)
            .unwrap();
        vfs.truncate_fd(fd, PAGE_SIZE * 8).unwrap();
        vfs.write(fd, b"page zero").unwrap();
        let objects = vfs.mapping_pages(fd, 0, PAGE_SIZE * 8, true, true).unwrap();
        let mut memory = Memory::new(PAGE_SIZE as usize * 2);
        memory
            .map_backed(0x10000, objects, true, Permissions::RW, false)
            .unwrap();
        let loaded = || {
            let node = vfs
                .descriptor(fd)
                .unwrap()
                .open
                .borrow()
                .data_node()
                .unwrap();
            let inode = node.borrow();
            let Content::File(FileData::Mapped(data)) = &inode.content else {
                unreachable!()
            };
            let count = data
                .pages
                .borrow()
                .values()
                .filter_map(alloc::sync::Weak::upgrade)
                .filter(|page| !page.deferred())
                .count();
            count
        };
        assert_eq!(loaded(), 0);
        assert_eq!(memory.resident_bytes(), 0);
        memory
            .check(0x10000, PAGE_SIZE as usize * 8, Access::Read)
            .unwrap();
        let mut registry = Registry::default();
        let view = memory.parallel_view(&mut registry).unwrap();
        view.shared_futex_key(0x11000).unwrap();
        view.check(0x10000, PAGE_SIZE as usize * 8, Access::Read)
            .unwrap();
        assert_eq!(loaded(), 0);
        assert_eq!(memory.resident_bytes(), 0);
        assert_eq!(view.read_array::<9>(0x10000).unwrap(), *b"page zero");
        assert_eq!(loaded(), 1);
        assert_eq!(memory.resident_bytes(), PAGE_SIZE as usize);
        drop(view);
        memory.publish_joined().unwrap();
        memory
            .with_read_chunk(0x13000, 8, |bytes| assert_eq!(bytes, &[0; 8]))
            .unwrap();
        assert_eq!(loaded(), 2);
        assert_eq!(memory.resident_bytes(), PAGE_SIZE as usize * 2);
        let view = memory.parallel_view(&mut registry).unwrap();
        assert_eq!(view.read_array::<8>(0x14000), Err(MemoryError::Limit));
        assert_eq!(
            loaded(),
            2,
            "quota failure must precede unnecessary backing I/O"
        );
        drop(view);
        memory.unmap(0x10000, PAGE_SIZE).unwrap();
        assert_eq!(memory.resident_bytes(), PAGE_SIZE as usize);
        assert_eq!(memory.read_array::<8>(0x14000).unwrap(), [0; 8]);
        assert_eq!(
            loaded(),
            2,
            "released mapping no longer pins its original page"
        );
    }
}
