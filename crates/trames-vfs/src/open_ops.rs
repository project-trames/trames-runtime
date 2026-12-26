// SPDX-License-Identifier: GPL-3.0-or-later
//! VFS open ops; original resource and namespace boundaries.
use super::*;
// Pre-decoded syscall and ring submissions bypass these raw VFS helpers.
pub(super) fn options(flags: u32, mode: u32, policy: u64) -> Result<OpenHow> {
    if policy == 0 {
        OpenHow::legacy(flags, mode)
    } else {
        OpenHow::strict(flags.into(), mode.into(), policy)
    }
    .map_err(Errno::open)
}
impl Vfs {
    #[cfg(test)]
    pub(super) fn available(&self, min: u32) -> Result<u32> {
        self.fds.available(min).ok_or(Errno(24))
    }
    pub fn open_at(&mut self, dirfd: i32, path: &[u8], flags: u32, mode: u32) -> Result<u32> {
        self.open_at_resolve(dirfd, path, flags, mode, 0)
    }
    pub fn open_at_resolve(
        &mut self,
        dirfd: i32,
        path: &[u8],
        flags: u32,
        mode: u32,
        policy: u64,
    ) -> Result<u32> {
        self.open_with(dirfd, path, options(flags, mode, policy)?)
    }
    pub fn open_with(&mut self, dirfd: i32, path: &[u8], how: OpenHow) -> Result<u32> {
        if self.host_resources() {
            let paths = self.path_queries();
            let files = FileEpoch::default().capture(self, true);
            if let Some(result) = paths.open_with(dirfd, path, how, &files) {
                return result;
            }
            let work = paths.take_open_work().ok_or(Errno(95))?;
            return match host_sync::Wait::default().file(self, work.run())? {
                FileValue::Count(fd) => Ok(fd as u32),
                _ => Err(Errno(5)),
            };
        }
        self.open_published::<false>(dirfd, path, how, None)
    }
    pub(super) fn open_published<const PATH_TRUNCATE: bool>(
        &mut self,
        dirfd: i32,
        path: &[u8],
        how: OpenHow,
        publication: Option<&DirectFiles>,
    ) -> Result<u32> {
        self.open_to::<PATH_TRUNCATE>(dirfd, path, how, publication, None)
    }
    pub(super) fn open_to<const PATH_TRUNCATE: bool>(
        &mut self,
        dirfd: i32,
        path: &[u8],
        how: OpenHow,
        publication: Option<&DirectFiles>,
        output: Option<&SharedFiles>,
    ) -> Result<u32> {
        // No host-I/O-free lookup guarantee exists for the disk-backed namespace.
        if how.resolve().cached() {
            return Err(Errno(11));
        }
        let (flags, mode, policy) = (how.flags(), how.mode(), how.resolve().bits());
        if flags & 0x40 != 0 && path.last() == Some(&b'/') {
            if path.len() >= MAX_PATH {
                return Err(Errno(36));
            }
            let mut plain = path;
            while plain.len() > 1 && plain.last() == Some(&b'/') {
                plain = &plain[..plain.len() - 1];
            }
            self.resolve_entry_policy(dirfd, plain, true, false, policy, false)?;
            return Err(Errno(21));
        }
        let membership = self
            .query
            .as_ref()
            .map_or_else(|| self.shared_files(), |q| q.files.clone());
        let reservation = output.unwrap_or(&membership).reserve()?;
        let resolved = self.resolve_entry_operation(
            dirfd,
            path,
            how.follow_final(),
            true,
            policy,
            true,
            (!PATH_TRUNCATE && flags & tmpfile::BIT == 0)
                .then_some(ResolveOperation::Fuse(fuse::PathOperation::Open(flags))),
            None,
        );
        let entry = match resolved {
            Ok(entry) => entry,
            Err(e) => {
                if let Some(q) = &self.query {
                    // The resolver still owns the operation until it returns
                    // the deferred open. Attach the reservation off-slot.
                    if let Some(mut work) = q.prepared.with(|p| p.fuse.take()) {
                        work.reserve_open(
                            reservation,
                            mode,
                            self.umask_capability(),
                            publication.cloned(),
                        );
                        q.prepare(|p| &mut p.fuse, Some(work));
                    }
                }
                return Err(e);
            }
        };
        let result = if flags & tmpfile::BIT != 0 {
            self.open_tmpfile::<PATH_TRUNCATE>(
                entry,
                flags,
                mode,
                publication,
                reservation,
                Default::default(),
            )
        } else {
            self.open_resolved::<PATH_TRUNCATE>(entry, flags, mode, publication, reservation)
        };
        if !PATH_TRUNCATE && flags & tmpfile::BIT == 0 {
            fuse::PathRetry::arm(
                self,
                dirfd,
                path,
                how.follow_final(),
                true,
                policy,
                true,
                fuse::PathOperation::Open(flags),
                None,
                true,
            );
        }
        result
    }
    pub(super) fn open_resolved<const PATH_TRUNCATE: bool>(
        &mut self,
        entry: ResolvedEntry,
        flags: u32,
        mode: u32,
        publication: Option<&DirectFiles>,
        reservation: fd_table::ReservedFd,
    ) -> Result<u32> {
        self.open_reserved::<PATH_TRUNCATE>(entry, flags, mode, publication, &mut Some(reservation))
    }
    pub(super) fn open_reserved<const PATH_TRUNCATE: bool>(
        &mut self,
        entry: ResolvedEntry,
        flags: u32,
        mode: u32,
        publication: Option<&DirectFiles>,
        reservation: &mut Option<fd_table::ReservedFd>,
    ) -> Result<u32> {
        self.open_reserved_phase::<PATH_TRUNCATE>(
            entry,
            flags,
            mode,
            publication,
            reservation,
            file_work::OpenPhase::New(Default::default()),
        )
    }
    /// Creation has only reserved an empty inode. Resolve an intervening
    /// create and check access before publication. Copy-up already holds
    /// the original grant and must not reacquire it after the wait.
    pub(super) fn open_reserved_phase<const PATH_TRUNCATE: bool>(
        &mut self,
        entry: ResolvedEntry,
        flags: u32,
        mode: u32,
        publication: Option<&DirectFiles>,
        reservation: &mut Option<fd_table::ReservedFd>,
        phase: file_work::OpenPhase,
    ) -> Result<u32> {
        let accepted = match &phase {
            file_work::OpenPhase::New(_) => None,
            file_work::OpenPhase::CopyUp { denied, .. } => Some(*denied),
        };
        let (mut p, target) = entry;
        let magic = match target {
            Some(ResolvedTarget::Inode(file)) => Some(file),
            Some(ResolvedTarget::Descriptor(open)) => {
                let original = open.borrow();
                if let Some(events::SharedControl::FuseFile(file)) = &original.control {
                    // A cached inode is still daemon-backed. Every FUSE magic
                    // reopen needs its original GETATTR followed by a new FH;
                    // generic inode open cannot replace that protocol.
                    let file = file.clone();
                    let path = if let FdKind::Node(path) = &original.kind {
                        path.clone()
                    } else {
                        Vec::new()
                    };
                    drop(original);
                    return self.reopen_fuse_file(
                        file,
                        path,
                        flags,
                        mode,
                        publication,
                        reservation,
                    );
                }
                if original.node.is_none() || original.namespace_resource.is_some() {
                    drop(original);
                    return self.reopen_proc_description(open, flags, publication, reservation);
                }
                drop(original);
                Some(self.proc_open_node(&open, &p)?)
            }
            None => None,
        };
        let mut forced_node = if let Some(file) = &magic {
            // Reopen the original inode through the ordinary open algorithm.
            // The accepted resource stays alive until this fresh OFD is ready.
            p = self
                .location(&file.node, &file.mount)
                .unwrap_or(ResolvedPath {
                    key: file.label.clone(),
                    directory_inode: None,
                    fuse_entry: None,
                    indexed_position: None,
                    #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                    host_position: None,
                    retained_directory: None,
                    proc_binding: file
                        .node
                        .proc_node
                        .get()
                        .and_then(|proc| proc.binding.clone()),
                    mount: file.mount.clone(),
                });
            Some(file.node.clone())
        } else {
            None
        };
        if flags & O_PATH == 0 {
            self.check_proc_inspection(&p, false)?;
        }
        let original = magic.as_ref().and_then(|m| m.file.as_ref());
        let oom = original
            .and_then(|o| o.oom.clone())
            .or_else(|| self.oom_for_path(&p));
        let network_control = original
            .and_then(|o| o.sysctl_control.as_ref())
            .map(|control| control.reopen(&self.credentials))
            .or_else(|| self.sysctl_control(&p));
        let mount_file = (flags & O_PATH == 0)
            .then(|| self.proc_mount_file(&p))
            .flatten();
        let proc_mem = proc_file::memory_path(&p) && self.uses_pseudo(&p);
        let check_write = |node: Option<&NodeRef>| -> Result<()> {
            if flags & O_PATH == 0 && (flags & 3 != 0 || flags & 0x200 != 0) {
                if let Some(mount) = &p.mount {
                    mount.writable_data(node)?;
                }
                if let Some(
                    control @ (sysctl::Control::Pty(..)
                    | sysctl::Control::UserNamespaces(..)
                    | sysctl::Control::UtsName(..)
                    | sysctl::Control::Namei(..)
                    | sysctl::Control::OverflowId(..)),
                ) = &network_control
                {
                    if !control.authorized(&self.credentials, self.lock_owner) {
                        return Err(Errno(13));
                    }
                }
            }
            if oom.is_none()
                && network_control.is_none()
                && self.uses_pseudo(&p)
                && self.pseudo_readonly(&p)
                && !proc_mem
                && !node.is_some_and(|n| n.seq_file)
                && (flags & 3 != 0
                    || flags & O_TRUNC != 0
                    || flags & O_CREAT != 0 && !self.proc_directory_tree(&p))
            {
                return Err(Errno(30));
            }
            Ok(())
        };
        if let Some((mount, fs)) = p
            .mount
            .as_ref()
            .filter(|_| flags & O_PATH == 0)
            .and_then(|m| m.fs.fuse.as_ref().map(|fs| (m, fs)))
            .filter(|_| {
                forced_node
                    .as_ref()
                    .or(p.directory_inode.as_ref())
                    .is_none_or(|node| {
                        matches!(
                            node.borrow().mode & 0o170000,
                            0o100000 | 0o040000 | 0o120000
                        )
                    })
            })
        {
            if PATH_TRUNCATE {
                return Err(Errno(21));
            }
            let query = self.query.as_ref().ok_or(Errno(95))?;
            let inode = self.node(&p)?;
            let denied = if flags & O_PATH == 0 {
                self.landlock_denied(
                    &p,
                    Some(&inode),
                    landlock::READ_DIR
                        | landlock::READ_FILE
                        | landlock::WRITE_FILE
                        | landlock::TRUNCATE,
                )?
            } else {
                0
            };
            let sticky_parent = if flags & O_CREAT != 0 && !inode.directory && magic.is_none() {
                let parent = self.parent_location(&p)?;
                if parent
                    .filesystem(self)
                    .fuse
                    .as_ref()
                    .is_none_or(|fs| fs.local_permissions())
                {
                    Some(self.node(&parent)?)
                } else {
                    None
                }
            } else {
                None
            };
            let mut pending = fuse::Metadata::open_inode(self, mount, fs, flags, inode)?;
            pending.retain_entry(p.fuse_entry.clone());
            pending.prepare_open(
                self.open_id(),
                mount.shared.clone(),
                p.key.clone(),
                flags,
                denied,
                self.credentials.open_identity(),
            );
            if let Some(parent) = sticky_parent {
                pending.retain_open_parent(parent);
            }
            pending.reserve_open(
                reservation.take().expect("original unpublished open slot"),
                mode,
                self.umask_capability(),
                publication.cloned(),
            );
            query.prepare(|p| &mut p.fuse, Some(Box::new(pending)));
            return query.defer();
        }
        let pressure_control = self
            .pressure_file(&p, flags)
            .map(events::SharedControl::Pressure);
        let mut runtime_file = None;
        let mut existed = match forced_node.clone().map_or_else(|| self.node(&p), Ok) {
            Ok(node) => {
                if flags & 0xc0 == 0xc0 {
                    return Err(Errno(17));
                }
                if flags & (3 | O_CREAT | O_TRUNC) != 0
                    && matches!(node.borrow().content, Content::Directory)
                {
                    return Err(Errno(21));
                }
                if accepted.is_none() {
                    check_write(Some(&node))?;
                }
                let proc_regular = {
                    let n = node.borrow();
                    n.volatile && matches!(n.content, Content::File(_))
                };
                if flags & O_PATH == 0
                    && (flags & 3 == 0 || node.seq_file || proc_mem)
                    && oom.is_none()
                    && network_control.is_none()
                    && mount_file.is_none()
                    && proc_regular
                {
                    runtime_file = self.proc_runtime_file(&p);
                    if proc_mem {
                        let file = runtime_file.as_ref().ok_or(Errno(3))?;
                        file.check_memory_open(&self.credentials, self.lock_owner)?;
                    }
                }
                if let Some(query) = &self.query {
                    let n = node.borrow();
                    // O_NOFOLLOW errors need no owner-only file capability.
                    // Decide before classifying whether a data open is shared.
                    if flags & O_PATH == 0 && matches!(n.content, Content::Symlink(_)) {
                        return Err(Errno(if flags & O_DIRECTORY != 0 { 20 } else { 40 }));
                    }
                    let pty = (self.terminal_task.get().is_some()
                        || p.mount
                            .as_ref()
                            .is_some_and(|m| m.devpts.is_some() && m.shared_resources().is_some()))
                        && flags & O_PATH == 0
                        && match n.content {
                            Content::Device(pseudo::Device::Ptmx) => true,
                            Content::Device(pseudo::Device::Pts(_, _)) => {
                                flags & 0x100 != 0 || self.terminal_task.get().is_some()
                            }
                            _ => false,
                        };
                    let controlling_tty = matches!(n.content, Content::Terminal)
                        && self.terminal_task.get().is_some();
                    // O_PATH retains inode/mount identity without opening the
                    // device or rendering volatile bytes (including devpts).
                    if !query.original
                        && flags & O_PATH == 0
                        && !pty
                        && !controlling_tty
                        && !matches!(n.content, Content::Fifo(_) | Content::MessageQueue(_))
                        && node.simple_device.is_none()
                        && !matches!(n.content, Content::Device(device) if device.source_open())
                        && !(matches!(n.content, Content::Directory)
                            && matches!(p.as_ref(), b"/dev/dri" | b"/dev/block"))
                        && oom.is_none()
                        && network_control.is_none()
                        && mount_file.is_none()
                        && pressure_control.is_none()
                        && runtime_file.is_none()
                        && !(Self::cgroup_mount(&p)
                            && matches!(n.content, Content::Directory | Content::File(_)))
                        && !(p.mount.as_ref().is_some_and(|m| m.devpts.is_some())
                            && matches!(n.content, Content::Directory))
                        && !(node.proc_node.get().is_some()
                            && (flags & O_PATH != 0 || matches!(n.content, Content::Directory)))
                        && (n.volatile
                            // A live executable retains the same anonymous inode
                            // capability as a proc fd, even after CLOEXEC closes
                            // its last descriptor. Reopen through normal shared
                            // open/permission handling instead of owner fallback.
                            || n.seals.is_some()
                                && magic
                                    .as_ref()
                                    .is_none_or(|m| m.file.is_none() && m._image.is_none())
                            || !matches!(
                                n.content,
                                Content::File(_) | Content::Directory | Content::Socket(_)
                            ))
                    {
                        return query.defer();
                    }
                }
                true
            }
            Err(Errno(2)) => false,
            Err(e) => return Err(e),
        };
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        let mut created_host_file = None;
        if !existed {
            if flags & O_CREAT == 0 || flags & O_DIRECTORY != 0 || self.proc_directory_tree(&p) {
                return Err(Errno(2));
            }
            check_write(None)?;
            self.check_create_parent_write(&p)?;
            let resume = |phase, reservation| file_work::ResourceOpen {
                entry: (p.clone(), None),
                flags,
                mode,
                path_truncate: PATH_TRUNCATE,
                phase,
                publication: publication.cloned(),
                reservation,
            };
            #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
            let native_created = if let Some(host) = &p.filesystem_ref(self).host {
                let filesystem = p.filesystem(self);
                // A competing create can be in native I/O. Park the
                // original open before any side effect, just like a
                // storage-backed create. On wake recheck existence,
                // access and O_EXCL with the same reserved descriptor.
                let _namespace = if let Some(query) = &self.query {
                    match filesystem.namespace.enter() {
                        Ok(owner) => owner,
                        Err(gate) => {
                            return resume(phase, reservation.take())
                                .park(query, trames_memory::PageWait::resource(gate))
                        }
                    }
                } else {
                    filesystem.namespace.for_caller()?
                };
                self.landlock_check_parent(&p, None, landlock::MAKE_REG)?;
                match host.create_open(&filesystem, &p, flags, mode, self.umask()) {
                    Ok((node, lease)) => {
                        self.notification_link(&p, &node, true);
                        self.notification_entry(&p, inotify::CREATE, 0, false);
                        created_host_file = Some(lease);
                    }
                    Err(Errno(17)) if flags & 0x80 == 0 => existed = true,
                    Err(e) => return Err(e),
                }
                true
            } else {
                false
            };
            #[cfg(not(all(feature = "hostfs", any(unix, target_os = "none"))))]
            let native_created = false;
            if !native_created {
                let file_work::OpenPhase::New(creation) = phase else {
                    return Err(Errno(2));
                };
                let created = self.create_file(
                    &p,
                    creation,
                    |v, data| {
                        v.insert_node(
                            p.clone(),
                            Content::File(data),
                            0o100000 | (mode & 0o7777),
                            true,
                            true,
                            true,
                        )
                    },
                    |creation| resume(file_work::OpenPhase::New(creation), reservation.take()),
                );
                match created {
                    Err(Errno(17)) if flags & 0x80 == 0 => existed = true,
                    result => forced_node = Some(result?),
                }
            }
        }
        let node = forced_node.map_or_else(|| self.node(&p), Ok)?;
        let landlock_denied = if let Some(denied) = accepted {
            denied
        } else if self.credentials.landlock.fs_mask() == 0 {
            0
        } else {
            let retained = magic
                .as_ref()
                .and_then(|file| self.landlock_retained_path(file));
            let path = if magic.is_some() {
                retained.as_ref()
            } else {
                Some(&p)
            };
            self.landlock_open::<PATH_TRUNCATE>(path, &node, flags)?
        };
        let fuse_special = node.fuse_leaf.get().is_some()
            && !matches!(
                node.borrow().mode & 0o170000,
                0o100000 | 0o040000 | 0o120000
            );
        if accepted.is_none() && existed && flags & O_CREAT != 0 && !fuse_special {
            self.check_sticky_create(&p, &node)?;
        }
        if accepted.is_none() {
            let n = node.borrow();
            self.check_device_open(&n, flags)?;
            if flags & O_NOATIME != 0 {
                let (uid, gid) = p.ids(self).owner(n.uid, n.gid);
                if self.credentials.fsuid != uid
                    && !self.credentials.inode_cap(capabilities::FOWNER, uid, gid)
                {
                    return Err(Errno(1));
                }
            }
            if matches!(n.content, Content::Symlink(_)) && flags & O_PATH == 0 {
                return Err(Errno(if flags & O_DIRECTORY != 0 { 20 } else { 40 }));
            }
            if matches!(n.content, Content::Directory) && flags & (3 | O_CREAT | O_TRUNC) != 0 {
                return Err(Errno(21));
            }
            if matches!(n.content, Content::Directory)
                && flags & O_DIRECT != 0
                && flags & O_PATH == 0
            {
                return Err(Errno(22));
            }
            if flags & O_DIRECTORY != 0
                && flags & tmpfile::BIT == 0
                && !matches!(n.content, Content::Directory)
            {
                return Err(Errno(20));
            }
            if existed
                && !(flags & tmpfile::BIT != 0 && node.tmpfile.load(Ordering::Relaxed) != 0)
                && !fuse_special
                && flags & O_PATH == 0
                && !network_control
                    .as_ref()
                    .is_some_and(|control| control.authorized(&self.credentials, self.lock_owner))
                && ((flags & 3 != 1 && !self.allowed_on(&n, 4, &p))
                    || ((flags & 3 != 0 || flags & 0x200 != 0) && !self.allowed_on(&n, 2, &p)))
            {
                return Err(Errno(13));
            }
            if matches!(n.content, Content::Socket(_)) && flags & O_PATH == 0 {
                return Err(Errno(6));
            }
            if flags & O_PATH == 0
                && p.mount
                    .as_ref()
                    .is_some_and(|m| m.flags.get() & mounts::MS_NODEV != 0)
                && matches!(
                    n.content,
                    Content::Device(_) | Content::Null | Content::Terminal
                )
            {
                return Err(Errno(13));
            }
        }
        let mut write_access = if node.regular_file && (fd_can_write(flags) || flags & O_TRUNC != 0)
        {
            Some(executable::WriteAccess::acquire(
                &node,
                p.mount.as_ref().map(|m| &m.identity),
            )?)
        } else {
            None
        };
        if fd_can_write(flags) || flags & O_TRUNC != 0 {
            let scope = resource_io::Scope::enter();
            let result = self.overlay_prepare(&p, &node, flags & 0x200 != 0);
            let pending = scope.finish();
            if let Some(pending) = pending {
                if let Some(query) = &self.query {
                    let original = magic
                        .clone()
                        .unwrap_or_else(|| Self::original_inode(&p, &node));
                    return file_work::ResourceOpen {
                        entry: (p.clone(), Some(ResolvedTarget::Inode(original))),
                        flags,
                        mode,
                        path_truncate: PATH_TRUNCATE,
                        phase: file_work::OpenPhase::CopyUp {
                            denied: landlock_denied,
                            _access: write_access.take(),
                        },
                        publication: publication.cloned(),
                        reservation: reservation.take(),
                    }
                    .park(query, pending.wait);
                }
                return Err(resource_io::memory_error(pending.wait.fault(0)));
            }
            result?;
            if let Some(access) = &mut write_access {
                access.retain_layer()?;
                if let Some(o) = p.filesystem_ref(self).overlay_handle() {
                    o.retain_writer(&node, access)?;
                }
            }
        }
        if flags & O_PATH == 0 {
            self.overlay_check_open(&p, &node, flags)?;
        }
        let disk_file = if flags & O_PATH == 0 {
            match &node.borrow().content {
                Content::File(data) => Some(
                    data.private_lease(fd_can_write(flags) || flags & O_TRUNC != 0)?
                        .map(Into::into)
                        .unwrap_or_default(),
                ),
                _ => None,
            }
        } else {
            None
        };
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        let host_file = match created_host_file {
            Some(file) => Some(file),
            None => p
                .filesystem_ref(self)
                .host
                .as_ref()
                .map(|host| host.lease_path(p.filesystem_ref(self), &p, &node, flags))
                .transpose()?
                .flatten(),
        };
        let truncate = existed
            && flags & 0x200 != 0
            && !node.seq_file
            && !proc_mem
            && !Self::cgroup_mount(&p)
            && oom.is_none()
            && network_control.is_none();
        if self.query.is_none() && truncate {
            let mut n = node.borrow_mut();
            if let Content::File(b) = &mut n.content {
                b.truncate(0)?;
                n.times[1] = storage::Timestamp::now();
                n.times[2] = n.times[1];
                drop(n);
                p.filesystem(self).checkpoint_metadata(&node)?;
                inotify::notify(&node, inotify::MODIFY, None);
            }
        }
        if flags & O_PATH == 0
            && matches!(
                node.borrow().content,
                Content::Device(pseudo::Device::Unregistered(_))
            )
        {
            return Err(Errno(6));
        }
        let bridge = if flags & O_PATH == 0 {
            if let Content::Device(pseudo::Device::Bridge(channel)) = node.borrow().content {
                Some(
                    self.bridge
                        .as_ref()
                        .ok_or(Errno(19))?
                        .connect_channel(channel)
                        .map_err(Errno)?,
                )
            } else {
                None
            }
        } else {
            None
        };
        let kernel_log = (flags & O_PATH == 0
            && matches!(node.borrow().content, Content::Device(pseudo::Device::Kmsg)))
        .then(|| kernel_log::Kmsg::new(self.kernel_log.clone()));
        let pty = if flags & O_PATH != 0 {
            None
        } else {
            match node.borrow().content {
                Content::Device(pseudo::Device::Ptmx) => Some(self.allocate_pty(&p)?),
                Content::Device(pseudo::Device::Pts(id, _)) => {
                    let pair = self.pty_by_id(id).ok_or(Errno(5))?;
                    // A retained devpts inode must never reopen a new pair
                    // that happens to have recycled the same scheduler ID.
                    if ((pair.private() || p.mount.as_ref().is_some_and(|m| m.devpts.is_some()))
                        && !Arc::ptr_eq(&node, &pair.slave))
                        || pair.locked.load(core::sync::atomic::Ordering::Relaxed)
                        || !pair
                            .master_alive
                            .load(core::sync::atomic::Ordering::Relaxed)
                    {
                        return Err(Errno(5));
                    }
                    Some(PtyEnd::open_slave(pair)?)
                }
                Content::Terminal => match self.controlling_terminal() {
                    None => return Err(Errno(6)),
                    Some(id) => {
                        let pair = self.pty_by_id(id).ok_or(Errno(6))?;
                        if !pair
                            .master_alive
                            .load(core::sync::atomic::Ordering::Relaxed)
                        {
                            return Err(Errno(6));
                        }
                        Some(PtyEnd::open_slave(pair)?)
                    }
                },
                _ => None,
            }
        };
        let pipe = if let Content::Fifo(pipe) = &node.borrow().content {
            PipeEnd::open(pipe, flags, self)?
        } else {
            None
        };
        let flags = if flags & O_PATH == 0 {
            flags | 0x20000
        } else {
            flags
        }; // ARM64 openat forces O_LARGEFILE except for O_PATH.
        let notification = if flags & O_PATH != 0 {
            None
        } else {
            let link = match original {
                Some(open) => open
                    .notification
                    .as_ref()
                    .and_then(|lease| lease.link.clone()),
                None => self.event_link(&p, &node),
            };
            Some(FileClose::open::<PATH_TRUNCATE>(&node, flags, link))
        };
        let read_node = if flags & O_PATH == 0 && flags & 3 == 0 {
            match &node.borrow().content {
                Content::File(storage::FileData::Lower(source)) => Some(source.clone()),
                Content::File(storage::FileData::Layer(file)) => Some(file.node.clone()),
                _ => None,
            }
        } else {
            None
        };
        let binder_control = if flags & O_PATH == 0 {
            match node.borrow().content {
                Content::MessageQueue(ref q) => {
                    Some(events::SharedControl::MessageQueue(q.clone()))
                }
                Content::Device(pseudo::Device::Fuse) => Some(events::SharedControl::Fuse(
                    fuse::Device::new(self.credentials.user_namespace.clone()),
                )),
                Content::Device(pseudo::Device::Tun) => Some(events::SharedControl::Tun(
                    self.network.open_tun(),
                    self.root_network.user_namespace.clone(),
                )),
                Content::Device(pseudo::Device::Binder(device)) => {
                    Some(events::SharedControl::Binder(self.binder.open(
                        device as usize,
                        self.lock_owner,
                        self.credentials.euid,
                    )))
                }
                Content::Device(pseudo::Device::Dxg) => {
                    let devices = self.pseudo.borrow().dxg.get().cloned().ok_or(Errno(19))?;
                    Some(events::SharedControl::Dxg(devices.open(self.lock_owner)))
                }
                Content::Device(pseudo::Device::SwSync) => {
                    Some(events::SharedControl::Sync(sync_file::File::timeline(
                        self.pseudo
                            .borrow()
                            .runtime
                            .monotonic_origin
                            .unwrap_or_else(trames_shared::time::Instant::now),
                    )))
                }
                _ => None,
            }
        } else {
            None
        };
        let cgroup_control = self
            .cgroup_file(&p, &node)?
            .map(events::SharedControl::Cgroup);
        let automatic_terminal = pty
            .as_ref()
            .filter(|end| !end.master && flags & 0x100 == 0)
            .cloned();
        let descriptor = Descriptor {
            open: OpenHandle::new(OpenDescription {
                shared: Arc::new(SharedOpenDescription {
                    _write_access: if fd_can_write(flags) {
                        write_access.take()
                    } else {
                        None
                    },
                    console: Default::default(),
                    oom,
                    sysctl_control: network_control,
                    mount_file,
                    runtime_file,
                    socket: None,
                    _disk_file: disk_file,
                    #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                    host_file,
                    native_image: None,
                    mount_resource: trames_shared::Published::new(),
                    mount_use: Default::default(),
                    directory_mount: Default::default(),
                    namespace_resource: None,
                    landlock_denied,
                    link_credentials: Some(self.credentials.open_identity()),
                    file_authority: Default::default(),
                    epoll_parents: Default::default(),
                    socket_namespace: None,
                    control: binder_control.or(cgroup_control).or(pressure_control),
                    read_node,
                    id: self.open_id(),
                    owner: (self.credentials.fsuid, self.credentials.fsgid),
                    kind: if flags & O_PATH == 0
                        && (pty.is_some()
                            || matches!(
                                node.borrow().content,
                                Content::Terminal | Content::Device(pseudo::Device::Pts(_, _))
                            ))
                    {
                        FdKind::Terminal
                    } else {
                        FdKind::Node(p.key.clone())
                    },
                    flags: (flags & !(O_CLOEXEC | OPEN_ONLY_FLAGS)).into(),
                    file_position: Arc::default(),
                    flock: trames_shared::Published::new(),
                    ofd_records: Default::default(),
                    node: Some(node),
                    pipe,
                    pty,
                    local: None,
                    bridge,
                    kernel_log,
                    notification,
                }),
                mount: p.mount.map(OpenMount::Owner),
                anonymous: None,
                namespace: None,
            }),
            cloexec: (flags & O_CLOEXEC != 0).into(),
        };
        if let Some(query) = &self.query {
            if truncate || PATH_TRUNCATE {
                let OpenHandle::Shared(shared) = &descriptor.open else {
                    return query.defer();
                };
                let file = SharedFd::new(shared.clone());
                let target = if PATH_TRUNCATE {
                    Some(file.filesystem_target())
                } else {
                    file.file_target()
                };
                if let Some(target) = target {
                    query.prepare(
                        |p| &mut p.open,
                        Some(file_work::PreparedOpen {
                            _truncate_access: write_access,
                            reservation: reservation
                                .take()
                                .expect("original unpublished open slot"),
                            target,
                            cloexec: descriptor.cloexec,
                            publication: publication.cloned(),
                        }),
                    );
                    return query.defer();
                }
            }
        }
        if let Some(files) = publication {
            files.publish_open(self, &descriptor.open.borrow());
        }
        let number = reservation
            .take()
            .expect("original unpublished open slot")
            .publish(descriptor, self.query.is_none().then_some(&self.fds))?;
        if let (Some(end), Some(task)) = (automatic_terminal, self.terminal_task()) {
            end.pair.bind_signal_route(task.clone());
            let _ = task.acquire(&end.pair, false, fd_can_read(flags), true);
        }
        Ok(number)
    }
}
