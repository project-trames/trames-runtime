// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use trames_kernel_files::memfd as policy;

const PUNCH_KEEP_SIZE: u64 = 0x02 | 0x01;

/// Imported name/flags for an anonymous memory file. Validation consumes no
/// filesystem/Files resource, and the accepted name never points into guest RAM.
pub struct MemfdParameters {
    name: Vec<u8>,
    flags: u32,
}
fn validate(name: &[u8], flags: u32) -> Result<()> {
    if name.len() > policy::NAME_MAX {
        Err(Errno(22))
    } else {
        policy::validate_flags(flags)
    }
}
impl MemfdParameters {
    pub fn new(name: Vec<u8>, flags: u32) -> Result<Self> {
        validate(&name, flags)?;
        Ok(Self { name, flags })
    }
    pub(super) fn create(&self, vfs: &mut Vfs) -> Result<u32> {
        vfs.memfd_publish(&self.name, self.flags)
    }
}
#[derive(Clone, Copy)]
pub(super) enum FileResize {
    Truncate(u64),
    Allocate {
        mode: u64,
        offset: u64,
        length: u64,
        end: u64,
    },
}
#[derive(Default)]
pub(super) struct ResizeState {
    accepted: Option<AcceptedResize>,
    lease: Option<trames_shared::FileTransactionLease>,
    sync: Option<mapped::DataSync>,
    reserved: bool,
    synced: bool,
    data_done: bool,
    metadata_done: bool,
    checkpointed: bool,
    notified: bool,
}
#[derive(Clone, Copy)]
struct AcceptedResize {
    old: u64,
    length: u64,
}
impl ResizeState {
    pub(super) fn notify(&mut self) {
        if let Some(sync) = &mut self.sync {
            sync.notify();
        }
    }
}
#[derive(Default)]
pub(super) struct SealState {
    lease: Option<trames_shared::FileTransactionLease>,
    sync: Option<mapped::DataSync>,
    accepted: Option<u32>,
    done: bool,
}
impl SealState {
    pub(super) fn notify(&mut self) {
        if let Some(sync) = &mut self.sync {
            sync.notify();
        }
    }
}
impl Vfs {
    /// Canonical fallocate range prelude, before descriptor/type admission.
    pub fn allocation_end(offset: u64, length: u64) -> Result<u64> {
        policy::allocation_end(offset, length)
    }
    /// Apply the host-managed session policy to the existing resource budget,
    /// including files already retained by FD transfers or native mappings.
    pub fn use_host_shared_memory(&self) {
        self.fs.borrow().shared_budget.use_host_memory();
    }
    #[cfg(test)]
    pub(super) fn memfd_available(&self) -> u64 {
        self.file_access().memfd_available()
    }
}
impl DataAccess<'_> {
    pub(super) fn memfd_available(&self) -> u64 {
        self.fs.borrow().shared_budget.available() as u64
    }
}
impl Vfs {
    /// Mode-zero allocation reserves the virtual inode's storage quota and
    /// extends logical EOF without changing existing bytes or the fd position.
    /// KEEP_SIZE preserves the guest's logical EOF and current file position.
    pub fn allocate_fd(&mut self, fd: u32, mode: u64, offset: u64, length: u64) -> Result<()> {
        let end = Self::allocation_end(offset, length)?;
        let descriptor = self.descriptor(fd)?;
        let request = Self::allocation_request(&descriptor.open, mode, offset, length, end)?;
        self.resize_description(&descriptor.open, request, false)
    }
    pub(super) fn allocation_request(
        file: &OpenHandle,
        mode: u64,
        offset: u64,
        length: u64,
        end: u64,
    ) -> Result<FileResize> {
        {
            let open = file.borrow();
            if !fd_can_write(open.flags.get()) {
                return Err(Errno(9));
            }
            if open.pipe.is_some() {
                return Err(Errno(29));
            }
            let node = open.node.as_ref().ok_or(Errno(19))?.borrow();
            if !matches!(node.content, Content::File(_)) {
                return Err(Errno(19));
            }
        }
        if !matches!(mode, 0 | 1 | PUNCH_KEEP_SIZE) {
            return Err(Errno(95));
        }
        Ok(FileResize::Allocate {
            mode,
            offset,
            length,
            end,
        })
    }
    pub(super) fn resize_fd(&mut self, fd: u32, request: FileResize) -> Result<()> {
        let descriptor = self.descriptor(fd)?;
        self.resize_description(&descriptor.open, request, false)
    }
    pub(super) fn truncate_open(&mut self, fd: u32) -> Result<()> {
        let descriptor = self.descriptor(fd)?;
        self.resize_description(&descriptor.open, FileResize::Truncate(0), true)
    }
    fn resize_description(
        &mut self,
        file: &OpenHandle,
        request: FileResize,
        opening: bool,
    ) -> Result<()> {
        if self.host_resources() {
            let target = FileTarget(SharedFd::new(file.borrow().shared.clone()));
            let command = match request {
                FileResize::Truncate(length) if opening && length == 0 => FileCommand::TruncateOpen,
                FileResize::Truncate(length) => FileCommand::Truncate(length),
                FileResize::Allocate {
                    mode,
                    offset,
                    length,
                    ..
                } => FileCommand::Allocate {
                    mode,
                    offset,
                    length,
                },
            };
            self.host_file_work(FileWork::from_vfs(self, target, command))?;
            return Ok(());
        }
        let mut state = ResizeState::default();
        let result = self
            .file_access()
            .resize_description_inner(file, request, opening, &mut state);
        state.notify();
        result
    }
}
impl DataAccess<'_> {
    pub(super) fn resize_description_inner(
        &self,
        file: &OpenHandle,
        request: FileResize,
        opening: bool,
        state: &mut ResizeState,
    ) -> Result<()> {
        let open = file.borrow();
        if state.accepted.is_none() {
            if matches!(request, FileResize::Truncate(_)) && open.flags.get() & O_PATH != 0 {
                return Err(Errno(9));
            }
            open.mount
                .as_ref()
                .map_or(Ok(()), |mount| mount.writable())?;
            if matches!(request, FileResize::Truncate(_))
                && open.landlock_denied & landlock::TRUNCATE != 0
            {
                return Err(Errno(13));
            }
        }
        let node = open.node.clone().ok_or(Errno(22))?;
        let anonymous = node.borrow().seals.is_some();
        let available = if anonymous {
            self.memfd_available()
        } else {
            self.description_available_bytes(&open)
        };
        if state.accepted.is_none() {
            if !opening && !fd_can_write(open.flags.get()) {
                return Err(Errno(22));
            }
            Vfs::pseudo_immutable_node(&node.borrow())?;
            if matches!(request, FileResize::Truncate(_)) {
                let n = node.borrow();
                self.open_ids(open.mount.as_ref())
                    .valid_owner(n.uid, n.gid)?;
            }
        }
        let mut n = node.borrow_mut();
        let seals = n.seals;
        let Content::File(data) = &mut n.content else {
            return Err(Errno(22));
        };
        if state.accepted.is_none() && state.lease.is_none() {
            state.lease = match data.begin_transaction()? {
                Ok(lease) => lease,
                Err(wait) => {
                    return Err(resource_io::memory_error(
                        trames_memory::PageWait::resource(wait).fault(0),
                    ))
                }
            };
        }
        let _transaction = state
            .lease
            .as_ref()
            .map(trames_shared::FileTransactionLease::enter);
        let punch = matches!(
            request,
            FileResize::Allocate {
                mode: PUNCH_KEEP_SIZE,
                ..
            }
        );
        let needs_layout = |length| data.layout_change(length) || (punch && data.mapped_work());
        let accepted = if let Some(accepted) = state.accepted {
            accepted
        } else {
            let old = data.len();
            let length = match request {
                FileResize::Truncate(length) => length,
                FileResize::Allocate {
                    mode: PUNCH_KEEP_SIZE,
                    ..
                } => {
                    if data.shared_file().is_none() && data.tmpfs_file().is_none() {
                        return Err(Errno(95));
                    }
                    // KEEP_SIZE neither grows nor shrinks the object. Punching
                    // is a write even for holes outside the current EOF.
                    if policy::denies_write(seals.unwrap_or_default()) {
                        return Err(Errno(1));
                    }
                    old
                }
                FileResize::Allocate { mode, end, .. } => {
                    if data.shared_file().is_some() || data.tmpfs_file().is_some() {
                        policy::check_allocation(seals.unwrap_or_default(), old, end)?;
                        // shmem validates the requested extent even for
                        // KEEP_SIZE. A range within EOF needs no growth.
                        if mode == 1 && end > old && end > self.file_size_limit.get() {
                            self.file_size_signal.set(true);
                            return Err(Errno(27));
                        }
                    }
                    if mode == 0 {
                        old.max(end)
                    } else {
                        old
                    }
                }
            };
            if length > i64::MAX as u64 {
                return Err(Errno(22));
            }
            if let Some(s) = seals {
                policy::check_size(s, old, length)?;
            }
            if length > old && length > self.file_size_limit.get() {
                self.file_size_signal.set(true);
                return Err(Errno(27));
            }
            if !self.exclusive && needs_layout(length) {
                return self.defer();
            }
            let accepted = AcceptedResize { old, length };
            state.accepted = Some(accepted);
            accepted
        };
        let length = if matches!(request, FileResize::Allocate { mode: 0, .. }) {
            accepted.length.max(data.len())
        } else {
            accepted.length
        };
        if !state.data_done && !self.exclusive && needs_layout(length) {
            return self.defer();
        }
        // This is the original inode's resize ownership. No mapped publisher
        // can appear between layout admission, reserve_range and final EOF.
        if !punch && !state.reserved {
            if let FileResize::Allocate {
                offset,
                length,
                end,
                ..
            } = request
            {
                if let Some(file) = data.tmpfs_file() {
                    file.reserve_tmpfs(offset, end)?;
                } else if let Some(file) = data.shared_file() {
                    file.reserve_range(
                        usize::try_from(offset).map_err(|_| Errno(27))?,
                        usize::try_from(length).map_err(|_| Errno(27))?,
                    )
                    .map_err(storage::host_errno)?;
                } else {
                    // Both fallocate modes must actually reserve the range.
                    // Only the following EOF publication differs.
                    data.reserve_keep_size(offset, end)?;
                }
            }
            state.reserved = true;
        }
        if !state.data_done {
            if !punch && data.growth_charge(length) > available {
                return Err(Errno(28));
            }
            if let FileResize::Allocate {
                mode: PUNCH_KEEP_SIZE,
                offset,
                end,
                ..
            } = request
            {
                data.punch_hole(offset, end)?;
            } else if matches!(request, FileResize::Truncate(_)) || length > accepted.old {
                if !state.synced {
                    if state.sync.is_none() {
                        state.sync = mapped::DataSync::before_truncate(data, length)?;
                    }
                    if let Some(sync) = &mut state.sync {
                        sync.run()?;
                    }
                    state.synced = true;
                }
                data.truncate_after_sync(length)?;
            }
            state.data_done = true;
        }
        if !state.metadata_done {
            let meta = n.file_metadata();
            n.mode = meta.mode
                & !dac::write_mask(
                    meta.mode,
                    self.credentials.has_cap(capabilities::FSETID),
                    || {
                        self.credentials
                            .in_group(self.open_ids(open.mount.as_ref()).visible(true, n.gid))
                    },
                );
            n.times[1] = storage::Timestamp::now();
            n.times[2] = n.times[1];
            state.metadata_done = true;
        }
        let linked = n.links != 0;
        drop(n);
        if linked && !state.checkpointed {
            open.mount
                .as_ref()
                .map_or(self.fs, |m| &m.fs)
                .borrow()
                .checkpoint()?;
        }
        state.checkpointed = true;
        if !state.notified {
            state.notified = true;
            inotify::notify(
                &node,
                inotify::MODIFY,
                open.notification.as_ref().and_then(|c| c.link.as_ref()),
            );
        }
        Ok(())
    }
}
impl Vfs {
    /// CPU-coherent system heap. The original shmem inode travels through
    /// Binder/SCM_RIGHTS, with no separate physical-page or mapping registry.
    pub fn dma_heap_alloc(
        &mut self,
        heap: u32,
        len: u64,
        flags: u32,
        copy: impl FnOnce(u32) -> Result<()>,
    ) -> Result<()> {
        {
            let desc = self.descriptor(heap)?;
            let open = desc.open.borrow();
            let node = open.node.as_ref().ok_or(Errno(25))?.borrow();
            if !matches!(node.content, Content::Device(pseudo::Device::DmaHeap)) {
                return Err(Errno(25));
            }
        }
        if len == 0 || flags & !(O_CLOEXEC | 3) != 0 || flags & 3 == 3 {
            return Err(Errno(22));
        }
        let size = len.checked_add(4095).ok_or(Errno(22))? & !4095;
        if size > i64::MAX as u64 {
            return Err(Errno(12));
        }
        let slot = self.shared_files().reserve()?;
        let mut open = self.memfd_open_with(b"system", 0, trames_memory::anonymous_file)?;
        Self::shared_file_open(&open)?
            .set_len(size as usize)
            .map_err(storage::host_errno)?;
        let shared = Arc::get_mut(&mut open.shared).unwrap();
        shared.flags = (flags & 3).into();
        shared.kind = FdKind::Node(b"/dmabuf:system".to_vec());
        {
            let mut node = shared.node.as_ref().unwrap().borrow_mut();
            node.seals = Some(policy::SEAL | policy::SHRINK | policy::GROW);
            node.mode = 0o100600;
        }
        copy(slot.number())?;
        slot.publish(
            Descriptor {
                open: OpenHandle::new(open),
                cloexec: (flags & O_CLOEXEC != 0).into(),
            },
            self.query.is_none().then_some(&self.fds),
        )?;
        Ok(())
    }
    pub fn dma_buf_sync(&self, fd: u32, flags: u64) -> Result<()> {
        let desc = self.descriptor(fd)?;
        let open = desc.open.borrow();
        if !matches!(&open.kind,FdKind::Node(path) if path == b"/dmabuf:system")
            || open
                .node
                .as_ref()
                .is_none_or(|node| node.borrow().seals.is_none())
        {
            return Err(Errno(25));
        }
        if flags & !7 != 0 || flags & 3 == 0 {
            return Err(Errno(22));
        }
        // Both endpoints access the same coherent pages. No cache flush.
        Ok(())
    }
    pub fn memfd_create(&mut self, name: &[u8], flags: u32) -> Result<u32> {
        validate(name, flags)?;
        self.memfd_publish(name, flags)
    }
    fn memfd_publish(&mut self, name: &[u8], flags: u32) -> Result<u32> {
        self.memfd_publish_with(name, flags, trames_memory::anonymous_file)
    }
    fn memfd_publish_with(
        &mut self,
        name: &[u8],
        flags: u32,
        backing: impl FnOnce(
            trames_shared::SharedBudget,
        ) -> trames_shared::io::Result<trames_shared::SharedFile>,
    ) -> Result<u32> {
        let reservation = self.shared_files().reserve()?;
        let open = self.memfd_open_with(name, flags, backing)?;
        reservation.publish(
            Descriptor {
                open: OpenHandle::new(open),
                cloexec: (flags & 1 != 0).into(),
            },
            self.query.is_none().then_some(&self.fds),
        )
    }
    fn memfd_open_with(
        &mut self,
        name: &[u8],
        flags: u32,
        backing: impl FnOnce(
            trames_shared::SharedBudget,
        ) -> trames_shared::io::Result<trames_shared::SharedFile>,
    ) -> Result<OpenDescription> {
        let mut fs = self.fs.borrow_mut();
        fs.admit_inode()?;
        let inode = fs.next_inode;
        fs.next_inode = inode.checked_add(1).ok_or(Errno(28))?;
        let (permissions, seals) = policy::initial(flags);
        let node = Arc::new(Inode::new(Node {
            identity: 0,
            record_locks: trames_shared::Published::new(),
            whole_locks: trames_shared::Published::new(),
            notifications: inotify::Marks::default(),
            path_hint: Default::default(),
            device: 16,
            // This unpublished inode reserves its actual original quota while
            // the native backing is created without the filesystem lock.
            content: Content::File(storage::FileData::memory(Vec::new())),
            mode: 0o100000 | permissions,
            uid: self.credentials.fsuid,
            gid: self.credentials.fsgid,
            volatile: false,
            inode,
            links: 0,
            times: [storage::Timestamp::now(); 3],
            xattrs: BTreeMap::new(),
            seals: Some(seals),
        }));
        fs.track_inode(&node)?;
        let budget = fs.shared_budget.clone();
        drop(fs);
        let backing = backing(budget).map_err(storage::host_errno)?;
        shared_account::install(&backing, false)?;
        node.borrow_mut().content = Content::File(storage::FileData::Shared(backing));
        let mut target = b"/memfd:".to_vec();
        target.extend_from_slice(name);
        let open = OpenDescription {
            shared: Arc::new(SharedOpenDescription {
                _write_access: None,
                console: Default::default(),
                oom: None,
                sysctl_control: None,
                mount_file: None,
                runtime_file: None,
                socket: None,
                _disk_file: None,
                #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                host_file: None,
                native_image: None,
                mount_resource: trames_shared::Published::new(),
                mount_use: Default::default(),
                directory_mount: Default::default(),
                namespace_resource: None,
                landlock_denied: 0,
                link_credentials: None,
                file_authority: Default::default(),
                epoll_parents: Default::default(),
                socket_namespace: None,
                control: None,
                read_node: None,
                id: self.open_id(),
                owner: (self.credentials.fsuid, self.credentials.fsgid),
                kind: FdKind::Node(target),
                flags: (2).into(),
                file_position: Arc::default(),
                flock: trames_shared::Published::new(),
                ofd_records: Default::default(),
                node: Some(node),
                pipe: None,
                pty: None,
                local: None,
                bridge: None,
                kernel_log: None,
                notification: None,
            }),
            anonymous: None,
            namespace: None,
            mount: None,
        };
        Ok(open)
    }
    /// A managed shared inode capability for native protocol FD translation.
    /// Guest descriptor numbers and guest-selected host paths never cross here.
    pub fn shared_file(&self, fd: u32) -> Result<trames_shared::SharedFile> {
        let open_descriptor = self.descriptor(fd)?;
        let open = open_descriptor.open.borrow();
        Self::shared_file_open(&open)
    }
    pub(super) fn shared_file_open(open: &OpenDescription) -> Result<trames_shared::SharedFile> {
        if !fd_can_read(open.flags.get()) {
            return Err(Errno(9));
        }
        let node = open.node.as_ref().ok_or(Errno(19))?.borrow();
        let Content::File(data) = &node.content else {
            return Err(Errno(19));
        };
        data.shared_file().ok_or(Errno(95))
    }
    pub fn seals(&self, fd: u32, add: Option<u32>) -> Result<u32> {
        if self.host_resources() && add.is_some() {
            let file = self.shared_files().lookup(fd).ok_or(Errno(9))??;
            return match self.host_file_work(FileWork::from_vfs(
                self,
                file.filesystem_target(),
                FileCommand::Seals(add),
            ))? {
                FileValue::Count(value) => Ok(value as u32),
                _ => Err(Errno(5)),
            };
        }
        Self::seals_description(&self.descriptor(fd)?.open, add)
    }
    pub(super) fn seals_description(file: &OpenHandle, add: Option<u32>) -> Result<u32> {
        let mut state = SealState::default();
        let result = Self::seals_description_inner(file, add, &mut state);
        state.notify();
        result
    }
    pub(super) fn seals_description_inner(
        file: &OpenHandle,
        add: Option<u32>,
        state: &mut SealState,
    ) -> Result<u32> {
        if state.done {
            return Ok(0);
        }
        let o = file.borrow();
        if o.flags.get() & O_PATH != 0 {
            return Err(Errno(9));
        }
        let node = o.node.as_ref().ok_or(Errno(22))?;
        let mut n = node.borrow_mut();
        // Named shmem inodes start permanently seal-sealed. Keep their normal
        // filesystem backing and quota even after unlink or a lazy unmount.
        let current = match n.seals {
            Some(seals) => seals,
            None if matches!(n.content, Content::File(_))
                && o.mount
                    .as_ref()
                    .is_some_and(|m| matches!(m.identity.kind, mounts::Kind::Tmpfs)) =>
            {
                1
            }
            None => return Err(Errno(22)),
        };
        let Some(add) = add else { return Ok(current) };
        let next = policy::addition(current, add, matches!(o.flags.get() & 3, 1 | 2), n.mode)?;
        if state.lease.is_none() {
            if let Content::File(data) = &mut n.content {
                state.lease = match data.begin_transaction()? {
                    Ok(lease) => lease,
                    Err(wait) => {
                        return Err(resource_io::memory_error(
                            trames_memory::PageWait::resource(wait).fault(0),
                        ))
                    }
                };
            }
        }
        let _transaction = state
            .lease
            .as_ref()
            .map(trames_shared::FileTransactionLease::enter);
        let accepted = *state.accepted.get_or_insert(next);
        if accepted & !current & policy::WRITE != 0 {
            if let Content::File(storage::FileData::Mapped(mapped)) = &n.content {
                if mapped.has_writers() {
                    return Err(Errno(16));
                }
                if state.sync.is_none() {
                    let Content::File(data) = &n.content else {
                        unreachable!()
                    };
                    state.sync = Some(mapped::DataSync::capture(data, false)?);
                }
                state.sync.as_mut().unwrap().run()?;
            }
        }
        n.seals = Some(accepted);
        state.done = true;
        Ok(0)
    }
}

