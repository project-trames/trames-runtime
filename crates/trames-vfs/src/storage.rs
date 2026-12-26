// SPDX-License-Identifier: GPL-3.0-or-later
//! Private inode objects and an atomic, versioned namespace manifest.
use super::*;
pub(super) use crate::resource_io::host_errno;
#[cfg(test)]
use std::{fs, fs::OpenOptions, path::Path, path::PathBuf};
pub mod provider;
use provider::{Directory, Key, Store as StoreIo};
#[cfg(not(target_os = "none"))]
mod native_store;
#[cfg(all(feature = "hostfs", target_os = "none"))]
pub(super) use crate::hostfs::sync_backing_range;
#[cfg(all(feature = "hostfs", unix))]
pub(super) use native_io::sync_backing_range;
#[cfg(not(target_os = "none"))]
use trames_shared::io;
use trames_shared::{io::Read, io::Write};
use trames_shared::{time::SystemTime, time::UNIX_EPOCH};
mod allocation;
pub(crate) use allocation::Blocks;
mod cap_record;
mod creation;
pub(super) use creation::Creation;
mod io_write;
mod journal;
#[cfg(all(target_os = "none", feature = "kernel-link"))]
pub(crate) mod link_probe;
mod log_file;
use log_file::LogFile;
#[cfg(test)]
mod journal_tests;
#[cfg(not(target_os = "none"))]
mod native_io;
mod objects;
pub(super) mod projection_caps;
#[cfg(test)]
mod resource_tests;
mod wal;

/// No implicit quota. File offsets are signed, and the v3-v5 manifest
/// represents both inode and path counts as unsigned 32-bit fields.
pub const DEFAULT_DISK_BYTES: u64 = i64::MAX as u64;
pub const MAX_TRANSFER: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StorageLimits {
    pub file_bytes: u64,
    pub nodes: usize,
}
impl StorageLimits {
    pub fn memory() -> Self {
        #[cfg(not(target_os = "none"))]
        let total = {
            static RAM: trames_shared::Published<usize> = trames_shared::Published::new();
            *RAM.get_or_publish(|| {
                trames_shared::memory::native_source()
                    .map(|source| source().total)
                    .filter(|&bytes| bytes != 0)
                    .unwrap_or(MAX_FILE_BYTES)
            })
        };
        #[cfg(target_os = "none")]
        let total = MAX_FILE_BYTES;
        Self::memory_capacity(total)
    }
    /// Upper bounds from the backing RAM. Data and metadata are charged
    /// on demand and still compete for the same physical memory.
    pub fn memory_capacity(bytes: usize) -> Self {
        let bytes = bytes.min(MAX_FILE_BYTES);
        Self {
            file_bytes: bytes as u64,
            nodes: bytes / core::mem::size_of::<Inode>(),
        }
    }
    pub fn disk() -> Self {
        Self {
            file_bytes: DEFAULT_DISK_BYTES,
            nodes: u32::MAX as usize,
        }
    }
    fn validate(self) -> Result<()> {
        self.validate_memory()?;
        if u32::try_from(self.nodes).is_err() {
            return Err(Errno(22));
        }
        Ok(())
    }
    fn validate_memory(self) -> Result<()> {
        if self.file_bytes == 0 || self.file_bytes > i64::MAX as u64 || self.nodes < 3 {
            return Err(Errno(22));
        }
        Ok(())
    }
}

/// Supplied by the platform adapter, e.g. the authorized iPad volume.
/// This is a snapshot, not a reservation of host storage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VolumeSpace {
    pub total_bytes: u64,
    pub available_bytes: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StorageCapacity {
    pub budget_bytes: u64,
    pub used_bytes: u64,
    pub available_bytes: u64,
    pub volume_total_bytes: Option<u64>,
    pub node_limit: usize,
    pub nodes_used: usize,
    pub persistent: bool,
}
#[derive(Clone, Copy, Debug, Default)]
pub struct DiskOptions {
    /// None preserves recorded limits. New stores have no implicit logical quota.
    pub limits: Option<StorageLimits>,
    pub volume_space: Option<VolumeSpace>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Timestamp {
    pub seconds: i64,
    pub nanos: u32,
}
impl Timestamp {
    pub fn now() -> Self {
        let d = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Self {
            seconds: d.as_secs() as i64,
            nanos: d.subsec_nanos(),
        }
    }
}

pub(super) enum FileData {
    /// Read-through reference; overlay copy-up replaces this before mutation.
    Lower(NodeRef),
    /// A projected overlay inode retains the original layer provider.
    Layer(Arc<overlay::LayerFile>),
    Plain(Arc<crate::file_data::PlainFile>),
    Shared(trames_shared::SharedFile),
    Mapped(Box<mapped::MappedData>),
}
mod version;
pub(super) use version::{DataVersion, Validation};
pub(super) struct DiskObject {
    pub(super) capabilities: Option<file_caps::FileCaps>,
    #[cfg(any(target_os = "none", test))]
    pub(super) issued: Option<alloc::sync::Weak<provider::device::Submission>>,
    #[cfg(any(target_os = "none", test))]
    pub(super) writeback: Option<Box<crate::file_data::Barrier>>,
    pub(super) backing: Arc<DiskBacking>,
}
// Backing identity, weak handles and its scalar charge cross the I/O boundary.
// This lease retains both the object and the store lock until the last job ends.
#[derive(Default)]
pub(super) struct FileHandles {
    entries: [Option<alloc::sync::Weak<dyn provider::ObjectIo>>; 2],
    newborn: bool,
    // Guarded by the same short inode exchange as the weak handles. No
    // provider call runs under the gate. A late metadata reply may satisfy
    // its original caller but cannot resurrect a pre-mutation snapshot.
    blocks: Option<u64>,
    allocation_revision: u64,
}
impl FileHandles {
    fn cached(&self, write: bool) -> Option<DiskLease> {
        let get = |index: usize| {
            self.entries[index]
                .as_ref()
                .and_then(alloc::sync::Weak::upgrade)
        };
        get(1).or_else(|| (!write).then(|| get(0)).flatten())
    }
}
pub(super) struct DiskBacking {
    // A disk completion and the inode use the very same logical end.
    pub(super) length: core::sync::atomic::AtomicU64,
    pub(super) remove_on_drop: core::sync::atomic::AtomicBool,
    // An open-unlinked file must keep the store's exclusive lock alive.
    pub(super) _store: Option<Arc<DiskStore>>,
    #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
    pub(super) host: Option<Arc<hostfs::HostFile>>,
    pub(super) inode: u64,
    // Open descriptions own strong leases; closed cached inodes own no FDs.
    pub(super) files: trames_shared::state::Slot<FileHandles>,
    pub(super) charge: trames_shared::Published<Arc<file_accounting::FileCharge>>,
    pub(super) preallocated_on_load: u64,
    // Updated under the original PlainFile byte guard; no per-byte counter.
    pub(super) dirty: core::sync::atomic::AtomicU8,
}
impl DiskObject {
    // Held under the existing byte lock. Bound sidecars reject changed object
    // bytes even if deferred unlink persistence is lost on host power failure.
    pub(super) fn revoke_caps(&mut self) -> Result<()> {
        if self.capabilities.is_none() {
            return Ok(());
        }
        match self.backing.store()?.remove(Key::Grant(self.backing.inode)) {
            Ok(()) | Err(Errno(2)) => (),
            Err(error) => return Err(error),
        }
        self.capabilities = None;
        self.backing.mark_caps_dirty();
        Ok(())
    }
    pub(super) fn set_caps(&mut self, caps: file_caps::FileCaps) -> Result<()> {
        let bytes = cap_record::encode(&self.backing, caps)?;
        // Admission precedes the temporary file and the durability barrier.
        // A suspended metadata request can retry without repeating either.
        let permit = cgroup::admit_io(bytes.len() as u64, true).map_err(host_errno)?;
        let store = self.backing.store()?;
        let temp = Key::PendingGrant(self.backing.inode);
        let mut file = store.record(temp)?;
        let commit = (|| {
            io_write::write_all(&mut file, &bytes, permit).map_err(host_errno)?;
            store.rename(temp, Key::Grant(self.backing.inode))
        })();
        if let Err(error) = commit {
            let _ = store.remove(temp);
            return Err(error);
        }
        self.capabilities = Some(caps);
        self.backing.mark_caps_dirty();
        Ok(())
    }

