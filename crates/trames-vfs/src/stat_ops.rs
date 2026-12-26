// SPDX-License-Identifier: GPL-3.0-or-later
//! VFS stat ops; original resource and namespace boundaries.
use super::*;

/// Metadata is captured at one resolution. The block count can come from
/// the physical store later; incomplete attributes never reach user memory.
pub(super) struct Attributes {
    pub(super) bytes: [u8; 128],
    #[cfg(any(target_os = "none", test))]
    pub(super) allocation: Option<storage::Blocks>,
}
impl From<[u8; 128]> for Attributes {
    fn from(bytes: [u8; 128]) -> Self {
        Self {
            bytes,
            #[cfg(any(target_os = "none", test))]
            allocation: None,
        }
    }
}
impl Attributes {
    pub(super) fn file(mut bytes: [u8; 128], blocks: storage::Blocks) -> Self {
        match blocks {
            storage::Blocks::Ready(n) => {
                bytes[64..72].copy_from_slice(&n.to_le_bytes());
                bytes.into()
            }
            #[cfg(any(target_os = "none", test))]
            pending => Self {
                bytes,
                allocation: Some(pending),
            },
        }
    }
    pub(super) fn inline(self) -> Option<[u8; 128]> {
        #[cfg(any(target_os = "none", test))]
        if self.allocation.is_some() {
            return None;
        }
        Some(self.bytes)
    }
    pub(super) fn resolve(self) -> Result<[u8; 128]> {
        #[cfg(any(target_os = "none", test))]
        if let Some(blocks) = self.allocation {
            let mut bytes = self.bytes;
            bytes[64..72].copy_from_slice(&blocks.resolve()?.to_le_bytes());
            return Ok(bytes);
        }
        Ok(self.bytes)
    }
    pub(super) fn mapped(mut self, credentials: &Credentials) -> Self {
        self.bytes = credentials.user_namespace.stat(self.bytes);
        self
    }
    fn publish(self, _view: &Vfs, mount: StatMount) -> Result<([u8; 128], StatMount)> {
        #[cfg(any(target_os = "none", test))]
        if self.allocation.is_some() {
            if let Some(query) = &_view.query {
                let work = FileWork::path_stat(_view.file_access().retain(), self, mount);
                query.prepare(|p| &mut p.work, Some(Box::new(work)));
                return query.defer();
            }
        }
        self.resolve().map(|bytes| (bytes, mount))
    }
}