#[cfg(test)]
mod allocation_tests {
    use super::*;
    #[test]
    fn dma_heap_publishes_fixed_coherent_files_after_successful_copy() {
        let mut v = Vfs::default();
        v.mknod_at(AT_FDCWD, b"/system-heap", 0o20666, 0xf300)
            .unwrap();
        let heap = v.open_at(AT_FDCWD, b"/system-heap", 0, 0).unwrap();
        let mut failed = u32::MAX;
        assert_eq!(
            v.dma_heap_alloc(heap, 1, 2, |fd| {
                failed = fd;
                Err(Errno(14))
            }),
            Err(Errno(14))
        );
        for (len, flags) in [(0, 2), (u64::MAX, 2), (1, 4), (1, 3)] {
            assert_eq!(
                v.dma_heap_alloc(heap, len, flags, |_| Ok(())),
                Err(Errno(22))
            );
        }
        let mut fd = u32::MAX;
        v.dma_heap_alloc(heap, 4097, 2 | O_CLOEXEC, |n| {
            fd = n;
            Ok(())
        })
        .unwrap();
        assert_eq!(fd, failed);
        let alias = v.dup(fd, 0, false).unwrap();
        v.close(fd).unwrap();
        assert_eq!(v.seek(alias, 0, 2).unwrap(), 8192);
        assert_eq!(v.truncate_fd(alias, 0), Err(Errno(1)));
        assert_eq!(v.truncate_fd(alias, 12288), Err(Errno(1)));
        for flags in [1, 2, 3, 5, 6, 7] {
            v.dma_buf_sync(alias, flags).unwrap();
        }
        assert_eq!(v.dma_buf_sync(alias, 4), Err(Errno(22)));
        let memfd = v.memfd_create(b"system", 0).unwrap();
        assert_eq!(v.dma_buf_sync(memfd, 3), Err(Errno(25)));
        v.close(alias).unwrap();
    }
    #[test]
    fn memfd_statfs_is_independent_of_root_and_shared_usage() {
        let mut v = Vfs::default();
        let fd = v.memfd_create(b"anon", 2).unwrap();
        let alias = v.dup(fd, 0, false).unwrap();
        for f in [fd, alias] {
            let data = v.statfs_fd(f).unwrap();
            let words: [u64; 15] = core::array::from_fn(|i| {
                u64::from_le_bytes(data[8 * i..8 * i + 8].try_into().unwrap())
            });
            assert_eq!(&words[..7], &[0x01021994, 4096, 0, 0, 0, 0, 0]);
            assert_eq!(words[10], 32);
            v.write(f, b"x").unwrap();
        }
    }
    #[test]
    fn allocation_preserves_bytes_position_and_shared_quota() {
        let mut v = Vfs::default();
        let quota = 128 * 1024 * 1024;
        v.fs.borrow_mut().shared_budget = trames_shared::SharedBudget::new(quota);
        let fd = v.memfd_create(b"buffer", 2).unwrap();
        v.write(fd, b"existing").unwrap();
        v.allocate_fd(fd, 0, 4096, 4096).unwrap();
        assert_eq!(v.pread(fd, 8, 0).unwrap(), b"existing");
        assert_eq!(v.seek(fd, 0, 1).unwrap(), 8);
        assert_eq!(v.pread(fd, 4, 4096).unwrap(), [0; 4]);
        assert_eq!(v.allocate_fd(fd, 0, 0, 0), Err(Errno(22)));
        assert_eq!(v.allocate_fd(fd, 1, 0, 1), Ok(()));
        assert_eq!(v.seek(fd, 0, 2).unwrap(), 8192);
        assert_eq!(v.allocate_fd(fd, 0, 0, quota as u64 + 1), Err(Errno(28)));
        assert_eq!(v.pread(fd, 8, 0).unwrap(), b"existing");
    }
    #[test]
    fn default_shmem_has_no_implicit_128_mib_quota() {
        let mut v = Vfs::default();
        let before = v.memfd_available();
        let size = 256 * 1024 * 1024;
        let fd = v.memfd_create(b"large", 0).unwrap();
        v.allocate_fd(fd, 0, 0, size).unwrap();
        assert_eq!(v.seek(fd, 0, 2).unwrap(), size);
        assert_eq!(v.memfd_available(), before - size);
        v.pwrite(fd, b"end", size - 3).unwrap();
        assert_eq!(v.pread(fd, 5, size - 5).unwrap(), b"\0\0end");
        v.close(fd).unwrap();
        assert_eq!(v.memfd_available(), before);
    }
    #[test]
    fn foot_sparse_pool_probe_punches_without_charging_512_mib() {
        let mut v = Vfs::default();
        for _ in 0..4 {
            let fd = v.memfd_create(b"foot-shm", 3).unwrap();
            let before = v.memfd_available();
            v.truncate_fd(fd, 512 * 1024 * 1024).unwrap();
            assert_eq!(v.memfd_available(), before);
            v.allocate_fd(fd, PUNCH_KEEP_SIZE, 0, 1).unwrap();
            v.truncate_fd(fd, 8192).unwrap();
            let pages = v.mapping_pages(fd, 0, 8192, true, true).unwrap();
            assert_eq!(v.memfd_available(), before);
            v.pwrite(fd, b"pixels", 4096).unwrap();
            assert!(v.memfd_available() < before);
            assert_eq!(v.pread(fd, 6, 4096).unwrap(), b"pixels");
            v.close(fd).unwrap();
            drop(pages);
            assert_eq!(v.memfd_available(), before);
        }
    }
}