    // Guest inode lifetime is independent of host descriptor lifetime. A store
    // with thousands of closed files must not consume thousands of iOS handles.
    // Orphans retain their private object path until the last guest reference dies.
    pub(super) fn open(&self, write: bool) -> Result<DiskLease> {
        self.backing.handle(write)
    }
    pub(super) fn sync_range(&self, offset: u64, length: u64, flags: u32) -> Result<()> {
        let result = self
            .open(self.backing.sync_needs_write())?
            .sync_range(offset, length, flags);
        self.backing.allocation_changed();
        result
    }
    pub(super) fn sync_content(&self, data_only: bool) -> Result<()> {
        let result = self
            .backing
            .access(self.backing.sync_needs_write(), Some(0))?
            .sync(data_only);
        self.backing.allocation_changed();
        result?;
        self.backing.sync_caps()?;
        // A data-only barrier need not persist all metadata. A later full
        // filesystem sync must still include this object.
        if !data_only {
            self.backing.dirty.store(0, Ordering::Relaxed);
        }
        Ok(())
    }
}
// An open file description pins the provider handle, without borrowing
// the provider or exposing a native descriptor to common mapping code.
pub(super) type DiskLease = Arc<dyn provider::ObjectIo>;

// One byte operation can borrow the already pinned descriptor, own a
// temporary lease, or transfer just its inode number for a single device
// window. Only retained leases may enter the inode's weak handle cache.
pub(super) enum Access<'a> {
    Pinned(&'a dyn provider::ObjectIo),
    Open(DiskLease),
    Direct(&'a dyn StoreIo, u64),
}
impl Access<'_> {
    fn file(&self) -> &dyn provider::ObjectIo {
        match self {
            Self::Pinned(f) => *f,
            Self::Open(f) => f.as_ref(),
            Self::Direct(..) => unreachable!(),
        }
    }
    pub(super) fn read_at(&self, b: &mut [u8], offset: u64) -> trames_shared::io::Result<usize> {
        if let Self::Direct(store, ino) = self {
            return store
                .single(*ino, provider::Single::Read(offset, b))
                .map_err(provider::error);
        }
        self.file().read_at(b, offset)
    }
    pub(super) fn write_at(&self, b: &[u8], offset: u64) -> trames_shared::io::Result<usize> {
        if let Self::Direct(store, ino) = self {
            return store
                .single(*ino, provider::Single::Write(offset, b))
                .map_err(provider::error);
        }
        self.file().write_at(b, offset)
    }
    fn sync(&self, data_only: bool) -> Result<()> {
        if let Self::Direct(store, ino) = self {
            return store
                .single(*ino, provider::Single::Sync(data_only))
                .map(drop);
        }
        self.file().sync(data_only)
    }
}
impl DiskBacking {
    pub(super) fn store(&self) -> Result<&dyn StoreIo> {
        self._store
            .as_ref()
            .map(|store| store.io.as_ref())
            .ok_or(Errno(95))
    }
    #[cfg(any(target_os = "none", test))]
    pub(super) fn write_channel(&self) -> Option<&Arc<dyn provider::device::Channel>> {
        self._store
            .as_ref()
            .filter(|s| s.exclusive_data)?
            .io
            .page_channel()
            .filter(|channel| channel.async_writes())
    }
    #[cfg(any(target_os = "none", test))]
    pub(super) fn writer(&self) -> Option<DiskLease> {
        self.files.with(|files| files.cached(true))
    }
    fn sync_needs_write(&self) -> bool {
        self._store
            .as_ref()
            .is_some_and(|store| store.io.sync_needs_write())
    }
    pub(super) fn sync_caps(&self) -> Result<()> {
        if self.dirty.load(Ordering::Relaxed) & 2 != 0 {
            match self.store()?.sync_file(Key::Grant(self.inode)) {
                Ok(()) | Err(Errno(2)) => (),
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
    pub(super) fn mark_caps_dirty(&self) {
        #[cfg(any(target_os = "none", test))]
        self.allocation_changed();
        self.mark_dirty(2);
        if let Some(store) = &self._store {
            store.objects_generation.fetch_add(1, Ordering::Relaxed);
        }
    }
    // The caller already holds the original byte mutation guard. Sync holds
    // that same read guard, so publishing dirty state needs no RMW or fence.
    pub(super) fn mark_dirty(&self, mask: u8) {
        self.dirty
            .store(self.dirty.load(Ordering::Relaxed) | mask, Ordering::Relaxed);
    }
    pub(super) fn blocks(&self) -> Result<u64> {
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        if let Some(host) = &self.host {
            return host.blocks();
        }
        let (known, cached, revision) = self.files.with(|files| {
            let handle = if files.blocks.is_none() {
                files.cached(false)
            } else {
                None
            };
            (files.blocks, handle, files.allocation_revision)
        });
        if let Some(blocks) = known {
            return Ok(blocks);
        }
        let blocks = if let Some(file) = cached {
            file.blocks()?
        } else {
            match self.store()?.data_blocks(self.inode)? {
                Some(blocks) => blocks,
                None => self.handle(false)?.blocks()?,
            }
        };
        if self.exclusive_data() {
            self.publish_blocks(revision, blocks);
        }
        Ok(blocks)
    }
    pub(super) fn direct_read(&self, count: usize) -> bool {
        self._store
            .as_ref()
            .is_some_and(|s| s.exclusive_data && count <= s.io.single_limit())
    }
    #[cfg(any(target_os = "none", test))]
    pub(super) fn allocation_revision(&self) -> u64 {
        self.files.with(|files| files.allocation_revision)
    }
    fn exclusive_data(&self) -> bool {
        self._store
            .as_ref()
            .is_some_and(|store| store.exclusive_data)
    }
    // Even a failed transfer can change physical allocation. Invalidate
    // after the provider has finished, including short writes and errors.
    pub(super) fn allocation_changed(&self) {
        if self.exclusive_data() {
            self.files.with(|files| {
                files.allocation_revision = files.allocation_revision.wrapping_add(1);
                files.blocks = None;
            });
        }
    }
    // Submitted durability jobs revalidate and open a fresh handle.
    pub(super) fn sync_independent(&self, data_only: bool) -> Result<()> {
        let result = self.sync_provider(data_only);
        self.allocation_changed();
        result
    }
    fn sync_provider(&self, data_only: bool) -> Result<()> {
        if let Some(store) = &self._store {
            if store.io.single_limit() != 0 {
                return store
                    .io
                    .single(self.inode, provider::Single::Sync(data_only))
                    .map(drop);
            }
        }
        self.open(self.sync_needs_write())?.sync(data_only)
    }
    pub(super) fn private_lease(&self, write: bool) -> Result<Option<DiskLease>> {
        if self._store.is_none() {
            return Ok(None);
        }
        // The OFD already owns the inode. A private key cannot be removed
        // until the last inode/mapping/job is gone. Keep any existing lease
        // (including a newborn), but do not open a device merely to close it.
        let single = self.exclusive_data().then_some(0);
        match self.access(write, single)? {
            Access::Open(file) => Ok(Some(file)),
            Access::Direct(..) => Ok(None),
            Access::Pinned(_) => unreachable!(),
        }
    }
    pub(super) fn handle(&self, write: bool) -> Result<DiskLease> {
        let Access::Open(file) = self.access(write, None)? else {
            unreachable!()
        };
        Ok(file)
    }
    pub(super) fn access(&self, write: bool, single: Option<usize>) -> Result<Access<'_>> {
        let Some(store) = &self._store else {
            return self.open(write).map(Access::Open);
        };
        // Only pin a weak handle and detach the birth marker under the
        // inode gate. Opening or closing a provider handle can leave the VM.
        let (cached, newborn) = self
            .files
            .with(|files| (files.cached(write), core::mem::take(&mut files.newborn)));
        if newborn {
            let retired = store.newborn.with(|birth| {
                if birth.as_ref().is_some_and(|(ino, _)| *ino == self.inode) {
                    birth.take()
                } else {
                    None
                }
            });
            drop(retired);
        }
        if let Some(file) = cached {
            return Ok(Access::Open(file));
        }
        if let Some(n) = single {
            let limit = store.io.single_limit();
            if limit != 0 && n <= limit {
                return Ok(Access::Direct(store.io.as_ref(), self.inode));
            }
        }

        let file = self.open(write)?;
        Ok(Access::Open(self.cache_lease(file, write)))
    }
    pub(super) fn cache_lease(&self, file: DiskLease, write: bool) -> DiskLease {
        // Another opener may publish while this request is in the device.
        // Prefer its compatible lease. Release both the losing handle and
        // any displaced weak allocation after leaving the metadata gate.
        let mut candidate = Some(Arc::downgrade(&file));
        let winner = self.files.with(|files| {
            let winner = files.cached(write);
            if winner.is_none() {
                core::mem::swap(&mut files.entries[usize::from(write)], &mut candidate);
            }
            winner
        });
        winner.unwrap_or(file)
    }
    /// Prepare a zero-cost account before publishing the first size.
    /// The backing keeps it alive even after the final OFD closes if
    /// a submitted job still retains the object.
    pub(super) fn account(&self) -> Option<&Arc<file_accounting::FileCharge>> {
        let store = self._store.as_ref()?;
        Some(self.charge.get_or_publish(|| {
            let charge = file_accounting::FileCharge::register(store.used.clone(), 0);
            charge.set_preallocated(self.preallocated_on_load);
            charge
        }))
    }

    fn open(&self, write: bool) -> Result<DiskLease> {
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        if let Some(host) = &self.host {
            return Ok(Arc::new(
                host.file(write)?.file.try_clone().map_err(host_errno)?,
            ));
        }
        self.store()?.open_object(self.inode, write)
    }
}
impl Drop for DiskBacking {
    fn drop(&mut self) {
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        if self.host.is_some() {
            return;
        }
        if self.remove_on_drop.load(Ordering::Relaxed) {
            if let Some(store) = &self._store {
                // A lost unsynced unlink frame must leave the prior checkpoint's
                // object available. Reclaim only after namespace durability.
                store.objects.retire(self.inode);
            }
        }
    }
}
impl FileData {
    pub(super) fn lower_links(&self) -> Option<u32> {
        match self {
            Self::Layer(file) if !file.upper => Some(file.node.borrow().links),
            Self::Lower(node) => Some(node.borrow().links),
            Self::Mapped(data) => data.lower_links(),
            _ => None,
        }
    }
    pub(super) fn source_node(&self) -> Option<NodeRef> {
        match self {
            Self::Layer(file) => Some(file.node.clone()),
            Self::Lower(node) => Some(node.clone()),
            Self::Mapped(data) => data.source_node(),
            _ => None,
        }
    }
    pub(super) fn layer_mount(&self) -> Option<Arc<mounts::MountIdentity>> {
        match self {
            Self::Layer(file) => Some(file.mount.clone()),
            Self::Mapped(data) => data.layer_mount(),
            _ => None,
        }
    }
    pub(super) fn mapped_work(&self) -> bool {
        matches!(self, Self::Mapped(data) if data.has_live_pages())
    }
    pub(super) fn layout_change(&self, length: u64) -> bool {
        length != self.len() && self.mapped_work()
    }
    pub(super) fn metadata(&self) -> Option<file_data::FileMeta> {
        match self {
            Self::Plain(data) => data.metadata(),
            Self::Mapped(data) => data.metadata(),
            Self::Layer(file) if file.upper => Some(file.node.borrow().file_metadata()),
            _ => None,
        }
    }
    pub(super) fn activate_metadata(&self, meta: file_data::FileMeta) {
        match self {
            Self::Plain(data) => data.activate(meta),
            Self::Mapped(data) => data.activate_metadata(meta),
            _ => (),
        }
    }
    pub(super) fn patch_metadata(&self, before: file_data::FileMeta, after: file_data::FileMeta) {
        match self {
            Self::Plain(data) => data.patch_metadata(before, after),
            Self::Mapped(data) => data.patch_metadata(before, after),
            Self::Layer(file) if file.upper => {
                let mut n = file.node.borrow_mut();
                if before.mode != after.mode {
                    n.mode = after.mode;
                }
                for i in 0..3 {
                    if before.times[i] != after.times[i] {
                        n.times[i] = after.times[i];
                    }
                }
            }
            _ => (),
        }
    }
    pub(super) fn register_storage(&self) {
        match self {
            Self::Plain(data) => data.register_storage(),
            Self::Mapped(data) => data.register_storage(),
            // Lower data is already charged to its source store; copy-up
            // registers its new private object when the inode changes source.
            _ => (),
        }
    }
    pub(super) fn bind_quota(&self, quota: &Arc<file_accounting::FileQuota>) -> Result<()> {
        match self {
            Self::Plain(data) => data.bind_quota(quota),
            Self::Mapped(data) => data.bind_quota(quota),
            _ => Ok(()), // SharedFile has its original reservation account; Lower retains its own provider.
        }
    }
    pub(super) fn private_lease(&self, write: bool) -> Result<Option<DiskLease>> {
        match self {
            Self::Plain(data) => data.private_lease(write),
            Self::Mapped(data) => data.private_lease(write),
            Self::Layer(file) => file.read(|data| data.private_lease(write)),
            Self::Lower(node) => match &node.borrow().content {
                Content::File(data) => data.private_lease(write),
                _ => Err(Errno(22)),
            },
            Self::Shared(_) => Ok(None),
        }
    }
    #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
    pub(super) fn append_host(&self, previous: u64, bytes: &[u8]) -> Option<Result<(usize, u64)>> {
        match self {
            Self::Plain(data) => data.append_host(bytes),
            Self::Mapped(data) => data.append_host(previous, bytes),
            Self::Layer(file) => file
                .read(|data| Ok(data.append_host(previous, bytes)))
                .ok()
                .flatten(),
            _ => None,
        }
    }
    pub(super) fn memory(bytes: Vec<u8>) -> Self {
        Self::Plain(crate::file_data::PlainFile::new(
            crate::file_data::Bytes::Memory(bytes, None),
        ))
    }
    pub(super) fn disk(data: DiskObject) -> Self {
        let store = data.backing._store.clone();
        let inode = data.backing.inode;
        let file = crate::file_data::PlainFile::new(crate::file_data::Bytes::Disk(data));
        if let Some(store) = store {
            store.objects.register(inode, &file);
        }
        Self::Plain(file)
    }
    pub(super) fn disk_backed(&self) -> bool {
        match self {
            Self::Plain(data) => data.disk_backed(),
            Self::Layer(file) => file.read(|data| Ok(data.disk_backed())).unwrap_or(false),
            Self::Lower(node) => {
                matches!(&node.borrow().content, Content::File(data) if data.disk_backed())
            }
            _ => false,
        }
    }
    pub(super) fn disk_source(&self) -> Option<(Arc<DiskBacking>, u64)> {
        match self {
            Self::Plain(data) => data.disk_source(),
            Self::Layer(file) => file.read(|data| Ok(data.disk_source())).ok().flatten(),
            Self::Lower(node) => match &node.borrow().content {
                Content::File(data) => data.disk_source(),
                _ => None,
            },
            _ => None,
        }
    }
    pub(super) fn epoch_io_safe(&self, write: bool) -> bool {
        match self {
            Self::Plain(_) => true,
            Self::Shared(_) => false,
            Self::Mapped(data) => data.epoch_io_safe(write),
            Self::Layer(file) => file
                .read(|data| Ok(data.epoch_io_safe(write)))
                .unwrap_or(false),
            Self::Lower(node) => {
                let node = node.borrow();
                !node.volatile
                    && matches!(&node.content, Content::File(data) if data.epoch_io_safe(write))
            }
        }
    }
    #[cfg(test)]
    pub fn blocks(&self) -> Result<u64> {
        self.allocation()?.resolve()
    }
    pub(super) fn allocation(&self) -> Result<Blocks> {
        match self {
            Self::Plain(data) => data.allocation(),
            Self::Mapped(data) => data.allocation(),
            Self::Layer(file) => file.read(FileData::allocation),
            Self::Shared(file) => Ok(Blocks::Ready(file.allocated().div_ceil(512) as u64)),
            Self::Lower(node) => match &node.borrow().content {
                Content::File(data) => data.allocation(),
                _ => Err(Errno(5)),
            },
        }
    }
    pub fn inode(&self) -> Option<u64> {
        match self {
            Self::Plain(data) => data.inode(),
            Self::Mapped(data) => data.inode(),
            Self::Layer(file) => file.read(|data| Ok(data.inode())).ok().flatten(),
            _ => None,
        }
    }
    pub fn len(&self) -> u64 {
        match self {
            Self::Plain(data) => data.len(),
            Self::Shared(file) => file.len() as u64,
            Self::Mapped(data) => data.len(),
            Self::Layer(file) => file.node.logical_size().load(Ordering::Relaxed),
            Self::Lower(node) => match &node.borrow().content {
                Content::File(data) => data.len(),
                _ => 0,
            },
        }
    }
    pub(super) fn logical_size(&self) -> trames_shared::LogicalSize {
        match self {
            Self::Plain(data) => data.logical_size(),
            Self::Shared(file) => file.logical_size(),
            Self::Lower(node) => node.logical_size(),
            Self::Layer(file) => file.node.logical_size(),
            Self::Mapped(data) => data.logical_size(),
        }
    }
    pub(super) fn shared_file(&self) -> Option<trames_shared::SharedFile> {
        match self {
            Self::Shared(file) => Some(file.clone()),
            Self::Mapped(data) => data.shared_file(),
            Self::Layer(file) => file.read(|data| Ok(data.shared_file())).ok().flatten(),
            _ => None,
        }
    }
    pub(super) fn tmpfs_file(&self) -> Option<Arc<file_data::PlainFile>> {
        match self {
            Self::Plain(file) if file.tmpfs => Some(file.clone()),
            Self::Mapped(data) => data.tmpfs_file(),
            Self::Layer(file) => file.read(|data| Ok(data.tmpfs_file())).ok().flatten(),
            Self::Lower(node) => match &node.borrow().content {
                Content::File(data) => data.tmpfs_file(),
                _ => None,
            },
            _ => None,
        }
    }
    pub(super) fn reserve_keep_size(&self, offset: u64, end: u64) -> Result<()> {
        match self {
            Self::Plain(file) => file.reserve_keep_size(offset, end),
            Self::Layer(file) => file.read(|data| data.reserve_keep_size(offset, end)),
            Self::Mapped(data) => data
                .plain_file()
                .ok_or(Errno(95))?
                .reserve_keep_size(offset, end),
            _ => Err(Errno(95)),
        }
    }
    pub(super) fn growth_charge(&self, length: u64) -> u64 {
        if self.shared_file().is_some() || self.tmpfs_file().is_some() {
            0
        } else {
            // KEEP_SIZE already consumes quota even beyond logical EOF.
            let prepaid = match self {
                Self::Plain(file) => file.preallocated(),
                Self::Mapped(data) => data.plain_file().map_or(0, |file| file.preallocated()),
                _ => 0,
            };
            length.saturating_sub(self.len().max(prepaid))
        }
    }
    pub fn read_at(&self, offset: u64, count: usize) -> Result<Vec<u8>> {
        match self {
            Self::Plain(data) => data.read_at(offset, count, None),
            Self::Mapped(data) => data.read_at(offset, count),
            Self::Layer(file) => file.read(|data| data.read_at(offset, count)),
            Self::Lower(node) => match &node.borrow().content {
                Content::File(data) => data.read_at(offset, count),
                _ => Err(Errno(5)),
            },
            Self::Shared(file) => {
                let count = count.min(self.len().saturating_sub(offset) as usize);
                if count == 0 {
                    Ok(Vec::new())
                } else {
                    file.read_at(offset, count).map_err(host_errno)
                }
            }
        }
    }
    /// An owned request keeps every appended prefix even if a later page waits.
    /// Legacy errno-only readers still use read_at and do not silently acquire
    /// a continuation they cannot retain.
    pub(super) fn read_into(&self, offset: u64, count: usize, out: &mut Vec<u8>) -> Result<()> {
        self.read_into_cached(offset, count, out, None)
    }
    pub(super) fn read_into_cached(
        &self,
        offset: u64,
        count: usize,
        out: &mut Vec<u8>,
        handles: Option<&mut DiskReadCache>,
    ) -> Result<()> {
        match self {
            Self::Plain(data) => data.read_into(offset, count, out, handles),
            Self::Mapped(data) => data.read_into(offset, count, out),
            Self::Layer(file) => {
                file.read(|data| data.read_into_cached(offset, count, out, handles))
            }
            Self::Lower(node) => match &node.borrow().content {
                Content::File(data) => data.read_into_cached(offset, count, out, handles),
                _ => Err(Errno(5)),
            },
            Self::Shared(file) => {
                let count = count.min(self.len().saturating_sub(offset) as usize);
                if count != 0 {
                    let bytes = file.read_at(offset, count).map_err(host_errno)?;
                    if out.is_empty() {
                        *out = bytes;
                    } else {
                        out.extend(bytes);
                    }
                }
                Ok(())
            }
        }
    }
    pub(super) fn write_transfer(
        &mut self,
        offset: u64,
        bytes: &[u8],
        append: bool,
        limit: u64,
        signal: impl FnOnce(),
    ) -> Result<(usize, u64)> {
        if let Self::Plain(data) = self {
            return data.write_limited(offset, bytes, append, limit, signal);
        }
        if let Self::Layer(file) = self {
            return file.write(|data| data.write_transfer(offset, bytes, append, limit, signal));
        }
        let position = if append { self.len() } else { offset };
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        if append {
            if let Some(result) = self.append_host(position, bytes) {
                return result;
            }
        }
        self.write_at(position, bytes)
            .map(|n| (n, position + n as u64))
    }
    pub fn write_at(&self, offset: u64, bytes: &[u8]) -> Result<usize> {
        match self {
            Self::Plain(data) => data.write_at(offset, bytes),
            Self::Mapped(data) => data.write_at(offset, bytes),
            Self::Layer(file) => file.write(|data| data.write_at(offset, bytes)),
            Self::Lower(_) => Err(Errno(30)),
            Self::Shared(file) => crate::resource_io::write_result(file.write_at(offset, bytes)),
        }
    }
    pub(super) fn begin_transaction(
        &self,
    ) -> Result<
        core::result::Result<
            Option<trames_shared::FileTransactionLease>,
            Arc<dyn trames_shared::ResourceWait>,
        >,
    > {
        match self {
            Self::Plain(data) => Ok(data.begin_transaction()),
            Self::Shared(file) => Ok(file.begin_transaction()),
            Self::Mapped(data) => data.begin_transaction(),
            Self::Layer(file) => file.write(|data| data.begin_transaction()),
            Self::Lower(_) => Ok(Ok(None)),
        }
    }
    pub fn truncate(&self, length: u64) -> Result<()> {
        match self {
            Self::Plain(data) => data.truncate(length),
            Self::Mapped(data) => data.truncate(length),
            Self::Layer(file) => file.write(|data| data.truncate(length)),
            Self::Lower(_) => Err(Errno(30)),
            Self::Shared(file) => file
                .set_len(usize::try_from(length).map_err(|_| Errno(27))?)
                .map_err(host_errno),
        }
    }
    pub(super) fn punch_hole(&self, offset: u64, end: u64) -> Result<()> {
        match self {
            Self::Mapped(data) => data.punch_hole(offset, end),
            Self::Layer(file) => file.write(|data| data.punch_hole(offset, end)),
            Self::Shared(file) => file
                .punch_hole(
                    usize::try_from(offset).map_err(|_| Errno(27))?,
                    usize::try_from(end - offset).map_err(|_| Errno(27))?,
                )
                .map_err(host_errno),
            Self::Plain(file) => file.punch_tmpfs(offset, end),
            _ => Err(Errno(95)),
        }
    }

    /// The accepted resize already completed its original mapped writeback.
    /// Re-entering a nested provider must not start a second sync wave.
    pub(super) fn truncate_after_sync(&self, length: u64) -> Result<()> {
        match self {
            Self::Mapped(data) => data.truncate_after_sync(length),
            Self::Layer(file) => file.write(|data| data.truncate_after_sync(length)),
            _ => self.truncate(length),
        }
    }
    pub(super) fn has_allocated_after(&self, length: u64) -> Result<bool> {
        match self {
            Self::Shared(file) => Ok(shared_account::has_allocated_after(file, length)),
            Self::Plain(data) => data.has_allocated_after(length),
            Self::Mapped(data) => data.has_allocated_after(length),
            Self::Layer(file) => file.read(|data| data.has_allocated_after(length)),
            _ => Ok(false),
        }
    }
    pub fn sync(&self, data_only: bool) -> Result<()> {
        match self {
            Self::Plain(data) => data.sync(data_only),
            Self::Mapped(data) => data.sync(data_only),
            Self::Layer(file) => file.read(|data| data.sync(data_only)),
            Self::Lower(node) => match &node.borrow().content {
                Content::File(data) => data.sync(data_only),
                _ => Err(Errno(5)),
            },
            _ => Ok(()),
        }
    }
    pub(super) fn sync_range(&self, offset: u64, length: u64, flags: u32) -> Result<()> {
        match self {
            Self::Mapped(data) => data.sync_range(offset, length, flags),
            Self::Layer(file) => file.read(|data| data.sync_range(offset, length, flags)),
            Self::Plain(data) => data.sync_range(offset, length, flags),
            Self::Lower(_) | Self::Shared(_) => Ok(()),
        }
    }
    pub fn orphan(&self, value: bool) {
        match self {
            Self::Plain(data) => data.orphan(value),
            Self::Mapped(data) => data.orphan(value),
            _ => {}
        }
    }
}

struct ManifestSnapshot {
    image: journal::Image,
    // True only for a current, durable manifest with no outstanding WAL.
    // Protected by the existing per-store checkpoint lease.
    checkpointed: bool,
    // A successful lookup under the private mount lease excludes creation
    // on first open. An absent or unverified name still needs a root sync.
    wal_present: bool,
    // A lost final acknowledgement can hide a committed rename. Neither
    // image may be used for further publication or orphan reclamation.
    uncertain: bool,
    wal_file: Option<LogFile>,
    #[cfg(any(target_os = "none", test))]
    directory: Option<journal::DirectorySync>,
    #[cfg(any(target_os = "none", test))]
    removal: Option<journal::Removal>,
    // Orphans are removed *after* their namespace log is durable. These
    // changes share the final objects barrier, not the next pre-WAL barrier.
    #[cfg(any(target_os = "none", test))]
    reclaimed: bool,
    #[cfg(any(target_os = "none", test))]
    opening: Option<provider::device::Opening>,
    #[cfg(any(target_os = "none", test))]
    publication: Option<Box<journal::Publication>>,
    scratch: Vec<u8>,
    operations: Vec<journal::Op>,
}
pub(super) struct DiskStore {
    #[cfg(test)]
    root: Option<PathBuf>,
    checkpoint: Arc<objects::Checkpoint<ManifestSnapshot>>,
    initializing: core::sync::atomic::AtomicBool,
    wal_bytes: AtomicU64,
    pub(super) wal_records: AtomicU64,
    // Namespace publication only; normal byte reads/writes do not touch these.
    // A generation observed before a successful host flush is covered by it.
    // Concurrent later mutations remain pending; completion never regresses.
    objects_generation: AtomicU64,
    objects_synced: AtomicU64,
    directory_generation: AtomicU64,
    directory_synced: AtomicU64,
    #[cfg(test)]
    sync_trace: std::sync::Mutex<Vec<&'static str>>,
    #[cfg(test)]
    directory_failures: core::sync::atomic::AtomicUsize,
    #[cfg(test)]
    pub(super) wal_failures: core::sync::atomic::AtomicUsize,
    #[cfg(test)]
    pub(super) wal_rollback_failures: core::sync::atomic::AtomicUsize,
    pub(super) used: Arc<AtomicU64>,
    objects: objects::Objects<crate::file_data::PlainFile>,
    // One cold creation handoff slot, never an FD per closed cached inode.
    newborn: trames_shared::state::Slot<Option<(u64, DiskLease)>>,
    // Dropped after the retained journal and newborn handle.
    io: Box<dyn StoreIo>,
    exclusive_data: bool,
}
impl DiskStore {
    fn from_provider(io: Box<dyn StoreIo>) -> Arc<Self> {
        Arc::new(Self {
            exclusive_data: io.exclusive_data(),
            io,
            #[cfg(test)]
            root: None,
            checkpoint: Default::default(),
            initializing: core::sync::atomic::AtomicBool::new(false),
            wal_bytes: AtomicU64::new(0),
            wal_records: AtomicU64::new(0),
            objects_generation: AtomicU64::new(1),
            objects_synced: AtomicU64::new(0),
            directory_generation: AtomicU64::new(1),
            directory_synced: AtomicU64::new(0),
            #[cfg(test)]
            sync_trace: std::sync::Mutex::new(Vec::new()),
            #[cfg(test)]
            directory_failures: core::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            wal_failures: core::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            wal_rollback_failures: core::sync::atomic::AtomicUsize::new(0),
            used: Arc::new(AtomicU64::new(0)),
            objects: Default::default(),
            newborn: Default::default(),
        })
    }
    fn load(
        self: &Arc<Self>,
        inode: u64,
        info: Option<provider::Info>,
    ) -> Result<Arc<DiskBacking>> {
        let info = info.ok_or(Errno(2))?;
        let length = info.length;
        let allocated = info.blocks.unwrap_or_default().saturating_mul(512);
        let preallocated_on_load = if let Some(end) = info.reserved {
            end
        } else if allocated > length.div_ceil(4096).saturating_mul(4096) {
            allocated
        } else {
            0
        };
        Ok(Arc::new(DiskBacking {
            length: length.into(),
            files: trames_shared::state::Slot::new(FileHandles {
                blocks: if self.exclusive_data {
                    info.blocks
                } else {
                    None
                },
                ..Default::default()
            }),
            charge: trames_shared::Published::new(),
            preallocated_on_load,
            dirty: Default::default(),
            remove_on_drop: core::sync::atomic::AtomicBool::new(false),
            _store: Some(self.clone()),
            #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
            host: None,
            inode,
        }))
    }

    fn sync_objects(&self) -> Result<()> {
        let generation = self.objects_generation.load(Ordering::Relaxed);
        if self.objects_synced.load(Ordering::Relaxed) < generation {
            #[cfg(test)]
            self.sync_trace.lock().unwrap().push("objects");
            self.io.sync_directory(Directory::Objects)?;
            self.objects_synced.fetch_max(generation, Ordering::Relaxed);
        }
        Ok(())
    }

    pub(super) fn sync_directory(&self) -> Result<()> {
        let generation = self.directory_generation.load(Ordering::Relaxed);
        if self.directory_synced.load(Ordering::Relaxed) >= generation {
            return Ok(());
        }
        #[cfg(test)]
        {
            self.sync_trace.lock().unwrap().push("directory");
            if self
                .directory_failures
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
                .is_ok()
            {
                return Err(Errno(5));
            }
        }
        self.io.sync_directory(Directory::Root)?;
        self.directory_synced
            .fetch_max(generation, Ordering::Relaxed);
        Ok(())
    }
    #[cfg(test)]
    pub(super) fn take_sync_trace(&self) -> Vec<&'static str> {
        core::mem::take(&mut *self.sync_trace.lock().unwrap())
    }
    #[cfg(test)]
    pub(super) fn fail_directory_syncs(&self, count: usize) {
        self.directory_failures.store(count, Ordering::Relaxed);
    }
    /// The private owner lock makes the length stable during recovery.
    /// Read only physical bytes, never a size claimed by a WAL frame.
    fn recover(&self, live: &BTreeMap<u64, NodeRef>) -> Result<()> {
        let mut garbage = Vec::new();
        let mut upgrades = Vec::new();
        self.io.visit(&mut |key| {
            garbage.try_reserve(1).map_err(|_| Errno(12))?;
            match key {
                Key::Grant(ino) if live.get(&ino).is_some_and(|n| n.restored_file()) => {
                    let node = &live[&ino];
                    let mut bytes = Vec::with_capacity(69);
                    self.io
                        .read(key)?
                        .take(69)
                        .read_to_end(&mut bytes)
                        .map_err(host_errno)?;
                    let (caps, legacy) = cap_record::decode(self.io.as_ref(), ino, &bytes)?;
                    let n = node.borrow();
                    let Content::File(FileData::Plain(file)) = &n.content else {
                        return Err(Errno(22));
                    };
                    if let Some(caps) = caps {
                        file.restore_disk_caps(caps)?;
                        if legacy {
                            upgrades.try_reserve(1).map_err(|_| Errno(12))?;
                            upgrades.push((file.clone(), caps));
                        }
                    } else {
                        garbage.push(key);
                    }
                }
                Key::Data(ino) if live.get(&ino).is_some_and(|n| n.restored_file()) => {}
                Key::Manifest | Key::PendingManifest | Key::Journal => return Err(Errno(22)),
                _ => garbage.push(key),
            }
            Ok(())
        })?;
        // Upgrade legacy grants before this open's explicit checkpoint. No guest
        // can mutate bytes until bound sidecars have reached that boundary.
        for (file, caps) in upgrades {
            file.migrate_disk_caps(caps)?;
            // The directory barrier below can now precede checkpoint_full.
            // Persist the replacement sidecar before its containing directory.
            file.sync_dirty()?;
        }
        // Do not delete anything until the manifest and every directory entry validate.
        let removed = !garbage.is_empty();
        if removed {
            self.objects_generation.fetch_add(1, Ordering::Relaxed);
            for key in garbage {
                self.io.remove(key)?;
            }
        }
        // A process may have stopped between rename and directory sync.
        // Even an empty journal cannot certify either directory. Only a
        // current checkpoint with no WAL to publish permits a single ordered
        // request. No task can mutate this volume until restore completes.
        let current = self.exclusive_data
            && self
                .checkpoint
                .acquire()?
                .as_ref()
                .is_some_and(|s| s.checkpointed);
        if current {
            let objects = self.objects_generation.load(Ordering::Relaxed);
            let root = self.directory_generation.load(Ordering::Relaxed);
            self.io.sync_without_pending_manifest()?;
            self.objects_synced.fetch_max(objects, Ordering::Relaxed);
            self.directory_synced.fetch_max(root, Ordering::Relaxed);
        } else {
            // Rollback may make old inode numbers available again. Account
            // for this barrier so the following checkpoint need not repeat it.
            if removed {
                self.sync_objects()?;
            }
            if self.io.info(Key::PendingManifest)?.is_some() {
                self.io.remove(Key::PendingManifest)?;
            }
        }
        Ok(())
    }
}

impl Filesystem {
    pub(super) fn sync_file_metadata(
        &self,
        data_only: bool,
        node: Option<&NodeRef>,
        overlay: Option<&overlay::Overlay>,
    ) -> Result<()> {
        self.sync_metadata_cursor(data_only, node, overlay, &mut false)
    }
    pub(super) fn sync_metadata_cursor(
        &self,
        data_only: bool,
        node: Option<&NodeRef>,
        overlay: Option<&overlay::Overlay>,
        checkpointed: &mut bool,
    ) -> Result<()> {
        // The v4 manifest contains identity/permissions/timestamps, not file
        // length. Private data length is recovered from the original host
        // object. fdatasync therefore needs that object's existing data sync,
        // not a timestamp-only namespace replacement. Overlay writeback keeps
        // its original checkpoint (it can still need to publish copy-up).
        if !*checkpointed && (!data_only || self.disk.is_none() || overlay.is_some()) {
            let patched = match (overlay, node) {
                (None, Some(node)) => self.checkpoint_inode(node)?,
                _ => false,
            };
            if !patched {
                self.checkpoint(overlay)?;
            }
        }
        *checkpointed = true;
        self.flush_namespace(overlay)
    }
    pub(super) fn flush_namespace(&self, overlay: Option<&overlay::Overlay>) -> Result<()> {
        if let Some(disk) = &self.disk {
            // Retry a previously failed post-rename directory flush. A clean
            // generation is already durable and requires no additional I/O.
            disk.flush_namespace()?;
        }
        if let Some(overlay) = overlay {
            overlay.flush_namespace()?;
        }
        Ok(())
    }
    fn checkpoint_inode(&self, node: &NodeRef) -> Result<bool> {
        if self.disk.is_none() {
            return Ok(false);
        }
        if node.borrow().links == 0 {
            return Ok(true);
        }
        self.journal_node(node, None)?;
        Ok(true)
    }
    pub(super) fn checkpoint_full(&self, overlay: Option<&overlay::Overlay>) -> Result<()> {
        if let Some(overlay) = overlay {
            return overlay.checkpoint(self);
        }
        let Some(disk) = &self.disk else {
            overlay::projection::prepare()?;
            return overlay::projection::publish(|| Ok(()));
        };
        if disk.initializing.load(Ordering::Relaxed) {
            return Ok(());
        }
        // One manifest transaction per store, including snapshot construction.
        // Other filesystems and ordinary byte I/O remain independent.
        let mut commit = disk.checkpoint.acquire()?;
        disk.resume_publication(&mut commit)?;
        if disk.refresh_snapshot(self, &mut commit)? {
            return Ok(());
        }
        let sequence = commit.as_ref().map_or(0, |state| state.image.sequence);
        let mut nodes = BTreeMap::new();
        for n in self.paths.values() {
            nodes.insert(n.number(), n.clone());
        }
        let mut out = b"TRAMESFS".to_vec();
        out.extend(5u32.to_le_bytes());
        out.extend(self.limits.file_bytes.to_le_bytes());
        out.extend((self.limits.nodes as u32).to_le_bytes());
        out.extend(self.next_inode.to_le_bytes());
        out.extend((nodes.len() as u32).to_le_bytes());
        out.extend((self.paths.len() as u32).to_le_bytes());
        out.extend(sequence.to_le_bytes());
        for (ino, node) in nodes {
            out.extend(ino.to_le_bytes());
            if let Some(h) = node.header() {
                out.extend(h.disk_metadata());
                out.extend(0u32.to_le_bytes());
                continue;
            }
            let n = node.borrow();
            out.extend(inode_metadata_bytes(&n)?);
            if let Content::Symlink(target) = &n.content {
                out.extend((target.len() as u32).to_le_bytes());
                out.extend(target);
            } else if let Content::Device(device) = n.content {
                // Tags 6/7 extend v3 with a fixed-width guest device number;
                // no host path or live driver state is persisted.
                out.extend(4u32.to_le_bytes());
                out.extend((device.rdev() as u32).to_le_bytes());
            } else {
                out.extend(0u32.to_le_bytes());
            }
        }
        // Version 4 adds an inode-keyed attribute table after the v3 nodes.
        let mut attrs = BTreeMap::new();
        for n in self.paths.values() {
            if n.header().is_some() {
                continue;
            }
            let n = n.borrow();
            if !n.xattrs.is_empty() {
                attrs.insert(n.inode, n.xattrs.clone());
            }
        }
        out.extend((attrs.len() as u32).to_le_bytes());
        for (ino, entries) in attrs {
            out.extend(ino.to_le_bytes());
            out.extend((entries.len() as u32).to_le_bytes());
            for (name, value) in entries {
                out.extend((name.len() as u32).to_le_bytes());
                out.extend((value.len() as u32).to_le_bytes());
                out.extend(name);
                out.extend(value);
            }
        }
        for (path, n) in &self.paths {
            out.extend((path.len() as u32).to_le_bytes());
            out.extend(n.number().to_le_bytes());
            out.extend(path);
        }
        out.extend(checksum(&out).to_le_bytes());
        let mut pending = self.paths.journal()?;
        disk.commit_image(&mut commit, out)?;
        pending.clear();
        Ok(())
    }
}
impl deferred_inode::Header {
    fn disk_metadata(self) -> [u8; 64] {
        encode_metadata(self.mode, self.uid, self.gid, 1, self.times)
    }
}
fn inode_metadata_bytes(n: &Node) -> Result<[u8; 64]> {
    let metadata = n.file_metadata();
    let kind = match n.content {
        Content::MessageQueue(_) | Content::Fuse => return Err(Errno(95)),
        Content::Directory => 0,
        Content::File(_) => 1,
        Content::Null => 2,
        Content::Terminal => 3,
        Content::Symlink(_) => 4,
        Content::Fifo(_) => 5,
        Content::Socket(_) => 8,
        Content::Device(_) if n.mode & 0o170000 == 0o60000 => 7,
        Content::Device(_) => 6,
    };
    Ok(encode_metadata(
        metadata.mode,
        n.uid,
        metadata.gid,
        kind,
        metadata.times,
    ))
}
fn encode_metadata(mode: u32, uid: u32, gid: u32, kind: u8, times: [Timestamp; 3]) -> [u8; 64] {
    let mut bytes = [0; 64];
    bytes[..4].copy_from_slice(&mode.to_le_bytes());
    bytes[4..8].copy_from_slice(&uid.to_le_bytes());
    bytes[8..12].copy_from_slice(&gid.to_le_bytes());
    bytes[12] = kind;
    for (i, time) in times.into_iter().enumerate() {
        let at = 16 + i * 16;
        bytes[at..at + 8].copy_from_slice(&time.seconds.to_le_bytes());
        bytes[at + 8..at + 12].copy_from_slice(&time.nanos.to_le_bytes());
    }
    bytes
}
struct Decoder<'a> {
    data: &'a [u8],
    at: usize,
}
impl<'a> Decoder<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self
            .at
            .checked_add(n)
            .filter(|&end| end <= self.data.len())
            .ok_or(Errno(22))?;
        let out = &self.data[self.at..end];
        self.at = end;
        Ok(out)
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(
            self.take(4)?.try_into().map_err(|_| Errno(22))?,
        ))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(
            self.take(8)?.try_into().map_err(|_| Errno(22))?,
        ))
    }
}
fn decode(disk: &Arc<DiskStore>, data: &[u8]) -> Result<Filesystem> {
    if data.len() < 48 {
        return Err(Errno(22));
    }
    let (data, hash) = data.split_at(data.len() - 8);
    if checksum(data).to_le_bytes() != hash {
        return Err(Errno(22));
    }
    let mut d = Decoder { data, at: 0 };
    if d.take(8)? != b"TRAMESFS" {
        return Err(Errno(22));
    }
    let version = d.u32()?;
    if !matches!(version, 3..=5) {
        return Err(Errno(22));
    }
    let limits = StorageLimits {
        file_bytes: d.u64()?,
        nodes: d.u32()? as usize,
    };
    limits.validate()?;
    let next_inode = d.u64()?;
    let count = d.u32()? as usize;
    let path_count = d.u32()? as usize;
    if version == 5 {
        let _sequence = d.u64()?;
    }
    if count == 0 || count > limits.nodes || path_count > limits.nodes {
        return Err(Errno(22));
    }
    let mut nodes = BTreeMap::new();
    let mut used = 0u64;
    let window = disk.io.info_window();
    type Fields = (u64, u32, u32, u32, [Timestamp; 3]);
    let mut pending = Vec::<Fields>::new();
    // Inode::new registers file data, caches the file type and publishes
    // metadata. Construct it only once, with the final content in place.
    enum Restored {
        File(Arc<DiskBacking>),
        Other(Content),
    }
    let mut insert = |(inode, mode, uid, gid, times): Fields, content: Restored| -> Result<()> {
        let n = match content {
            Restored::File(backing) => {
                let length = backing.length.load(Ordering::Relaxed);
                used = used
                    .checked_add(length)
                    .filter(|&v| v <= limits.file_bytes)
                    .ok_or(Errno(28))?;
                backing.account().expect("disk owner").publish(length);
                Inode::deferred(
                    deferred_inode::Header {
                        device: 0xfd01,
                        inode,
                        mode,
                        uid,
                        gid,
                        times,
                        links: 0,
                    },
                    deferred_inode::Provider::Disk(backing),
                )
            }
            Restored::Other(content) => Inode::new(Node {
                identity: 0,
                record_locks: Default::default(),
                whole_locks: Default::default(),
                notifications: inotify::Marks::default(),
                path_hint: Default::default(),
                device: 0xfd01,
                content,
                mode,
                uid,
                gid,
                volatile: false,
                inode,
                links: 0,
                times,
                xattrs: BTreeMap::new(),
                seals: None,
            }),
        };
        if nodes.insert(inode, Arc::new(n)).is_some() {
            return Err(Errno(22));
        }
        Ok(())
    };
    let flush = |pending: &mut Vec<Fields>,
                 insert: &mut dyn FnMut(Fields, Restored) -> Result<()>|
     -> Result<()> {
        let mut records = pending.iter();
        disk.io
            .data_info(&mut pending.iter().map(|r| r.0), &mut |ino, info| {
                let fields = records.next().filter(|r| r.0 == ino).ok_or(Errno(5))?;
                insert(*fields, Restored::File(disk.load(ino, info)?))
            })?;
        if records.next().is_some() {
            return Err(Errno(5));
        }
        pending.clear();
        Ok(())
    };
    for _ in 0..count {
        let ino = d.u64()?;
        let mode = d.u32()?;
        let (uid, gid) = (d.u32()?, d.u32()?);
        let kind = d.take(4)?;
        if ino == 0 || ino >= next_inode || kind[1..] != [0, 0, 0] {
            return Err(Errno(22));
        }
        let mut times = [Timestamp::default(); 3];
        for t in &mut times {
            t.seconds = d.u64()? as i64;
            t.nanos = d.u32()?;
            if t.nanos >= 1_000_000_000 || d.u32()? != 0 {
                return Err(Errno(22));
            }
        }
        let size = d.u32()? as usize;
        if size >= MAX_PATH {
            return Err(Errno(22));
        }
        let target = d.take(size)?.to_vec();
        match kind[0] {
            4 if target.is_empty() || target.contains(&0) => return Err(Errno(22)),
            6 | 7 if target.len() != 4 => return Err(Errno(22)),
            4 | 6 | 7 => {}
            _ if !target.is_empty() => return Err(Errno(22)),
            _ => {}
        }
        let (content, type_) = match kind[0] {
            0 => (Content::Directory, 0o40000),
            1 if mode & !0o7777 == 0o100000 => {
                if window > 1 {
                    pending.try_reserve(1).map_err(|_| Errno(12))?;
                    pending.push((ino, mode, uid, gid, times));
                    if pending.len() == window {
                        flush(&mut pending, &mut insert)?;
                    }
                    continue;
                }
                insert(
                    (ino, mode, uid, gid, times),
                    Restored::File(disk.load(ino, disk.io.info(Key::Data(ino))?)?),
                )?;
                continue;
            }
            2 => (Content::Null, 0o20000),
            3 => (Content::Terminal, 0o20000),
            4 => (Content::Symlink(target), 0o120000),
            5 => (Content::Fifo(Pipe::new(ino)), 0o10000),
            8 => (Content::Socket(ipc::PathBinding::default()), 0o140000),
            6 | 7 => (
                pseudo::Device::node(
                    u32::from_le_bytes(target.try_into().map_err(|_| Errno(22))?),
                    kind[0] == 7,
                ),
                if kind[0] == 7 { 0o60000 } else { 0o20000 },
            ),
            _ => return Err(Errno(22)),
        };
        if mode & !0o7777 != type_ {
            return Err(Errno(22));
        }
        insert((ino, mode, uid, gid, times), Restored::Other(content))?;
    }
    if !pending.is_empty() {
        flush(&mut pending, &mut insert)?;
    }
    if version >= 4 {
        let count = d.u32()? as usize;
        if count > nodes.len() {
            return Err(Errno(22));
        }
        let mut seen = alloc::collections::BTreeSet::new();
        let mut total = 0;
        for _ in 0..count {
            let ino = d.u64()?;
            if !seen.insert(ino) {
                return Err(Errno(22));
            }
            let node = nodes.get(&ino).ok_or(Errno(22))?;
            let mut n = node.borrow_mut();
            let entries = d.u32()?;
            if entries == 0 || entries > 128 {
                return Err(Errno(22));
            }
            for _ in 0..entries {
                let len = d.u32()? as usize;
                let size = d.u32()? as usize;
                if len > 255 || size > 65536 {
                    return Err(Errno(22));
                }
                let name = d.take(len)?.to_vec();
                let value = d.take(size)?.to_vec();
                let trusted = super::xattr::trusted_attribute(&name);
                if !trusted
                    && !matches!(n.content, Content::File(_) | Content::Directory)
                    && (!super::acl::name(&name) || matches!(n.content, Content::Symlink(_)))
                {
                    return Err(Errno(22));
                }
                if super::acl::name(&name) {
                    super::acl::validate(&value)?;
                    if value.len() == 4
                        || name == super::acl::DEFAULT && !matches!(n.content, Content::Directory)
                    {
                        return Err(Errno(22));
                    }
                }
                if !(name.starts_with(b"user.") || trusted || super::acl::name(&name))
                    || name.len() <= 5
                    || name.contains(&0)
                    || n.xattrs.insert(name, value).is_some()
                {
                    return Err(Errno(22));
                }
            }
            let size = super::xattr::xattr_size(&n.xattrs);
            total += size;
            if size > 65536 || total > super::xattr::XATTR_BUDGET {
                return Err(Errno(22));
            }
        }
    }
    let mut paths = BTreeMap::new();
    for _ in 0..path_count {
        let len = d.u32()? as usize;
        let ino = d.u64()?;
        if len == 0 || len >= MAX_PATH {
            return Err(Errno(22));
        }
        let path = d.take(len)?.to_vec();
        if path[0] != b'/'
            || path.contains(&0)
            || (path != b"/"
                && path[1..]
                    .split(|&b| b == b'/')
                    .any(|p| p.is_empty() || p == b"." || p == b".." || p.len() > 255))
        {
            return Err(Errno(22));
        }
        let n = nodes.get(&ino).ok_or(Errno(22))?.clone();
        n.add_restored_link();
        if paths.insert(path, n).is_some() {
            return Err(Errno(22));
        }
    }
    if d.at != data.len()
        || !paths
            .get(b"/".as_slice())
            .is_some_and(|n| matches!(n.borrow().content, Content::Directory))
    {
        return Err(Errno(22));
    }
    for (path, n) in &paths {
        if n.directory_entry() && n.borrow().links != 1 {
            return Err(Errno(22));
        }
        if path != b"/" {
            let end = path
                .iter()
                .rposition(|&b| b == b'/')
                .ok_or(Errno(22))?
                .max(1);
            if !paths
                .get(&path[..end])
                .is_some_and(|n| matches!(n.borrow().content, Content::Directory))
            {
                return Err(Errno(22));
            }
        }
    }
    if nodes.values().any(|n| {
        n.header()
            .map_or_else(|| n.borrow().links == 0, |h| h.links == 0)
    }) {
        return Err(Errno(22));
    }
    disk.recover(&nodes)?;
    for (path, node) in &paths {
        if path == b"/" {
            continue;
        }
        let at = path
            .iter()
            .rposition(|&b| b == b'/')
            .expect("absolute path");
        if let Some(parent) = paths.get(&path[..at.max(1)]) {
            inotify::restore_link(node, parent, &path[at + 1..]);
        }
    }
    Ok(Filesystem {
        shared_budget: trames_shared::SharedBudget::default(),
        paths: paths.into(),
        live_inodes: Arc::new(()),
        inodes: nodes.values().map(Arc::downgrade).collect(),
        next_inode,
        limits,
        disk: Some(disk.clone()),
        volume: None,
    })
}
pub(super) fn checksum(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ b as u64).wrapping_mul(0x100_0000_01b3)
    })
}

