// SPDX-License-Identifier: GPL-3.0-or-later
//! VFS namespace lookup; original resource and namespace boundaries.
use super::*;
impl Vfs {
    pub(super) fn insert(
        &mut self,
        path: impl Into<ResolvedPath>,
        content: Content,
        mode: u32,
    ) -> Result<()> {
        self.insert_entry(path.into(), content, mode, false)
    }
    pub(super) fn insert_entry(
        &mut self,
        path: ResolvedPath,
        content: Content,
        mode: u32,
        exclusive: bool,
    ) -> Result<()> {
        self.insert_node(path, content, mode, exclusive, true, exclusive)
            .map(|_| ())
    }
    pub(super) fn insert_node(
        &mut self,
        path: ResolvedPath,
        content: Content,
        mut mode: u32,
        exclusive: bool,
        _sync_data: bool,
        must_be_absent: bool,
    ) -> Result<NodeRef> {
        let filesystem = path.filesystem(self);
        let _namespace = filesystem.namespace.for_caller()?;
        let path = self.rebase_indexed(path)?;
        if exclusive {
            self.landlock_check_parent(&path, None, landlock::make(mode))?;
        }
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        if let Some(host) = &filesystem.host {
            let node = host.create(
                &filesystem,
                &path,
                &content,
                mode,
                if exclusive { self.umask() } else { 0 },
            )?;
            self.notification_link(&path, &node, true);
            self.notification_entry(
                &path,
                inotify::CREATE,
                0,
                matches!(content, Content::Directory),
            );
            return Ok(node);
        }
        let parent = if path == b"/" {
            None
        } else {
            let i = path.iter().rposition(|b| *b == b'/').ok_or(Errno(2))?;
            let parent = self.node(&ResolvedPath {
                directory_inode: None,
                fuse_entry: None,
                indexed_position: None,
                #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                host_position: None,
                retained_directory: None,
                proc_binding: None,
                key: path[..i.max(1)].to_vec(),
                mount: path.mount.clone(),
            })?;
            if !matches!(parent.borrow().content, Content::Directory) {
                return Err(Errno(20));
            }
            Some(parent)
        };
        let (inherited, xattrs) = {
            let state = parent.as_ref().map(|p| p.borrow());
            acl::inherit(
                state.as_deref(),
                &content,
                &mut mode,
                exclusive,
                self,
                &path,
            )
        };
        let parent_times = directory::EntryTimes::lock(parent.as_deref(), None)?;
        let mut fs = filesystem.borrow_mut();
        if must_be_absent && fs.paths.contains_key(&path.key) {
            return Err(Errno(17));
        }
        let (uid, gid) = path.ids(self).creator(&self.credentials)?;
        fs.admit_inode()?;
        if fs.paths.len() >= fs.limits.nodes {
            return Err(Errno(28));
        }
        let old_next = fs.next_inode;
        let inode = if let Content::File(data) = &content {
            match data.inode() {
                Some(inode) => inode,
                None => match &fs.overlay {
                    Some(overlay) => overlay.allocate_inode()?,
                    None => fs.next_inode,
                },
            }
        } else if let Some(overlay) = &fs.overlay {
            overlay.allocate_inode()?
        } else {
            fs.next_inode
        };
        if inode == fs.next_inode {
            fs.next_inode = fs.next_inode.checked_add(1).ok_or(Errno(28))?;
        }
        // Ordinary namespace publication defers object durability to the
        // original explicit sync/checkpoint/close boundary, including overlays.
        let now = storage::Timestamp::now();
        let node = Arc::new(Inode::new(Node {
            identity: 0,
            record_locks: trames_shared::Published::new(),
            whole_locks: trames_shared::Published::new(),
            notifications: inotify::Marks::default(),
            path_hint: Default::default(),
            device: path
                .mount
                .as_ref()
                .map_or(0xfd01, |m| m.root.borrow().device),
            content,
            mode,
            uid,
            gid: inherited.unwrap_or(gid),
            volatile: false,
            inode,
            links: 1,
            times: [now; 3],
            xattrs,
            seals: None,
        }));
        fs.track_inode(&node)?;
        fs.paths.insert(path.key.clone(), node.clone());
        if let Err(e) = parent_times.commit(now, || fs.checkpoint()) {
            fs.paths.remove(&path.key);
            let previous = fs.inodes.len() - 1;
            fs.rollback_inodes(previous);
            fs.next_inode = old_next;
            return Err(e);
        }
        if let Content::File(data) = &mut node.borrow_mut().content {
            data.orphan(false);
        }
        drop(fs);
        drop(parent_times);
        self.notification_link(&path, &node, true);
        // Resolving the notification parent takes a filesystem read guard.
        // Release the inode guard first: overlay publication holds the
        // backing filesystem for writing before updating individual inodes.
        let directory = matches!(node.borrow().content, Content::Directory);
        self.notification_entry(&path, inotify::CREATE, 0, directory);
        Ok(node)
    }
    pub(super) fn node<P: PathArg + ?Sized>(&self, path: &P) -> Result<NodeRef> {
        let key = path.key();
        if let Some(query) = &self.query {
            // Every implemented mount uses original shared inode/topology
            // resources. Admission follows the actual node/provider, not a
            // filesystem-name whitelist (which used to exclude mqueue roots).
            query.pin_mount(path.mount());
        }
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        if let Some(position) = path.host_position() {
            let fs = path
                .mount()
                .map_or_else(|| self.fs.clone(), |mount| mount.fs.clone());
            return Ok(position
                .pin(fs.host.as_ref().ok_or(Errno(5))?, &fs, key)?
                .node
                .clone());
        }
        if let Some(position) = path.indexed_position() {
            return position.node(path.mount().map_or(&self.fs, |mount| &mount.fs));
        }
        if let Some(directory) = path.retained_directory().or_else(|| path.directory_inode()) {
            if let Some(fs) = path.mount().and_then(|mount| mount.fs.fuse.as_ref()) {
                fs.check(&self.credentials)?;
            }
            return Ok(directory.clone());
        }
        if path
            .mount()
            .is_some_and(|m| m.kind == mounts::Kind::Cgroup && m.root.borrow().links == 0)
        {
            return Err(Errno(19));
        }
        if let Some((mount, fs)) = path
            .mount()
            .and_then(|mount| mount.fs.fuse.as_ref().map(|fs| (mount, fs)))
        {
            fs.check(&self.credentials)?;
            return if path.key() == mount.root_path_view().as_ref() {
                Ok(mount.root.clone())
            } else {
                Err(Errno(95))
            };
        }
        if self.uses_pseudo(path) {
            if key == b"/proc" || key.starts_with(b"/proc/") {
                self.proc_accessed.set(true);
                let demand = ProcRefresh::for_path(key);
                let previous = self.proc_refresh.get();
                self.proc_refresh.set(if previous.descriptors() {
                    previous.merge(demand)
                } else {
                    demand
                });
            }
            if let Some(node) = self.pseudo_node(path)? {
                return Ok(node);
            }
        }
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        if let Some(mount) = path.mount() {
            if let Some(host) = &mount.fs.host {
                return host.lookup(&mount.fs, key);
            }
        }
        let filesystem = path.mount().map_or(&self.fs, |m| &m.fs);
        let fs = filesystem.borrow();
        if let Some(node) = fs.paths.cached(key) {
            return Ok(node);
        }
        let overlay = fs.overlay.clone();
        drop(fs);
        overlay.ok_or(Errno(2))?.lookup_new(filesystem, key)
    }
    pub(super) fn descriptor(&self, fd: u32) -> Result<Descriptor> {
        if let Some(query) = &self.query {
            return query.descriptor(fd);
        }
        self.fds.lookup(fd)
    }
    pub(super) fn rebase_indexed(&self, mut path: ResolvedPath) -> Result<ResolvedPath> {
        if let Some(position) = &path.indexed_position {
            path.key = position.key(&path.filesystem(self))?;
        }
        Ok(path)
    }
    pub fn allocated_bytes(&self) -> u64 {
        Self::filesystem_used_bytes(&self.fs.borrow())
    }
    pub fn cwd(&self) -> Result<Vec<u8>> {
        self.display().cwd()
    }
    pub(super) fn cwd_name<const GETCWD: bool>(
        &self,
        paths: &fs_context::Paths,
    ) -> Result<Vec<u8>> {
        self.display().cwd_name::<GETCWD>(paths)
    }
}
impl PathDisplay<'_> {
    pub(super) fn pseudo_path(&self, node: &NodeRef) -> Option<Vec<u8>> {
        if let Some(task) = self.task {
            task.pseudo.borrow().path_of(node)
        } else {
            self.nodes.as_ref()?.borrow().path_of(node)
        }
    }
    pub fn cwd(&self) -> Result<Vec<u8>> {
        self.cwd_name::<false>(&self.paths.borrow())
    }
    pub(super) fn cwd_name<const GETCWD: bool>(
        &self,
        paths: &fs_context::Paths,
    ) -> Result<Vec<u8>> {
        let location = self.location(paths.cwd_node.as_ref().ok_or(Errno(2))?, &paths.cwd_mount)?;
        self.render_path::<GETCWD>(&location, &self.root_location_in(paths)?)
    }
    pub(super) fn path_of(&self, node: &NodeRef) -> Result<Vec<u8>> {
        if let Some(path) = self.pseudo_path(node) {
            return Ok(path);
        }
        let fs = self.fs.borrow();
        let result = node.borrow().path_in(&fs.paths, b"/").ok_or(Errno(2));
        result
    }
}
impl Vfs {
    pub fn regular_file_fd(&self, fd: u32) -> Result<bool> {
        Ok(self.descriptor(fd)?.open.borrow().is_regular_file())
    }
    pub fn fd_kind(&self, fd: u32) -> Result<FdKind> {
        Ok(self.descriptor(fd)?.open.borrow().kind.clone())
    }
    /// Internal OFD identity for retained owner-side wait validation.
    pub fn open_description_identity(&self, fd: u32) -> Result<OfdIdentity> {
        Ok(OfdIdentity::new(&self.descriptor(fd)?.open.borrow().shared))
    }
    pub fn matches_open_description(&self, fd: u32, identity: &OfdIdentity) -> bool {
        self.descriptor(fd)
            .is_ok_and(|d| identity.matches(&d.open.borrow().shared))
    }
    pub(super) fn is_directory<P: PathArg + ?Sized>(&self, path: &P) -> bool {
        self.node(path)
            .is_ok_and(|n| matches!(n.borrow().content, Content::Directory))
    }
    pub(super) fn base(&self, dirfd: i32) -> Result<ResolvedPath> {
        self.path_base(dirfd, None)
    }
    pub(super) fn path_base(
        &self,
        dirfd: i32,
        accepted: Option<&Descriptor>,
    ) -> Result<ResolvedPath> {
        let path = if dirfd == AT_FDCWD {
            let paths = self.context.paths.borrow();
            self.location(paths.cwd_node.as_ref().ok_or(Errno(2))?, &paths.cwd_mount)?
        } else {
            let o_descriptor = accepted
                .cloned()
                .map_or_else(|| self.descriptor(dirfd as u32), Ok)?;
            let o = o_descriptor.open.borrow();
            let n = o.node.as_ref().ok_or(Errno(20))?;
            if !matches!(n.borrow().content, Content::Directory) {
                return Err(Errno(20));
            }
            self.location(n, &self.mount_for_path(o.mount.as_ref()))?
        };
        if path
            .proc_binding
            .as_ref()
            .and_then(|p| p.at(&path, self.proc_namespace(&path).id()))
            .is_some_and(|p| !p.target.present())
        {
            return Err(Errno(3));
        }
        Ok(path)
    }
    pub fn resolve(&self, dirfd: i32, path: &[u8]) -> Result<ResolvedPath> {
        self.resolve_final(dirfd, path, true)
    }
    pub(super) fn check_resolve_mount(
        from: &ResolvedPath,
        to: &ResolvedPath,
        policy: Resolve,
    ) -> Result<()> {
        if policy.no_xdev() && from.mount.as_ref().map(|m| m.id) != to.mount.as_ref().map(|m| m.id)
        {
            return Err(Errno(18));
        }
        Ok(())
    }
    pub(super) fn is_proc_magic_link(&self, at: &ResolvedPath) -> bool {
        if !self.uses_pseudo(at) {
            return false;
        }
        let Some(rest) = at.strip_prefix(b"/proc/") else {
            return false;
        };
        let parts: Vec<_> = rest.split(|b| *b == b'/').collect();
        let tail = match parts.as_slice() {
            [_, b"task", _, tail @ ..] => tail,
            [_, tail @ ..] => tail,
            _ => return false,
        };
        matches!(tail, [b"cwd" | b"root" | b"exe"] | [b"fd" | b"ns", _])
            && self
                .node(at)
                .is_ok_and(|n| matches!(n.borrow().content, Content::Symlink(_)))
    }
    /// Observe the actual traversal, including cwd/dirfd, symlinks and failed
    /// lookups of newly created process directories. A textual prefix check
    /// would miss aliases such as /dev/fd and links into another process's proc.
    pub fn accesses_proc(&self, dirfd: i32, path: &[u8]) -> bool {
        self.proc_observation(dirfd, path).is_some()
    }
    /// The last actual proc traversal identifies the data dependency even when
    /// lookup fails (e.g. missing /proc/sys keys). Missing process directories
    /// first refresh identities; the caller re-probes the final data dependency
    /// after publishing newly-created tasks.
    pub fn proc_observation(&self, dirfd: i32, path: &[u8]) -> Option<ProcRefresh> {
        self.observe_proc(|vfs| vfs.resolve(dirfd, path)).1
    }
    /// Observe the actual operation when its result can be prepared before a
    /// possible proc refresh. Ordinary paths then need no discovery-only walk.
    /// A caller that refreshes proc must repeat the query before publishing it.
    pub fn observe_proc<T>(&self, operation: impl FnOnce(&Self) -> T) -> (T, Option<ProcRefresh>) {
        self.proc_accessed.set(false);
        self.proc_refresh.set(ProcRefresh::Independent);
        let result = operation(self);
        let demand = self
            .proc_accessed
            .replace(false)
            .then(|| self.proc_refresh.get());
        (result, demand)
    }
    pub fn resolve_final(
        &self,
        dirfd: i32,
        path: &[u8],
        follow_final: bool,
    ) -> Result<ResolvedPath> {
        self.resolve_entry(dirfd, path, follow_final, false)
            .map(|entry| entry.0)
    }
    pub(super) fn metadata_target(
        &self,
        dirfd: i32,
        path: &[u8],
        follow: bool,
    ) -> Result<MetadataTarget> {
        if let Some(target) = self
            .query
            .as_ref()
            .filter(|query| query.metadata_call)
            .and_then(|query| query.resource_metadata.borrow_mut().take())
        {
            return Ok(*target);
        }
        // Metadata calls have one pathname operand. Retain it only after an
        // actual suspension, rather than allocating an operand map on every
        // ordinary chmod/chown/utimens call.
        let accepted = self
            .query
            .as_ref()
            .filter(|q| q.metadata_call)
            .and_then(|q| q.metadata_entry.borrow_mut().take());
        let entry = if let Some(entry) = accepted {
            *entry
        } else {
            // Initial namespace admission already selected the native executor.
            // Per-component scheduling advice belongs to a resumed cold walk.
            let operation = self
                .query
                .as_ref()
                .filter(|q| q.metadata_call)
                .map(|_| ResolveOperation::Fuse(fuse::PathOperation::ResolveEntry));
            self.resolve_entry_operation(dirfd, path, follow, true, 0, false, operation, None)?
        };
        self.metadata_target_resolved(entry)
    }
    pub(super) fn metadata_retry(&self, target: Option<MetadataTarget>) -> MetadataRetry<'_> {
        MetadataRetry {
            target,
            slot: self
                .query
                .as_ref()
                .filter(|query| query.metadata_call)
                .map(|query| &query.resource_metadata),
        }
    }
    pub(super) fn metadata_target_resolved(
        &self,
        (path, magic): ResolvedEntry,
    ) -> Result<MetadataTarget> {
        let magic = match magic {
            Some(ResolvedTarget::Inode(file)) => Some(file),
            Some(ResolvedTarget::Descriptor(open)) => Some(self.proc_open_node(&open, &path)?),
            None => None,
        };
        if let Some(file) = &magic {
            Ok(MetadataTarget {
                path: ResolvedPath {
                    directory_inode: None,
                    fuse_entry: None,
                    indexed_position: None,
                    #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                    host_position: None,
                    retained_directory: None,
                    proc_binding: None,
                    key: file.label.clone(),
                    mount: file.mount.clone(),
                },
                node: file.node.clone(),
                _magic: magic,
            })
        } else {
            let node = self.node(&path)?;
            Ok(MetadataTarget {
                path,
                node,
                _magic: None,
            })
        }
    }
    pub(super) fn resolve_entry(
        &self,
        dirfd: i32,
        path: &[u8],
        follow_final: bool,
        retain_magic: bool,
    ) -> Result<ResolvedEntry> {
        self.resolve_entry_policy(dirfd, path, follow_final, retain_magic, 0, false)
    }
    pub(super) fn resolve_entry_policy(
        &self,
        dirfd: i32,
        path: &[u8],
        follow_final: bool,
        retain_magic: bool,
        policy: u64,
        stop_magic: bool,
    ) -> Result<ResolvedEntry> {
        self.resolve_entry_operation(
            dirfd,
            path,
            follow_final,
            retain_magic,
            policy,
            stop_magic,
            None,
            None,
        )
    }
    #[allow(clippy::too_many_arguments)]
    pub(super) fn resolve_entry_operation(
        &self,
        dirfd: i32,
        path: &[u8],
        follow_final: bool,
        retain_magic: bool,
        policy: u64,
        stop_magic: bool,
        operation: Option<ResolveOperation<'_>>,
        accepted: Option<&Descriptor>,
    ) -> Result<ResolvedEntry> {
        // A topology call can resolve multiple operands. Once accepted, each
        // operand remains an object capability while a later operand waits.
        let paths = if operation.is_none() {
            self.query
                .as_ref()
                .and_then(|query| query.topology_paths.as_deref())
        } else {
            None
        };
        let key = paths.as_ref().map(|paths| {
            let mut paths = paths.borrow_mut();
            let operand = paths.cursor;
            paths.cursor += 1;
            namespace_work::PathKey::new(
                operand,
                dirfd,
                path,
                follow_final,
                retain_magic,
                policy,
                stop_magic,
            )
        });
        if let Some(paths) = &paths {
            if let Some(entry) = paths.borrow().accepted.get(key.as_ref().unwrap()) {
                return entry.clone();
            }
        }
        let operation = operation.or_else(|| {
            paths.as_ref().map(|paths| {
                ResolveOperation::ResumeFuse(
                    fuse::PathOperation::ResolveEntry,
                    paths.borrow().native,
                )
            })
        });
        let walk = self.start_path_walk(
            dirfd,
            path,
            follow_final,
            retain_magic,
            policy,
            stop_magic,
            accepted,
        );
        let result = walk
            .and_then(|walk| self.resolve_walk(walk, operation))
            .and_then(|entry| {
                if paths.is_some() {
                    self.pin_topology_entry(entry)
                } else {
                    Ok(entry)
                }
            });
        match operation {
            Some(ResolveOperation::Fuse(op) | ResolveOperation::ResumeFuse(op, _))
                if result.is_err() =>
            {
                fuse::PathRetry::arm(
                    self,
                    dirfd,
                    path,
                    follow_final,
                    retain_magic,
                    policy,
                    stop_magic,
                    op,
                    accepted,
                    false,
                );
            }
            Some(ResolveOperation::CaptureFuse(captured)) => {
                if let Some(plan) = captured.borrow_mut().as_mut() {
                    plan.arm_retry(|| {
                        fuse::PathRetry::capture(
                            self,
                            dirfd,
                            path,
                            follow_final,
                            retain_magic,
                            policy,
                            stop_magic,
                            fuse::PathOperation::ResolveDirectory,
                            accepted,
                        )
                    });
                }
            }
            _ => (),
        }
        if let Some(paths) = paths {
            if result.is_ok() {
                paths
                    .borrow_mut()
                    .accepted
                    .insert(key.unwrap(), result.clone());
            } else {
                paths.borrow_mut().pending = key;
            }
        }
        result
    }
    pub(super) fn pin_topology_entry(&self, mut entry: ResolvedEntry) -> Result<ResolvedEntry> {
        if entry.1.is_none() {
            let node = self.node(&entry.0)?;
            #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
            let native = entry.0.filesystem_ref(self).host.is_some();
            #[cfg(not(all(feature = "hostfs", any(unix, target_os = "none"))))]
            let native = false;
            // A named host walk already retains its accepted native position.
            // Its projected cache need not exist in the mount's owner index.
            // Reconstructing that path loses the operand with ENOENT.
            if node.fuse_leaf.get().is_none() && !native {
                entry.0 = self.location(&node, &entry.0.mount)?;
            }
            // This is an accepted mount operand, which may also name an
            // ordinary file. Keep its inode even when a second operand waits.
            entry.0.directory_inode = Some(node);
        }
        Ok(entry)
    }
    #[allow(clippy::too_many_arguments)]
    pub(super) fn start_path_walk(
        &self,
        dirfd: i32,
        path: &[u8],
        follow_final: bool,
        retain_magic: bool,
        policy: u64,
        stop_magic: bool,
        accepted: Option<&Descriptor>,
    ) -> Result<PathWalk> {
        self.begin_proc_query();
        open::validate_path(path).map_err(Errno::open)?;
        let policy = Resolve::new(policy).map_err(Errno::open)?;
        let scoped = policy.scoped();
        let sequence = scoped.then(|| self.path_sequence());
        let climbed = false;
        let base = if policy.needs_base(path[0] == b'/') {
            Some(self.path_base(dirfd, accepted)?)
        } else {
            None
        };
        let boundary = scoped.then(|| base.as_ref().unwrap().clone());
        if path[0] == b'/' {
            policy.leave_base().map_err(Errno::open)?;
        }
        let root = if policy.in_root() {
            boundary.clone().unwrap()
        } else {
            self.root_location()?
        };
        let current = if path[0] == b'/' {
            root.clone()
        } else {
            base.unwrap()
        };
        let parts = open::split_path(path);
        let trailing = path.last() == Some(&b'/');
        let links = 0;
        Ok(PathWalk {
            retry: None,
            root,
            current,
            boundary,
            parts,
            trailing,
            follow_final,
            retain_magic,
            policy,
            stop_magic,
            sequence,
            climbed,
            links,
            credentials: None,
            follow_start: path[0] == b'/',
        })
    }
    pub(super) fn directory_resolved(
        &self,
        (path, target): ResolvedEntry,
    ) -> Result<(ResolvedPath, NodeRef)> {
        let (path, node) = match target {
            Some(ResolvedTarget::Inode(file)) => {
                if path.host_position_present() || path.indexed_position.is_some() {
                    if !matches!(file.node.borrow().content, Content::Directory) {
                        return Err(Errno(20));
                    }
                    return Ok((path, file.node));
                }
                (self.location(&file.node, &file.mount)?, file.node)
            }
            Some(ResolvedTarget::Descriptor(open)) => {
                let file = self.proc_open_node(&open, &path)?;
                (self.location(&file.node, &file.mount)?, file.node)
            }
            None => {
                let node = self.node(&path)?;
                (path, node)
            }
        };
        if !matches!(node.borrow().content, Content::Directory) {
            return Err(Errno(20));
        }
        Ok((path, node))
    }
    pub(super) fn filesystem_native_work(fs: &FsHandle) -> bool {
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        if fs.host.is_some() {
            return true;
        }
        fs.borrow().disk.is_some() || fs.has_overlay()
    }
    pub(super) fn path_native_work(&self, path: &ResolvedPath) -> bool {
        Self::filesystem_native_work(path.filesystem_ref(self))
    }
    pub(super) fn entry_native_work(&self, (path, target): &ResolvedEntry) -> bool {
        match target {
            Some(ResolvedTarget::Descriptor(open)) => {
                let open = open.borrow();
                #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                if open.host_file.is_some() {
                    return true;
                }
                open.mount
                    .as_ref()
                    .is_some_and(|mount| Self::filesystem_native_work(&mount.fs))
            }
            Some(ResolvedTarget::Inode(file)) => file
                .mount
                .as_ref()
                .is_some_and(|mount| Self::filesystem_native_work(&mount.fs)),
            None => self.path_native_work(path),
        }
    }
    // A bind of the root directory can enter the indexed walk with a
    // pinned directory inode. Its synthetic mountpoints still come from
    // the same provider as an ordinary walk. An archive may contain empty
    // directories at those names, with different inode and mount identity.
    fn descend_indexed(
        &self,
        position: &path_position::Position,
        child: &mut ResolvedPath,
        name: &[u8],
    ) -> Result<()> {
        if (matches!(child.key.as_slice(), b"/proc" | b"/sys") || child.starts_with(b"/dev/"))
            && self.uses_pseudo(child)
        {
            if let Some(node) = self.pseudo_node(child)? {
                child.directory_inode = Some(node);
                return Ok(());
            }
        }
        child.indexed_position = Some(position.child(name)?);
        Ok(())
    }
    pub(super) fn resolve_walk(
        &self,
        walk: PathWalk,
        operation: Option<ResolveOperation<'_>>,
    ) -> Result<ResolvedEntry> {
        self.resolve_walk_permission(walk, operation, false)
    }
    pub(super) fn resolve_walk_permission(
        &self,
        walk: PathWalk,
        operation: Option<ResolveOperation<'_>>,
        mut permission_checked: bool,
    ) -> Result<ResolvedEntry> {
        let PathWalk {
            retry,
            root,
            mut current,
            boundary,
            mut parts,
            trailing,
            follow_final,
            retain_magic,
            policy,
            stop_magic,
            sequence,
            mut climbed,
            mut links,
            credentials: _,
            follow_start,
        } = walk;
        if follow_start {
            current = self.follow_mounts(current)?;
            Self::check_resolve_mount(&root, &current, policy)?;
        }
        loop {
            if let Some(ResolveOperation::ResumeFuse(operation, native)) = operation {
                if current.indexed_position.is_none() && !current.host_position_present() {
                    if let Some(node) = &current.directory_inode {
                        if !node.borrow().volatile
                            && current.mount.as_ref().is_none_or(|m| m.fs.fuse.is_none())
                        {
                            current.indexed_position =
                                Some(path_position::Position::inode(node.clone()));
                        }
                    }
                }
                // Scheduling advice has no lookup or filesystem effect. Stop
                // before an ordinary native path stage, retaining the original
                // current directory and unconsumed components for its executor.
                #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                let anchored = current.host_position.is_some()
                    || current.indexed_position.is_some() && self.path_native_work(&current);
                #[cfg(not(all(feature = "hostfs", any(unix, target_os = "none"))))]
                let anchored =
                    current.indexed_position.is_some() && self.path_native_work(&current);
                let next = if let Some(part) = parts.front().filter(|p| {
                    // Scheduling advice cannot form a grandchild of an
                    // unresolved indexed component. Let the ordinary node
                    // lookup below report ENOENT/ENOTDIR first.
                    !anchored
                        && current
                            .indexed_position
                            .as_ref()
                            .is_none_or(|position| position.known_node().is_some())
                        && p.as_slice() != b"."
                        && p.as_slice() != b".."
                }) {
                    let mut next = current.clone();
                    if next != b"/" {
                        next.push(b'/');
                    }
                    next.extend_from_slice(part);
                    if let Some(position) = &current.indexed_position {
                        self.descend_indexed(position, &mut next, part)?;
                    }
                    Some(self.follow_mounts(next)?)
                } else {
                    None
                };
                let owner = self.path_owner_work(&current)
                    || next.as_ref().is_some_and(|next| self.path_owner_work(next));
                let host = !native
                    && (self.path_native_work(&current)
                        || next
                            .as_ref()
                            .is_some_and(|next| self.path_native_work(next)));
                if owner || host {
                    let query = self.query.as_ref().unwrap();
                    let continuation = Some(Box::new((
                        PathWalk {
                            retry,
                            root,
                            current,
                            boundary,
                            parts,
                            trailing,
                            follow_final,
                            retain_magic,
                            policy,
                            stop_magic,
                            sequence,
                            climbed,
                            links,
                            credentials: Some(Box::new(self.credentials.clone())),
                            follow_start: false,
                        },
                        operation,
                    )));
                    if owner {
                        query.prepare(|p| &mut p.owner_continuation, continuation);
                    } else {
                        query.prepare(|p| &mut p.continuation, continuation);
                    }
                    return query.defer();
                }
            }
            let Some(part) = parts.pop_front() else { break };
            let parent_node = self.node(&current)?;
            #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
            if let Some(position) = &current.host_position {
                let fs = current.filesystem_ref(self);
                position
                    .pin(fs.host.as_ref().ok_or(Errno(5))?, fs, &current.key)?
                    .file
                    .refresh_permissions(&parent_node)?;
            }
            let n = parent_node.borrow();
            if !matches!(n.content, Content::Directory) {
                return Err(Errno(20));
            }
            if !permission_checked {
                if let Some((mount, fs)) = current
                    .mount
                    .as_ref()
                    .and_then(|m| m.fs.fuse.as_ref().map(|fs| (m, fs)))
                    .filter(|(_, fs)| fs.local_permissions() || !fs.connection.initialized())
                {
                    let resume = match operation {
                        Some(ResolveOperation::Fuse(op)) => Some((op, false)),
                        Some(ResolveOperation::ResumeFuse(op, native)) => Some((op, native)),
                        _ => None,
                    };
                    if let Some((op, native)) = resume {
                        if fs.permission_refresh(&parent_node, &self.credentials, 1) {
                            drop(n);
                            parts.push_front(part);
                            let mut pending = fuse::Metadata::search_permission(
                                self,
                                &mount.shared,
                                fs,
                                parent_node.clone(),
                                PathWalk {
                                    retry,
                                    root,
                                    current: current.clone(),
                                    boundary,
                                    parts,
                                    trailing,
                                    follow_final,
                                    retain_magic,
                                    policy,
                                    stop_magic,
                                    sequence,
                                    climbed,
                                    links,
                                    credentials: Some(Box::new(self.credentials.clone())),
                                    follow_start: false,
                                },
                                op,
                                native,
                            )?;
                            if let fuse::PathOperation::Open(flags) = op {
                                // Reserve/publication state must exist before
                                // an early parent-permission daemon wait.
                                pending.prepare_open(
                                    self.open_id(),
                                    mount.shared.clone(),
                                    current.key.clone(),
                                    flags,
                                    0,
                                    self.credentials.open_identity(),
                                );
                            }
                            let query = self.query.as_ref().ok_or(Errno(95))?;
                            query.prepare(|p| &mut p.fuse, Some(Box::new(pending)));
                            return query.defer();
                        }
                    }
                }
            }
            permission_checked = false;
            if !self.allowed_on(&n, 1, &current)
                && !current.mount.as_ref().is_some_and(|m| m.fs.fuse.is_some())
            {
                return Err(Errno(13));
            }
            let parent_owner = current.ids(self).visible(false, n.uid);
            let parent_mode = n.mode;
            drop(n);
            if part == b"." {
                continue;
            }
            if part == b".." {
                if let Some(seq) = sequence {
                    climbed = true;
                    if seq as u32 != 0 || self.path_sequence() != seq {
                        return Err(Errno(11));
                    }
                }
                if boundary.as_ref() == Some(&current) {
                    policy.leave_base().map_err(Errno::open)?;
                    continue;
                }
                let parent = self.parent_location_in(&current, &root)?;
                Self::check_resolve_mount(&current, &parent, policy)?;
                current = parent;
                continue;
            }
            if current.retained_directory.is_some() {
                return Err(Errno(2));
            }
            if part.len() > 255 {
                return Err(Errno(if self.proc_directory_tree(&current) {
                    2
                } else {
                    36
                }));
            }
            let parent = current.clone();
            if current != b"/" {
                current.push(b'/');
            }
            current.extend_from_slice(&part);
            if let Some(position) = &parent.indexed_position {
                self.descend_indexed(position, &mut current, &part)?;
            }
            #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
            if let Some(position) = &parent.host_position {
                current.host_position = Some(position.child(&part)?);
            }
            if current.len() >= MAX_PATH {
                return Err(Errno(36));
            }
            current = self.follow_mounts(current)?;
            self.bind_proc_path(&mut current)?;
            Self::check_resolve_mount(&parent, &current, policy)?;
            if let Some(operation) = operation {
                if let Some((m, fs)) = current
                    .mount
                    .as_ref()
                    .and_then(|m| m.fs.fuse.as_ref().map(|fs| (m, fs)))
                {
                    // One daemon-owned component suspends the same VFS walk.
                    // A bind mount's root may be a non-root FUSE directory.
                    if current.key.as_slice() != m.root_path_view().as_ref() {
                        let operation = match operation {
                            ResolveOperation::CaptureFuse(captured) => {
                                let mut names = parts;
                                names.push_front(part);
                                let plan = fuse::PathPlan::root(m, fs, names, trailing)
                                    .at_directory(parent_node.clone());
                                *captured.borrow_mut() = Some(plan.with_walk(PathWalk {
                                    retry,
                                    root,
                                    current: parent,
                                    boundary,
                                    parts: VecDeque::new(),
                                    trailing: true,
                                    follow_final: true,
                                    retain_magic: true,
                                    policy,
                                    stop_magic: false,
                                    sequence,
                                    climbed,
                                    links,
                                    credentials: Some(Box::new(self.credentials.clone())),
                                    follow_start: false,
                                }));
                                return Ok((current, None));
                            }
                            ResolveOperation::Fuse(operation)
                            | ResolveOperation::ResumeFuse(operation, _) => operation,
                        };
                        let query = self.query.as_ref().ok_or(Errno(95))?;
                        let open = if let fuse::PathOperation::Open(flags) = operation {
                            let mut path = current.key.clone();
                            for part in &parts {
                                path.push(b'/');
                                path.extend_from_slice(part);
                            }
                            let denied = if flags & O_PATH == 0
                                && self.credentials.landlock.fs_mask() != 0
                            {
                                let root = ResolvedPath {
                                    key: m.root_path(),
                                    mount: Some(m.clone()),
                                    directory_inode: None,
                                    fuse_entry: None,
                                    indexed_position: None,
                                    #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                                    host_position: None,
                                    retained_directory: None,
                                    proc_binding: None,
                                };
                                // Daemon-backed leaf rules are unavailable until FUSE
                                // publishes stable identities to the guest inode table.
                                self.landlock_denied(
                                    &root,
                                    None,
                                    landlock::READ_FILE
                                        | landlock::WRITE_FILE
                                        | landlock::READ_DIR
                                        | landlock::TRUNCATE
                                        | landlock::MAKE_REG,
                                )?
                            } else {
                                0
                            };
                            Some((path, flags, denied))
                        } else {
                            None
                        };
                        let selected_mount = m.clone();
                        let selected_fs = fs.clone();
                        let mut pending = fuse::Metadata::lookup(
                            self,
                            &selected_mount,
                            &selected_fs,
                            parent_node.clone(),
                            part,
                            PathWalk {
                                retry,
                                root,
                                current,
                                boundary,
                                parts,
                                trailing,
                                follow_final,
                                retain_magic,
                                policy,
                                stop_magic,
                                sequence,
                                climbed,
                                links,
                                credentials: Some(Box::new(self.credentials.clone())),
                                follow_start: false,
                            },
                            parent,
                            operation,
                        )?;
                        if let Some((path, flags, denied)) = open {
                            pending.prepare_open(
                                self.open_id(),
                                selected_mount.shared.clone(),
                                path,
                                flags,
                                denied,
                                self.credentials.open_identity(),
                            );
                        }
                        query.prepare(|p| &mut p.fuse, Some(Box::new(pending)));
                        return query.defer();
                    }
                }
            }
            if !parts.is_empty() || follow_final || trailing {
                if current
                    .mount
                    .as_ref()
                    .is_some_and(|m| m.flags.get() & mounts::MS_NOSYMFOLLOW != 0)
                    && self.is_proc_magic_link(&current)
                {
                    return Err(Errno(40));
                }
                if let Some(error) = policy.magic_error() {
                    if self.is_proc_magic_link(&current) {
                        return Err(Errno::open(error));
                    }
                }
                // An nsfs magic link names an original kernel object, not its
                // display label. Accept that object once for open/metadata.
                if parts.is_empty()
                    && !trailing
                    && (self.uses_pseudo(&current)
                        || current
                            .mount
                            .as_ref()
                            .is_some_and(|m| m.namespace.is_some()))
                {
                    if let Some(namespace) = self.namespace_for_path(&current)? {
                        if policy.no_xdev() {
                            return Err(Errno(18));
                        }
                        let target = retain_magic.then(|| {
                            ResolvedTarget::Descriptor(self.namespace_description(
                                namespace,
                                current.mount.clone().map(OpenMount::Owner),
                            ))
                        });
                        return Ok((current, target));
                    }
                }
                if stop_magic && parts.is_empty() && !trailing && self.uses_pseudo(&current) {
                    if let Some(open) = self.proc_fd_description_normalized(&current)? {
                        Self::check_resolve_mount(
                            &current,
                            &ResolvedPath {
                                key: Vec::new(),
                                directory_inode: None,
                                fuse_entry: None,
                                indexed_position: None,
                                #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                                host_position: None,
                                retained_directory: None,
                                proc_binding: None,
                                mount: self.mount_for_path(open.borrow().mount.as_ref()),
                            },
                            policy,
                        )?;
                        return Ok((current, Some(ResolvedTarget::Descriptor(open))));
                    }
                    if let Some(file) = self.proc_exe_node_normalized(&current)? {
                        Self::check_resolve_mount(
                            &current,
                            &ResolvedPath {
                                key: file.label.clone(),
                                directory_inode: None,
                                fuse_entry: None,
                                indexed_position: None,
                                #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                                host_position: None,
                                retained_directory: None,
                                proc_binding: None,
                                mount: file.mount.clone(),
                            },
                            policy,
                        )?;
                        return Ok((current, Some(ResolvedTarget::Inode(file))));
                    }
                }
                let directory = if self.uses_pseudo(&current) && !retain_magic && parts.is_empty() {
                    self.proc_directory_node_normalized(&current)?
                } else {
                    None
                };
                if self.uses_pseudo(&current)
                    && (retain_magic || !parts.is_empty() || directory.is_some())
                {
                    let magic = match directory {
                        Some(directory) => Some(directory),
                        None => self.proc_magic_node_normalized(&current)?,
                    };
                    if let Some(file) = magic {
                        Self::check_resolve_mount(
                            &current,
                            &ResolvedPath {
                                directory_inode: None,
                                fuse_entry: None,
                                indexed_position: None,
                                #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                                host_position: None,
                                retained_directory: None,
                                proc_binding: None,
                                key: file.label.clone(),
                                mount: file.mount.clone(),
                            },
                            policy,
                        )?;
                        if parts.is_empty() && !trailing && retain_magic {
                            return Ok((current, Some(ResolvedTarget::Inode(file))));
                        }
                        if !matches!(file.node.borrow().content, Content::Directory) {
                            return Err(Errno(20));
                        }
                        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                        if file
                            .mount
                            .as_ref()
                            .is_some_and(|mount| mount.fs.host.is_some())
                        {
                            current = ResolvedPath {
                                key: file.node.host.get().ok_or(Errno(2))?.key_hint(),
                                mount: file.mount.clone(),
                                host_position: Some(hostfs::Position::magic(file)),
                                directory_inode: None,
                                fuse_entry: None,
                                indexed_position: None,
                                retained_directory: None,
                                proc_binding: None,
                            };
                            continue;
                        }
                        current = self.location(&file.node, &file.mount)?;
                        if !file.node.borrow().volatile
                            && file.mount.as_ref().is_none_or(|m| m.fs.fuse.is_none())
                        {
                            current.indexed_position = Some(path_position::Position::magic(file));
                        }
                        continue;
                    }
                }
                let node = match self.node(&current) {
                    Ok(node) => Some(node),
                    Err(Errno(2)) => None,
                    Err(e) => return Err(e),
                };
                // Deferred entries are ordinary files, never links.
                if let Some(node) = node.filter(|n| n.live.get().is_some()) {
                    let n = node.borrow();
                    if n.mode & 0o170000 == 0o120000 && node.fuse_leaf.get().is_some() {
                        if parts.is_empty()
                            && parent_mode & 0o1002 == 0o1002
                            && current.ids(self).visible(false, n.uid) != self.credentials.fsuid
                            && current.ids(self).visible(false, n.uid) != parent_owner
                            && self.namei_policy.get(sysctl::Protection::Symlinks) != 0
                        {
                            return Err(Errno(13));
                        }
                        policy
                            .check_link(
                                links,
                                current
                                    .mount
                                    .as_ref()
                                    .is_some_and(|m| m.flags.get() & mounts::MS_NOSYMFOLLOW != 0),
                            )
                            .map_err(Errno::open)?;
                        drop(n);
                        // A daemon wait may outlive rename/replacement of the
                        // mountpoint's parent. Retain that accepted directory,
                        // then let the existing walker anchor its relative work.
                        let mut parent = parent;
                        parent.fuse_entry = fuse::Entry::directory(&parent_node);
                        parent.directory_inode = Some(parent_node.clone());
                        let mount = current.mount.as_ref().ok_or(Errno(5))?.clone();
                        let fs = mount.fs.fuse.as_ref().ok_or(Errno(5))?;
                        let walk = PathWalk {
                            retry,
                            root,
                            current,
                            boundary,
                            parts,
                            trailing,
                            follow_final,
                            retain_magic,
                            policy,
                            stop_magic,
                            sequence,
                            climbed,
                            links,
                            credentials: Some(Box::new(self.credentials.clone())),
                            follow_start: false,
                        };
                        if let Some(ResolveOperation::CaptureFuse(captured)) = operation {
                            let mut walk = walk;
                            let names = core::mem::take(&mut walk.parts);
                            let accepted = walk.current.clone();
                            *captured.borrow_mut() = Some(
                                fuse::PathPlan::root(&mount, fs, names, trailing)
                                    .with_walk(walk)
                                    .at_link(node, parent),
                            );
                            return Ok((accepted, None));
                        }
                        let operation = match operation {
                            Some(
                                ResolveOperation::Fuse(op) | ResolveOperation::ResumeFuse(op, _),
                            ) => op,
                            _ => return Err(Errno(95)),
                        };
                        let mut pending =
                            fuse::Metadata::follow_inode(self, node, walk, parent, operation)?;
                        if let fuse::PathOperation::Open(flags) = operation {
                            // The final target supplies its own access policy.
                            // This plan only carries the original FD reservation.
                            pending.prepare_open(
                                self.open_id(),
                                mount.shared.clone(),
                                mount.root_path(),
                                flags,
                                0,
                                self.credentials.open_identity(),
                            );
                        }
                        let query = self.query.as_ref().ok_or(Errno(95))?;
                        query.prepare(|p| &mut p.fuse, Some(Box::new(pending)));
                        return query.defer();
                    }
                    if let Content::Symlink(target) = &n.content {
                        if parts.is_empty()
                            && parent_mode & 0o1002 == 0o1002
                            && current.ids(self).visible(false, n.uid) != self.credentials.fsuid
                            && current.ids(self).visible(false, n.uid) != parent_owner
                            && self.namei_policy.get(sysctl::Protection::Symlinks) != 0
                        {
                            return Err(Errno(13));
                        }
                        let caller_target = self.proc_caller_link(&current)?;
                        let target = caller_target.as_deref().unwrap_or(target);
                        policy
                            .check_link(
                                links,
                                current
                                    .mount
                                    .as_ref()
                                    .is_some_and(|m| m.flags.get() & mounts::MS_NOSYMFOLLOW != 0),
                            )
                            .map_err(Errno::open)?;
                        let absolute = target.starts_with(b"/");
                        if absolute {
                            policy.leave_base().map_err(Errno::open)?;
                            Self::check_resolve_mount(&current, &root, policy)?;
                        }
                        self.check_proc_inspection(&current, true)?;
                        links += 1;
                        open::prepend_link(&mut parts, target).map_err(Errno::open)?;
                        let mount = current.mount.as_deref().map(|m| &**m);
                        mounts::link_accessed(&node, n, mount);
                        current = if absolute { root.clone() } else { parent };
                    }
                }
            }
        }
        if trailing {
            let node = self.node(&current)?;
            if !matches!(node.borrow().content, Content::Directory) {
                return Err(Errno(20));
            }
        }
        if climbed && sequence != Some(self.path_sequence()) {
            return Err(Errno(11));
        }
        if matches!(
            operation,
            Some(
                ResolveOperation::Fuse(fuse::PathOperation::ResolveDirectory)
                    | ResolveOperation::ResumeFuse(fuse::PathOperation::ResolveDirectory, _)
            )
        ) {
            let node = self.node(&current)?;
            if !matches!(node.borrow().content, Content::Directory) {
                return Err(Errno(20));
            }
            let directory = current
                .mount
                .as_ref()
                .map(|mount| Arc::new(mounts::MountUse::new(mount.identity.clone())));
            let target = ResolvedTarget::Inode(ResolvedInode {
                node,
                label: current.key.clone(),
                mount: current.mount.clone(),
                file: None,
                #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                host_file: None,
                _image: None,
                _directory: directory,
            });
            return Ok((current, Some(target)));
        }
        Ok((current, None))
    }
}
