// SPDX-License-Identifier: GPL-3.0-or-later
//! Plain file bytes are shared independently of namespace and mapping owners.
use super::*;
use core::sync::atomic::AtomicBool;
#[cfg(any(target_os = "none", test))]
mod writeback;
#[cfg(not(any(target_os = "none", test)))]
use resource_io::Data;
use storage::{DiskObject, Timestamp};
use trames_shared::state::Slot;
#[cfg(any(target_os = "none", test))]
use writeback::Data;
#[cfg(any(target_os = "none", test))]
pub(crate) use writeback::{Barrier, Issued, Write as DeviceWrite};
mod position;
pub(crate) use position::{FilePosition, PositionGuard, Seek};
mod projection_caps;
pub(super) use projection_caps::{PreparedCaps, PublishedCaps};
#[cfg(test)]
#[path = "file_data_transaction_tests.rs"]
mod transaction_tests;

pub(super) enum Bytes {
    Memory(Vec<u8>, Option<file_caps::FileCaps>),
    Tmpfs(Box<tmpfs::SparseFile>, Option<file_caps::FileCaps>),
    Disk(DiskObject),
}
// Large in-memory files share RAM with executable pages, page tables and
// other inodes. Keep growth amortized without doubling a large file on
// append. Speculative capacity must never make an otherwise valid write fail.
fn reserve_memory(bytes: &mut Vec<u8>, end: usize) -> Result<()> {
    let capacity = bytes.capacity();
    if end <= capacity {
        return Ok(());
    }
    let required = end - bytes.len();
    let preferred = if capacity < trames_memory::PAGE_SIZE as usize {
        capacity.saturating_mul(2).max(8)
    } else {
        capacity.saturating_add(capacity / 4)
    };
    if preferred > end && bytes.try_reserve_exact(preferred - bytes.len()).is_ok() {
        return Ok(());
    }
    bytes.try_reserve_exact(required).map_err(|_| Errno(12))
}