impl Vfs {
    /// Explicit application installer: replace every alias of this executable in
    /// one namespace commit. Existing open descriptions retain the previous inode.
    pub fn install_executable(&mut self, path: &[u8], mut bytes: &[u8]) -> Result<()> {
        let canonical = match self.resolve(AT_FDCWD, path) {
            Ok(p) => p,
            Err(Errno(2)) => return self.import_reader(path, &mut bytes, true).map(|_| ()),
            Err(e) => return Err(e),
        };
        let old = match self.node(&canonical) {
            Ok(n) => n,
            Err(Errno(2)) => return self.import_reader(path, &mut bytes, true).map(|_| ()),
            Err(e) => return Err(e),
        };
        if !matches!(old.borrow().content, Content::File(_)) {
            return Err(Errno(21));
        }
        let identical = old.logical_size().load(Ordering::Relaxed) == bytes.len() as u64
            && crate::host_files::read_sync(old.clone())? == bytes;
        if identical {
            if old.borrow().file_metadata().mode != 0o100755 {
                self.chmod_at(AT_FDCWD, &canonical, 0o755)?;
            }
            return Ok(());
        }
        self.check_growth(0, bytes.len() as u64)?;
        let (FileData::Plain(data), _) = self.stage_import(&mut bytes)? else {
            return Err(Errno(5));
        };
        let mut wait = host_sync::Wait::default();
        loop {
            let mut fs = self.fs.borrow_mut();
            if fs
                .paths
                .get(&canonical.key)
                .is_none_or(|node| !Arc::ptr_eq(node, &old))
            {
                return Err(Errno(116));
            }
            let previous_next = fs.next_inode;
            fs.admit_inode()?;
            let previous_inodes = fs.inodes.len();
            let inode = FileData::Plain(data.clone())
                .inode()
                .unwrap_or(fs.next_inode);
            if inode == fs.next_inode {
                fs.next_inode = fs.next_inode.checked_add(1).ok_or(Errno(28))?;
            }
            let links = old.borrow().links;
            let new = Arc::new(Inode::new(Node {
                identity: 0,
                record_locks: trames_shared::Published::new(),
                whole_locks: trames_shared::Published::new(),
                notifications: inotify::Marks::default(),
                path_hint: Default::default(),
                device: 0xfd01,
                content: Content::File(FileData::Plain(data.clone())),
                mode: 0o100755,
                uid: old.borrow().uid,
                gid: old.borrow().gid,
                volatile: false,
                inode,
                links,
                times: [Timestamp::now(); 3],
                xattrs: BTreeMap::new(),
                seals: None,
            }));
            for n in fs.paths.values_mut() {
                if Arc::ptr_eq(n, &old) {
                    *n = new.clone();
                }
            }
            old.borrow_mut().links = 0;
            let scope = resource_io::Scope::enter();
            let result = fs.track_inode(&new).and_then(|_| fs.checkpoint());
            let pending = scope.finish();
            if let Err(e) = result {
                for n in fs.paths.values_mut() {
                    if Arc::ptr_eq(n, &new) {
                        *n = old.clone();
                    }
                }
                fs.next_inode = previous_next;
                fs.rollback_inodes(previous_inodes);
                old.borrow_mut().links = links;
                drop(fs);
                if let Some(pending) = pending {
                    wait.page(&pending.wait)?;
                    continue;
                }
                return Err(e);
            }
            if let Content::File(data) = &mut new.borrow_mut().content {
                data.orphan(false);
            }
            if let Content::File(data) = &mut old.borrow_mut().content {
                data.orphan(true);
            }
            return Ok(());
        }
    }
    /// Populate a private, unpublished staging store before creating a runtime.
    /// The caller must discard the whole store on error. This is not a live
    /// transaction: only the final namespace is published, and no guest may run
    /// or share this VFS until the call returns. File data still uses normal
    /// ownership, capacity and sync rules. The final sync commits every object
    /// before its manifest; unwinding always restores normal checkpoints.
    pub fn populate_staged<T, E: From<Errno>>(
        &mut self,
        populate: impl FnOnce(&mut Self) -> core::result::Result<T, E>,
    ) -> core::result::Result<T, E> {
        let disk = self.fs.borrow().disk.clone().ok_or(Errno(22))?;
        if disk.initializing.swap(true, Ordering::Relaxed) {
            return Err(Errno(16).into());
        }
        struct Reset(Arc<DiskStore>);
        impl Drop for Reset {
            fn drop(&mut self) {
                self.0.initializing.store(false, Ordering::Relaxed);
            }
        }
        let reset = Reset(disk);
        let result = populate(self);
        drop(reset);
        match result {
            Ok(value) => {
                self.sync()?;
                Ok(value)
            }
            Err(error) => Err(error),
        }
    }
    /// Attach a deployment-owned private volume. All providers run the same
    /// manifest, write-ahead log, quota and recovery transactions.
    pub fn open_store(provider: Box<dyn StoreIo>, options: DiskOptions) -> Result<Self> {
        Self::restore_disk(DiskStore::from_provider(provider), options)
    }
    fn restore_disk(mut disk: Arc<DiskStore>, options: DiskOptions) -> Result<Self> {
        let mut v = Vfs::default();
        Arc::get_mut(&mut disk).expect("unpublished store").used = v.fs.quota.used.clone();
        let mut restored = None;
        if let Some(mut bytes) = disk.io.metadata(Key::Manifest)? {
            wal::recover(&disk, &mut bytes)?;
            v.fs = FsHandle::new(decode(&disk, &bytes)?);
            // Both the journal image and live filesystem have validated these
            // same bytes. Mount setup only adds pseudo mounts. Keep the exact
            // recovered v5 image unless limits may change the namespace log.
            if options.limits.is_none() && bytes[8..12] == 5u32.to_le_bytes() {
                restored = Some(bytes);
            }
        } else {
            disk.recover(&BTreeMap::new())?;
            let mut fs = v.fs.borrow_mut();
            fs.disk = Some(disk);
            fs.limits = StorageLimits::disk();
            fs.quota.configure(fs.limits.file_bytes, fs.volume);
        }
        let root = v.node(b"/")?;
        v.context.paths.edit(fs_context::Update::Cwd, |paths| {
            paths.cwd_node = Some(root.clone())
        });
        v.initialize_mounts()?;
        if let Some(limits) = options.limits {
            v.set_storage_limits(limits)?;
        }
        if let Some(space) = options.volume_space {
            v.set_volume_space(space)?;
        }
        if let Some(bytes) = restored {
            let fs = v.fs.borrow();
            let disk = fs.disk.as_ref().expect("restored store");
            let mut state = disk.checkpoint.acquire()?;
            let mut pending = fs.paths.journal()?;
            disk.commit_current(&mut state, bytes)?;
            pending.clear();
        } else {
            v.fs.borrow().checkpoint_full()?;
        }
        v.fs.borrow()
            .disk
            .as_ref()
            .expect("disk")
            .sync_directory()?;
        Ok(v)
    }
    pub fn set_storage_limits(&mut self, limits: StorageLimits) -> Result<()> {
        if self.fs.borrow().disk.is_some() {
            limits.validate()?;
        } else {
            limits.validate_memory()?;
        }
        if self.allocated_bytes() > limits.file_bytes || self.capacity().nodes_used > limits.nodes {
            return Err(Errno(28));
        }
        let mut fs = self.fs.borrow_mut();
        let old = fs.limits;
        fs.limits = limits;
        if let Err(e) = fs.checkpoint() {
            fs.limits = old;
            return Err(e);
        }
        fs.quota.configure(fs.limits.file_bytes, fs.volume);
        Ok(())
    }
    pub fn set_volume_space(&mut self, space: VolumeSpace) -> Result<()> {
        if space.total_bytes == 0 || space.available_bytes > space.total_bytes {
            return Err(Errno(22));
        }
        let used = self.allocated_bytes();
        if used > space.total_bytes {
            return Err(Errno(28));
        }
        let mut fs = self.fs.borrow_mut();
        fs.volume = Some((space, used));
        fs.quota.configure(fs.limits.file_bytes, fs.volume);
        Ok(())
    }
    pub fn capacity(&self) -> StorageCapacity {
        Self::capacity_for(&self.fs)
    }
    pub(super) fn capacity_for(filesystem: &FsHandle) -> StorageCapacity {
        let (mut capacity, disk) = {
            let fs = filesystem.borrow();
            (Self::filesystem_capacity(&fs), fs.disk.clone())
        };
        // Query outside the namespace borrow. An explicit deployment
        // snapshot retains its original accounting rules.
        if capacity.volume_total_bytes.is_none() {
            if let Some(space) = disk.and_then(|d| d.io.space()) {
                capacity.volume_total_bytes = Some(space.total_bytes);
                capacity.budget_bytes = capacity.budget_bytes.min(space.total_bytes);
                capacity.available_bytes = capacity.available_bytes.min(space.available_bytes);
            }
        }
        capacity
    }
    pub(super) fn filesystem_used_bytes(
        fs: &FsBorrow<'_, impl core::ops::Deref<Target = Filesystem>>,
    ) -> u64 {
        fs.quota.used.load(Ordering::Relaxed)
    }
    pub(super) fn filesystem_bytes(
        fs: &FsBorrow<'_, impl core::ops::Deref<Target = Filesystem>>,
    ) -> (u64, u64, u64) {
        if let Some(overlay) = &fs.overlay {
            return overlay.capacity_bytes();
        }
        let used = Self::filesystem_used_bytes(fs);
        let mut budget = fs.limits.file_bytes;
        let mut available = budget.saturating_sub(used);
        if let Some((volume, at_used)) = fs.volume {
            budget = budget.min(volume.total_bytes);
            let host_free = if used >= at_used {
                volume.available_bytes.saturating_sub(used - at_used)
            } else {
                volume
                    .available_bytes
                    .saturating_add(at_used - used)
                    .min(volume.total_bytes)
            };
            available = budget.saturating_sub(used).min(host_free);
        }
        (used, budget, available)
    }
    pub(super) fn filesystem_capacity(
        fs: &FsBorrow<'_, impl core::ops::Deref<Target = Filesystem>>,
    ) -> StorageCapacity {
        if let Some(overlay) = &fs.overlay {
            return overlay.capacity();
        }
        let (used, budget, available) = Self::filesystem_bytes(fs);
        StorageCapacity {
            budget_bytes: budget,
            used_bytes: used,
            available_bytes: available,
            volume_total_bytes: fs.volume.map(|(v, _)| v.total_bytes),
            node_limit: fs.limits.nodes,
            nodes_used: fs.live_count().max(fs.paths.len()),
            persistent: fs.disk.is_some(),
        }
    }
    pub(super) fn check_growth(&self, old: u64, new: u64) -> Result<()> {
        if new > i64::MAX as u64 {
            return Err(Errno(27));
        }
        if new.saturating_sub(old) > Self::filesystem_bytes(&self.fs.borrow()).2 {
            return Err(Errno(28));
        }
        Ok(())
    }
    pub(super) fn ram_file(quota: &Arc<file_accounting::FileQuota>) -> Result<FileData> {
        if quota.tmpfs {
            Ok(FileData::Plain(file_data::PlainFile::new(
                file_data::Bytes::Tmpfs(Box::new(tmpfs::SparseFile::new(quota)?), None),
            )))
        } else {
            Ok(FileData::memory(Vec::new()))
        }
    }
    pub(super) fn filesystem_empty_data(
        fs: &mut FsBorrow<'_, impl core::ops::DerefMut<Target = Filesystem>>,
        creation: &mut Creation,
    ) -> Result<FileData> {
        if let Some(overlay) = &fs.overlay {
            return overlay.empty_data(creation);
        }
        let data = if let Some(d) = fs.disk.clone() {
            creation.create(&d, fs.next_inode, Some(&mut fs.next_inode))?
        } else {
            Self::ram_file(fs.quota)?
        };
        data.bind_quota(fs.quota)?;
        Ok(data)
    }
    pub fn checkpoint(&self) -> Result<()> {
        if self.query.is_none() {
            let mut filesystems = Vec::new();
            let mut seen = alloc::collections::BTreeSet::new();
            for mount in self
                .mount_registry
                .resources()
                .iter()
                .filter_map(alloc::sync::Weak::upgrade)
            {
                if seen.insert(mount.fs.identity()) && mount.fs.borrow().overlay.is_some() {
                    filesystems.push(mount.fs.clone());
                }
            }
            if !filesystems
                .iter()
                .any(|filesystem| filesystem.same_data(&self.fs))
            {
                filesystems.push(self.fs.clone());
            }
            let mut wait = host_sync::Wait::default();
            for filesystem in filesystems {
                wait.operation(|| filesystem.borrow().checkpoint_flush())?;
            }
            return Ok(());
        }
        let mut seen = alloc::collections::BTreeSet::new();
        for mount in self
            .mount_registry
            .resources()
            .iter()
            .filter_map(alloc::sync::Weak::upgrade)
        {
            if seen.insert(mount.fs.identity()) && mount.fs.borrow().overlay.is_some() {
                mount.fs.borrow().checkpoint_flush()?;
            }
        }
        self.fs.borrow().checkpoint_flush()
    }
    /// Flush every live file, then the namespace and its directory entry.
    pub fn sync(&self) -> Result<()> {
        if self.query.is_none() {
            self.host_file_work(FileWork::sync_all(self.path_queries()))?;
            return Ok(());
        }
        let mut filesystems = BTreeMap::new();
        filesystems.insert(self.fs.identity(), self.fs.clone());
        for mount in self
            .mount_registry
            .resources()
            .iter()
            .filter_map(alloc::sync::Weak::upgrade)
        {
            filesystems
                .entry(mount.fs.identity())
                .or_insert_with(|| mount.fs.clone());
        }
        for filesystem in filesystems.into_values() {
            Self::sync_filesystem(&filesystem)?;
        }
        Ok(())
    }
    fn sync_filesystem(filesystem: &FsHandle) -> Result<()> {
        FilesystemSync::new(filesystem.clone()).run()
    }
    pub(super) fn sync_targets(&self, all: bool) -> Vec<FilesystemSync> {
        let mut filesystems = BTreeMap::new();
        filesystems.insert(self.fs.identity(), self.fs.clone());
        if all {
            for mount in self
                .mount_registry
                .resources()
                .iter()
                .filter_map(alloc::sync::Weak::upgrade)
            {
                filesystems
                    .entry(mount.fs.identity())
                    .or_insert_with(|| mount.fs.clone());
            }
        }
        filesystems.into_values().map(FilesystemSync::new).collect()
    }
    pub fn sync_file_range(&self, fd: u32, offset: u64, length: u64, flags: u32) -> Result<()> {
        if self.query.is_none() {
            let file = self.shared_files().lookup(fd).ok_or(Errno(9))??;
            self.host_file_work(FileWork::from_vfs(
                self,
                file.filesystem_target(),
                FileCommand::SyncRange {
                    offset,
                    length,
                    flags,
                },
            ))?;
            return Ok(());
        }
        self.file_access()
            .sync_range(&self.descriptor(fd)?.open, offset, length, flags)
    }
}
impl DataAccess<'_> {
    pub(super) fn sync_range(
        &self,
        file: &OpenHandle,
        offset: u64,
        length: u64,
        flags: u32,
    ) -> Result<()> {
        let open = file.borrow();
        if open.flags.get() & O_PATH != 0 {
            return Err(Errno(9));
        }
        trames_kernel_files::io::sync_range(offset, length, flags)?;
        if !matches!(
            self.cache_file_type(&open, false)?,
            0o100000 | 0o040000 | 0o120000 | 0o060000
        ) {
            return Err(Errno(29));
        }
        if flags == 0 {
            return Ok(());
        }
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        if let Some(host) = &open.host_file {
            if let Some(node) = &open.node {
                if let Content::File(FileData::Mapped(data)) = &node.borrow().content {
                    data.flush_requested_range(offset, length, flags)?;
                }
            }
            return sync_backing_range(&host.file, offset, length, flags);
        }
        if let Some(node) = &open.node {
            if let Content::File(data) = &node.borrow().content {
                return data.sync_range(offset, length, flags);
            }
        }
        Ok(())
    }
}
impl Vfs {
    pub fn sync_filesystem_fd(&self, fd: u32) -> Result<()> {
        if self.query.is_none() {
            let file = self.shared_files().lookup(fd).ok_or(Errno(9))??;
            self.host_file_work(FileWork::from_vfs(
                self,
                file.filesystem_target(),
                FileCommand::SyncFilesystem,
            ))?;
            return Ok(());
        }
        let descriptor = self.descriptor(fd)?;
        let open = descriptor.open.borrow();
        if open.flags.get() & O_PATH != 0 {
            return Err(Errno(9));
        }
        let filesystem = open.mount.as_ref().map_or(&self.fs, |m| &m.fs).clone();
        drop(open);
        Self::sync_filesystem(&filesystem)
    }
    pub fn sync_fd(&self, fd: u32, data_only: bool) -> Result<()> {
        if self.query.is_none() {
            let file = self.shared_files().lookup(fd).ok_or(Errno(9))??;
            self.host_file_work(FileWork::from_vfs(
                self,
                file.filesystem_target(),
                FileCommand::Sync { data_only },
            ))?;
            return Ok(());
        }
        self.sync_description(&self.descriptor(fd)?.open, data_only)
    }
    pub(super) fn host_file_work(&self, work: FileWork) -> Result<FileValue> {
        host_sync::Wait::default().file_data(self, work.run())
    }
    pub(super) fn sync_description(&self, file: &OpenHandle, data_only: bool) -> Result<()> {
        self.file_access().sync_description(file, data_only)
    }
}
impl DataAccess<'_> {
    pub(super) fn sync_description(&self, file: &OpenHandle, data_only: bool) -> Result<()> {
        let o = file.borrow();
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        if let Some(file) = &o.host_file {
            if let Some(node) = &o.node {
                if let Content::File(FileData::Mapped(data)) = &node.borrow().content {
                    data.flush_range(0, u64::MAX)?;
                }
            }
            return file.sync(data_only);
        }
        let node = o.node.as_ref().ok_or(Errno(22))?.clone();
        let n = node.borrow();
        if let Content::File(data) = &n.content {
            data.sync(data_only)?;
        } else if !matches!(n.content, Content::Directory) {
            return Err(Errno(22));
        }
        let linked = n.links != 0;
        let regular = matches!(n.content, Content::File(_));
        let filesystem = o.mount.as_ref().map_or(self.fs, |mount| &mount.fs).clone();
        drop(n);
        drop(o);
        if linked {
            // fsync observes this inode's filesystem, including a retained
            // detached mount. Anonymous/unlinked files have no namespace entry
            // to commit; their data sync above is still required.
            let fs = filesystem.borrow();
            fs.sync_file_metadata(data_only && regular, regular.then_some(&node))?;
        }
        Ok(())
    }
}
impl Vfs {
    /// Startup imports into /dev/shm belong to the session tmpfs. Keep raw
    /// archive imports on private storage, including directories hidden at boot.
    pub fn import_session_reader(
        &mut self,
        path: &[u8],
        reader: &mut impl Read,
        executable: bool,
    ) -> Result<u64> {
        if path.len() >= MAX_PATH || !path.starts_with(b"/") {
            return Err(Errno(22));
        }
        let mut parts = path.split(|&b| b == b'/').filter(|part| !part.is_empty());
        if parts.next() == Some(b"dev".as_slice())
            && parts.next() == Some(b"shm".as_slice())
            && parts.clone().next().is_some()
        {
            let shm = self.resolve_final(AT_FDCWD, b"/dev/shm", false)?;
            if let Some(mount) = &shm.mount {
                if mount.kind == mounts::Kind::Tmpfs && shm.key == b"/" {
                    shm.writable()?;
                    if path.ends_with(b"/") {
                        return Err(Errno(22));
                    }
                    let mut relative = Vec::new();
                    for part in parts {
                        relative.push(b'/');
                        relative.extend_from_slice(part);
                    }
                    let work = self
                        .host_import(&relative, reader, false, executable)
                        .on_mount(mount.clone());
                    return Self::finish_import(work);
                }
            }
        }
        self.import_reader(path, reader, executable)
    }
    /// Copy a platform-authorized stream into private storage using bounded buffers.
    pub fn import_reader(
        &mut self,
        path: &[u8],
        reader: &mut impl Read,
        executable: bool,
    ) -> Result<u64> {
        self.import_reader_sync(path, reader, false, executable, None)
    }
    pub(super) fn import_reader_sync(
        &self,
        path: &[u8],
        reader: &mut impl Read,
        replace: bool,
        executable: bool,
        length: Option<u64>,
    ) -> Result<u64> {
        let mut work = self.host_import(path, reader, replace, executable);
        work.expect_length(length);
        Self::finish_import(work)
    }
    fn finish_import(mut work: HostImport<impl Read>) -> Result<u64> {
        let mut wait = host_sync::Wait::default();
        loop {
            if let Some(result) = work.run()? {
                return Ok(result.bytes);
            }
            wait.page(work.wait().expect("retained import wait"))?;
        }
    }
    /// An unpublished object owns its quota and cleanup through cancellation.
    pub(super) fn stage_import(&self, reader: &mut impl Read) -> Result<(FileData, u64)> {
        let mut stage = crate::import_work::StagedImport::new(reader);
        let mut wait = host_sync::Wait::default();
        while !stage.run(&self.fs, &|| false)? {
            wait.page(stage.wait().expect("original import staging wait"))?;
        }
        Ok((stage.file(), stage.bytes()))
    }

