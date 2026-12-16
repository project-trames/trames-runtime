// SPDX-License-Identifier: GPL-3.0-or-later
//! Coordinator capabilities and Send-only host work are deliberately distinct.
use super::*;
use trames_shared::io;

/// An already authorized object handle. The original backing chooses how
/// to open it. Cache entries keep read and write authority distinct.
pub(crate) trait ObjectIo: Send + Sync {
    fn read_at(&self, bytes: &mut [u8], offset: u64) -> io::Result<usize>;
    fn write_at(&self, bytes: &[u8], offset: u64) -> io::Result<usize>;
    fn blocks(&self) -> Result<u64>;
    fn set_len(&self, length: u64) -> io::Result<()>;
    fn reserve(&self, offset: u64, end: u64) -> Result<()>;
    fn sync_range(&self, offset: u64, length: u64, flags: u32) -> Result<()>;
    fn sync(&self, data_only: bool) -> Result<()>;
}

/// Worker-local, bounded host handles. Weak identities neither retain an
/// unlinked object nor keep a store locked after its last guest/job reference.
#[derive(Default)]
pub struct DiskReadCache {
    entries: Vec<(
        alloc::sync::Weak<storage::DiskBacking>,
        bool,
        storage::DiskLease,
    )>,
}
impl DiskReadCache {
    pub(super) fn file(
        &mut self,
        backing: &Arc<storage::DiskBacking>,
        write: bool,
    ) -> Result<&dyn ObjectIo> {
        // Do not leave dead/orphan handles behind a frequently hit live entry.
        self.entries.retain(|(key, _, _)| key.strong_count() != 0);
        if let Some(index) = self.entries.iter().position(|(key, writable, _)| {
            // Host directory grants can retain O_WRONLY descriptors. A write
            // handle is not a read capability, even though owned store files
            // happen to open their writable handles with O_RDWR.
            key.as_ptr() == Arc::as_ptr(backing) && write == *writable
        }) {
            // The retained Weak prevents address reuse while an entry exists.
            let entry = self.entries.remove(index);
            self.entries.push(entry);
        } else {
            let file = backing.handle(write)?;
            if self.entries.len() == 16 {
                self.entries.remove(0);
            }
            self.entries.push((Arc::downgrade(backing), write, file));
        }
        Ok(self.entries.last().expect("opened disk handle").2.as_ref())
    }
}

