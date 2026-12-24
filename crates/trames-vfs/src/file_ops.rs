// SPDX-License-Identifier: GPL-3.0-or-later
//! VFS file ops; original resource and namespace boundaries.
use super::*;

/// Transfers and file workers reach the same endpoint without going through
/// the direct socket syscall. Admit the transport only for the byte operation,
/// never across file I/O, copyout or a parked pipe reservation.
fn socket_io<T>(socket: &NetSocket, control: bool, run: impl FnOnce() -> Result<T>) -> Result<T> {
    if !resource_io::can_suspend() {
        return run();
    }
    trames_memory::PageWait::try_io(|signal| {
        if control {
            socket.with_control(signal, |_| run())
        } else {
            socket.with_data(signal, |_| run())
        }
    })
    .map_err(|wait| resource_io::memory_error(wait.fault(0)))?
}

impl Vfs {
    pub fn close(&mut self, fd: u32) -> Result<()> {
        if let Some(result) = self.fds.membership().close(fd, self.lock_owner) {
            if !self.detached_mounts.is_empty() {
                self.reap_detached_mounts();
            }

            return result;
        }
        let descriptor = self.fds.close(fd)?;
        self.release_record_locks(&descriptor);
        drop(descriptor);

        self.reap_detached_mounts();
        Ok(())
    }
    pub fn fifo_open_ready(&self, fd: u32) -> Result<bool> {
        let d = self.fds.get(&fd).ok_or(Errno(9))?;
        let o = d.open.borrow();
        let Some(end) = &o.pipe else { return Ok(true) };
        Ok(end.open_ready())
    }
    pub fn close_range(&mut self, first: u32, last: u32, flags: u32) -> Result<()> {
        // Task namespace transactions detach Files before UNSHARE reaches here.
        self.shared_files()
            .close_range(first, last, flags, self.lock_owner)?;

        self.reap_detached_mounts();
        Ok(())
    }
    pub fn close_all(&mut self) {
        let descriptors = self.fds.drain();
        for d in descriptors.values() {
            self.release_record_locks(d);
        }
        drop(descriptors);

        self.reap_detached_mounts();
    }
    /// Detach a task's view while another task retains the shared file table.
    /// No descriptor has actually closed, so POSIX process locks stay held.
    pub fn detach_file_table(&mut self) {
        let mut empty = DescriptorTable::default();
        empty.share_limit(&self.fds);
        self.fds = empty;
    }
    /// exit/exec drops this task's table reference. Only the final reference
    /// closes entries; no process-table scan or separate files_id is needed.
    pub fn release_descriptors(&mut self) {
        self.fds.retire(self.lock_owner);
        self.collect_retired_descriptors();
    }
    /// Collect owner-local projections after the original FileTableOwner has
    /// retired. Source exits must not re-run descriptor or process-lock release.
    pub fn collect_retired_descriptors(&mut self) {
        self.detach_file_table();

        self.reap_detached_mounts();
    }
    pub fn file_table_owner(&self) -> FileTableOwner {
        self.fds.task_owner()
    }
    pub fn close_exec(&mut self) {
        self.fds.membership().close_exec(self.lock_owner);
        self.reap_detached_mounts();
    }
    pub fn dup(&mut self, old: u32, min: u32, cloexec: bool) -> Result<u32> {
        if let Some(result) = self.fds.membership().duplicate(old, min, cloexec) {
            return result;
        }
        self.fds.duplicate(old, min, cloexec)
    }
    pub fn dup3(&mut self, old: u32, new: u32, flags: u32) -> Result<u32> {
        if let Some(result) = self
            .fds
            .membership()
            .duplicate_to(old, new, flags, self.lock_owner)
        {
            if !self.detached_mounts.is_empty() {
                self.reap_detached_mounts();
            }
            return result;
        }
        if let Some(replaced) = self.fds.duplicate_to(old, new, flags)? {
            self.release_record_locks(&replaced);
        }
        self.reap_detached_mounts();
        Ok(new)
    }
    pub fn flags(&self, fd: u32) -> Result<u32> {
        let d = self.descriptor(fd)?;
        let open = d.open.borrow();
        Ok(open.flags.get() | if d.cloexec.get() { O_CLOEXEC } else { 0 })
    }
    pub fn set_cloexec(&mut self, fd: u32, enabled: bool) -> Result<()> {
        self.descriptor(fd)?.cloexec.set(enabled);
        Ok(())
    }
    pub fn set_status_flags(&mut self, fd: u32, flags: u32) -> Result<()> {
        self.descriptor_control(fd)?
            .short(fd, 4, flags.into(), &self.credentials)
            .map(drop)
    }
    pub fn check_status_flags(&self, fd: u32, flags: u32) -> Result<()> {
        let descriptor = self.descriptor(fd)?;
        let open = descriptor.open.borrow();
        fd_status::check_status(&open, &self.credentials, flags)
    }
    pub fn set_nonblocking(&self, fd: u32, enabled: bool) -> Result<()> {
        self.descriptor(fd)?
            .open
            .borrow()
            .flags
            .nonblocking(enabled)
    }
    pub fn pipe(&mut self, flags: u32) -> Result<[u32; 2]> {
        self.descriptor_factory().pipe(flags)
    }
    /// Bounded splice through a pipe. Commit pipe consumption only after the
    /// destination accepts bytes; EAGAIN must never lose buffered stream data.
    /// Existing splice descriptor/type prelude, without byte or offset effects.
    pub fn check_splice(
        &self,
        input: u32,
        output: u32,
        from: Option<u64>,
        to: Option<u64>,
    ) -> Result<()> {
        let source = self.descriptor(input)?.open.clone();
        let dest = self.descriptor(output)?.open.clone();
        Self::splice_pipes(&source, &dest, from, to).map(|_| ())
    }
    #[allow(clippy::type_complexity)] // Original read/write pipe-end capabilities.
    pub(super) fn splice_pipes(
        source: &OpenHandle,
        dest: &OpenHandle,
        from: Option<u64>,
        to: Option<u64>,
    ) -> Result<(Option<(Pipe, bool)>, Option<(Pipe, bool)>)> {
        if OpenHandle::ptr_eq(source, dest) {
            return Err(Errno(22));
        }
        let source_pipe = {
            let o = source.borrow();
            if !fd_can_read(o.flags.get()) {
                return Err(Errno(9));
            }
            o.pipe.as_ref().map(|p| (p.pipe.clone(), p.read))
        };
        let dest_pipe = {
            let o = dest.borrow();
            if !fd_can_write(o.flags.get()) {
                return Err(Errno(9));
            }
            if o.flags.get() & 0x400 != 0 {
                return Err(Errno(22));
            }
            o.pipe.as_ref().map(|p| (p.pipe.clone(), p.write))
        };
        for (open, write) in [(source, false), (dest, true)] {
            let o = open.borrow();
            if o.socket.as_ref().is_some_and(|s| {
                s.info().is_some_and(|i| i.kind != 1)
                    && !(write && source_pipe.is_some() && s.is_inet_message())
            }) || o.local.as_ref().is_some_and(|s| s.kind() != 1)
            {
                return Err(Errno(22));
            }
        }
        if source_pipe.is_none() && dest_pipe.is_none() {
            return Err(Errno(22));
        }
        if source_pipe.is_some() && from.is_some() || dest_pipe.is_some() && to.is_some() {
            return Err(Errno(29));
        }
        if let (Some((a, _)), Some((b, _))) = (&source_pipe, &dest_pipe) {
            if Arc::ptr_eq(&a.data, &b.data) {
                return Err(Errno(22));
            }
        }
        if source_pipe.as_ref().is_some_and(|(_, read)| !*read)
            || dest_pipe.as_ref().is_some_and(|(_, write)| !*write)
        {
            return Err(Errno(9));
        }
        Ok((source_pipe, dest_pipe))
    }
    pub fn tee(&mut self, input: u32, output: u32, count: u64, flags: u32) -> Result<u64> {
        if let Some(result) = StreamTransfer::tee_empty(count, flags) {
            return result;
        }
        let files = self.shared_files();
        let input = files.query_lookup(input).ok_or(Errno(9))??;
        let output = files.query_lookup(output).ok_or(Errno(9))??;
        match StreamTransfer::tee(input, output, count, flags)?
            .execute(&mut transfer_io::Session::Task(self))?
        {
            FileValue::Transfer { count, .. } => Ok(count),
            _ => unreachable!("pipe transfer"),
        }
    }
    pub fn splice(
        &mut self,
        input: u32,
        output: u32,
        count: usize,
        from: Option<u64>,
        to: Option<u64>,
    ) -> Result<usize> {
        let files = self.shared_files();
        if let (Some(Ok(source)), Some(Ok(dest))) = (files.lookup(input), files.lookup(output)) {
            if StreamTransfer::admitted(&source, &dest) {
                let transfer = StreamTransfer::new(source, dest, from, to, count as u64, true, 0);
                // A private-disk child can park on resource admission just as
                // a daemon operation can. The original query must retain the
                // enclosing pipe reservation, offsets and read/write cursor.
                {
                    let target = transfer.output.filesystem_target();
                    let command = FileCommand::Transfer(transfer);
                    return match self.transfer_work(FileWork::from_vfs(self, target, command))? {
                        FileValue::Transfer { count, .. } => Ok(count as usize),
                        _ => unreachable!("retained splice result"),
                    };
                }
            }
        }
        let source = self.descriptor(input)?.open.clone();
        let dest = self.descriptor(output)?.open.clone();
        let (source_pipe, dest_pipe) = Self::splice_pipes(&source, &dest, from, to)?;
        if count == 0 {
            return Ok(0);
        }
        if let Some((pipe, _)) = source_pipe {
            let (read, bytes) = stream_transfer::ReadLease::take(pipe.data.clone(), count)?;
            if bytes.is_empty() {
                return Ok(0);
            }
            let n = if let Some((target, _)) = &dest_pipe {
                let mut write =
                    stream_transfer::WriteLease::for_pipe(target.data.clone(), bytes.len())?;
                write.transfer(&bytes, Some(&read), false)?
            } else if let Some(offset) = to {
                self.pwrite(output, &bytes, offset)?
            } else {
                self.write(output, &bytes)?
            };
            read.commit(n);
            return Ok(n);
        }
        let (pipe, _) = dest_pipe.unwrap();
        let mut write = stream_transfer::WriteLease::take(pipe.data.clone(), count)?;
        let bytes = if let Some(offset) = from {
            self.pread(input, write.count, offset)?
        } else {
            self.read(input, write.count)?
        };
        write.transfer(&bytes, None, false)
    }
    pub fn tun_file(&self, fd: u32) -> Result<Option<TunOperation>> {
        let d = self.descriptor(fd)?;
        let o = d.open.borrow();
        if o.flags.get() & O_PATH != 0 {
            return Err(Errno(9));
        }
        Ok(match &o.control {
            Some(events::SharedControl::Tun(file, namespace)) => Some(TunOperation {
                file: file.clone(),
                namespace: namespace.clone(),
            }),
            _ => None,
        })
    }
    pub fn read(&mut self, fd: u32, count: usize) -> Result<Vec<u8>> {
        self.refresh_pseudo_fd(fd)?;
        let descriptor = self.descriptor(fd)?;
        self.read_description(&descriptor.open, count)
    }
    pub(super) fn read_description(&mut self, file: &OpenHandle, count: usize) -> Result<Vec<u8>> {
        if self.host_resources() {
            let target = FileTarget(SharedFd::new(file.borrow().shared.clone()));
            if target.regular_file() {
                return self
                    .host_file_work(FileWork::from_vfs(
                        self,
                        target,
                        FileCommand::Read {
                            count,
                            offset: None,
                        },
                    ))?
                    .into_bytes()
                    .ok_or(Errno(5));
            }
        }
        let o = file.borrow();
        if let Some(kind) = o.node.as_ref().and_then(|n| n.simple_device) {
            return o.simple_read(kind, count);
        }
        if !fd_can_read(o.flags.get()) {
            return Err(Errno(9));
        }
        if let Some(events::SharedControl::MessageQueue(q)) = &o.control {
            return q.read(&o.file_position, count);
        }
        if let Some(events::SharedControl::Fuse(file)) = &o.control {
            let file = file.clone();
            drop(o);
            return file.connection()?.read(count);
        }
        if let Some(events::SharedControl::Tun(file, _)) = &o.control {
            let file = file.clone();
            drop(o);
            return file.read(count).map_err(|e| Errno(e.0));
        }
        if let Some(file) = &o.mount_file {
            let mut position = o.file_position.acquire()?;
            let bytes = file.read(position.value, count, &self.cgroup_namespace.path);
            position.value += bytes.len() as u64;
            drop(position);
            o.notify_read(&bytes);
            return Ok(bytes);
        }
        if let Some(file) = &o.runtime_file {
            let mut position = o.file_position.acquire()?;
            let bytes = file.read(position.value, count, self)?;
            position.value += bytes.len() as u64;
            drop(position);
            o.notify_read(&bytes);
            return Ok(bytes);
        }
        if let Some(control) = &o.sysctl_control {
            let mut position = o.file_position.acquire()?;
            let data = control.read(position.value, count, self)?;
            position.value += data.len() as u64;
            drop(position);
            o.notify_read(&data);
            return Ok(data);
        }
        if o.oom.is_some() {
            let mut position = o.file_position.acquire()?;
            if let Some(data) = Self::oom_read(&o, position.value, count)? {
                position.value += data.len() as u64;
                drop(position);
                o.notify_read(&data);
                return Ok(data);
            }
        }
        if let Some(events::SharedControl::Pressure(file)) = &o.control {
            let mut position = o.file_position.acquire()?;
            let data = file.read(position.value, count);
            position.value += data.len() as u64;
            return Ok(data);
        }
        if let Some(events::SharedControl::Cgroup(file)) = &o.control {
            let mut position = o.file_position.acquire()?;
            let data = file
                .cgroup_read(&self.cgroup_access(), position.value, count)?
                .ok_or(Errno(19))?;
            position.value += data.len() as u64;
            drop(position);
            o.notify_read(&data);
            return Ok(data);
        }
        if let Some(log) = &o.kernel_log {
            return log.read(count);
        }
        if let Some(local) = &o.local {
            return self
                .local_view(local.clone())
                .recv(count, 0)
                .map(|r| r.data);
        }
        if o.namespace.is_some() {
            return Err(Errno(22));
        }
        if let Some(anonymous) = &o.anonymous {
            return anonymous.read(count);
        }
        if let Some(bridge) = &o.bridge {
            return bridge.read(count).map_err(Errno);
        }
        if let Some(socket) = &o.socket {
            let flags = if o.flags.get() & O_NONBLOCK != 0 {
                0x40
            } else {
                0
            };
            return socket_io(socket, false, || {
                socket
                    .recv(count, flags)
                    .map(|r| r.data)
                    .map_err(|e| Errno(e.0))
            });
        }
        Self::read_data(&o, count)
    }
    pub(super) fn read_data(o: &OpenDescription, count: usize) -> Result<Vec<u8>> {
        if count == 0 {
            return Ok(Vec::new());
        }
        if let Some(end) = &o.pipe {
            if !end.read {
                return Err(Errno(9));
            }
            return end.data.for_io()?.read(count);
        }
        let node = o.data_node().ok_or(Errno(9))?;
        let n = node.borrow();
        let result = match &n.content {
            Content::Fuse => Err(Errno(95)),
            Content::MessageQueue(q) => q.read(&o.file_position, count),
            Content::File(b) => {
                let mut position = o.file_position.acquire()?;
                Self::check_io_range(position.value, count as u64)?;
                let out = b.read_at(position.value, count)?;
                position.value += out.len() as u64;
                Ok(out)
            }
            Content::Null => Ok(Vec::new()),
            Content::Device(device) => device.read(count),
            Content::Directory => Err(Errno(21)),
            Content::Socket(_) => Err(Errno(6)),
            Content::Symlink(_) => Err(Errno(40)),
            Content::Terminal => Err(Errno(11)),
            Content::Fifo(_) => Err(Errno(29)),
        };
        drop(n);
        Self::complete_file_read(o, &node, &result, true);
        result
    }
    pub fn write(&mut self, fd: u32, bytes: &[u8]) -> Result<usize> {
        let descriptor = self.descriptor(fd)?;
        self.write_description(&descriptor.open, bytes)
    }
    pub(super) fn write_description(&mut self, file: &OpenHandle, bytes: &[u8]) -> Result<usize> {
        let o = file.borrow();
        if let Some(kind) = o.node.as_ref().and_then(|n| n.simple_device) {
            return o.simple_write(kind, bytes);
        }
        if !fd_can_write(o.flags.get()) {
            return Err(Errno(9));
        }
        if let Some(events::SharedControl::MessageQueue(_)) = &o.control {
            return Err(Errno(22));
        }
        if let Some(events::SharedControl::Fuse(file)) = &o.control {
            let file = file.clone();
            drop(o);
            return file.connection()?.write(bytes);
        }
        if let Some(events::SharedControl::Tun(file, _)) = &o.control {
            let file = file.clone();
            drop(o);
            return file.write(bytes).map_err(|e| Errno(e.0));
        }
        if let Some(log) = &o.kernel_log {
            return log.write(bytes);
        }
        if let Some(local) = &o.local {
            return self.local_send_to(
                &self.local_view(local.clone()),
                bytes,
                0,
                None,
                LocalRights::default(),
            );
        }
        if o.namespace.is_some() {
            return Err(Errno(22));
        }
        if let Some(anonymous) = &o.anonymous {
            return anonymous.write(bytes);
        }
        if let Some(bridge) = &o.bridge {
            return bridge.write(bytes).map_err(Errno);
        }
        if o.socket.is_some() {
            let socket = SocketOperation(o.shared.clone());
            drop(o);
            return socket_io(&socket, socket.is_netlink(), || {
                self.socket_send_bytes(&socket, bytes, 0, None)
            });
        }
        if let Some(end) = &o.pipe {
            if !end.write {
                return Err(Errno(9));
            }
            return end
                .data
                .for_io()?
                .write_mode(bytes, o.flags.get() & O_DIRECT != 0);
        }
        drop(o);
        self.file_write_description(file, bytes, None)
    }
    /// Per-task RLIMIT_FSIZE; disk quota remains a separate ENOSPC constraint.
    pub fn file_size_limit_handle(&self) -> FileSizeLimit {
        self.file_size_limit.clone()
    }
    pub fn memory_resource_limits(&self) -> &MemoryResourceLimits {
        &self.memory_resource_limits
    }
    pub fn bind_memory_resource_limits(&mut self, limits: MemoryResourceLimits) {
        self.memory_resource_limits = limits;
    }
    pub fn map_count_limit(&self) -> trames_memory::MapCount {
        self.pseudo.borrow().map_count.clone()
    }
    pub fn aio_limits(&self) -> AioLimits {
        self.pseudo.borrow().aio.clone()
    }
    pub fn possible_cpus(&self) -> usize {
        self.pseudo.borrow().runtime.cpu_count.max(1)
    }
    pub fn descriptor_ceiling(&self) -> DescriptorCeiling {
        self.pseudo.borrow().nr_open.clone()
    }
    pub fn descriptor_limit_handle(&self) -> DescriptorLimit {
        self.shared_files().limit_handle()
    }
    pub fn bind_resource_limits(&mut self, file_size: FileSizeLimit, nofile: DescriptorLimit) {
        self.file_size_limit = file_size;
        self.fds.bind_limit(nofile.0);
    }
    pub fn set_file_size_limit(&mut self, limit: u64) {
        self.file_size_limit.set(limit);
        self.file_size_signal.set(false);
    }
    pub fn take_file_size_signal(&self) -> bool {
        self.file_size_signal.replace(false)
    }
    pub(super) fn file_write_description(
        &mut self,
        file: &OpenHandle,
        bytes: &[u8],
        offset: Option<u64>,
    ) -> Result<usize> {
        let target = FileTarget(SharedFd::new(file.borrow().shared.clone()));
        let command = FileCommand::Write {
            bytes: Vec::new(),
            offset,
        };
        if target.memory_control(&command) || self.host_resources() && target.regular_file() {
            let command = FileCommand::Write {
                bytes: bytes.to_vec(),
                offset,
            };
            return match self.transfer_work(FileWork::from_vfs(self, target, command))? {
                FileValue::Count(count) => Ok(count as usize),
                _ => unreachable!("memory controller write count"),
            };
        }
        self.file_access().file_write_description_inner::<false>(
            file,
            bytes,
            offset,
            None,
            (0, 0),
            &mut 0,
            None,
        )
    }
    pub(super) fn file_write_sync_description(
        &mut self,
        file: &OpenHandle,
        bytes: &[u8],
        offset: Option<u64>,
        data_only: bool,
    ) -> Result<usize> {
        let ordinary = file
            .borrow()
            .node
            .as_ref()
            .is_some_and(|node| matches!(node.borrow().content, Content::File(_)));
        if ordinary {
            self.file_access().file_write_description_inner::<false>(
                file,
                bytes,
                offset,
                Some(data_only),
                (0, 0),
                &mut 0,
                None,
            )
        } else {
            let count = self.file_write_description(file, bytes, offset)?;
            self.sync_description(file, data_only)?;
            Ok(count)
        }
    }
}
impl DataAccess<'_> {
    #[allow(clippy::too_many_arguments)] // Original write ABI plus the retained copy/write policy share one byte body.
    pub(super) fn file_write_description_inner<const COPY_TAIL: bool>(
        &self,
        file: &OpenHandle,
        bytes: &[u8],
        offset: Option<u64>,
        sync: Option<bool>,
        tail: (u64, usize),
        offered: &mut usize,
        policy: Option<file_work::WritePolicy>,
    ) -> Result<usize> {
        let file_size_limit = policy.map_or_else(
            || self.file_size_limit.get(),
            |policy| policy.progress.size_limit(),
        );
        let o = file.borrow();
        let synchronous = if policy.is_some() {
            None
        } else {
            fd_status::write_sync(o.flags.get(), sync)
        };
        let append = policy.map_or_else(
            || o.flags.get() & 0x400 != 0,
            |policy| policy.progress.append(),
        );
        if offset.is_some() && o.pipe.is_some() {
            return Err(Errno(29));
        }
        if !fd_can_write(o.flags.get()) {
            return Err(Errno(9));
        }
        let readonly = o.mount.as_ref().is_some_and(|mount| mount.readonly());
        if readonly && !mounts::special_file(o.node.as_ref()) {
            return Err(Errno(30));
        }
        let available = self.description_available_bytes(&o);
        let memfd_available = self.memfd_available();
        if let Some(control) = &o.sysctl_control {
            let caller = self.task.expect("sysctl caller");
            let count = if let Some(mut explicit) = offset {
                control.write(bytes, &mut explicit, caller)?
            } else {
                let mut position = o.file_position.acquire()?;
                if matches!(control, sysctl::Control::Comm { .. }) {
                    control.write(bytes, &mut 0, caller)?
                } else {
                    control.write(bytes, &mut position.value, caller)?
                }
            };
            // Wake callbacks may inspect this same open description.
            if let sysctl::Control::UtsName(domain, _) = control {
                caller.uts.notify_name(*domain);
            }
            return Ok(count);
        }
        if o.runtime_file.as_ref().is_some_and(|file| file.is_memory()) {
            // Mutable guest memory is available on its own executing worker.
            return Err(Errno(95));
        }
        if o.oom.is_some() {
            let _position = offset
                .is_none()
                .then(|| o.file_position.acquire())
                .transpose()?;
            if let Some(count) = self.task.expect("proc caller").oom_write(&o, bytes)? {
                // proc oom_score_adj_write ignores and does not advance f_pos.
                return Ok(count);
            }
        }
        if let Some(events::SharedControl::Pressure(file)) = &o.control {
            return file.write(bytes);
        }
        if let Some(events::SharedControl::Cgroup(file)) = &o.control {
            if offset.is_some() {
                return file
                    .cgroup_write(&self.task.expect("cgroup caller").cgroup_access(), bytes)?
                    .ok_or(Errno(19));
            }
            let mut position = o.file_position.acquire()?;
            let count = file
                .cgroup_write(&self.task.expect("cgroup caller").cgroup_access(), bytes)?
                .ok_or(Errno(19))?;
            position.value = position.value.saturating_add(count as u64);
            return Ok(count);
        }
        if matches!(o.control, Some(events::SharedControl::Pid(_))) {
            return Err(Errno(22));
        }
        let node = o.node.clone().ok_or(Errno(29))?;
        {
            let n = if policy.is_some() {
                node.state.read_for_io()?
            } else {
                node.borrow()
            };
            Vfs::pseudo_immutable_node(&n).map_err(|e| {
                // proc_reg_write returns EIO when the entry has no write operation.
                if node.seq_file {
                    Errno(5)
                } else {
                    e
                }
            })?;
            if !COPY_TAIL && n.seals.is_none() {
                if let Content::File(storage::FileData::Plain(data)) = &n.content {
                    let bytes = &bytes[..bytes.len().min(crate::MAX_FILE_WRITE)];
                    if bytes.is_empty() {
                        return Ok(0);
                    }
                    let (at, mut position) = o.file_position.begin_write(offset)?;
                    let (start, requested) =
                        policy.map_or((at, bytes.len()), |p| p.progress.original_range());
                    Vfs::check_io_range(start, requested as u64)?;
                    #[cfg(any(target_os = "none", test))]
                    if let Some(p) = policy.filter(|_| resource_io::can_suspend()) {
                        let user = file_data::DeviceWrite::User {
                            open: &o.shared,
                            credentials: self.credentials,
                            append,
                            limit: file_size_limit,
                            signal: self.file_size_signal,
                        };
                        if let Some(io) = data.submit_write(at, bytes, user, Vec::new())? {
                            let error = io.request.pending();
                            p.issued.set(Some(io));
                            return Err(error);
                        }
                    }
                    let result = data.write_limited(at, bytes, append, file_size_limit, || {
                        self.file_size_signal.set(true)
                    });
                    let mut deferred_position = None;
                    if let Ok((_, end)) = result {
                        if let Some(policy) = policy {
                            policy.end.set(Some(end));
                        }
                        if let Some(position) = position.take() {
                            deferred_position =
                                o.file_position
                                    .written(position, end, synchronous.is_some());
                        }
                    }
                    drop(position);
                    if result.as_ref().is_ok_and(|(n, _)| *n != 0) {
                        data.modified(self.credentials.has_cap(capabilities::FSETID), |gid| {
                            self.credentials
                                .in_group(self.open_ids(o.mount.as_ref()).visible(true, gid))
                        });
                    }
                    drop(n);
                    if result.as_ref().is_ok_and(|(n, _)| *n != 0) {
                        o.notify_file_io(&node, inotify::MODIFY);
                    }
                    drop(o);
                    if result.is_ok() {
                        if let Some(data_only) = synchronous {
                            self.sync_description(file, data_only)?;
                        }
                        if let Some(position) = deferred_position {
                            position.complete();
                        }
                    }
                    return result.map(|(n, _)| n);
                }
            }
        }
        let mut n = if policy.is_some() {
            node.begin_edit(node.state.write_for_io()?)
        } else {
            node.borrow_mut()
        };
        let seals = n.seals;
        let count = bytes.len().min(if matches!(n.content, Content::File(_)) {
            crate::MAX_FILE_WRITE
        } else {
            storage::MAX_TRANSFER
        });
        let bytes = &bytes[..count];
        let mut deferred_position = None;
        let result = match &mut n.content {
            Content::Fuse => Err(Errno(95)),
            Content::MessageQueue(_) => Err(Errno(22)),
            Content::Null => Ok(bytes.len()),
            Content::Device(device) => device.write(bytes),
            Content::Fifo(_) => Err(Errno(29)),
            Content::Directory => Err(Errno(21)),
            Content::Socket(_) => Err(Errno(6)),
            Content::Symlink(_) => Err(Errno(40)),
            Content::Terminal => Err(Errno(11)),
            Content::File(b) => {
                if bytes.is_empty() {
                    return Ok(0);
                }
                let (at, file_position) = o.file_position.begin_write(offset)?;
                let (start, requested) =
                    policy.map_or((at, bytes.len()), |p| p.progress.original_range());
                Vfs::check_io_range(start, requested as u64)?;
                let position = if append { b.len() } else { at };
                // A forward copy whose output starts at EOF consumes its own writes.
                // Under this inode and OFD lock each following byte in the chunk
                // repeats the original tail. Ordinary writes take the borrowed path.
                let expanded;
                let bytes = if COPY_TAIL
                    && position == b.len()
                    && tail.0.checked_add(bytes.len() as u64) == Some(position)
                    && tail.1 > bytes.len()
                    && !bytes.is_empty()
                {
                    expanded = file_work::repeat_tail(bytes, tail.1);
                    *offered = expanded.len();
                    &expanded[..]
                } else {
                    bytes
                };
                let plain = seals.is_none() && matches!(b, storage::FileData::Plain(_));
                let bytes = if plain {
                    bytes
                } else {
                    let count = Vfs::write_length(position, bytes.len(), file_size_limit, || {
                        self.file_size_signal.set(true)
                    })?;
                    let count = match seals {
                        Some(s) => {
                            trames_kernel_files::memfd::write_len(s, b.len(), position, count)?
                        }
                        None => count,
                    };
                    let bytes = &bytes[..count];
                    let end = position + count as u64;
                    let available = if seals.is_some() {
                        memfd_available
                    } else {
                        available
                    };
                    if !self.exclusive && end > b.len() && b.layout_change(end) {
                        return self.defer();
                    }
                    if b.growth_charge(end) > available {
                        return Err(Errno(28));
                    }
                    bytes
                };
                #[cfg(any(target_os = "none", test))]
                if let Some(p) = policy.filter(|_| seals.is_none()) {
                    let user = file_data::DeviceWrite::User {
                        open: &o.shared,
                        credentials: self.credentials,
                        append,
                        limit: file_size_limit,
                        signal: self.file_size_signal,
                    };
                    if let Some(io) = b.submit_write(position, bytes, user)? {
                        let error = io.request.pending();
                        p.issued.set(Some(io));
                        return Err(error);
                    }
                }
                let (written, end) =
                    b.write_transfer(position, bytes, append, file_size_limit, || {
                        self.file_size_signal.set(true)
                    })?;
                if let Some(policy) = policy {
                    policy.end.set(Some(end));
                }
                if let Some(position) = file_position {
                    deferred_position =
                        o.file_position
                            .written(position, end, synchronous.is_some());
                }
                Ok(written)
            }
        };
        if !readonly && result.is_ok_and(|n| n != 0) {
            let fsetid = self.credentials.has_cap(capabilities::FSETID);
            let in_group = |gid| {
                self.credentials
                    .in_group(self.open_ids(o.mount.as_ref()).visible(true, gid))
            };
            let shared = if let Content::File(storage::FileData::Plain(data)) = &n.content {
                data.modified(fsetid, in_group)
            } else {
                None
            };
            if shared.is_none() {
                if matches!(n.content, Content::File(_)) {
                    n.mode &= !dac::write_mask(n.mode, fsetid, || in_group(n.gid));
                }
                n.times[1] = storage::Timestamp::now();
                n.times[2] = n.times[1];
            }
        }
        drop(n);
        if result.is_ok_and(|n| n != 0)
            && !(node.borrow().seals.is_some() && o.notification.is_none())
        {
            o.notify_file_io(&node, inotify::MODIFY);
        }
        drop(o);
        if result.is_ok() {
            if let Some(data_only) = synchronous {
                self.sync_description(file, data_only)?;
            }
            if let Some(position) = deferred_position {
                position.complete();
            }
        }
        result
    }
}
impl Vfs {
    pub fn pread(&self, fd: u32, count: usize, offset: u64) -> Result<Vec<u8>> {
        self.refresh_pseudo_fd(fd)?;
        if offset > i64::MAX as u64
            && !self
                .descriptor(fd)?
                .open
                .borrow()
                .runtime_file
                .as_ref()
                .is_some_and(|f| f.is_memory())
        {
            return Err(Errno(22));
        }
        let descriptor = self.descriptor(fd)?;
        self.pread_description(&descriptor.open, count, offset)
    }
    pub(super) fn pread_description(
        &self,
        file: &OpenHandle,
        count: usize,
        offset: u64,
    ) -> Result<Vec<u8>> {
        if self.host_resources() {
            let target = FileTarget(SharedFd::new(file.borrow().shared.clone()));
            if target.regular_file() {
                return self
                    .host_file_work(FileWork::from_vfs(
                        self,
                        target,
                        FileCommand::Read {
                            count,
                            offset: Some(offset),
                        },
                    ))?
                    .into_bytes()
                    .ok_or(Errno(5));
            }
        }
        let o = file.borrow();
        if o.bridge.is_some() || o.kernel_log.is_some() || o.pipe.is_some() {
            return Err(Errno(29));
        }
        if let Some(kind) = o.node.as_ref().and_then(|n| n.simple_device) {
            return o.simple_read(kind, count);
        }
        if !fd_can_read(o.flags.get()) {
            return Err(Errno(9));
        }
        if let Some(file) = &o.mount_file {
            let data = file.read(offset, count, &self.cgroup_namespace.path);
            o.notify_read(&data);
            return Ok(data);
        }
        if let Some(file) = &o.runtime_file {
            return file
                .read(offset, count, self)
                .inspect(|data| o.notify_read(data));
        }
        if let Some(control) = &o.sysctl_control {
            return control
                .read(offset, count, self)
                .inspect(|data| o.notify_read(data));
        }
        if let Some(data) = Self::oom_read(&o, offset, count)? {
            o.notify_read(&data);
            return Ok(data);
        }
        if let Some(data) = self.cgroup_read(&o, offset, count)? {
            o.notify_read(&data);
            return Ok(data);
        }
        if matches!(o.control, Some(events::SharedControl::Pid(_))) {
            return Err(Errno(22));
        }
        Self::pread_data(&o, count, offset)
    }
    pub(super) fn pread_data(o: &OpenDescription, count: usize, offset: u64) -> Result<Vec<u8>> {
        let node = o.data_node().ok_or(Errno(29))?;
        let n = node.borrow();
        if node.regular_file {
            Self::check_io_range(offset, count as u64)?;
        }
        let result = match &n.content {
            Content::Fuse => Err(Errno(95)),
            Content::MessageQueue(q) => Ok(q.status(offset, count)),
            Content::File(b) => b.read_at(offset, count),
            Content::Null => Ok(Vec::new()),
            Content::Device(device) => device.read(count),
            Content::Directory => Err(Errno(21)),
            Content::Socket(_) => Err(Errno(6)),
            Content::Symlink(_) => Err(Errno(40)),
            Content::Terminal | Content::Fifo(_) => Err(Errno(29)),
        };
        drop(n);
        Self::complete_file_read(o, &node, &result, count != 0);
        result
    }
    pub fn pwrite(&mut self, fd: u32, bytes: &[u8], offset: u64) -> Result<usize> {
        let descriptor = self.descriptor(fd)?;
        self.pwrite_description(&descriptor.open, bytes, offset)
    }
    pub(super) fn pwrite_description(
        &mut self,
        file: &OpenHandle,
        bytes: &[u8],
        offset: u64,
    ) -> Result<usize> {
        let o = file.borrow();
        if o.bridge.is_some()
            || o.kernel_log.is_some()
            || o.pipe.is_some()
            || matches!(o.control, Some(events::SharedControl::Inotify(_)))
        {
            return Err(Errno(29));
        }
        if offset > i64::MAX as u64 && !o.runtime_file.as_ref().is_some_and(|f| f.is_memory()) {
            return Err(Errno(22));
        }
        if let Some(kind) = o.node.as_ref().and_then(|n| n.simple_device) {
            return o.simple_write(kind, bytes);
        }
        drop(o);
        self.file_write_description(file, bytes, Some(offset))
    }
    pub fn truncate_fd(&mut self, fd: u32, length: u64) -> Result<()> {
        self.resize_fd(fd, memfd::FileResize::Truncate(length))
    }
    pub fn truncate_at(&mut self, path: &[u8], length: u64) -> Result<()> {
        let fd = self.open_published::<true>(
            AT_FDCWD,
            path,
            OpenHow::legacy(1, 0).map_err(Errno::open)?,
            None,
        )?;
        let result = self.truncate_fd(fd, length);
        self.close(fd)?;
        result
    }
    pub fn seek(&mut self, fd: u32, offset: i64, whence: u32) -> Result<u64> {
        let o_descriptor = self.descriptor(fd)?;
        Self::seek_description(&o_descriptor.open, offset, whence)
    }
    pub(super) fn seek_description(file: &OpenHandle, offset: i64, whence: u32) -> Result<u64> {
        let o = file.borrow();
        if o.flags.get() & O_PATH != 0 {
            return Err(Errno(9));
        }
        if let Some(image) = &o.native_image {
            return match (offset, whence) {
                (0, 0) => Ok(0),
                (0, 2) => Ok(image.info().size),
                _ => Err(Errno(22)),
            };
        }
        if matches!(
            o.anonymous,
            Some(events::Anonymous::Userfault(_) | events::Anonymous::Signal(_))
        ) {
            return Ok(o.file_position.snapshot());
        }
        if o.kind == FdKind::Terminal {
            return Err(Errno(29));
        }
        if o.bridge.is_some() {
            return Err(Errno(29));
        }
        let node = o.data_node().ok_or(Errno(29))?;
        let n = node.borrow();
        if let Some(log) = &o.kernel_log {
            return log.seek(offset, whence);
        }
        if whence == 2
            && (o.runtime_file.as_ref().is_some_and(|file| file.is_memory())
                || node.seq_file
                || !n.volatile && matches!(n.content, Content::Directory))
        {
            return Err(Errno(22));
        }
        if matches!(whence, 3 | 4) && !node.regular_file {
            return Err(Errno(22));
        }
        let length = if o.oom.is_some() {
            0
        } else {
            match &n.content {
                Content::File(b) => b.len(),
                Content::MessageQueue(_) => 80,
                Content::Directory => 0,
                Content::Fuse => return Err(Errno(95)),
                Content::Socket(_) => return Err(Errno(6)),
                Content::Symlink(_) => return Err(Errno(40)),
                Content::Null => return Ok(0),
                Content::Device(_) => return Ok(0),
                Content::Terminal | Content::Fifo(_) => return Err(Errno(29)),
            }
        };
        drop(n);
        let mut file_position = o.file_position.acquire()?;
        let kind = if o.runtime_file.as_ref().is_some_and(|f| f.is_memory()) {
            file_data::Seek::Memory
        } else {
            file_data::Seek::File
        };
        file_position.seek(kind, length, offset, whence)
    }
    pub(super) fn stat_node(
        &self,
        node: &Node,
        mount: Option<&OpenMount>,
    ) -> Result<stat_ops::Attributes> {
        self.file_access().stat_node(node, mount)
    }
}
impl DataAccess<'_> {
    pub(super) fn stat_node(
        &self,
        node: &Node,
        mount: Option<&OpenMount>,
    ) -> Result<stat_ops::Attributes> {
        let mut out = Vfs::stat_node_fields(node, node.stat_device(mount));
        let ids = self.open_ids(mount);
        if ids.is_mapped() {
            let (uid, gid) = ids.owner(node.uid, node.gid);
            out[24..28].copy_from_slice(&uid.to_le_bytes());
            out[28..32].copy_from_slice(&gid.to_le_bytes());
        }
        match &node.content {
            Content::File(data) if !node.volatile => {
                Ok(stat_ops::Attributes::file(out, data.allocation()?))
            }
            _ => Ok(out.into()),
        }
    }
}
impl Vfs {
    pub(super) fn stat_node_fields(node: &Node, device: u64) -> [u8; 128] {
        let metadata = node.file_metadata();
        let links = if node.links != 0 {
            match &node.content {
                Content::File(data) => data.lower_links().unwrap_or(node.links),
                _ => node.links,
            }
        } else {
            0
        };
        let rdev = if !matches!(node.mode & 0o170000, 0o20000 | 0o60000) {
            0
        } else {
            match node.content {
                Content::Null => 0x103u64,
                Content::Terminal => 0x500,
                Content::Device(device) => device.rdev(),
                _ => 0,
            }
        };
        let size = match &node.content {
            Content::MessageQueue(_) => 80,
            Content::File(b) if !node.volatile => b.len(),
            Content::Symlink(_) if node.volatile && node.device == 2 => 0,
            Content::Symlink(target) => target.len() as u64,
            _ => 0,
        };
        deferred_inode::Header {
            device,
            inode: node.inode,
            mode: metadata.mode,
            uid: node.uid,
            gid: node.gid,
            links,
            times: metadata.times,
        }
        .stat_fields(rdev, size)
    }
}
impl deferred_inode::Header {
    pub(super) fn stat_fields(&self, rdev: u64, size: u64) -> [u8; 128] {
        let mut out = [0; 128];
        out[..8].copy_from_slice(&self.device.to_le_bytes());
        out[8..16].copy_from_slice(&self.inode.to_le_bytes());
        out[16..20].copy_from_slice(&self.mode.to_le_bytes());
        out[20..24].copy_from_slice(&self.links.to_le_bytes());
        out[24..28].copy_from_slice(&self.uid.to_le_bytes());
        out[28..32].copy_from_slice(&self.gid.to_le_bytes());
        out[32..40].copy_from_slice(&rdev.to_le_bytes());
        out[48..56].copy_from_slice(&size.to_le_bytes());
        out[56..60].copy_from_slice(&4096u32.to_le_bytes());
        for (offset, t) in [72, 88, 104].into_iter().zip(self.times) {
            out[offset..offset + 8].copy_from_slice(&t.seconds.to_le_bytes());
            out[offset + 8..offset + 16].copy_from_slice(&(t.nanos as u64).to_le_bytes());
        }
        out
    }
}
