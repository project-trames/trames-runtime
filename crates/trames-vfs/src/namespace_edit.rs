// SPDX-License-Identifier: GPL-3.0-or-later
//! VFS namespace edit; original resource and namespace boundaries.
use super::*;
impl Vfs {
    pub fn symlink_at(&mut self, target: &[u8], dirfd: i32, path: &[u8]) -> Result<()> {
        if self.host_resources() {
            return self.host_namespace_work(NamespaceCall::Symlink {
                target: target.to_vec(),
                fd: dirfd,
                path: path.to_vec(),
            });
        }
        if target.is_empty() {
            return Err(Errno(2));
        }
        if target.len() >= MAX_PATH || target.contains(&0) {
            return Err(Errno(36));
        }
        let (dest, fuse) = self.capture_fuse_path(dirfd, path, false)?;
        if let Some(plan) = fuse {
            return self.defer_fuse_namespace(
                plan,
                fuse::NamespaceAction::Symlink(target.to_vec()),
                None,
                landlock::MAKE_SYM,
            );
        }
        self.symlink_resolved(dest, target, path.ends_with(b"/"))
    }
    pub(super) fn symlink_resolved(
        &mut self,
        dest: ResolvedPath,
        target: &[u8],
        trailing: bool,
    ) -> Result<()> {
        match self.node(&dest) {
            Ok(_) => return Err(Errno(17)),
            Err(Errno(2)) if !trailing => {}
            Err(error) => return Err(error),
        }
        self.check_create_parent_write(&dest)?;
        self.insert_entry(dest, Content::Symlink(target.to_vec()), 0o120777, true)
    }
    pub fn readlink_at(&self, dirfd: i32, path: &[u8]) -> Result<Vec<u8>> {
        // readlinkat has implicit AT_EMPTY_PATH support for an O_PATH handle
        // opened with O_NOFOLLOW. Keep the inode alive even after unlink, and
        // refresh dynamic proc magic links before reading their current target.
        if path.is_empty() {
            if dirfd == AT_FDCWD {
                return Err(Errno(2));
            }
            let description = self.descriptor(dirfd as u32)?.open.clone();
            crate::output_resources::OutputScope::retain(|| {
                let open = description.borrow();
                (
                    open.node.clone(),
                    open.mount.clone(),
                    open.mount
                        .as_ref()
                        .map(|mount| mounts::MountUse::new(mount.identity.clone())),
                )
            });
            if let Some(path) = self.proc_description_path(&description.borrow()) {
                self.begin_proc_query();
                self.refresh_proc_source(&path)?;
                self.check_proc_inspection(&path, true)?;
                if let Some(target) = self.proc_directory_readlink(&path)? {
                    return Ok(target);
                }
                if let Some(target) = self.proc_caller_link(&path)? {
                    return Ok(target);
                }
            }
            self.refresh_pseudo_fd(dirfd as u32)?;
            let open = description.borrow();
            let node = open
                .node
                .clone()
                .or_else(|| match &open.control {
                    Some(events::SharedControl::FuseFile(file)) => file.inode(),
                    _ => None,
                })
                .ok_or(Errno(2))?;
            return self.symlink_text(&node, open.mount.as_deref(), Errno(2));
        }
        let (dest, _) = self.resolve_entry_operation(
            dirfd,
            path,
            false,
            false,
            0,
            false,
            Some(ResolveOperation::Fuse(fuse::PathOperation::Readlink)),
            None,
        )?;
        let result = self.readlink_resolved(&dest);
        fuse::PathRetry::arm(
            self,
            dirfd,
            path,
            false,
            false,
            0,
            false,
            fuse::PathOperation::Readlink,
            None,
            true,
        );
        result
    }
    pub(super) fn readlink_resolved(&self, dest: &ResolvedPath) -> Result<Vec<u8>> {
        crate::output_resources::OutputScope::path(dest);
        self.check_proc_inspection(dest, true)?;
        if let Some(target) = self.proc_directory_readlink(dest)? {
            return Ok(target);
        }
        if let Some(target) = self.proc_caller_link(dest)? {
            return Ok(target);
        }
        let node = self.node(dest)?;
        crate::output_resources::OutputScope::retain(|| node.clone());
        self.symlink_text(&node, dest.mount.as_deref().map(|m| &**m), Errno(22))
    }
    pub(super) fn symlink_text(
        &self,
        node: &NodeRef,
        mount: Option<&mounts::MountData>,
        invalid: Errno,
    ) -> Result<Vec<u8>> {
        if node.borrow().mode & 0o170000 == 0o120000 && node.fuse_leaf.get().is_some() {
            let mount = mount.ok_or(Errno(5))?;
            let fs = mount.fs.fuse.as_ref().ok_or(Errno(5))?;
            let query = self.query.as_ref().ok_or(Errno(95))?;
            let pending = fuse::Metadata::readlink_inode(self, mount, fs, node.clone())?;
            query.prepare(|p| &mut p.fuse, Some(Box::new(pending)));
            return query.defer();
        }
        let n = node.borrow();
        let Content::Symlink(target) = &n.content else {
            return Err(invalid);
        };
        let text = target.clone();
        mounts::link_accessed(node, n, mount);
        Ok(text)
    }
    pub fn import_file(&mut self, path: &[u8], bytes: Vec<u8>) -> Result<()> {
        self.import_reader(path, &mut bytes.as_slice(), false)
            .map(|_| ())
    }
    pub(super) fn import_data_node(
        &mut self,
        path: &ResolvedPath,
        data: storage::FileData,
        executable: bool,
        sync_data: bool,
    ) -> Result<NodeRef> {
        let (current, parents) = self.import_plan(path)?;
        // Staged bytes already own their original quota reservation.
        for parent in parents {
            match self.insert_node(
                parent.clone(),
                Content::Directory,
                0o40755,
                false,
                true,
                true,
            ) {
                Ok(_) => {}
                Err(Errno(17)) if self.is_directory(&parent) => {}
                Err(Errno(17)) => return Err(Errno(20)),
                Err(error) => return Err(error),
            }
        }
        self.insert_node(
            current,
            Content::File(data),
            if executable { 0o100755 } else { 0o100644 },
            false,
            sync_data,
            true,
        )
    }
    pub(super) fn import_plan(
        &self,
        path: &ResolvedPath,
    ) -> Result<(ResolvedPath, Vec<ResolvedPath>)> {
        if !path.starts_with(b"/")
            || path.contains(&0)
            || path.len() >= MAX_PATH
            || path.ends_with(b"/")
        {
            return Err(Errno(22));
        }
        let parts: Vec<_> = path
            .split(|&b| b == b'/')
            .filter(|p| !p.is_empty())
            .collect();
        if parts
            .iter()
            .any(|p| *p == b"." || *p == b".." || p.len() > 255)
        {
            return Err(Errno(22));
        }
        let mut current = ResolvedPath::from(Vec::new());
        current.mount = path.mount.clone();
        let mut parents = Vec::new();
        for (i, part) in parts.iter().enumerate() {
            current.key.push(b'/');
            current.key.extend_from_slice(part);
            if i + 1 == parts.len() {
                if self.node(&current).is_ok() {
                    return Err(Errno(17));
                }
            } else if self.node(&current).is_err() {
                parents.push(current.clone());
            } else if !self.is_directory(&current) {
                return Err(Errno(20));
            }
        }
        let filesystem = path.filesystem(self);
        let fs = filesystem.borrow();
        let required = parents.len() + 1;
        let Some(room) = fs.limits.nodes.checked_sub(required) else {
            return Err(Errno(28));
        };
        // Weak registrations overestimate usage. Count live inodes only
        // when the upper bound cannot prove the whole import fits.
        if fs.paths.len() > room
            || (fs.inodes.len() > room
                && fs.inodes.iter().filter(|n| n.strong_count() != 0).count() > room)
        {
            return Err(Errno(28));
        }
        Ok((current, parents))
    }
    /// Explicit embedding API: install an executable/hard link, without duplicating file data.
    pub fn import_alias(&mut self, existing: &[u8], alias: &[u8], executable: bool) -> Result<()> {
        let source = self.resolve_final(AT_FDCWD, existing, false)?;
        let dest = self.resolve_final(AT_FDCWD, alias, false)?;
        self.link_resolved(&source, &dest, None, Some(executable))
    }
    pub(super) fn link_resolved(
        &mut self,
        source: &ResolvedPath,
        dest: &ResolvedPath,
        retained: Option<&NodeRef>,
        import_executable: Option<bool>,
    ) -> Result<()> {
        if source.mount.as_ref().map(|m| m.id) != dest.mount.as_ref().map(|m| m.id) {
            return Err(Errno(18));
        }
        let filesystem = dest.filesystem(self);
        let _namespace = filesystem.namespace.for_caller()?;
        let source = self.rebase_indexed(source.clone())?;
        let dest = self.rebase_indexed(dest.clone())?;
        let source = &source;
        let dest = &dest;
        let source_path = source;
        #[cfg(all(feature = "hostfs", unix))]
        let host_source = source.clone();
        let source = match retained.filter(|node| {
            node.tmpfile.load(Ordering::Relaxed) & tmpfile::LINKABLE != 0
                && node.borrow().links == 0
        }) {
            Some(node) => node.clone(),
            None => self.node(source)?,
        };
        if retained.is_some_and(|node| !Arc::ptr_eq(node, &source)) {
            return Err(Errno(2));
        }
        if self.node(dest).is_ok() {
            return Err(Errno(17));
        }
        if import_executable.is_none() {
            dest.writable()?;
            self.check_link_source(&source.borrow(), source_path)?;
            self.check_create_parent_write(dest)?;
            if self.credentials.landlock.fs_mask() != 0 {
                let mode = source.borrow().mode;
                self.landlock_check_parent(dest, None, landlock::make(mode))?;
                self.landlock_reparent(&source_path.parent(), &dest.parent(), &source)?;
            }
        }
        let executable = import_executable == Some(true);
        // Synthesized endpoints have a separate inode allocation/lifetime and
        // cannot be inserted into the persistent filesystem's inode table.
        {
            let n = source.borrow();
            if n.volatile
                || !matches!(
                    n.content,
                    Content::File(_)
                        | Content::Symlink(_)
                        | Content::Null
                        | Content::Terminal
                        | Content::Device(_)
                        | Content::Fifo(_)
                        | Content::Socket(_)
                )
            {
                return Err(Errno(1));
            }
            if import_executable.is_none()
                && !tmpfile::may_link(source.tmpfile.load(Ordering::Relaxed), n.links)
            {
                return Err(Errno(2));
            }
        }
        {
            let fs = filesystem.borrow();
            if fs.paths.len() >= fs.limits.nodes {
                return Err(Errno(28));
            }
        }
        let parent = filesystem.borrow().paths.get(&dest.parent().key).cloned();
        let parent_times = directory::EntryTimes::lock(parent.as_deref(), None)?;
        let now = storage::Timestamp::now();
        let source_metadata = source.metadata.for_caller()?;
        #[cfg(all(feature = "hostfs", unix))]
        if let Some(host) = &filesystem.host {
            host.link(&filesystem, &host_source, dest)?;
        }
        let (old_mode, old_ctime) = {
            let mut n = source.borrow_mut();
            let old = (n.mode, n.times[2]);
            n.links += 1;
            n.times[2] = now;
            if executable {
                n.mode |= 0o111;
            }
            old
        };
        let mut fs = filesystem.borrow_mut();
        fs.paths.insert(dest.key.clone(), source.clone());
        if let Err(e) = parent_times.commit(now, || fs.checkpoint()) {
            fs.paths.remove(&dest.key);
            let mut n = source.borrow_mut();
            n.links -= 1;
            if executable {
                n.mode = old_mode;
            }
            if n.times[2] == now {
                n.times[2] = old_ctime;
            }
            return Err(e);
        }
        drop(fs);
        drop(source_metadata);
        drop(parent_times);
        source
            .tmpfile
            .fetch_and(!tmpfile::LINKABLE, Ordering::Relaxed);
        if let Content::File(data) = &mut source.borrow_mut().content {
            data.orphan(false);
        }
        self.notification_link(dest, &source, true);
        source
            .borrow()
            .notifications
            .send(inotify::ATTRIB, 0, b"", false);
        self.notification_entry(dest, inotify::CREATE, 0, false);
        Ok(())
    }
    /// Resolve the executable capability without materializing the file.
    pub fn open_executable(&self, path: &[u8]) -> Result<Arc<ExecutableFile>> {
        self.executable_file_at(AT_FDCWD, path, 0)
    }
    /// For consumers that explicitly require a complete file copy.
    pub fn executable(&self, path: &[u8]) -> Result<Vec<u8>> {
        self.open_executable(path)?.bytes()
    }
    pub fn mkdir_at(&mut self, dirfd: i32, path: &[u8], mode: u32) -> Result<()> {
        if self.host_resources() {
            return self.host_namespace_work(NamespaceCall::Mkdir {
                fd: dirfd,
                path: path.to_vec(),
                mode,
            });
        }
        if path.len() >= MAX_PATH {
            return Err(Errno(36));
        }
        // mkdir creates the last dentry even when its spelling ends in '/'.
        // It must not follow an existing final symlink to create its target.
        let mut path = path;
        while path.len() > 1 && path.last() == Some(&b'/') {
            path = &path[..path.len() - 1];
        }
        let (p, fuse) = self.capture_fuse_path(dirfd, path, false)?;
        if let Some(plan) = fuse {
            return self.defer_fuse_namespace(
                plan,
                fuse::NamespaceAction::Mkdir { mode },
                None,
                landlock::MAKE_DIR,
            );
        }
        self.mkdir_resolved(p, mode)
    }
    pub(super) fn mkdir_resolved(&mut self, p: ResolvedPath, mode: u32) -> Result<()> {
        if self.node(&p).is_ok() {
            return Err(Errno(17));
        }
        if Self::cgroup_mount(&p) {
            self.landlock_check_parent(&p, None, landlock::MAKE_DIR)?;
            return self.cgroup_mkdir(&p, mode);
        }
        self.check_create_parent_write(&p)?;
        self.insert_entry(p, Content::Directory, 0o40000 | (mode & 0o7777), true)
    }
    pub fn mknod_at(&mut self, dirfd: i32, path: &[u8], mode: u32, device: u64) -> Result<()> {
        if self.host_resources() {
            return self.host_namespace_work(NamespaceCall::Mknod {
                fd: dirfd,
                path: path.to_vec(),
                mode,
                device,
            });
        }
        self.mknod_file(dirfd, path, mode, device, &mut Default::default())
    }
    pub(super) fn mknod_file(
        &mut self,
        dirfd: i32,
        path: &[u8],
        mode: u32,
        device: u64,
        creation: &mut storage::Creation,
    ) -> Result<()> {
        let type_ = mode & 0o170000;
        if type_ == 0o040000 {
            return Err(Errno(1));
        }
        if !matches!(type_, 0 | 0o100000 | 0o10000 | 0o20000 | 0o60000 | 0o140000) {
            return Err(Errno(22));
        }
        let (p, fuse) = self.capture_fuse_path(dirfd, path, false)?;
        if let Some(plan) = fuse {
            if matches!(type_, 0o20000 | 0o60000) {
                if !self.credentials.has_cap(capabilities::MKNOD) {
                    return Err(Errno(1));
                }
                self.cgroup_device(type_, device as u32 as u64, 1)?;
            }
            let mode = (if type_ == 0 { 0o100000 } else { type_ }) | (mode & 0o7777);
            return self.defer_fuse_namespace(
                plan,
                fuse::NamespaceAction::Mknod {
                    mode,
                    device: device as u32,
                },
                None,
                landlock::make(mode),
            );
        }
        self.mknod_resolved(p, mode, device, path.ends_with(b"/"), creation)
    }
    pub(super) fn mknod_resolved(
        &mut self,
        p: ResolvedPath,
        mode: u32,
        device: u64,
        trailing: bool,
        creation: &mut storage::Creation,
    ) -> Result<()> {
        let type_ = mode & 0o170000;
        match self.node(&p) {
            Ok(_) => return Err(Errno(17)),
            Err(Errno(2)) if trailing => return Err(Errno(2)),
            Err(Errno(2)) => {}
            Err(e) => return Err(e),
        }
        self.check_create_parent_write(&p)?;
        let content = match type_ {
            0o20000 | 0o60000 => {
                if !self.credentials.has_cap(capabilities::MKNOD) {
                    return Err(Errno(1));
                }
                self.cgroup_device(type_, device as u32 as u64, 1)?;
                // Linux's syscall ABI accepts an unsigned 32-bit new_encode_dev.
                pseudo::Device::node(device as u32, type_ == 0o60000)
            }
            0o140000 => Content::Socket(ipc::PathBinding::default()),
            0o10000 => Content::Fifo(Pipe::new(self.open_id())),
            _ => Content::File(self.empty_data_at(&p, creation)?),
        };
        let type_ = if type_ == 0 { 0o100000 } else { type_ };
        self.insert_entry(p, content, type_ | (mode & 0o7777), true)
    }
    pub fn unlink_at(&mut self, dirfd: i32, path: &[u8], directory: bool) -> Result<()> {
        if self.host_resources() {
            return self.host_namespace_work(NamespaceCall::Unlink {
                fd: dirfd,
                path: path.to_vec(),
                directory,
            });
        }
        let (p, fuse) = self.capture_fuse_path(dirfd, path, false)?;
        if directory {
            match path.rsplit(|&b| b == b'/').find(|part| !part.is_empty()) {
                Some(b".") => return Err(Errno(22)),
                Some(b"..") => return Err(Errno(39)),
                _ => {}
            }
        }
        if let Some(plan) = fuse {
            return self.defer_fuse_namespace(
                plan,
                fuse::NamespaceAction::Unlink { directory },
                None,
                if directory {
                    landlock::REMOVE_DIR
                } else {
                    landlock::REMOVE_FILE
                },
            );
        }
        self.unlink_resolved(p, directory, path.ends_with(b"/"))
    }
    pub(super) fn unlink_resolved(
        &mut self,
        p: ResolvedPath,
        directory: bool,
        trailing: bool,
    ) -> Result<()> {
        let filesystem = p.filesystem(self);
        let _namespace = filesystem.namespace.for_caller()?;
        let p = self.rebase_indexed(p)?;
        if self.is_mount_root(&p) {
            return Err(Errno(16));
        }
        let node = self.node(&p)?;
        if trailing && !matches!(node.borrow().content, Content::Directory) {
            return Err(Errno(20));
        }
        let parent = self.check_remove(&p)?;
        let (is_dir, is_queue) = match node.borrow().content {
            Content::Directory => (true, false),
            Content::MessageQueue(_) => (false, true),
            _ => (false, false),
        };
        if directory != is_dir {
            return Err(Errno(if is_dir { 21 } else { 20 }));
        }
        if !is_queue {
            self.landlock_check_parent(
                &p,
                Some(&parent),
                if is_dir {
                    landlock::REMOVE_DIR
                } else {
                    landlock::REMOVE_FILE
                },
            )?;
        }
        if Self::cgroup_mount(&p) {
            return if directory {
                self.cgroup_rmdir(&p)
            } else {
                Err(Errno(1))
            };
        }
        if is_queue {
            p.writable()?;
            if !self.allowed_on(&self.node(&p.parent())?.borrow(), 3, &p) {
                return Err(Errno(13));
            }
        } else {
            self.check_parent_write(&p)?;
        }
        let filesystem = p.filesystem(self);
        #[cfg(all(feature = "hostfs", unix))]
        if let Some(host) = &filesystem.host {
            host.unlink(&filesystem, &p, directory)?;
            let mut fs = filesystem.borrow_mut();
            fs.paths.remove(&p.key);
            if is_dir {
                let _ = node.removed_directory_parent.set(parent.clone());
                let mut prefix = p.key.clone();
                prefix.push(b'/');
                let stale: Vec<_> = fs
                    .paths
                    .range(prefix.clone()..)
                    .take_while(|(key, _)| key.starts_with(&prefix))
                    .map(|(key, _)| key.clone())
                    .collect();
                for key in stale {
                    fs.paths.remove(&key);
                }
            }
            drop(fs);
            let links = if is_dir {
                0
            } else {
                node.borrow().links.saturating_sub(1)
            };
            node.borrow_mut().links = links;
            self.notification_entry(&p, inotify::DELETE, 0, is_dir);
            self.notification_link(&p, &node, false);
            return Ok(());
        }
        if is_dir {
            let mut prefix = p.clone();
            prefix.push(b'/');
            if filesystem
                .borrow()
                .paths
                .keys()
                .any(|n| n.starts_with(&prefix))
            {
                return Err(Errno(39));
            }
        }
        let parent_times = directory::EntryTimes::lock(Some(&parent), None)?;
        let now = storage::Timestamp::now();
        let node_metadata = node.metadata.for_caller()?;
        let old_ctime = {
            let mut n = node.borrow_mut();
            n.links -= 1;
            core::mem::replace(&mut n.times[2], now)
        };
        let mut fs = filesystem.borrow_mut();
        fs.paths.remove(&p.key);
        if let Err(e) = parent_times.commit(now, || fs.checkpoint()) {
            let mut n = node.borrow_mut();
            n.links += 1;
            if n.times[2] == now {
                n.times[2] = old_ctime;
            }
            drop(n);
            fs.paths.insert(p.key.clone(), node.clone());
            return Err(e);
        }
        if is_dir {
            let _ = node.removed_directory_parent.set(parent.clone());
        }
        drop(fs);
        drop(node_metadata);
        drop(parent_times);
        self.notification_link(&p, &node, false);
        if !is_dir {
            let mut n = node.borrow_mut();
            n.notifications.send(inotify::ATTRIB, 0, b"", false);
            if n.links == 0 {
                if let Content::File(data) = &mut n.content {
                    data.orphan(true);
                }
            }
        }
        // Release the namespace operation's own reference before the parent
        // event. An open descriptor may still defer DELETE_SELF until close.
        drop(node);
        self.notification_entry(&p, inotify::DELETE, 0, is_dir);
        Ok(())
    }
}