    /// Explicit host import replacement. Stage a complete inode before one
    /// namespace rename; cancellation/short reads never truncate the old file.
    pub fn import_reader_replace(&mut self, path: &[u8], reader: &mut impl Read) -> Result<u64> {
        self.import_reader_sync(path, reader, true, false, None)
    }
    /// Export through an authorized platform writer; no guest-to-host path mapping.
    pub fn export_writer(&self, path: &[u8], writer: &mut impl Write) -> Result<u64> {
        let mut work = self.host_export(path)?.into_work(writer);
        let mut wait = host_sync::Wait::default();
        loop {
            let admission = wait.layout(&work.layout())?;
            let result = work.run(&admission, || false);
            drop(admission);
            if let Some(bytes) = result? {
                return Ok(bytes);
            }
            wait.page(work.wait().expect("retained export wait"))?;
        }
    }
    pub fn storage_stat(&self) -> [u8; 120] {
        self.capacity()
            .statfs()
            .encode(trames_kernel_files::statfs::TRAMES, 0, 0)
    }
}

impl StorageCapacity {
    pub(super) fn statfs(&self) -> trames_kernel_files::statfs::Capacity {
        trames_kernel_files::statfs::Capacity {
            bytes: self.budget_bytes,
            available: self.available_bytes,
            nodes: self.node_limit as u64,
            free_nodes: self.node_limit.saturating_sub(self.nodes_used) as u64,
        }
    }
}