#[cfg(test)]
#[path = "memfd_source_tests.rs"]
mod source_tests;

#[cfg(test)]
mod future_write_tests {
    use super::*;
    use trames_memory::{Memory, Permissions, PAGE_SIZE};
    #[test]
    fn memfd_execute_seals_preserve_mode_and_imply_content_protection() {
        let mut v = Vfs::default();
        assert!(matches!(v.memfd_create(b"conflict", 24), Err(Errno(22))));
        let fd = v.memfd_create(b"noexec", 8).unwrap();
        assert_eq!(v.seals(fd, None), Ok(32));
        assert_eq!(v.chmod_fd(fd, 0o755), Err(Errno(1)));
        v.chmod_fd(fd, 0o600).unwrap();
        v.write(fd, b"ok").unwrap();
        v.seals(fd, Some(1)).unwrap();
        let exec = v.memfd_create(b"exec", 18).unwrap();
        v.write(exec, b"image").unwrap();
        v.seals(exec, Some(32)).unwrap();
        assert_eq!(v.seals(exec, None), Ok(62));
        assert_eq!(v.chmod_fd(exec, 0o600), Err(Errno(1)));
        assert_eq!(v.pwrite(exec, b"x", 0), Err(Errno(1)));
        assert_eq!(v.truncate_fd(exec, 0), Err(Errno(1)));
    }

