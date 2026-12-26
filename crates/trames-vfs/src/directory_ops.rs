// SPDX-License-Identifier: GPL-3.0-or-later
//! VFS directory ops; original resource and namespace boundaries.
use super::*;
impl Vfs {
    /// Bounded component cursor for an exclusively owned v4 disk. No
    /// process pseudo-files, symlink traversal or directory offset edits.
    pub fn disk_child_names(&self, fd: u32, after: &[u8], limit: usize) -> Result<Vec<Vec<u8>>> {
        let d = self.descriptor(fd)?;
        let open = d.open.borrow();
        let node = open.node.as_ref().ok_or(Errno(20))?;
        if !node.directory || open.flags.get() & O_PATH != 0 {
            return Err(Errno(9));
        }
        let at = self.location(node, &self.mount_for_path(open.mount.as_ref()))?;
        let filesystem = at.filesystem(self);
        let fs = filesystem.borrow();
        if fs.disk.is_none() {
            return Err(Errno(95));
        }
        Ok(directory::children(&fs.paths, &at.key)
            .after(after)
            .take(limit)
            .map(|(name, _)| name.to_vec())
            .collect())
    }

    /// Check a multi-linked disk inode before delegating it. The v4
    /// adapter owns the whole disk and serializes namespace changes.
    /// Keep one surviving alias for linkat on an unlinked description.
    pub fn disk_link_in_tree(&self, prefix: &[u8], inode: u64) -> Result<Vec<u8>> {
        let fs = self.fs.borrow();
        if fs.disk.is_none() || !prefix.ends_with(b"/") {
            return Err(Errno(22));
        }
        let mut alias = None;
        for (path, node) in &*fs.paths {
            if node.number() == inode {
                if !path.starts_with(prefix) {
                    return Err(Errno(18));
                }
                alias = Some(path.clone());
            }
        }
        alias.ok_or(Errno(2))
    }