pub(super) struct PlainFile {
    #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
    host: Option<Arc<hostfs::HostFile>>,
    bytes: Data<Bytes>,
    pub tmpfs: bool,
    local_length: AtomicU64,
    charge: trames_shared::Published<Arc<file_accounting::FileCharge>>,
    logical_size: Slot<Option<trames_shared::LogicalSize>>,
    backing: Option<Arc<storage::DiskBacking>>,
    cache: trames_shared::Published<Arc<file_cache::Cache>>,
    transaction: trames_shared::Published<Arc<trames_shared::FileTransaction>>,
    projection_caps: trames_shared::Published<projection_caps::Cache>,
    mapped: AtomicBool,
    meta: Slot<Option<FileMeta>>,
}
#[derive(Clone, Copy)]
pub(super) struct FileMeta {
    // Kept with the mode so a prepared write sees the current owning group
    // without acquiring the inode lock under the metadata lock.
    pub gid: u32,
    pub mode: u32,
    pub times: [Timestamp; 3],
}
/// Keeps the original data owner alive through a submitted disk read.
pub(super) struct ReadLease {
    _data: Arc<PlainFile>,
}
impl PlainFile {
    pub(super) fn cache_pages(&self) -> Option<usize> {
        self.cache.get().map(|c| c.resident_pages())
    }
    /// Cold conditional host replacement uses the existing byte lock through
    /// its namespace commit. Ordinary writes gain no additional gate/check.
    pub(super) fn with_reader<T>(
        &self,
        call: impl FnOnce(&mut dyn trames_shared::io::Read) -> Result<T>,
    ) -> Result<T> {
        let bytes = self.bytes.read()?;
        struct Reader<'a> {
            bytes: &'a Bytes,
            offset: u64,
        }
        impl trames_shared::io::Read for Reader<'_> {
            fn read(&mut self, out: &mut [u8]) -> trames_shared::io::Result<usize> {
                let data = self
                    .bytes
                    .read_at(self.offset, out.len(), None)
                    .map_err(|e| trames_shared::io::Error::from_raw_os_error(e.0 as i32))?;
                out[..data.len()].copy_from_slice(&data);
                self.offset += data.len() as u64;
                Ok(data.len())
            }
        }
        let mut reader = Reader {
            bytes: &bytes,
            offset: 0,
        };
        call(&mut reader)
    }
    pub(super) fn private_lease(&self, write: bool) -> Result<Option<storage::DiskLease>> {
        match &self.backing {
            Some(backing) => backing.private_lease(write),
            None => Ok(None),
        }
    }
    pub(super) fn bind_quota(&self, quota: &Arc<file_accounting::FileQuota>) -> Result<()> {
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        if self.host.is_some() {
            return Ok(());
        }
        if self.tmpfs {
            return Ok(());
        }
        if let Some(charge) = self.charge.get() {
            charge.bind(quota);
            return Ok(());
        }
        // The original data lock excludes another first publisher; no double
        // provisional charge or cached admission error can escape a failed bind.
        let _data = self.bytes.write()?;
        if self.private_disk() {
            self.register_storage();
            self.charge
                .get()
                .expect("registered disk charge")
                .bind(quota);
        } else if self.charge.get().is_none() {
            let charge = file_accounting::FileCharge::admit(
                quota,
                self.size_cell().load(Ordering::Relaxed),
            )?;
            let _ = self.charge.set(charge);
        }
        Ok(())
    }
    pub(super) fn register_storage(&self) {
        if self.charge.get().is_some() {
            return;
        }
        let Some(charge) = self.backing.as_ref().and_then(|backing| backing.account()) else {
            return;
        };
        // Inode installation can run during Drop. Publish the first charge
        // with length changes, before any writer can reserve growth on it.
        // A later registration must never reset an outstanding reservation.
        self.logical_size.with(|_| {
            if self.charge.get().is_none() {
                charge.publish(self.size_cell().load(Ordering::Relaxed));
                let _ = self.charge.set(charge.clone());
            }
        });
    }
    #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
    pub(super) fn append_host(&self, bytes: &[u8]) -> Option<Result<(usize, u64)>> {
        let host = self.host.as_ref()?;
        let _data = match self.bytes.write() {
            Ok(data) => data,
            Err(e) => return Some(Err(e)),
        };
        let result = host.append(bytes);
        if let Ok((_, end)) = result {
            self.publish_length(end);
        }
        Some(result)
    }
    #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
    pub(super) fn host_stat(&self) -> Option<Result<[u8; 128]>> {
        self.host.as_ref().map(|host| host.any_file()?.stat())
    }
    pub fn new(bytes: Bytes) -> Arc<Self> {
        let length = match &bytes {
            Bytes::Memory(data, _) => data.len() as u64,
            Bytes::Tmpfs(data, _) => data.length,
            Bytes::Disk(_) => 0,
        };
        let backing = match &bytes {
            Bytes::Disk(d) => Some(d.backing.clone()),
            _ => None,
        };
        Arc::new(Self {
            #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
            host: backing.as_ref().and_then(|b| b.host.clone()),
            tmpfs: matches!(bytes, Bytes::Tmpfs(_, _)),
            bytes: Data::new(bytes),
            local_length: AtomicU64::new(length),
            charge: trames_shared::Published::new(),
            logical_size: Slot::default(),
            backing,
            cache: Default::default(),
            transaction: Default::default(),
            projection_caps: Default::default(),
            mapped: AtomicBool::new(false),
            meta: Slot::default(),
        })
    }
    pub fn activate(&self, initial: FileMeta) {
        self.meta.with(|meta| {
            // A live mirror may survive an aborted cohort; never overwrite its
            // already-completed effects with stale coordinator fields.
            if meta.is_none() {
                *meta = Some(initial);
            }
        })
    }
    pub(super) fn begin_transaction(
        &self,
    ) -> core::result::Result<
        Option<trames_shared::FileTransactionLease>,
        Arc<dyn trames_shared::ResourceWait>,
    > {
        let _data = self.bytes.admit_write()?;
        self.transaction.get_or_publish(Arc::default).try_acquire()
    }
    fn check_transaction(&self) -> Result<()> {
        if let Some(transaction) = self.transaction.get() {
            transaction.check().map_err(storage::host_errno)?;
        }
        Ok(())
    }
    pub fn metadata(&self) -> Option<FileMeta> {
        self.meta.get()
    }
    pub(super) fn patch_metadata(&self, before: FileMeta, after: FileMeta) {
        self.meta.with(|meta| {
            if let Some(meta) = meta.as_mut() {
                if before.gid != after.gid {
                    meta.gid = after.gid;
                }
                if before.mode != after.mode {
                    meta.mode = after.mode;
                }
                for i in 0..3 {
                    if before.times[i] != after.times[i] {
                        meta.times[i] = after.times[i];
                    }
                }
            }
        })
    }
    pub fn accessed(&self, relatime: bool) -> Option<FileMeta> {
        let now = Timestamp::now();
        self.meta.with(|meta| {
            if let Some(meta) = meta.as_mut() {
                let atime = meta.times[0];
                if !(relatime
                    && meta.times[1..]
                        .iter()
                        .all(|t| (t.seconds, t.nanos) < (atime.seconds, atime.nanos))
                    && now.seconds.saturating_sub(atime.seconds) < 86400)
                {
                    meta.times[0] = now;
                }
            }
            *meta
        })
    }
    pub fn modified(&self, fsetid: bool, in_group: impl Fn(u32) -> bool) -> Option<FileMeta> {
        // Group lookup may walk the mount ID map or consult credentials.
        // Revalidate its key against the live inode after leaving the slot.
        let mut membership = None;
        loop {
            let now = Timestamp::now();
            let missing = self.meta.with(|slot| {
                let Some(meta) = slot else { return Ok(None) };
                let mut lookup = false;
                let mask = dac::write_mask(meta.mode, fsetid, || {
                    if let Some((gid, allowed)) = membership {
                        if gid == meta.gid {
                            return allowed;
                        }
                    }
                    lookup = true;
                    false
                });
                if lookup {
                    return Err(meta.gid);
                }
                meta.mode &= !mask;
                meta.times[1] = now;
                meta.times[2] = now;
                Ok(Some(*meta))
            });
            match missing {
                Ok(result) => return result,
                Err(gid) => membership = Some((gid, in_group(gid))),
            }
        }
    }
    fn size_cell(&self) -> &AtomicU64 {
        self.backing
            .as_ref()
            .map_or(&self.local_length, |b| &b.length)
    }
    // Metadata/quota scans need only a scalar, not a byte-data lock. Relaxed
    // length does not publish file bytes; their access still uses the RwLock.
    pub fn len(&self) -> u64 {
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        if let Some(host) = &self.host {
            let size = host.len();
            if self.size_cell().load(Ordering::Relaxed) != size {
                self.publish_length(size);
            }
            return size;
        }
        self.size_cell().load(Ordering::Relaxed)
    }
    pub fn logical_size(&self) -> trames_shared::LogicalSize {
        if let Some(size) = self.logical_size.with(|size| size.clone()) {
            return size;
        }
        // Prepare the observer outside the slot. Size publication either
        // sees it or causes the stale candidate to be discarded.
        loop {
            let length = self.len();
            let candidate = trames_shared::LogicalSize::new(length);
            if let Some(size) = self.logical_size.with(|slot| {
                if slot.is_none() && self.size_cell().load(Ordering::Relaxed) == length {
                    *slot = Some(candidate.clone());
                }
                slot.clone()
            }) {
                return size;
            }
        }
    }
    fn publish_length(&self, length: u64) {
        // Overwrites never need the observer slot. Actual length changes
        // are serialized by the same byte authority as the data mutation.
        let size = if self.size_cell().load(Ordering::Relaxed) != length {
            self.logical_size.with(|slot| {
                self.size_cell().store(length, Ordering::Relaxed);
                slot.clone()
            })
        } else {
            None
        };
        if let Some(charge) = self.charge.get() {
            charge.publish(length);
        }
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        if let Some(host) = &self.host {
            host.publish_length(length);
        }
        if let Some(size) = size {
            size.store(length, Ordering::Relaxed);
        }
    }
    // Only private storage has an exclusive writer. The original data
    // lock orders first fill against writes and truncation.
    fn read_cache(&self) -> Option<&Arc<file_cache::Cache>> {
        self.private_disk()
            .then(|| self.cache.get_or_publish(Arc::default))
    }
    pub fn disk_backed(&self) -> bool {
        self.backing.is_some()
    }
    pub(super) fn private_disk(&self) -> bool {
        self.backing
            .as_ref()
            .is_some_and(|backing| backing._store.is_some())
    }
    pub fn disk_source(&self) -> Option<(Arc<storage::DiskBacking>, u64)> {
        self.backing
            .as_ref()
            .map(|backing| (backing.clone(), self.len()))
    }
    pub(super) fn allocation(&self) -> Result<storage::Blocks> {
        if let Some(backing) = &self.backing {
            return backing.allocation();
        }
        if self.tmpfs {
            if let Bytes::Tmpfs(file, _) = &*self.bytes.read()? {
                return Ok(storage::Blocks::Ready(file.charge.size() / 512));
            }
        }
        Ok(storage::Blocks::Ready(self.len().div_ceil(512)))
    }
    pub fn inode(&self) -> Option<u64> {
        self.backing.as_ref().map(|backing| backing.inode)
    }
    pub fn read_at(
        &self,
        offset: u64,
        count: usize,
        cache: Option<&mut DiskReadCache>,
    ) -> Result<Vec<u8>> {
        self.read_bytes(&*self.bytes.read()?, offset, count, cache)
    }
    fn read_bytes(
        &self,
        data: &Bytes,
        offset: u64,
        count: usize,
        descriptors: Option<&mut DiskReadCache>,
    ) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        self.read_bytes_into(data, offset, count, descriptors, &mut out, false)?;
        Ok(out)
    }
    pub(super) fn read_into(
        &self,
        offset: u64,
        count: usize,
        out: &mut Vec<u8>,
        handles: Option<&mut DiskReadCache>,
    ) -> Result<()> {
        self.read_bytes_into(&*self.bytes.read()?, offset, count, handles, out, true)
    }
    fn read_bytes_into(
        &self,
        data: &Bytes,
        offset: u64,
        count: usize,
        mut descriptors: Option<&mut DiskReadCache>,
        out: &mut Vec<u8>,
        resumable: bool,
    ) -> Result<()> {
        let Some(cache) = self.read_cache() else {
            return data.read_into(offset, count, descriptors, out);
        };
        let count = count.min(data.len().saturating_sub(offset) as usize);
        let before = out.len();
        out.try_reserve_exact(count).map_err(|_| Errno(12))?;
        let mut window = file_cache::ReadWindow::default();
        let end = offset + count as u64;
        while out.len() - before < count {
            let at = offset + (out.len() - before) as u64;
            let base = at & !(trames_memory::PAGE_SIZE - 1);
            let page = self.cache_read(cache, data, base, resumable.then_some(end), || {
                window.page(cache, base, end, data.len(), |at, n| {
                    data.read_at(at, n, descriptors.as_deref_mut())
                })
            })?;
            let within = (at - base) as usize;
            let chunk = (count - (out.len() - before)).min(page.valid.saturating_sub(within));
            if chunk == 0 {
                break;
            }
            let start = out.len();
            out.resize(start + chunk, 0);
            page.bytes.copy_read(within, &mut out[start..]);
        }
        Ok(())
    }
    pub(super) fn cache_page(&self, offset: u64) -> Result<Option<Arc<file_cache::Page>>> {
        if let Some(cache) = self.read_cache() {
            return Ok(Some(cache.page(offset)));
        }
        if self.tmpfs {
            if let Bytes::Tmpfs(file, _) = &mut *self.bytes.write()? {
                return Ok(Some(file.page(offset / trames_memory::PAGE_SIZE)));
            }
        }
        Ok(None)
    }
    pub(super) fn discard_mapped_cache(
        &self,
        offset: u64,
        owners: &trames_memory::MappedResidents,
        bytes: &Arc<trames_memory::SharedPage>,
        publish_owner: impl FnOnce(),
    ) -> bool {
        self.cache
            .get()
            .is_some_and(|cache| cache.discard_mapped(offset, owners, bytes, publish_owner))
    }
    pub(super) fn fault_requires_io(&self, offset: u64) -> bool {
        self.disk_backed() && !self.cache.get().is_some_and(|cache| cache.resident(offset))
    }
    pub(super) fn cached_fault(
        &self,
        offset: u64,
    ) -> Option<Result<Arc<trames_memory::SharedPage>>> {
        if self.tmpfs {
            let mut data = match self.bytes.write() {
                Ok(data) => data,
                Err(e) => return Some(Err(e)),
            };
            let Bytes::Tmpfs(file, _) = &mut *data else {
                unreachable!()
            };
            return Some(file.fault_page(offset));
        }
        let cache = self.read_cache()?;
        let data = match self.bytes.read() {
            Ok(data) => data,
            Err(e) => return Some(Err(e)),
        };
        Some(
            self.cache_read(cache, &data, offset, Some(offset), || {
                data.read_at(offset, trames_memory::PAGE_SIZE as usize, None)
            })
            .map(|page| page.bytes),
        )
    }
    /// A file cursor and an mmap fault join exactly the same physical fill.
    /// A synchronous caller without a saved cursor cannot replay a prefix.
    fn cache_read(
        &self,
        cache: &Arc<file_cache::Cache>,
        data: &Bytes,
        offset: u64,
        requested_end: Option<u64>,
        fallback: impl FnOnce() -> Result<Vec<u8>>,
    ) -> Result<file_cache::Contents> {
        #[cfg(not(any(target_os = "none", test)))]
        let _ = (data, requested_end);
        #[cfg(any(target_os = "none", test))]
        if let Some(end) = requested_end.filter(|_| resource_io::can_suspend()) {
            if let Bytes::Disk(disk) = data {
                let count = data
                    .len()
                    .saturating_sub(offset)
                    .min(trames_memory::PAGE_SIZE) as usize;
                if count != 0 && disk.backing.direct_read(count) {
                    if let Some(channel) = disk.backing.store().ok().and_then(|s| s.page_channel())
                    {
                        return cache.fault(offset, || {
                            cache.submit_read(
                                &disk.backing,
                                channel.as_ref(),
                                offset,
                                end,
                                data.len(),
                            )
                        });
                    }
                }
            }
        }
        cache.load(offset, fallback)
    }
    pub(super) fn restore_disk_caps(&self, caps: file_caps::FileCaps) -> Result<()> {
        let mut data = self.bytes.write()?;
        let Bytes::Disk(d) = &mut *data else {
            return Err(Errno(22));
        };
        d.capabilities = Some(caps);
        Ok(())
    }
    pub(super) fn migrate_disk_caps(&self, caps: file_caps::FileCaps) -> Result<()> {
        let mut data = self.bytes.write()?;
        let Bytes::Disk(d) = &mut *data else {
            return Err(Errno(22));
        };
        d.set_caps(caps)
    }
    pub(super) fn capabilities(&self) -> Result<Option<file_caps::FileCaps>> {
        Ok(self.bytes.read()?.capabilities())
    }
    pub(super) fn revoke_capabilities(&self) -> Result<()> {
        match &mut *self.bytes.write()? {
            Bytes::Disk(d) => {
                if d.capabilities.is_some() {
                    self.check_transaction()?;
                }
                d.revoke_caps()
            }
            Bytes::Memory(_, caps) | Bytes::Tmpfs(_, caps) => {
                if caps.is_some() {
                    self.check_transaction()?;
                    *caps = None;
                }
                Ok(())
            }
        }
    }
    pub(super) fn edit_capabilities(
        &self,
        caps: Option<file_caps::FileCaps>,
        flags: u32,
    ) -> Result<()> {
        let mut data = self.bytes.write()?;
        if matches!(&*data, Bytes::Disk(d) if d.backing._store.is_none()) {
            return Err(Errno(95));
        }
        let old = data.capabilities();
        if old.is_some() && flags & 1 != 0 {
            return Err(Errno(17));
        }
        if old.is_none() && (caps.is_none() || flags & 2 != 0) {
            return Err(Errno(61));
        }
        self.check_transaction()?;
        match &mut *data {
            Bytes::Memory(_, slot) | Bytes::Tmpfs(_, slot) => {
                *slot = caps;
                Ok(())
            }
            Bytes::Disk(d) => match caps {
                None => d.revoke_caps(),
                Some(c) => d.set_caps(c),
            },
        }
    }
    /// Publish the change of byte authority under the same lock as direct I/O.
    pub fn mark_mapped(&self) -> Result<()> {
        let _bytes = self.bytes.write()?;
        self.mapped.store(true, Ordering::Relaxed);
        Ok(())
    }
    #[cfg(test)]
    pub fn epoch_read_at(
        &self,
        offset: u64,
        count: usize,
        cache: &mut DiskReadCache,
    ) -> Option<Result<Vec<u8>>> {
        let mut out = Vec::new();
        self.epoch_read_into(offset, count, cache, &mut out)
            .map(|result| result.map(|()| out))
    }
    pub fn epoch_read_into(
        &self,
        offset: u64,
        count: usize,
        cache: &mut DiskReadCache,
        out: &mut Vec<u8>,
    ) -> Option<Result<()>> {
        let data = self.bytes.try_read()?;
        if self.mapped.load(Ordering::Relaxed) {
            return None;
        }
        if let Some(resident) = self.read_cache() {
            let count = count.min(data.len().saturating_sub(offset) as usize);
            // Speculative short reads have no cursor. A cold Guest disk
            // read belongs to retained FileWork even when it fits one page.
            if cfg!(target_os = "none")
                || count > (trames_memory::PAGE_SIZE - offset % trames_memory::PAGE_SIZE) as usize
            {
                return resident.read_resident_into(offset, count, out);
            }
        }
        Some(self.read_bytes_into(&data, offset, count, Some(cache), out, false))
    }
    pub fn write_at(&self, offset: u64, bytes: &[u8]) -> Result<usize> {
        self.write_transfer(offset, bytes, false, None)
            .map(|(n, _)| n)
    }
    pub(super) fn write_transfer(
        &self,
        offset: u64,
        bytes: &[u8],
        append: bool,
        cache: Option<&mut DiskReadCache>,
    ) -> Result<(usize, u64)> {
        let mut data = self.bytes.write()?;
        self.transfer(&mut data, offset, bytes, append, cache, u64::MAX, || ())
    }
    pub(super) fn write_limited(
        &self,
        offset: u64,
        bytes: &[u8],
        append: bool,
        limit: u64,
        signal: impl FnOnce(),
    ) -> Result<(usize, u64)> {
        let mut data = self.bytes.write()?;
        self.transfer(&mut data, offset, bytes, append, None, limit, signal)
    }
    // Both synchronous writes and queued ranges reserve the writable prefix
    // on the original volume. A sparse gap alone is not a successful write.
    fn reserve_write(
        &self,
        offset: u64,
        count: usize,
    ) -> Result<(usize, Option<file_accounting::Growth>)> {
        let end = offset.checked_add(count as u64).ok_or(Errno(27))?;
        let Some(charge) = self.charge.get() else {
            return Ok((count, None));
        };
        if count == 0 {
            return Ok((0, None));
        }
        if !self.private_disk() {
            return Ok((count, charge.grow(end)?));
        }
        let (end, growth) = charge.grow_to(end, offset + 1)?;
        Ok(((end - offset) as usize, growth))
    }
    #[allow(clippy::too_many_arguments)] // One original byte transaction plus cache and guest limit/signal policy.
    fn transfer(
        &self,
        data: &mut Bytes,
        offset: u64,
        bytes: &[u8],
        append: bool,
        cache: Option<&mut DiskReadCache>,
        limit: u64,
        signal: impl FnOnce(),
    ) -> Result<(usize, u64)> {
        self.check_transaction()?;
        let old_length = data.len();
        let position = if append { old_length } else { offset };
        let count = Vfs::write_length(position, bytes.len(), limit, signal)?;
        let (count, growth) = self.reserve_write(position, count)?;
        let bytes = &bytes[..count];
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        let result = if let Some(host) = self.host.as_ref().filter(|_| append) {
            host.append(bytes)
        } else {
            data.write_at(position, bytes, cache)
                .map(|n| (n, position + n as u64))
        };
        #[cfg(not(all(feature = "hostfs", any(unix, target_os = "none"))))]
        let result = data
            .write_at(position, bytes, cache)
            .map(|n| (n, position + n as u64));
        let length = if self.private_disk() {
            result.as_ref().map_or(old_length, |&(n, end)| {
                if n == 0 {
                    old_length
                } else {
                    old_length.max(end)
                }
            })
        } else {
            data.len()
        };
        if let Ok((count, end)) = result {
            self.publish_write(
                end - count as u64,
                &bytes[..count],
                old_length,
                length,
                None,
            );
        }
        if let Some(growth) = growth {
            growth.commit(length);
        }
        self.publish_length(length);
        result
    }
    fn publish_write(
        &self,
        at: u64,
        bytes: &[u8],
        before: u64,
        length: u64,
        source: Option<&trames_memory::SharedPage>,
    ) {
        if let Some(cache) = self.cache.get() {
            cache.written_from(at, bytes, source);
            if length > before {
                cache.extended(before, length);
            }
        }
    }
    /// None is before effects. Busy native data or long host transfers are
    /// handed to the existing file executor; RAM and cached short writes stay
    /// on their original calling CPU. Growth/append use the same data algorithm.
    pub fn write_local(
        &self,
        offset: u64,
        bytes: &[u8],
        append: bool,
        cache: &mut DiskReadCache,
    ) -> Option<Result<(usize, u64)>> {
        // A queued disk mutation must keep the task's position and byte
        // cursor until the device confirms a prefix, even for one byte.
        #[cfg(any(target_os = "none", test))]
        if self
            .backing
            .as_ref()
            .is_some_and(|b| b.write_channel().is_some())
        {
            return None;
        }
        let mut data = self.bytes.try_write()?;
        if self
            .transaction
            .get()
            .is_some_and(|transaction| !transaction.available())
        {
            return None;
        }
        if self.mapped.load(Ordering::Relaxed)
            || matches!(&*data, Bytes::Disk(d) if d.capabilities.is_some() || bytes.len() >= 16 * 1024)
        {
            return None;
        }
        Some(self.transfer(
            &mut data,
            offset,
            bytes,
            append,
            Some(cache),
            u64::MAX,
            || (),
        ))
    }
    pub fn register_read(self: &Arc<Self>) -> Option<ReadLease> {
        // This is speculative batch admission. Decline before reserving the
        // OFD if a writer owns the bytes and let normal read work take over.
        let _data = self.bytes.try_read()?;
        Some(ReadLease {
            _data: self.clone(),
        })
    }
    pub fn copy_up_tmpfs(
        &self,
        quota: &Arc<file_accounting::FileQuota>,
    ) -> Result<storage::FileData> {
        let bytes = self.bytes.read()?;
        let Bytes::Tmpfs(file, _) = &*bytes else {
            unreachable!()
        };
        Ok(storage::FileData::Plain(Self::new(Bytes::Tmpfs(
            Box::new(file.copy_up(quota)?),
            None,
        ))))
    }
    pub fn punch_tmpfs(&self, offset: u64, end: u64) -> Result<()> {
        let mut bytes = self.bytes.write()?;
        self.check_transaction()?;
        let Bytes::Tmpfs(file, caps) = &mut *bytes else {
            return Err(Errno(95));
        };
        *caps = None;
        file.punch(offset, end);
        Ok(())
    }
    pub fn reserve_tmpfs(&self, offset: u64, end: u64) -> Result<()> {
        let mut bytes = self.bytes.write()?;
        self.check_transaction()?;
        let Bytes::Tmpfs(file, _) = &mut *bytes else {
            return Err(Errno(95));
        };
        file.allocate(offset, end)
    }
    pub(super) fn preallocated(&self) -> u64 {
        self.charge.get().map_or(0, |c| c.preallocated())
    }
    /// An indexed import knows the final extent. Reserve its backing once
    /// without publishing EOF or charging bytes before the original writes.
    pub(super) fn prepare_import(&self, length: u64) -> Result<()> {
        if self.tmpfs || self.backing.is_some() || length == 0 {
            return Ok(());
        }
        if let Bytes::Memory(bytes, _) = &mut *self.bytes.write()? {
            let len = usize::try_from(length).map_err(|_| Errno(27))?;
            // The page allocator already rounds large allocations to pages.
            let page = trames_memory::PAGE_SIZE as usize;
            let capacity = if len < page {
                len
            } else {
                len.checked_next_multiple_of(page).unwrap_or(len)
            };
            if reserve_memory(bytes, capacity).is_err() {
                reserve_memory(bytes, len)?;
            }
        }
        Ok(())
    }
    pub fn reserve_keep_size(&self, offset: u64, end: u64) -> Result<()> {
        let mut data = self.bytes.write()?;
        self.check_transaction()?;
        let charge = self.charge.get();
        let growth = charge.map(|c| c.grow(end)).transpose()?.flatten();
        match &mut *data {
            Bytes::Memory(bytes, _) => {
                let length = usize::try_from(end).map_err(|_| Errno(27))?;
                bytes
                    .try_reserve_exact(length.saturating_sub(bytes.len()))
                    .map_err(|_| Errno(12))?;
            }
            Bytes::Disk(disk) => {
                let backing = disk.open(true)?;
                disk.backing.mark_dirty(1);
                let result = backing.reserve(offset, end);
                disk.backing.allocation_changed();
                result?;
            }
            Bytes::Tmpfs(file, _) => return file.allocate(offset, end),
        }
        if let Some(charge) = charge {
            charge.set_preallocated(charge.preallocated().max(end));
        }
        if let Some(growth) = growth {
            growth.commit(end);
        }
        Ok(())
    }
    pub fn fault_read(&self, offset: u64) -> Result<Vec<u8>> {
        let page = trames_memory::PAGE_SIZE;
        if !self.tmpfs {
            return self.read_at(offset, page as usize, None);
        }
        let mut bytes = self.bytes.write()?;
        let Bytes::Tmpfs(file, _) = &mut *bytes else {
            unreachable!()
        };
        if offset >= file.length {
            return Ok(Vec::new());
        }
        let end = (offset + page).min(file.length);
        file.fault_page(offset)?;
        file.read(offset, (end - offset) as usize)
    }
    pub(super) fn has_allocated_after(&self, length: u64) -> Result<bool> {
        Ok(self.tmpfs
            && matches!(&*self.bytes.read()?, Bytes::Tmpfs(file, _) if file.has_allocated_after(length)))
    }
    pub fn truncate(&self, length: u64) -> Result<()> {
        let mut data = self.bytes.write()?;
        self.check_transaction()?;
        let before = data.len();
        let shrinks = length <= before;
        let growth = self
            .charge
            .get()
            .map(|c| c.grow(length))
            .transpose()?
            .flatten();
        match &mut *data {
            Bytes::Tmpfs(file, caps) => {
                *caps = None;
                file.resize(length);
            }
            Bytes::Memory(b, caps) => {
                let n = usize::try_from(length).map_err(|_| Errno(27))?;
                reserve_memory(b, n)?;
                *caps = None;
                b.resize(n, 0);
            }
            Bytes::Disk(d) => {
                d.revoke_caps()?;
                d.backing.mark_dirty(1);
                let result = d.open(true)?.set_len(length);
                d.backing.allocation_changed();
                result.map_err(storage::host_errno)?;
            }
        }
        if shrinks {
            if let Some(charge) = self.charge.get() {
                charge.set_preallocated(0);
            }
        }
        if let Some(growth) = growth {
            growth.commit(length);
        }
        self.publish_length(length);
        if let Some(cache) = self.cache.get() {
            if shrinks {
                cache.truncated(length);
            } else {
                // The old partial page can be strictly before the page
                // containing the new EOF. Make the zero tail readable.
                cache.extended(before, length);
            }
        }
        Ok(())
    }
    pub(super) fn sync_range(&self, offset: u64, length: u64, flags: u32) -> Result<()> {
        if let Bytes::Disk(d) = &*self.bytes.read()? {
            d.sync_range(offset, length, flags)?;
        }
        Ok(())
    }
    pub fn sync(&self, data_only: bool) -> Result<()> {
        if let Bytes::Disk(d) = &*self.bytes.read()? {
            d.sync_content(data_only)?;
        }
        Ok(())
    }
    pub(super) fn sync_dirty(&self) -> Result<()> {
        #[cfg(any(target_os = "none", test))]
        if self.private_disk() {
            return self.sync_store();
        }
        let data = self.bytes.read()?;
        if let Bytes::Disk(d) = &*data {
            // External host files can change outside the VFS byte guard.
            if d.backing._store.is_none() || d.backing.dirty.load(Ordering::Relaxed) != 0 {
                d.sync_content(false)?;
            }
        }
        Ok(())
    }
    pub fn orphan(&self, value: bool) {
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        if self.host.is_some() {
            return;
        }
        if let Some(backing) = &self.backing {
            backing.remove_on_drop.store(value, Ordering::Relaxed);
        }
    }
}
impl Bytes {
    // The same byte guard serializes in-memory data and its inode metadata.
    // The backing format (dense archive or sparse tmpfs) is not an xattr policy.
    fn capabilities(&self) -> Option<file_caps::FileCaps> {
        match self {
            Self::Memory(_, caps) | Self::Tmpfs(_, caps) => *caps,
            Self::Disk(d) => d.capabilities,
        }
    }
    fn len(&self) -> u64 {
        match self {
            Self::Memory(b, _) => b.len() as u64,
            Self::Tmpfs(file, _) => file.length,
            Self::Disk(d) => {
                #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                if let Some(host) = &d.backing.host {
                    return host.len();
                }
                d.backing.length.load(Ordering::Relaxed)
            }
        }
    }
    fn read_at(
        &self,
        offset: u64,
        count: usize,
        cache: Option<&mut DiskReadCache>,
    ) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        self.read_into(offset, count, cache, &mut out)?;
        Ok(out)
    }
    fn read_into(
        &self,
        offset: u64,
        count: usize,
        cache: Option<&mut DiskReadCache>,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let count = count.min(self.len().saturating_sub(offset) as usize);
        if count == 0 {
            return Ok(());
        }
        match self {
            Self::Tmpfs(file, _) => file.read_into(offset, count, out),
            Self::Memory(bytes, _) => {
                out.try_reserve_exact(count).map_err(|_| Errno(12))?;
                out.extend_from_slice(&bytes[offset as usize..offset as usize + count]);
                Ok(())
            }
            Self::Disk(d) => {
                // A complete cache fill has no following device window to
                // amortize a new handle. Keep pinned handles for larger reads.
                let whole =
                    offset == 0 && count as u64 == self.len() && d.backing.direct_read(count);
                let file = if let Some(cache) = cache.filter(|_| !whole) {
                    storage::Access::Pinned(cache.file(&d.backing, false)?)
                } else {
                    d.backing.access(false, Some(count))?
                };
                let permit = if d.backing._store.is_some() {
                    cgroup::admit_io(count as u64, false).map_err(storage::host_errno)?
                } else {
                    None
                };
                let start = out.len();
                out.try_reserve_exact(count).map_err(|_| Errno(12))?;
                out.resize(start + count, 0);
                let result = file.read_at(&mut out[start..], offset);
                match cgroup::complete_io(permit, result).map_err(storage::host_errno) {
                    Ok(n) => {
                        out.truncate(start + n);
                        Ok(())
                    }
                    Err(error) => {
                        out.truncate(start);
                        Err(error)
                    }
                }
            }
        }
    }
    fn write_at(
        &mut self,
        offset: u64,
        bytes: &[u8],
        cache: Option<&mut DiskReadCache>,
    ) -> Result<usize> {
        match self {
            Self::Tmpfs(file, caps) => {
                let count = file.write(offset, bytes)?;
                if count != 0 {
                    *caps = None;
                }
                Ok(count)
            }
            Self::Memory(b, caps) => {
                let end = usize::try_from(offset)
                    .ok()
                    .and_then(|n| n.checked_add(bytes.len()))
                    .ok_or(Errno(27))?;
                if end > b.len() {
                    reserve_memory(b, end)?;
                    b.resize(end, 0);
                }
                if !bytes.is_empty() {
                    *caps = None;
                }
                b[offset as usize..end].copy_from_slice(bytes);
                Ok(bytes.len())
            }
            Self::Disk(d) => {
                if !bytes.is_empty() {
                    d.revoke_caps()?;
                    d.backing.mark_dirty(1);
                }
                let file = if let Some(cache) = cache {
                    storage::Access::Pinned(cache.file(&d.backing, true)?)
                } else {
                    d.backing.access(true, Some(bytes.len()))?
                };
                let permit = if d.backing._store.is_some() {
                    cgroup::admit_io(bytes.len() as u64, true).map_err(storage::host_errno)?
                } else {
                    None
                };
                let result = file.write_at(bytes, offset);
                d.backing.allocation_changed();
                let n = cgroup::complete_io(permit, result).map_err(storage::host_errno)?;
                Ok(n)
            }
        }
    }
}
