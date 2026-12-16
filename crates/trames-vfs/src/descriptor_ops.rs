// SPDX-License-Identifier: GPL-3.0-or-later
//! VFS descriptor ops; original resource and namespace boundaries.
use super::*;
impl Vfs {
    #[cfg(not(target_os = "none"))]
    pub fn attach_bridge(&mut self, broker: trames_bridge::Broker) {
        self.attach_bridge_device(Arc::new(broker));
    }
    pub fn attach_bridge_device(&mut self, device: Arc<dyn trames_bridge::Device>) {
        self.bridge = Some(device);
    }
    pub fn bridge_fd(&self, fd: u32) -> bool {
        self.descriptor(fd)
            .is_ok_and(|d| d.open.borrow().bridge.is_some())
    }
    pub fn has_bridge_descriptors(&self) -> bool {
        self.fds
            .entries()
            .values()
            .any(|d| d.open.borrow().bridge.is_some())
    }
    pub(super) fn open_id(&self) -> u64 {
        descriptor_factory::next_id(&self.next_open)
    }
    /// CLONE_FILES joins the same membership object; later edits need no propagation.
    pub fn share_descriptors_from(&mut self, other: &Self) {
        self.fds = other.fds.shared();
    }
    pub fn shares_descriptors_with(&self, other: &Self) -> bool {
        self.fds.shares_with(&other.fds)
    }
    /// Detach table metadata, retaining the same open descriptions. Structural
    /// clone/unshare/exec still execute at a joined lifecycle boundary.
    pub fn unshare_descriptors(&mut self) {
        // FD membership changes, but this process keeps the same live rlimit.
        let limit = self.descriptor_limit_handle();
        self.fds = self.fds.clone();
        self.fds.bind_limit(limit.0);
    }
    /// Immutable descriptor kinds for one CPU epoch. Cached per shared table
    /// version, so dispatch does not scan all descriptors on every syscall.
    pub fn stream_descriptors(&self) -> FdMask {
        self.descriptor_io_masks().0
    }
    /// Actual membership only; consumers must not scan the numeric ceiling.
    pub fn descriptor_numbers(&self) -> Vec<u32> {
        self.fds
            .entries()
            .iter()
            .filter_map(|(&fd, _)| (fd < MAX_FDS).then_some(fd))
            .collect()
    }
    /// Live admitted membership/status/CLOEXEC. Excluded owner controls keep
    /// their frozen epoch capabilities; those structural edits still join.
    pub fn fd_flags_snapshot(&self) -> FdFlags {
        self.descriptor_snapshots().0
    }
    pub(super) fn descriptor_snapshots(&self) -> (FdFlags, DirectFds) {
        let revision = FD_FLAGS_REVISION.load(Ordering::Relaxed);
        let mut cache = self.fds.cache();
        let cached = &cache.flags;
        if let Some((old, snapshot)) = cached {
            if *old == revision {
                if let Some((direct_revision, direct)) = &cache.direct {
                    if *direct_revision == revision {
                        return (
                            snapshot.clone(),
                            DirectFds(
                                direct.clone(),
                                Some(self.shared_files()),
                                None,
                                None,
                                self.monotonic.clone(),
                            ),
                        );
                    }
                }
            }
        }
        let descriptors = self.fds.entries();
        let mut entries = vec![
            None;
            descriptors
                .last_key_value()
                .map_or(0, |(&fd, _)| fd as usize + 1)
        ];
        let mut direct = vec![None; entries.len()];
        for (&fd, d) in descriptors.iter() {
            let open = d.open.borrow();
            if matches!(d.open, open_handle::OpenView::Owner(_)) {
                entries[fd as usize] = Some(DescriptorFlags {
                    status: open.flags.clone(),
                    cloexec: d.cloexec.clone(),
                });
                direct[fd as usize] = DirectFd::snapshot(&open);
            }
        }
        let snapshot = FdFlags(entries.into(), Some(self.shared_files()));
        cache.flags = Some((revision, snapshot.clone()));
        let direct = DirectFds(
            direct.into(),
            Some(self.shared_files()),
            None,
            None,
            self.monotonic.clone(),
        );
        cache.direct = Some((revision, direct.0.clone()));
        (snapshot, direct)
    }
    pub(super) fn ordinary_stream(o: &OpenDescription) -> bool {
        matches!(
            o.kind,
            FdKind::Stdin | FdKind::Stdout | FdKind::Stderr | FdKind::PipeRead | FdKind::PipeWrite
        ) || o.bridge.is_some()
            || o.local.as_ref().is_some_and(|socket| socket.kind() == 1)
    }
    /// Ready byte I/O shares original OFDs with message and terminal operations.
    /// Local sockets never reference worker Memory.
    pub fn epoch_stream_io(&self, fd: u32) -> bool {
        self.descriptor(fd)
            .is_ok_and(|d| Self::ordinary_stream(&d.open.borrow()))
    }
    pub(super) fn descriptor_io_masks(&self) -> (FdMask, FdMask) {
        self.fds
            .cache()
            .io
            .get_or_init(|| {
                let descriptors = self.fds.entries();
                let words = descriptors
                    .last_key_value()
                    .map_or(0, |(&fd, _)| (fd as usize + 1).div_ceil(64));
                let mut streams = vec![0; words];
                let mut files = vec![0; words];
                for (&fd, d) in descriptors.iter() {
                    let o = d.open.borrow();
                    if Self::ordinary_stream(&o) {
                        streams[fd as usize / 64] |= 1 << (fd % 64);
                    } else if Self::ordinary_file(&o, false).is_some() {
                        files[fd as usize / 64] |= 1 << (fd % 64);
                    }
                }
                while streams.last() == Some(&0) {
                    streams.pop();
                }
                while files.last() == Some(&0) {
                    files.pop();
                }
                (FdMask(streams.into()), FdMask(files.into()))
            })
            .clone()
    }
    /// Candidate regular files, not a cached authorization or mapping decision.
    /// Recheck epoch_file_io before effects: mmap need not edit the FD table.
    pub fn file_descriptors(&self) -> FdMask {
        self.descriptor_io_masks().1
    }
    pub(super) fn ordinary_file(o: &OpenDescription, write: bool) -> Option<NodeRef> {
        if !matches!(o.kind, FdKind::Node(_))
            || o.bridge.is_some()
            || o.kernel_log.is_some()
            || o.oom.is_some()
            || o.sysctl_control.is_some()
            || o.mount.as_ref().is_some_and(|m| {
                matches!(
                    m.kind,
                    mounts::Kind::Proc | mounts::Kind::Sysfs | mounts::Kind::Cgroup
                )
            })
        {
            return None;
        }
        let node = if write { o.node.clone() } else { o.data_node() }?;
        let regular = node.regular_file;
        regular.then_some(node)
    }
    /// Coordinator-only check against the retained inode, never a path lookup.
    /// Reads exclude shared writers in every VM; writes exclude all live maps.
    /// Writable shared snapshots must be committed before VFS can observe them.
    pub fn epoch_file_io(&self, fd: u32, write: bool) -> bool {
        matches!(self.epoch_io(fd, write), Some(EpochIo::File))
    }
    /// One retained-description lookup for service admission; no path cloning
    /// or second stream/file table walk in the coordinator's common I/O path.
    pub fn epoch_io(&self, fd: u32, write: bool) -> Option<EpochIo> {
        let o_descriptor = self.descriptor(fd).ok()?;
        let o = o_descriptor.open.borrow();
        if Self::ordinary_stream(&o) {
            return Some(EpochIo::Stream);
        }
        let node = Self::ordinary_file(&o, write)?;
        let ready =
            matches!(&node.borrow().content, Content::File(data) if data.epoch_io_safe(write));
        ready.then_some(EpochIo::File)
    }