/// The files accepted by one filesystem sync. Native work keeps this snapshot,
/// so a later open does not join its byte locks or durability transaction.
pub(super) struct FilesystemSync {
    filesystem: FsHandle,
    nodes: Vec<NodeRef>,
    active: bool,
    index: usize,
    current: Option<mapped::DataSync>,
    checkpointed: bool,
    done: bool,
}
impl FilesystemSync {
    pub(super) fn new(filesystem: FsHandle) -> Self {
        let nodes = filesystem
            .borrow()
            .inodes
            .iter()
            .filter_map(alloc::sync::Weak::upgrade)
            .filter(|node| node.live.get().is_some_and(|live| live.regular_file))
            .collect();
        Self {
            filesystem,
            nodes,
            active: false,
            index: 0,
            current: None,
            checkpointed: false,
            done: false,
        }
    }
    pub(super) fn queued(mut self) -> Self {
        for node in &self.nodes {
            node.active_file_work.fetch_add(1, Ordering::Relaxed);
        }
        self.active = true;
        self
    }
    pub(super) fn run(&mut self) -> Result<()> {
        if self.done {
            return Ok(());
        }
        let _writeback = trames_shared::FileTransactionScope::writeback();
        while let Some(node) = self.nodes.get(self.index) {
            if self.current.is_none() {
                if let Content::File(data) = &node.borrow().content {
                    self.current = Some(mapped::DataSync::capture_operation(
                        data,
                        mapped::SyncOperation::Dirty,
                        true,
                    )?);
                }
            }
            if let Some(current) = &mut self.current {
                let result = {
                    let _node = node.borrow();
                    current.run()
                };
                current.notify();
                result?;
            }
            self.current = None;
            self.index += 1;
        }
        let fs = self.filesystem.borrow();
        if !self.checkpointed {
            if let Some(disk) = &fs.disk {
                disk.wal_records
                    .store(journal::CHECKPOINT_RECORDS, Ordering::Relaxed);
            }
            fs.checkpoint_full()?;
            self.checkpointed = true;
        }
        // A queued upper-directory flush resumes here without projecting the
        // accepted overlay tree again.
        if let Some(overlay) = self.filesystem.overlay_handle() {
            overlay.flush_namespace()?;
        }
        if let Some(disk) = &fs.disk {
            disk.sync_directory()?;
        }
        self.done = true;
        Ok(())
    }
}
impl Drop for FilesystemSync {
    fn drop(&mut self) {
        if self.active {
            for node in &self.nodes {
                node.active_file_work.fetch_sub(1, Ordering::Relaxed);
            }
        }
    }
}