/// Retained only by the coordinator until the submitted read is completed.
pub struct DiskRead {
    open: OpenHandle,
    node: NodeRef,
    backing: Arc<storage::DiskBacking>,
    position: Option<(Arc<file_data::FilePosition>, u64)>,
    _lease: Option<file_data::ReadLease>,
    count: usize,
}
/// Contains no guest memory, VFS Rc, descriptor table, or borrowed page.
pub struct DiskReadJob {
    backing: Arc<storage::DiskBacking>,
    offset: u64,
    count: usize,
}
/// Coordinator lifetime only; the original OFD survives close/reuse until the
/// submitted operation completes. No file-data guard spans host durability I/O.
pub struct DiskSync {
    _open: OpenHandle,
}
/// Owned host resources only, shared with the existing bounded disk workers.
pub struct DiskSyncJob {
    backing: Arc<storage::DiskBacking>,
    node: NodeRef,
    filesystem: Option<Arc<SharedCell<Filesystem>>>,
    data_only: bool,
}
impl DiskSyncJob {
    pub fn run(self) -> Result<()> {
        self.backing.sync_independent(self.data_only)?;
        self.backing.sync_caps()?;
        if let Some(filesystem) = self.filesystem {
            let fs = filesystem.borrow();
            fs.sync_file_metadata(self.data_only, Some(&self.node), None)?;
        }
        Ok(())
    }
}
impl DiskReadJob {
    pub fn run(self) -> Result<Vec<u8>> {
        self.run_cached(&mut DiskReadCache::default(), Vec::new())
    }
    pub fn run_cached(self, cache: &mut DiskReadCache, mut bytes: Vec<u8>) -> Result<Vec<u8>> {
        // Revalidate guest admission each time; only the private object handle
        // is cached. First open keeps regular/O_NOFOLLOW/metadata confinement.
        let file = cache.file(&self.backing, false)?;
        bytes
            .try_reserve_exact(self.count.saturating_sub(bytes.len()))
            .map_err(|_| Errno(12))?;
        bytes.resize(self.count, 0);
        let count = file
            .read_at(&mut bytes, self.offset)
            .map_err(storage::host_errno)?;
        bytes.truncate(count);
        Ok(bytes)
    }
}
impl Drop for DiskRead {
    fn drop(&mut self) {
        if let Some((position, _)) = &self.position {
            position.finish(None);
        }
    }
}
impl DiskRead {
    /// While this read is outstanding, offset-changing operations on the same
    /// OFD and writes/sync on the same backing must wait. Positioned reads on
    /// independent OFDs can overlap, including through hard links.
    pub fn conflicts(&self, vfs: &Vfs, fd: u32, number: u32) -> bool {
        let Ok(d) = vfs.descriptor(fd) else {
            return false;
        };
        if self.position.is_some()
            && OpenHandle::ptr_eq(&self.open, &d.open)
            && matches!(number, 62..=66)
        {
            return true;
        }
        if !matches!(number, 64 | 66 | 68 | 70 | 82 | 83) {
            return false;
        }
        let o = d.open.borrow();
        let Some(node) = &o.node else { return false };
        // Retained inode identity also covers a mapped wrapper, if present.
        Arc::ptr_eq(&self.node, node)
            || matches!(&node.borrow().content, Content::File(data)
                if data.disk_source().is_some_and(|(b,_)| Arc::ptr_eq(&b, &self.backing)))
    }
    pub fn finish(mut self, result: Result<Vec<u8>>) -> Result<Vec<u8>> {
        let o = self.open.borrow();
        Vfs::complete_file_read(&o, &self.node, &result, self.count != 0);
        drop(o);
        if let Some((position, start)) = self.position.take() {
            position.finish(result.as_ref().ok().map(|bytes| start + bytes.len() as u64));
        }
        result
    }
}
impl Vfs {
    /// Admission has no effects. Mapped/overlay providers keep their existing
    /// joined writeback; ordinary disk files need only retained host resources.
    pub fn prepare_disk_sync(
        &self,
        fd: u32,
        data_only: bool,
    ) -> Result<Option<(DiskSync, DiskSyncJob)>> {
        let descriptor = self.descriptor(fd)?;
        let o = descriptor.open.borrow();
        let Some(node) = Self::ordinary_file(&o, false) else {
            return Ok(None);
        };
        let n = node.borrow();
        let Content::File(storage::FileData::Plain(data)) = &n.content else {
            return Ok(None);
        };
        let Some((backing, _)) = data.disk_source() else {
            return Ok(None);
        };
        let filesystem = o.mount.as_ref().map_or(&self.fs, |mount| &mount.fs);
        if filesystem.has_overlay() {
            return Ok(None);
        }
        let job = DiskSyncJob {
            backing,
            node: node.clone(),
            filesystem: (n.links != 0).then(|| filesystem.shared.clone()),
            data_only,
        };
        Ok(Some((
            DiskSync {
                _open: descriptor.open.clone(),
            },
            job,
        )))
    }
    pub fn disk_read_candidate(&self, fd: u32) -> bool {
        self.descriptor(fd).is_ok_and(|d| {
            Self::ordinary_file(&d.open.borrow(), false).is_some_and(
                |node| matches!(&node.borrow().content, Content::File(data) if data.disk_backed()),
            )
        })
    }
    /// Call only in an epoch, before changing this inode/OFD or mapping state.
    /// All outstanding reads must finish before the epoch is joined.
    pub fn prepare_disk_read(
        &self,
        fd: u32,
        count: usize,
        offset: Option<u64>,
    ) -> Result<Option<(DiskRead, DiskReadJob)>> {
        let descriptor = self.descriptor(fd)?;
        let o = descriptor.open.borrow();
        let Some(node) = Self::ordinary_file(&o, false) else {
            return Ok(None);
        };
        let n = node.borrow();
        let Content::File(data) = &n.content else {
            return Ok(None);
        };
        if !data.epoch_io_safe(false) {
            return Ok(None);
        }
        let Some((backing, length)) = data.disk_source() else {
            return Ok(None);
        };
        if offset.is_some_and(|offset| offset > i64::MAX as u64) {
            return Err(Errno(22));
        }
        if !fd_can_read(o.flags.get()) {
            return Err(Errno(9));
        }
        // Explicit reads bypass f_pos. A duplicate can already own it even
        // when a caller did not use the optional batch conflict check.
        let mut guard = if offset.is_none() {
            let Some(state) = o.file_position.try_acquire() else {
                return Ok(None);
            };
            Some(state)
        } else {
            None
        };
        let start = offset.unwrap_or_else(|| guard.as_ref().unwrap().value);
        Self::check_io_range(start, count as u64)?;
        let size = count.min(usize::try_from(length.saturating_sub(start)).unwrap_or(usize::MAX));
        if size == 0 {
            return Ok(None);
        }
        let lease = if let storage::FileData::Plain(data) = data {
            let Some(lease) = data.register_read() else {
                return Ok(None);
            };
            Some(lease)
        } else {
            None
        };
        let position = if let Some(state) = guard.as_mut() {
            let Some(start) = state.reserve() else {
                return Ok(None);
            };
            Some((o.file_position.clone(), start))
        } else {
            None
        };
        drop(guard);
        let job = DiskReadJob {
            backing: backing.clone(),
            offset: start,
            count: size,
        };
        let read = DiskRead {
            position,
            _lease: lease,
            open: descriptor.open.clone(),
            node: node.clone(),
            backing,
            count,
        };
        Ok(Some((read, job)))
    }
    pub(super) fn complete_file_read<B: AsRef<[u8]>>(
        o: &OpenDescription,
        node: &NodeRef,
        result: &Result<B>,
        access: bool,
    ) {
        if access && result.is_ok() && o.flags.get() & O_NOATIME == 0 {
            mounts::accessed(&mut node.borrow_mut(), o.mount.as_deref());
        }
        let notification_node = o.node.as_ref().unwrap_or(node);
        if !Arc::ptr_eq(notification_node, node) && result.is_ok() && o.flags.get() & O_NOATIME == 0
        {
            mounts::accessed(&mut notification_node.borrow_mut(), o.mount.as_deref());
        }
        if result.as_ref().is_ok_and(|b| !b.as_ref().is_empty())
            && !(node.borrow().seals.is_some() && o.notification.is_none())
        {
            o.notify_file_io(notification_node, inotify::ACCESS);
        }
    }
}