impl Vfs {
    pub(super) fn stat_inode(
        &self,
        inode: &NodeRef,
        mount: Option<&OpenMount>,
    ) -> Result<Attributes> {
        if let Some((m, fs)) = mount.and_then(|m| m.fs.fuse.as_ref().map(|fs| (m, fs))) {
            let query = self.query.as_ref().ok_or(Errno(95))?;
            let pending = fuse::Metadata::stat_inode(self, m, fs, inode.clone())?;
            query.prepare(|p| &mut p.fuse, Some(Box::new(pending)));
            return query.defer();
        }
        if let Some((mut h, backing)) = inode.deferred_stat() {
            h.device = mount
                .filter(|m| m.kind == mounts::Kind::Overlay)
                .map_or(h.device, |m| m.device());
            let ids = self.open_ids(mount);
            if ids.is_mapped() {
                (h.uid, h.gid) = ids.owner(h.uid, h.gid);
            }
            let bytes = h.stat_fields(0, backing.length.load(Ordering::Relaxed));
            return Ok(Attributes::file(bytes, backing.allocation()?));
        }
        let (mut out, directory) = {
            let node = inode.borrow();
            (
                self.stat_node(&node, mount)?,
                node.links != 0 && matches!(node.content, Content::Directory),
            )
        };
        if directory {
            if let Some(proc) = inode
                .proc_node
                .get()
                .filter(|proc| proc.path.ends_with(b"/task"))
            {
                let at = ResolvedPath {
                    directory_inode: None,
                    fuse_entry: None,
                    indexed_position: None,
                    #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                    host_position: None,
                    retained_directory: None,
                    proc_binding: proc.binding.clone(),
                    key: proc.path.clone(),
                    mount: self.mount_for_path(mount),
                };
                if let Some(group) = self.proc_thread_directory(&at) {
                    let ns = self.proc_namespace(&at);
                    let count = group
                        .target
                        .threads()
                        .iter()
                        .filter(|task| ns.local(task.pid()) != 0)
                        .count();
                    out.bytes[20..24].copy_from_slice(&(2 + count as u32).to_le_bytes());
                    return Ok(out);
                }
            }
            // Namespace/checkpoint writers use filesystem -> inode. In
            // particular, never carry the above scalar inode guard into here.
            let (path, mut directories) = {
                let fs = mount.map_or(&self.fs, |m| &m.fs).borrow();
                let path = inode.borrow().path_in(&fs.paths, b"/").or_else(|| {
                    self.pseudo
                        .borrow()
                        .nodes
                        .borrow()
                        .entries
                        .iter()
                        .find(|(_, n)| n.identity == inode.identity)
                        .map(|((_, p), _)| p.clone())
                });
                let mut directories = alloc::collections::BTreeSet::new();
                if let Some(path) = &path {
                    for (name, n) in directory::children(&fs.paths, path) {
                        if n.directory_entry() {
                            directories.insert(name.to_vec());
                        }
                    }
                }
                (path, directories)
            };
            if let Some(path) = path {
                let mut prefix = path.clone();
                if prefix != b"/" {
                    prefix.push(b'/');
                }
                let at = ResolvedPath {
                    directory_inode: None,
                    fuse_entry: None,
                    indexed_position: None,
                    #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                    host_position: None,
                    retained_directory: None,
                    proc_binding: None,
                    key: path,
                    mount: self.mount_for_path(mount),
                };
                // These lookups can re-enter the filesystem. No namespace or
                // inode guard remains, even if a writer is already queued.
                for name in self.mounted_pseudo_children(&at)? {
                    let mut child = prefix.clone();
                    child.extend_from_slice(&name);
                    if self
                        .node(&child)
                        .is_ok_and(|n| matches!(n.borrow().content, Content::Directory))
                    {
                        directories.insert(name);
                    }
                }
                out.bytes[20..24].copy_from_slice(&(2 + directories.len() as u32).to_le_bytes());
            }
        }
        Ok(out)
    }
    pub fn stat_at(&self, dirfd: i32, path: &[u8]) -> Result<[u8; 128]> {
        self.stat_at_flags(dirfd, path, false)
    }
    pub fn stat_at_flags(&self, dirfd: i32, path: &[u8], nofollow: bool) -> Result<[u8; 128]> {
        self.stat_at_with_mount(dirfd, path, nofollow)
            .map(|(stat, _)| stat)
    }
    /// One pathname resolution retains both metadata and its mount identity.
    pub fn stat_at_with_mount(
        &self,
        dirfd: i32,
        path: &[u8],
        nofollow: bool,
    ) -> Result<([u8; 128], u64)> {
        self.statx_at(dirfd, path, nofollow)
            .map(|(stat, mount)| (stat, mount.id))
    }
    pub fn statx_at(
        &self,
        dirfd: i32,
        path: &[u8],
        nofollow: bool,
    ) -> Result<([u8; 128], StatMount)> {
        self.stat_at_raw(dirfd, path, nofollow)
            .and_then(|(stat, mount)| stat.mapped(&self.credentials).publish(self, mount))
    }
    fn stat_at_raw(
        &self,
        dirfd: i32,
        path: &[u8],
        nofollow: bool,
    ) -> Result<(Attributes, StatMount)> {
        let (p, magic) = self.resolve_entry_operation(
            dirfd,
            path,
            !nofollow,
            !nofollow,
            0,
            !nofollow,
            Some(ResolveOperation::Fuse(fuse::PathOperation::Stat)),
            None,
        )?;
        let result = self.stat_fields((p, magic));
        fuse::PathRetry::arm(
            self,
            dirfd,
            path,
            !nofollow,
            !nofollow,
            0,
            !nofollow,
            fuse::PathOperation::Stat,
            None,
            true,
        );
        result
    }
    pub(super) fn stat_resolved(&self, entry: ResolvedEntry) -> Result<([u8; 128], StatMount)> {
        self.stat_fields(entry)
            .and_then(|(stat, mount)| stat.mapped(&self.credentials).publish(self, mount))
    }
    fn stat_fields(&self, (p, magic): ResolvedEntry) -> Result<(Attributes, StatMount)> {
        match magic {
            Some(ResolvedTarget::Descriptor(open)) => {
                let open = open.borrow();
                return self
                    .open_attributes(&open)
                    .map(|stat| (stat, StatMount::for_open(&open)));
            }
            Some(ResolvedTarget::Inode(file)) => {
                let mount = StatMount {
                    id: file.mount.as_ref().map_or(1, |m| m.id),
                    mounted: file.mount.is_some(),
                    is_root: file
                        .mount
                        .as_ref()
                        .is_some_and(|m| Arc::ptr_eq(&file.node, &m.root)),
                };
                return self
                    .stat_inode(
                        &file.node,
                        file.mount.clone().map(OpenMount::Owner).as_ref(),
                    )
                    .map(|stat| (stat, mount));
            }
            None => {}
        }
        let id = p.mount.as_ref().map_or(1, |m| m.id);
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        if let Some(host) = &p.filesystem_ref(self).host {
            if let Some(position) = &p.host_position {
                let stat = position
                    .pin(host, p.filesystem_ref(self), &p.key)?
                    .file
                    .stat()?;
                let is_root = position.known_node().is_some_and(|node| {
                    p.mount
                        .as_ref()
                        .is_some_and(|mount| Arc::ptr_eq(node, &mount.root))
                });
                return Ok((stat.into(), StatMount::mounted(id, is_root)));
            }
            let stat = host.stat_at(&p.key)?;
            let is_root = p
                .mount
                .as_ref()
                .and_then(|m| m.root.host.get())
                .is_some_and(|root| root.matches_stat(&stat));
            return Ok((
                stat.into(),
                StatMount {
                    id,
                    is_root,
                    mounted: p.mount.is_some(),
                },
            ));
        }
        let n = self.node(&p)?;
        let is_root = p
            .mount
            .as_ref()
            .map_or_else(|| p.key == b"/", |m| Arc::ptr_eq(&n, &m.root));
        let mount = p.mount.map(OpenMount::Owner);
        let out = self.stat_inode(&n, mount.as_ref());
        out.map(|stat| {
            (
                stat,
                StatMount {
                    id,
                    is_root,
                    mounted: mount.is_some(),
                },
            )
        })
    }
    pub fn stat_fd(&self, fd: u32) -> Result<[u8; 128]> {
        self.stat_fd_with_mount(fd).map(|(stat, _)| stat)
    }
    /// One membership lookup accepts the original OFD for the entire query.
    pub fn stat_fd_with_mount(&self, fd: u32) -> Result<([u8; 128], u64)> {
        self.statx_fd(fd).map(|(stat, mount)| (stat, mount.id))
    }
    pub fn statx_fd(&self, fd: u32) -> Result<([u8; 128], StatMount)> {
        let descriptor = self.descriptor(fd)?;
        let open = descriptor.open.borrow();
        self.statx_open::<false>(&open)
    }
    pub fn statx_fd_cached(&self, fd: u32) -> Result<([u8; 128], StatMount)> {
        let descriptor = self.descriptor(fd)?;
        let open = descriptor.open.borrow();
        self.statx_open::<true>(&open)
    }
    pub(super) fn statx_open<const CACHED: bool>(
        &self,
        open: &OpenDescription,
    ) -> Result<([u8; 128], StatMount)> {
        if CACHED {
            if let Some(events::SharedControl::FuseFile(file)) = &open.control {
                return file.cached_stat(self);
            }
            if let Some((mount, fs)) = open
                .mount
                .as_ref()
                .and_then(|mount| mount.fs.fuse.as_ref().map(|fs| (mount, fs)))
            {
                if let Some(node) = open.node.as_ref() {
                    return fuse::Metadata::cached_inode(self, mount, fs, node);
                }
            }
        }
        self.open_attributes(open)?
            .mapped(&self.credentials)
            .publish(self, StatMount::for_open(open))
    }
    pub(super) fn namespace_stat(id: u64) -> [u8; 128] {
        let mut stat = [0; 128];
        stat[..8].copy_from_slice(&17u64.to_le_bytes());
        stat[8..16].copy_from_slice(&id.to_le_bytes());
        stat[16..20].copy_from_slice(&0o100444u32.to_le_bytes());
        stat[20..24].copy_from_slice(&1u32.to_le_bytes());
        stat[56..60].copy_from_slice(&4096u32.to_le_bytes());
        stat
    }
    /// Cache operations need the open mode and file type from the same OFD.
    pub(super) fn cache_file_type(&self, open: &OpenDescription, reading: bool) -> Result<u32> {
        self.file_access().cache_file_type(open, reading)
    }
}
impl DataAccess<'_> {
    pub(super) fn cache_file_type(&self, open: &OpenDescription, reading: bool) -> Result<u32> {
        trames_kernel_files::advice::access(open.flags.get(), reading)?;
        if let Some(node) = open.metadata_node() {
            return Ok(node.borrow().mode & 0o170000);
        }
        let stat = self
            .task
            .expect("non-inode cache control")
            .stat_open(open)?;
        Ok(u32::from_le_bytes(stat[16..20].try_into().unwrap()) & 0o170000)
    }
}
impl Vfs {
    pub fn cache_fd_type(&self, fd: u32, reading: bool) -> Result<u32> {
        self.cache_file_type(&self.descriptor(fd)?.open.borrow(), reading)
    }
    pub(super) fn stat_open(&self, o: &OpenDescription) -> Result<[u8; 128]> {
        self.open_attributes(o)?.resolve()
    }
    fn open_attributes(&self, o: &OpenDescription) -> Result<Attributes> {
        if let Some(events::SharedControl::FuseFile(file)) = &o.control {
            let q = self.query.as_ref().ok_or(Errno(95))?;
            q.prepare(|p| &mut p.fuse, Some(Box::new(file.stat(self)?)));
            return q.defer();
        }
        if let Some(namespace) = &o.namespace_resource {
            return Ok(Self::namespace_stat(namespace.id()).into());
        }
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        if let Some(file) = &o.host_file {
            return file.stat().map(Into::into);
        }
        if let Some(image) = &o.native_image {
            let mut stat = [0; 128];
            let info = image.info();
            stat[..8].copy_from_slice(&16u64.to_le_bytes());
            stat[8..16].copy_from_slice(&o.id.to_le_bytes());
            stat[16..20].copy_from_slice(&0o100600u32.to_le_bytes());
            stat[20..24].copy_from_slice(&1u32.to_le_bytes());
            stat[24..28].copy_from_slice(&o.owner.0.to_le_bytes());
            stat[28..32].copy_from_slice(&o.owner.1.to_le_bytes());
            stat[48..56].copy_from_slice(&info.size.to_le_bytes());
            stat[56..60].copy_from_slice(&4096u32.to_le_bytes());
            stat[64..72].copy_from_slice(&info.size.div_ceil(512).to_le_bytes());
            return Ok(stat.into());
        }
        if let Some(n) = o.metadata_node() {
            return DataAccess::stat_source(o, self.stat_inode(&n, o.mount.as_ref())?);
        }
        if matches!(o.kind, FdKind::Terminal) {
            if let Ok(n) = self.node(b"/dev/pts/0") {
                return self.stat_inode(&n, o.mount.as_ref());
            }
        }
        let pid_inode = match &o.control {
            Some(events::SharedControl::Pid(target)) => Some(target.wait_key().inode()),
            _ => None,
        };
        let owner = o
            .socket
            .as_ref()
            .map_or([o.owner.0, o.owner.1], |s| s.inode_owner());
        self.stat_node(
            &Node {
                identity: 0,
                record_locks: trames_shared::Published::new(),
                whole_locks: trames_shared::Published::new(),
                notifications: inotify::Marks::default(),
                path_hint: Default::default(),
                device: if pid_inode.is_some() {
                    pidfd::PIDFS_DEVICE
                } else if o.namespace.is_some() {
                    17
                } else if o.anonymous.is_some() {
                    16
                } else if o.socket.is_some() || o.local.is_some() {
                    5
                } else if o.pipe.is_some() {
                    6
                } else {
                    1
                },
                content: Content::Null,
                mode: if pid_inode.is_some() {
                    0o700
                } else if o.namespace.is_some() {
                    0o100444
                } else if o.anonymous.is_some() {
                    0o600
                } else if let Some(local) = &o.local {
                    0o140000 | local.inode_permissions.load(Ordering::Relaxed)
                } else if o.socket.is_some() {
                    0o140600
                } else if o.pipe.is_some()
                    || matches!(o.kind, FdKind::Stdin | FdKind::Stdout | FdKind::Stderr)
                {
                    0o10600
                } else {
                    0o20666
                },
                inode: pid_inode.unwrap_or_else(|| {
                    o.namespace.as_ref().map_or_else(
                        || o.pipe.as_ref().map_or(o.id, |p| p.pipe.inode),
                        linux_namespace::NamespaceHandle::id,
                    )
                }),
                links: 1,
                uid: owner[0],
                gid: owner[1],
                volatile: false,
                times: [storage::Timestamp::default(); 3],
                xattrs: BTreeMap::new(),
                seals: None,
            },
            None,
        )
    }
}

impl DataAccess<'_> {
    pub(super) fn stat_file(&self, o: &OpenDescription) -> Result<Attributes> {
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        if let Some(file) = &o.host_file {
            return file.stat().map(Into::into);
        }
        let node = o.metadata_node().ok_or(Errno(9))?;
        let stat = self.stat_node(&node.borrow(), o.mount.as_ref())?;
        Self::stat_source(o, stat)
    }
    fn stat_source(o: &OpenDescription, mut stat: Attributes) -> Result<Attributes> {
        if let Some(source) = &o.read_node {
            if let Content::File(data) = &source.borrow().content {
                stat.bytes[48..56].copy_from_slice(&data.len().to_le_bytes());
                return Ok(Attributes::file(stat.bytes, data.allocation()?));
            }
        }
        Ok(stat)
    }
}