    #[test]
    fn memfd_grow_seal_returns_only_completed_pages() {
        let mut v = Vfs::default();
        let fd = v.memfd_create(b"short", 2).unwrap();
        v.truncate_fd(fd, 9000).unwrap();
        v.seals(fd, Some(4)).unwrap();
        assert_eq!(v.pwrite(fd, &[1; 8901], 100), Ok(8092));
        assert_eq!(v.pread(fd, 2, 8191).unwrap(), [1, 0]);
        assert_eq!(v.pwrite(fd, &[2; 809], 8192), Err(Errno(1)));
    }

    #[test]
    fn future_write_preserves_old_vma_rights_but_denies_new_write_entries() {
        let mut v = Vfs::default();
        let fd = v.memfd_create(b"android", 3).unwrap();
        v.truncate_fd(fd, PAGE_SIZE).unwrap();
        let mut memory = Memory::default();
        memory
            .map_backed(
                0x1000,
                v.mapping_pages(fd, 0, PAGE_SIZE, true, true).unwrap(),
                true,
                Permissions::RW,
                false,
            )
            .unwrap();
        memory
            .map_backed(
                0x2000,
                v.mapping_pages(fd, 0, PAGE_SIZE, true, false).unwrap(),
                true,
                Permissions {
                    read: true,
                    write: false,
                    execute: false,
                },
                false,
            )
            .unwrap();
        assert_eq!(v.seals(fd, Some(0x10)), Ok(0));
        assert_eq!(v.seals(fd, None), Ok(0x10));
        assert_eq!(v.write(fd, b"new"), Err(Errno(1)));
        assert_eq!(v.pwrite(fd, b"new", 0), Err(Errno(1)));
        assert!(matches!(
            v.mapping_pages(fd, 0, PAGE_SIZE, true, true),
            Err(Errno(1))
        ));
        memory.write(0x1000, b"old").unwrap();
        memory.protect(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.write(0x2000, b"vma").unwrap();
        assert_eq!(v.pread(fd, 3, 0).unwrap(), b"vma");
        let pages = v.mapping_pages(fd, 0, PAGE_SIZE, true, false).unwrap();
        memory
            .map_backed(
                0x3000,
                pages,
                true,
                Permissions {
                    read: true,
                    write: false,
                    execute: false,
                },
                false,
            )
            .unwrap();
        assert!(memory.protect(0x3000, PAGE_SIZE, Permissions::RW).is_err());
        // This seal does not imply GROW/SHRINK. Android sizes a new sealed
        // memfd after sealing it; both operations must remain legal.
        v.truncate_fd(fd, PAGE_SIZE * 2).unwrap();
        v.truncate_fd(fd, PAGE_SIZE).unwrap();
        assert_eq!(v.seals(fd, Some(8)), Err(Errno(16)));
        memory.unmap(0x1000, PAGE_SIZE * 3).unwrap();
        assert_eq!(v.seals(fd, Some(8)), Ok(0));
    }
}

#[cfg(test)]
mod ranges;