#[cfg(all(test, feature = "hostfs", unix))]
mod tests {
    use super::*;
    #[test]
    fn host_write_only_cache_does_not_supply_a_read_capability() {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "trames-cache-access-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&root).unwrap();
        let mut vfs = Vfs::default();
        vfs.mkdir_at(AT_FDCWD, b"/host", 0o755).unwrap();
        vfs.mount_host(b"/host", &root, false).unwrap();
        let writer = vfs
            .open_at(AT_FDCWD, b"/host/data", 1 | O_CREAT, 0o600)
            .unwrap();
        let reader = vfs.open_at(AT_FDCWD, b"/host/data", 0, 0).unwrap();
        let node = vfs
            .descriptor(reader)
            .unwrap()
            .open
            .borrow()
            .node
            .clone()
            .unwrap();
        let (backing, _) = match &node.borrow().content {
            Content::File(file) => file.disk_source().unwrap(),
            _ => panic!("ordinary host file"),
        };
        let mut cache = DiskReadCache::default();
        for value in 0..64u8 {
            let output = cache.file(&backing, true).unwrap();
            assert_eq!(
                output.read_at(&mut [0u8; 1], 0).unwrap_err().raw_os_error(),
                Some(libc::EBADF)
            );
            output.write_at(&[value; 8], 0).unwrap();
            let input = cache.file(&backing, false).unwrap();
            let mut bytes = [0; 8];
            assert_eq!(input.read_at(&mut bytes, 0).unwrap(), 8);
            assert_eq!(bytes, [value; 8]);
        }
        // Retain the original read authority across namespace removal; the
        // cached write FD must still never stand in for that authority.
        vfs.unlink_at(AT_FDCWD, b"/host/data", false).unwrap();
        let mut bytes = [0; 8];
        assert_eq!(
            cache
                .file(&backing, false)
                .unwrap()
                .read_at(&mut bytes, 0)
                .unwrap(),
            8
        );
        assert_eq!(bytes, [63; 8]);
        drop(cache);
        drop(vfs);
        drop(node);
        drop(backing);
        std::fs::remove_dir_all(root).unwrap();
        let _ = writer;
    }
}