#[cfg(test)]
pub(super) fn test_image(root: &Path) -> Vec<u8> {
    let mut bytes = fs::read(root.join("manifest")).unwrap();
    if let Ok(wal) =
        fs::read(root.join("manifest.wal")).or_else(|_| fs::read(root.join("manifest.wal.saved")))
    {
        if wal.starts_with(journal::MAGIC) {
            if let Ok(mut image) = journal::Image::decode(&bytes) {
                if journal::replay(&mut image, &wal).is_ok() {
                    bytes = image.encode().unwrap();
                }
            }
        } else {
            let mut next = bytes.clone();
            if wal::replay(&mut next, &wal).is_ok() {
                bytes = next;
            }
        }
    }
    bytes
}
#[cfg(test)]
pub(super) fn block_publication(root: &Path) -> io::Result<()> {
    let wal = root.join("manifest.wal");
    if wal.exists() {
        fs::rename(&wal, root.join("manifest.wal.saved"))?;
    }
    fs::create_dir(wal)
}
#[cfg(test)]
pub(super) fn unblock_publication(root: &Path) -> io::Result<()> {
    fs::remove_dir(root.join("manifest.wal"))?;
    let saved = root.join("manifest.wal.saved");
    if saved.exists() {
        fs::rename(saved, root.join("manifest.wal"))?;
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn test_record_bytes(root: &Path) -> u64 {
    let wal = fs::read(root.join("manifest.wal")).unwrap();
    let (mut at, mut last) = (0, 0);
    while at + 24 <= wal.len() {
        let logical = &wal[at..at + 8] == journal::MAGIC;
        let offset = if logical { 16 } else { 8 };
        let length = u64::from_le_bytes(wal[at + offset..at + offset + 8].try_into().unwrap())
            as usize
            + if logical { 32 } else { 24 };
        if at + length > wal.len() {
            break;
        }
        last = length;
        at += length;
    }
    last as u64
}

#[cfg(test)]
pub(super) fn force_checkpoint_for_test(v: &Vfs, root: &Path) {
    let set = |fs: &FsHandle| {
        if let Some(disk) = &fs.borrow().disk {
            if disk
                .root
                .as_ref()
                .is_some_and(|path| root.canonicalize().ok().as_ref() == Some(path))
            {
                disk.wal_records
                    .store(journal::CHECKPOINT_RECORDS, Ordering::Relaxed);
            }
        }
    };
    set(&v.fs);
    for mount in v
        .mount_registry
        .resources()
        .iter()
        .filter_map(alloc::sync::Weak::upgrade)
    {
        set(&mount.fs);
    }
}