    pub fn import_executable(&mut self, path: &[u8], bytes: Vec<u8>) -> Result<()> {
        self.import_reader(path, &mut bytes.as_slice(), true)
            .map(|_| ())
    }
    pub(super) fn check_parent_write(&self, path: &ResolvedPath) -> Result<NodeRef> {
        self.check_parent_write_mode(path, false)
    }
    pub(super) fn check_create_parent_write(&self, path: &ResolvedPath) -> Result<NodeRef> {
        self.check_parent_write_mode(path, true)
    }
    pub(super) fn check_parent_write_mode(
        &self,
        path: &ResolvedPath,
        create: bool,
    ) -> Result<NodeRef> {
        if self.proc_directory_tree(path) {
            self.node(path)?;
        }
        path.writable()?;
        if create {
            path.ids(self).creator(&self.credentials)?;
        }
        if Self::cgroup_mount(path)
            || path.mount.as_ref().is_some_and(|m| {
                m.devpts.is_some()
                    || matches!(
                        m.kind,
                        mounts::Kind::Mqueue | mounts::Kind::FuseControl | mounts::Kind::Debugfs
                    )
            })
        {
            return Err(Errno(1));
        }
        if self.pseudo_readonly(&path.key) && self.uses_pseudo(path) {
            let parent = path.parent();
            if self.proc_task_directory(&parent) && self.node(path).is_ok() {
                return Err(Errno(1));
            }
            if self.proc_directory_tree(path)
                && !self.allowed_on(&self.node(&parent)?.borrow(), 3, &parent)
            {
                return Err(Errno(13));
            }
            return Err(Errno(30));
        }
        let parent = self.node(&path.parent())?;
        if !self.allowed_on(&parent.borrow(), 3, path) {
            return Err(Errno(13));
        }
        Ok(parent)
    }
    pub fn poll(&self, fd: u32, events: u16) -> u16 {
        self.poll_signals(fd, events, 0)
    }
    /// Non-consuming FIONREAD query for guest queues, including native Wayland
    /// connections (whose incoming bytes use the same local socket channel).
    pub fn readable_bytes(&self, fd: u32) -> Result<Option<usize>> {
        let open_descriptor = self.descriptor(fd)?;
        let open = open_descriptor.open.borrow();
        if let Some(socket) = &open.local {
            return socket.readable_bytes().map(Some);
        }
        if let Some(socket) = open.socket.clone() {
            drop(open);
            return socket.readable_bytes().map_err(|e| Errno(e.0));
        }
        if let Some(end) = &open.pipe {
            return Ok(Some(end.data.lock().unwrap().available()));
        }
        Ok(match &open.anonymous {
            Some(events::Anonymous::Inotify(i)) => Some(i.queue.available()),
            _ => None,
        })
    }
    pub fn poll_signals(&self, fd: u32, events: u16, pending: u64) -> u16 {
        let Ok(d) = self.descriptor(fd) else {
            return 32;
        };
        let open = d.open.borrow();
        Self::poll_open(&open, events, pending, self.signal_reader.borrow().as_ref())
    }
    pub(super) fn poll_open(
        o: &OpenDescription,
        events: u16,
        pending: u64,
        reader: Option<&Arc<dyn SignalReader>>,
    ) -> u16 {
        if let Some(events::SharedControl::Perf(event)) = &o.control {
            return event.poll(events).0;
        }
        if let Some(events::SharedControl::MessageQueue(q)) = &o.control {
            return q.poll(events).0;
        }
        if let Some(events::SharedControl::Fuse(file)) = &o.control {
            return file.poll(events).0;
        }
        if let Some(events::SharedControl::Tun(file, _)) = &o.control {
            return if o.flags.get() & O_PATH != 0 {
                32
            } else {
                file.poll(events).0
            };
        }
        if let Some(events::SharedControl::Binder(process)) = &o.control {
            return if o.flags.get() & O_PATH != 0 {
                32
            } else {
                process
                    .poll_for(
                        reader
                            .and_then(|r| r.global_tid())
                            .unwrap_or(process.owner()),
                        events,
                    )
                    .0
            };
        }
        if let Some(events::SharedControl::Pid(pid)) = &o.control {
            return pid.poll(events).0;
        }
        if let Some(events::SharedControl::Sync(file)) = &o.control {
            return file.poll(events).0;
        }
        if let Some(watch) = o.proc_watch() {
            return watch.poll(events).0;
        }
        if let Some(end) = &o.pty {
            return end.pair.poll(end.master, events);
        }
        if let Some(log) = &o.kernel_log {
            return log.poll(events).0;
        }
        if let Some(events::SharedControl::Pressure(file)) = &o.control {
            return file.poll(events).0;
        }
        if let Some(events::SharedControl::Cgroup(file)) = &o.control {
            return if o.flags.get() & O_PATH != 0 {
                32
            } else {
                file.poll(events).0
            };
        }
        if matches!(o.kind, FdKind::Stdout | FdKind::Stderr) {
            return events & 4;
        }
        if let Some(local) = &o.local {
            return local.poll(events);
        }
        if let Some(anonymous) = &o.anonymous {
            return anonymous.poll(events, pending, reader, o.flags.get() & O_NONBLOCK != 0);
        }
        if let Some(bridge) = &o.bridge {
            return bridge.poll(events);
        }
        if let Some(socket) = &o.socket {
            return socket.poll(events).unwrap_or(8);
        }
        if let Some(end) = &o.pipe {
            return end.data.lock().unwrap().poll(
                end.read,
                end.write,
                end.initial_write_epoch,
                events,
            );
        }
        events & (poll_mask::READ_NORMAL | poll_mask::WRITE_NORMAL)
    }
    pub fn enable_terminal(&mut self) -> Result<()> {
        let pair = if let Some(pair) = self.embedding_terminal.get() {
            pair.clone()
        } else {
            let cached = self.pseudo.borrow().prepare(
                0,
                b"/dev/pts/0",
                Content::Device(pseudo::Device::Pts(0, 0)),
                0o20620,
            )?;
            let slave = cached.finish();
            {
                let mut node = slave.borrow_mut();
                node.uid = self.credentials.fsuid;
                node.gid = 5;
            }
            let pair = Pty::embedding(slave);
            self.embedding_terminal.get_or_publish(|| pair).clone()
        };
        self.ptys.lock().unwrap().insert(0, Arc::downgrade(&pair));
        self.set_controlling_terminal(Some(0))
            .expect("embedding terminal");
        if self.node(b"/dev/tty").is_err() {
            self.insert(b"/dev/tty".to_vec(), Content::Terminal, 0o20666)?;
        }
        for fd in 0..=2 {
            self.fds.insert(
                fd,
                Descriptor {
                    open: OpenHandle::new(OpenDescription {
                        shared: Arc::new(SharedOpenDescription {
                            _write_access: None,
                            console: Default::default(),
                            oom: None,
                            sysctl_control: None,
                            mount_file: None,
                            runtime_file: None,
                            socket: None,
                            _disk_file: None,
                            #[cfg(all(feature = "hostfs", unix))]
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
                            tcp_publication: Default::default(),
                            socket_control: None,
                            control: None,
                            read_node: None,
                            id: self.open_id(),
                            owner: (self.credentials.fsuid, self.credentials.fsgid),
                            kind: FdKind::Terminal,
                            flags: (2).into(),
                            file_position: Arc::default(),
                            flock: trames_shared::Published::new(),
                            ofd_records: Default::default(),
                            node: None,
                            pipe: None,
                            pty: Some(pty::PtyEnd::new(pair.clone(), false)),
                            local: None,
                            bridge: None,
                            kernel_log: None,
                            notification: None,
                        }),
                        anonymous: None,
                        namespace: None,
                        mount: None,
                    }),
                    cloexec: (false).into(),
                },
            );
        }
        Ok(())
    }
}