    pub fn chdir_fd(&mut self, fd: u32) -> Result<()> {
        let open = self.descriptor(fd)?.open;
        self.chdir_resolved((
            ResolvedPath {
                key: Vec::new(),
                mount: None,
                directory_inode: None,
                fuse_entry: None,
                indexed_position: None,
                #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                host_position: None,
                retained_directory: None,
                proc_binding: None,
            },
            Some(ResolvedTarget::Descriptor(open)),
        ))
    }
    pub fn chdir(&mut self, path: &[u8]) -> Result<()> {
        let entry = self.resolve_entry_operation(
            AT_FDCWD,
            path,
            true,
            true,
            0,
            true,
            Some(ResolveOperation::Fuse(fuse::PathOperation::Chdir)),
            None,
        )?;
        let result = self.chdir_resolved(entry);
        fuse::PathRetry::arm(
            self,
            AT_FDCWD,
            path,
            true,
            true,
            0,
            true,
            fuse::PathOperation::Chdir,
            None,
            true,
        );
        result
    }
    pub(super) fn chdir_resolved(&mut self, entry: ResolvedEntry) -> Result<()> {
        self.change_directory_resolved(entry, false)
    }
    pub(super) fn change_directory_resolved(
        &mut self,
        entry: ResolvedEntry,
        root: bool,
    ) -> Result<()> {
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        let retained_host = match &entry.1 {
            Some(ResolvedTarget::Descriptor(open)) => open.borrow().host_file.clone(),
            Some(ResolvedTarget::Inode(file)) => file.host_file.clone(),
            None => entry.0.host_position.as_ref().and_then(|p| p.known_file()),
        };
        // Keep the accepted target alive until publication. Its display name
        // is not another pathname to resolve after the execution-slot handoff.
        let (p, n) = match &entry.1 {
            Some(ResolvedTarget::Descriptor(open)) => {
                let open = open.borrow();
                let node = open.node.clone().ok_or(Errno(20))?;
                let path = ResolvedPath {
                    key: entry.0.key.clone(),
                    mount: self.mount_for_path(open.mount.as_ref()),
                    directory_inode: None,
                    fuse_entry: None,
                    indexed_position: None,
                    #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                    host_position: None,
                    retained_directory: None,
                    proc_binding: None,
                };
                (path, node)
            }
            Some(ResolvedTarget::Inode(file)) => {
                let path = ResolvedPath {
                    key: file.label.clone(),
                    mount: file.mount.clone(),
                    directory_inode: None,
                    fuse_entry: None,
                    indexed_position: None,
                    #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                    host_position: None,
                    retained_directory: None,
                    proc_binding: None,
                };
                (path, file.node.clone())
            }
            None => (entry.0.clone(), self.node(&entry.0)?),
        };
        if !matches!(n.borrow().content, Content::Directory) {
            return Err(Errno(20));
        }
        if let Some((mount, fs)) = p
            .mount
            .as_ref()
            .and_then(|mount| mount.fs.fuse.as_ref().map(|fs| (mount, fs)))
        {
            let query = self.query.as_ref().ok_or(Errno(95))?;
            query.prepare(
                |p| &mut p.fuse,
                Some(Box::new(fuse::Metadata::change_directory(
                    self, mount, fs, n, root,
                )?)),
            );
            return query.defer();
        }
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        if let Some(file) = &retained_host {
            file.refresh_permissions(&n)?;
        }
        if !self.allowed_on(&n.borrow(), 1, &p) {
            return Err(Errno(13));
        }
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        let host_cwd = if retained_host.is_some() {
            retained_host
        } else {
            p.filesystem(self)
                .host
                .as_ref()
                .map(|host| host.lease_path(&p.filesystem(self), &p, &n, 0))
                .transpose()?
                .flatten()
        };
        let update = if root {
            fs_context::Update::Root
        } else {
            fs_context::Update::Cwd
        };
        self.context.paths.edit(update, |paths| {
            if root {
                #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                {
                    paths.host_root = host_cwd.clone();
                }
                paths.root_mount = p.mount.clone();
                paths.root_node = Some(n.clone());
            } else {
                #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                {
                    paths.host_cwd = host_cwd.clone();
                }
                paths.cwd_mount = p.mount.clone();
                paths.cwd_node = Some(n.clone());
            }
        });
        Ok(())
    }
    pub fn getdents(&mut self, fd: u32, count: usize) -> Result<Vec<u8>> {
        self.getdents_to(fd, count, |_, _| Ok(()))
    }
    pub fn getdents_to(
        &self,
        fd: u32,
        count: usize,
        mut copy: impl FnMut(usize, &[u8]) -> Result<()>,
    ) -> Result<Vec<u8>> {
        let d = self.descriptor(fd)?;
        self.getdents_description(&d.open, count, &mut copy)
    }
    pub(super) fn getdents_description(
        &self,
        d: &OpenHandle,
        count: usize,
        copy: &mut directory::CopyDirents<'_>,
    ) -> Result<Vec<u8>> {
        let o = d.borrow();
        if count > i32::MAX as usize {
            return Err(Errno(22));
        }
        let result = self.read_directory_entries(&o, count, copy);
        if result.is_ok() {
            if o.flags.get() & O_NOATIME == 0 {
                if let Some(node) = &o.node {
                    mounts::accessed(&mut node.borrow_mut(), o.mount.as_deref());
                }
            }
            if let Some(lease) = &o.notification {
                lease.path_event(inotify::ACCESS);
            }
        }
        result
    }
    pub(super) fn read_directory_entries(
        &self,
        o: &OpenDescription,
        count: usize,
        copy: &mut directory::CopyDirents<'_>,
    ) -> Result<Vec<u8>> {
        if o.flags.get() & O_PATH != 0 {
            return Err(Errno(9));
        }
        let node = o.node.as_ref().ok_or(Errno(20))?;
        if !matches!(node.borrow().content, Content::Directory) {
            return Err(Errno(20));
        }
        let p = self.location(node, &self.mount_for_path(o.mount.as_ref()))?;
        if p.proc_binding
            .as_ref()
            .and_then(|scope| scope.at(&p, self.proc_namespace(&p).id()))
            .is_some_and(|scope| !scope.target.present())
        {
            if self.proc_thread_directory(&p).is_some() {
                return Err(Errno(2));
            }
            return Ok(Vec::new());
        }
        let filesystem = p.filesystem(self);
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        if let Some(host) = &filesystem.host {
            let children = host.children(&filesystem, &p)?;
            let inode = node.borrow().inode;
            let parent = self.node(&self.parent_location(&p)?)?.borrow().inode;
            return directory::encode(
                &o.file_position,
                count,
                (inode, parent),
                children,
                false,
                copy,
            );
        }
        let inode = node.borrow().inode;
        let parent = self.node(&self.parent_location(&p)?)?.borrow().inode;
        let mut children = directory::metadata(&filesystem, &p.key);
        let mut prefix = p.clone();
        if prefix != b"/" {
            prefix.push(b'/');
        }
        let mut add = |name: Vec<u8>, child: ResolvedPath| -> Result<()> {
            let node = match self.node(&child) {
                Err(Errno(2)) if p.starts_with(b"/proc/") || p.as_ref() == b"/proc" => {
                    return Ok(())
                }
                result => result?,
            };
            let n = node.borrow();
            children.insert(name, (n.inode, ((n.mode & 0o170000) >> 12) as u8));
            Ok(())
        };
        if let Some(group) = self.proc_thread_directory(&p) {
            let ns = self.proc_namespace(&p);
            // Resolve the original group once. A concurrent exit can invalidate
            // an entry before its metadata lookup, without hiding its siblings.
            for peer in group.target.threads() {
                let tid = ns.local(peer.pid());
                if tid == 0 {
                    continue;
                }
                let name = tid.to_string().into_bytes();
                let mut child = prefix.clone();
                child.extend_from_slice(&name);
                child.proc_binding = Some(group.member(&child, peer));
                add(name, child)?;
            }
        } else {
            for name in self.mounted_pseudo_children(&p)? {
                let mut child = prefix.clone();
                child.extend_from_slice(&name);
                add(name, child)?;
            }
        }
        let numbered = directory::proc_fds(&p.key) && self.uses_pseudo(&p);
        directory::encode(
            &o.file_position,
            count,
            (inode, parent),
            children,
            numbered,
            copy,
        )
    }
}
