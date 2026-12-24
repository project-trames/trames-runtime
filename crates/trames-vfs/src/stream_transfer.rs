// SPDX-License-Identifier: GPL-3.0-or-later
//! Accepted cross-resource transfers. Pipe reservations protect the original
//! prefix/capacity without holding a pipe mutex over disk I/O or a parked task.
use super::*;
use crate::file_work::Progress;
use trames_shared::io;
use trames_shared::time::Instant;

pub(super) struct ReadLease {
    pipe: Arc<PipeResource>,
}
impl ReadLease {
    pub(super) fn take_bytes(pipe: Arc<PipeResource>, count: usize) -> Result<(Self, Vec<u8>)> {
        let bytes = {
            let mut data = pipe.for_io()?;
            let n = data.read_limit(count);
            data.reserve_read(n)?
        };
        Ok((Self { pipe }, bytes))
    }
    pub(super) fn take(pipe: Arc<PipeResource>, count: usize) -> Result<(Self, Vec<u8>)> {
        let bytes = {
            let mut data = pipe.for_io()?;
            if data.notification() {
                return Err(Errno(22));
            }
            data.reserve_read(count)?
        };
        Ok((Self { pipe }, bytes))
    }
    pub(super) fn commit(&self, count: usize) {
        self.pipe.lock().consume(count);
    }
}
impl Drop for ReadLease {
    fn drop(&mut self) {
        self.pipe.lock().release_read();
    }
}
impl read_reply::CommitRead for ReadLease {
    fn commit(&mut self, copied: usize) {
        self.pipe.lock().consume_read(copied);
    }
}
pub(super) struct WriteLease {
    pipe: Arc<PipeResource>,
    pub(super) count: usize,
}
impl WriteLease {
    // A single byte can occupy one packet slot. Reserve for that worst
    // case, then return unused slots atomically with queue publication.
    pub(super) fn for_pipe(pipe: Arc<PipeResource>, count: usize) -> Result<Self> {
        Self::take(
            pipe,
            count.saturating_mul(trames_kernel_files::pipe::PAGE_BYTES),
        )
    }
    pub(super) fn transfer(
        &mut self,
        bytes: &[u8],
        read: Option<&ReadLease>,
        duplicate: bool,
    ) -> Result<usize> {
        let layout = read.map(|lease| lease.pipe.lock().layout(bytes.len(), duplicate));
        self.pipe
            .lock()
            .commit_transfer(&mut self.count, bytes, layout.as_deref())
    }
    pub(super) fn take(pipe: Arc<PipeResource>, count: usize) -> Result<Self> {
        let count = pipe.for_io()?.reserve_write(count)?;
        Ok(Self { pipe, count })
    }
    pub(super) fn commit(&mut self, bytes: &[u8]) -> Result<usize> {
        self.pipe.lock().commit_write(&mut self.count, bytes)
    }
}
impl Drop for WriteLease {
    fn drop(&mut self) {
        if self.count != 0 {
            self.pipe.lock().release_write(self.count);
        }
    }
}
struct Stage {
    bytes: Vec<u8>,
    read: Option<ReadLease>,
    from: u64,
    written: Option<usize>,
    source_committed: bool,
    output_committed: bool,
}
/// Fully accepted original OFDs. Only one executing source/disk job owns this
/// state; FileWork moves it across readiness/layout boundaries without FD lookup.
pub struct StreamTransfer {
    pub(crate) input: SharedFd,
    pub(crate) output: SharedFd,
    from: Option<u64>,
    to: Option<u64>,
    requested: u64,
    mode: TransferMode,
    flags: u32,
    saved: Option<Box<StreamCursor>>,
}
#[derive(Default)]
struct StreamCursor {
    io: transfer_io::Io,
    tee: bool,
    stage: Option<Stage>,
    blocked: Option<bool>, // true: output; false: input
    deadline: Option<Instant>,
    read_from: Option<u64>,
    source_position: Option<transfer_io::Position>,
    output_position: Option<transfer_io::Position>,
    validated: bool,
}
struct CancelledTransfer {
    _io: transfer_io::Io,
    position: Option<transfer_io::Position>,
    output: Option<transfer_io::Position>,
    stage: Option<Stage>,
    prefix: usize,
    output_end: Option<u64>,
}
impl Drop for CancelledTransfer {
    fn drop(&mut self) {
        drop(core::mem::take(&mut self._io));
        if let Some(stage) = &mut self.stage {
            if let Some(lease) = stage.read.take() {
                lease.commit(self.prefix);
            }
            if self.prefix != 0 && !stage.source_committed {
                if let Some(position) = &self.position {
                    position.record(stage.from + self.prefix as u64);
                }
            }
        }
        if let (Some(position), Some(end)) = (&self.output, self.output_end) {
            position.record(end);
        }
    }
}
impl Drop for StreamCursor {
    fn drop(&mut self) {
        let request = self.io.fuse_signal_request();
        transfer_io::retire(request, self.cancel_pending());
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum TransferMode {
    Sendfile,
    Splice,
    Tee,
}
#[derive(Default)]
pub struct TransferWait {
    pub subscriptions: Vec<IoSubscription>,
    #[cfg(not(target_os = "none"))]
    pub native: Vec<(HostFd, bool)>,
    pub deadline: Option<Instant>,
}
impl TransferWait {
    /// Can a completion-only executor progress solely through the retained
    /// notifications, without a timer or a separate native poller?
    pub fn notifications_only(&self) -> bool {
        #[cfg(not(target_os = "none"))]
        if !self.native.is_empty() {
            return false;
        }
        self.deadline.is_none()
    }
}
impl StreamCursor {
    fn cancel_pending(&mut self) -> CancelledTransfer {
        let prefix = if self.tee {
            0
        } else {
            self.stage.as_ref().map_or(0, |stage| {
                stage
                    .written
                    .unwrap_or_else(|| self.io.cancelled_write_progress())
            })
        };
        CancelledTransfer {
            output_end: self
                .stage
                .as_ref()
                .filter(|stage| !stage.output_committed && prefix != 0)
                .and_then(|_| {
                    self.output_position.as_ref().map(|position| {
                        self.io
                            .write_end()
                            .unwrap_or(position.offset + prefix as u64)
                    })
                }),
            _io: core::mem::take(&mut self.io),
            position: self.source_position.take(),
            output: self.output_position.take(),
            stage: self.stage.take(),
            prefix,
        }
    }
}

impl StreamTransfer {
    pub(super) fn io(&self) -> Option<&transfer_io::Io> {
        self.saved.as_ref().map(|cursor| &cursor.io)
    }
    pub(super) fn io_mut(&mut self) -> Option<&mut transfer_io::Io> {
        self.saved.as_mut().map(|cursor| &mut cursor.io)
    }
    pub(super) fn daemon_backed(&self) -> bool {
        [&self.input, &self.output].iter().any(|f| {
            matches!(
                f.open.control,
                Some(events::SharedControl::Fuse(_) | events::SharedControl::FuseFile(_))
            )
        })
    }
    pub fn admitted(input: &SharedFd, output: &SharedFd) -> bool {
        if [input, output]
            .iter()
            .any(|f| matches!(f.open.control, Some(events::SharedControl::Fuse(_))))
            && input.open.pipe.is_none()
            && output.open.pipe.is_none()
        {
            return false;
        }
        if input.open.pipe.is_some()
            && output
                .open
                .socket
                .as_ref()
                .is_some_and(|s| s.is_inet_message())
        {
            return input.open.control.is_none() && output.open.control.is_none();
        }
        [input, output].iter().all(|file| {
            let open = &file.open;
            (matches!(&open.control, Some(events::SharedControl::Fuse(_)))
                || matches!(&open.control, Some(events::SharedControl::FuseFile(file)) if file.regular()))
                || open.control.is_none()
                && (open.node.as_ref().is_some_and(|n| n.regular_file)
                    || open.pipe.is_some()
                    || open.local.as_ref().is_some_and(|s| s.kind() == 1)
                    || open.socket.as_ref().is_some_and(|s| s.is_stream()))
        })
    }
    pub fn new(
        input: SharedFd,
        output: SharedFd,
        from: Option<u64>,
        to: Option<u64>,
        count: u64,
        splice: bool,
        flags: u32,
    ) -> Self {
        Self {
            input,
            output,
            from,
            to,
            requested: count,
            mode: if splice {
                TransferMode::Splice
            } else {
                TransferMode::Sendfile
            },
            flags,
            saved: None,
        }
    }
    pub fn tee(input: SharedFd, output: SharedFd, count: u64, flags: u32) -> Result<Self> {
        let mut transfer = Self::new(input, output, None, None, count, true, flags);
        let source = &transfer.input.open;
        let dest = &transfer.output.open;
        if !fd_can_read(source.flags.get()) || !fd_can_write(dest.flags.get()) {
            return Err(Errno(9));
        }
        let (Some(reader), Some(writer)) = (&source.pipe, &dest.pipe) else {
            return Err(Errno(22));
        };
        if Arc::ptr_eq(&reader.data, &writer.data) {
            return Err(Errno(22));
        }
        if (source.flags.get() | dest.flags.get()) & O_NONBLOCK != 0 {
            transfer.flags |= 2;
        }
        transfer.mode = TransferMode::Tee;
        Ok(transfer)
    }
    pub fn tee_empty(count: u64, flags: u32) -> Option<Result<u64>> {
        if flags & !15 != 0 {
            Some(Err(Errno(22)))
        } else {
            (count == 0).then_some(Ok(0))
        }
    }
    fn count(&self) -> usize {
        self.requested.min(storage::MAX_TRANSFER as u64) as usize
    }
    pub(crate) fn host_work(&self) -> bool {
        [&self.input, &self.output].iter().any(|f| {
            f.file_target().is_some_and(|target| {
                target.host_work(&FileCommand::Read {
                    count: self.count(),
                    offset: None,
                })
            })
        })
    }
    pub(crate) fn host_work_owned(&self) -> bool {
        // Match the existing joined short-read/write policy. Preserve queued
        // inode work and synchronous output; only a retained/bulk transfer
        // needs an island and a disk-pool round trip.
        [&self.input, &self.output].iter().any(|f| {
            f.open
                .node
                .as_ref()
                .is_some_and(|n| n.active_file_work.load(Ordering::Relaxed) != 0)
        }) || ((self.requested >= 16 * 1024 || self.output.open.flags.get() & 0x1000 != 0)
            && self.host_work())
    }
    pub(crate) fn waits(&self) -> bool {
        self.saved
            .as_deref()
            .is_some_and(|cursor| self.would_wait(cursor))
    }
    fn would_wait(&self, cursor: &StreamCursor) -> bool {
        if cursor.io.blocked() {
            return true;
        }
        let Some(write) = cursor.blocked else {
            return false;
        };
        let file = if write { &self.output } else { &self.input };
        file.open.flags.get() & O_NONBLOCK == 0
            && !(self.mode != TransferMode::Sendfile
                && self.flags & 2 != 0
                && file.open.pipe.is_some())
            && !cursor.deadline.is_some_and(|d| Instant::now() >= d)
    }
    fn blocked(&self, cursor: &mut StreamCursor, write: bool) {
        // Return the unconsumed prefix even when the endpoint is busy.
        // FileWork already owns the admission wait. It must retry even on
        // O_NONBLOCK, without starting a transport timeout or polling data.
        if cursor.stage.as_ref().is_some_and(|s| s.read.is_some()) {
            cursor.stage = None;
        }
        if resource_io::waiting() {
            return;
        }
        cursor.blocked = Some(write);
        if cursor.deadline.is_none() {
            let file = if write { &self.output } else { &self.input };
            cursor.deadline = file
                .open
                .socket
                .as_ref()
                .and_then(|s| s.io_timeout(!write))
                .and_then(|d| Instant::now().checked_add(d));
        }
    }
    pub(crate) fn ready(&self) -> bool {
        let Some(cursor) = self.saved.as_deref() else {
            return true;
        };
        if !self.would_wait(cursor) {
            return true;
        }
        if cursor.deadline.is_some_and(|d| Instant::now() >= d) {
            return true;
        }
        let Some(write) = cursor.blocked else {
            return true;
        };
        let file = if write { &self.output } else { &self.input };
        if let Some(pipe) = &file.open.pipe {
            let data = pipe.data.lock();
            if write {
                data.readers == 0 || data.write_room() != 0
            } else {
                data.can_read()
            }
        } else if let Some(socket) = &file.open.socket {
            socket.poll(if write { 4 } else { 1 }).unwrap_or(8) != 0
        } else {
            file.clone()
                .direct_byte()
                .is_none_or(|fd| fd.poll_ready(if write { 4 } else { 1 }).unwrap_or(8) != 0)
        }
    }
    #[cfg(not(target_os = "none"))]
    pub(crate) fn native_wait_fds(&self) -> Vec<HostFd> {
        let Some(cursor) = self.saved.as_deref() else {
            return Vec::new();
        };
        cursor
            .blocked
            .and_then(|write| {
                if write {
                    self.output.open.socket.as_ref()
                } else {
                    self.input.open.socket.as_ref()
                }
            })
            .and_then(|socket| socket.wait_sources().ok())
            .map_or_else(Vec::new, |(fds, _)| {
                fds.into_iter().map(Into::into).collect()
            })
    }
    pub(crate) fn wait_sources(&self, signal: &Arc<IoSignal>) -> io::Result<TransferWait> {
        let cursor = self.saved.as_deref().expect("accepted transfer wait");
        if cursor.io.blocked() {
            return cursor.io.wait_sources(signal);
        }
        let Some(write) = cursor.blocked else {
            // Resource release won the race with wait registration.
            return Ok(TransferWait::default());
        };
        let file = if write { &self.output } else { &self.input };
        let mut wait = TransferWait {
            subscriptions: vec![],
            deadline: cursor.deadline,
            ..Default::default()
        };
        if file.open.socket.is_some() {
            let socket = SocketOperation::from_shared(file.clone())
                .map_err(|e| io::Error::other(e.to_string()))?;
            if let Some(subscription) = socket.subscribe(signal) {
                wait.subscriptions.push(subscription);
            } else {
                wait.subscriptions
                    .extend(socket.subscribe_io_ready(signal, !write));
                #[cfg(not(target_os = "none"))]
                let delay = {
                    let (fds, delay) = socket.subscribe_sources(signal, &mut wait.subscriptions)?;
                    wait.native = fds.into_iter().map(|fd| (fd.into(), false)).collect();
                    delay
                };
                #[cfg(target_os = "none")]
                let delay = socket.subscribe_sources(signal, &mut wait.subscriptions);
                if let Some(delay) = delay {
                    let deadline = Instant::now() + delay;
                    wait.deadline = Some(wait.deadline.map_or(deadline, |old| old.min(deadline)));
                }
            }
        } else if let Some(fd) = file.clone().direct_byte() {
            wait.subscriptions = fd.subscribe(signal);
        }
        Ok(wait)
    }
    pub(super) fn local_data(&self) -> bool {
        [&self.input, &self.output]
            .into_iter()
            .all(|f| f.open.pipe.is_some() || FileTarget(f.clone()).local_data())
    }
    pub(crate) fn execute(&mut self, v: &mut transfer_io::Session<'_>) -> Result<FileValue> {
        let mut progress = Progress::resume(self.saved.take(), || {
            let mut state = StreamCursor::default();
            state.tee = self.mode == TransferMode::Tee;
            state
        });
        let cursor = progress.current();
        let result = self.drive(cursor, v);
        if cursor.io.suspended(v) || self.would_wait(cursor) {
            self.saved = Some(progress.park());
        }
        result
    }
    fn drive(
        &self,
        cursor: &mut StreamCursor,
        v: &mut transfer_io::Session<'_>,
    ) -> Result<FileValue> {
        let source = &self.input.open;
        let dest = &self.output.open;
        if !cursor.validated {
            if self.mode != TransferMode::Sendfile && self.flags & !15 != 0 {
                return Err(Errno(22));
            }
            use trames_kernel_files::io::Transfer;
            let kind = if self.mode == TransferMode::Tee {
                Transfer::Tee
            } else {
                Transfer::SendfileOrSplice
            };
            Vfs::check_transfer_modes(kind, source.flags.get(), dest.flags.get())?;
        }
        let source_pipe = source.pipe.as_ref().map(|p| p.data.clone());
        let dest_pipe = dest.pipe.as_ref().map(|p| p.data.clone());
        if source_pipe
            .iter()
            .chain(dest_pipe.iter())
            .any(|pipe| pipe.notification)
        {
            return Err(Errno(22));
        }
        let from_seekable = transfer_io::Io::regular(&self.input);
        let to_seekable = transfer_io::Io::regular(&self.output);
        if !cursor.validated
            && (Arc::ptr_eq(source, dest)
                || source_pipe
                    .as_ref()
                    .zip(dest_pipe.as_ref())
                    .is_some_and(|(a, b)| Arc::ptr_eq(a, b)))
        {
            return Err(Errno(22));
        }
        if !cursor.validated
            && (self.from.is_some() && !from_seekable || self.to.is_some() && !to_seekable)
        {
            return Err(Errno(29));
        }
        if !cursor.validated
            && (self.mode != TransferMode::Sendfile && source_pipe.is_none() && dest_pipe.is_none()
                || self.mode == TransferMode::Sendfile && !from_seekable && dest_pipe.is_none())
        {
            return Err(Errno(22));
        }
        let from = self.from;
        let to = self.to;
        let start = if from_seekable && cursor.stage.is_none() {
            if from.is_none() && self.input.open.file_position.busy() {
                return cursor
                    .io
                    .wait_position(v, self.input.open.file_position.clone());
            }
            let pos = if let Some(pos) = cursor.read_from.or(from) {
                pos
            } else {
                if self.input.open.is_regular_file() {
                    if cursor.source_position.is_none() {
                        cursor.source_position =
                            Some(transfer_io::Position::capture(self.input.clone(), None));
                    }
                    cursor.source_position.as_ref().unwrap().offset
                } else {
                    cursor
                        .io
                        .seek(v, &OpenHandle::Shared(self.input.open.clone()), 0, 1)?
                }
            };
            if !cursor.validated {
                Vfs::check_io_range(pos, self.requested)?;
            }
            pos
        } else {
            0
        };
        if to_seekable
            && to.is_none()
            && self.output.open.is_regular_file()
            && cursor.output_position.is_none()
        {
            cursor.output_position =
                Some(transfer_io::Position::capture(self.output.clone(), None));
        }
        if to_seekable && !cursor.validated {
            let pos = if let Some(to) = to {
                to
            } else if let Some(position) = &cursor.output_position {
                position.offset
            } else {
                cursor
                    .io
                    .seek(v, &OpenHandle::Shared(self.output.open.clone()), 0, 1)?
            };
            Vfs::check_io_range(pos, self.requested.min(Vfs::MAX_RW_COUNT))?;
        }
        cursor.validated = true;
        let count = self.count();
        if count == 0 {
            return Ok(FileValue::Transfer {
                count: 0,
                from: from.unwrap_or(0),
                to,
            });
        }
        if cursor.deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(Errno(11));
        }
        cursor.blocked = None;
        // EOF in a drained pipe never waits for space in an unrelated sink.
        if let Some(pipe) = source_pipe.as_ref().filter(|_| cursor.stage.is_none()) {
            let data = pipe.lock();
            if self.mode == TransferMode::Tee && !data.can_read() {
                drop(data);
                self.blocked(cursor, false);
                return Err(Errno(11));
            }
            if data.eof() {
                return Ok(FileValue::Transfer {
                    count: 0,
                    from: 0,
                    to,
                });
            }
        }
        let mut destination = if cursor.stage.as_ref().is_some_and(|s| s.written.is_some()) {
            None
        } else if let Some(pipe) = dest_pipe {
            let reserve = if source_pipe.is_some() {
                WriteLease::for_pipe(pipe, count)
            } else {
                WriteLease::take(pipe, count)
            };
            match reserve {
                Ok(lease) => Some(lease),
                Err(Errno(11)) => {
                    self.blocked(cursor, true);
                    return Err(Errno(11));
                }
                Err(e) => return Err(e),
            }
        } else {
            None
        };
        let count = destination.as_ref().map_or(count, |r| r.count.min(count));
        if cursor.stage.is_none() {
            let input = OpenHandle::Shared(self.input.open.clone());
            let from = start;
            cursor.read_from = Some(from);
            let result = if let Some(pipe) = source_pipe {
                ReadLease::take(pipe, count).map(|(lease, bytes)| Stage {
                    bytes,
                    read: Some(lease),
                    from,
                    written: None,
                    source_committed: false,
                    output_committed: false,
                })
            } else if from_seekable
                || matches!(source.control, Some(events::SharedControl::FuseFile(_)))
            {
                cursor
                    .io
                    .call(
                        &input,
                        v,
                        FileCommand::Read {
                            count,
                            offset: Some(from),
                        },
                        transfer_io::Step::Read,
                    )
                    .and_then(transfer_io::Io::bytes)
                    .map(|bytes| Stage {
                        bytes,
                        read: None,
                        from,
                        written: None,
                        source_committed: false,
                        output_committed: false,
                    })
            } else {
                v.control()
                    .read_description(&input, count)
                    .map(|bytes| Stage {
                        bytes,
                        read: None,
                        from,
                        written: None,
                        source_committed: false,
                        output_committed: false,
                    })
            };
            match result {
                Ok(stage) => {
                    cursor.stage = Some(stage);
                    cursor.read_from = None;
                }
                Err(Errno(11)) => {
                    self.blocked(cursor, false);
                    return Err(Errno(11));
                }
                Err(e) => return Err(e),
            }
        }
        let stage = cursor.stage.as_mut().unwrap();
        let length = stage.bytes.len().min(count);
        let output = OpenHandle::Shared(self.output.open.clone());
        let written = if let Some(written) = stage.written {
            Ok(written)
        } else if to_seekable && (cursor.io.retained() || length != 0) {
            cursor.io.write(&output, v, &mut stage.bytes, to, None)
        } else if length == 0 {
            Ok(0)
        } else if let Some(lease) = &mut destination {
            lease.transfer(
                &stage.bytes[..length],
                stage.read.as_ref(),
                self.mode == TransferMode::Tee,
            )
        } else if matches!(
            dest.control,
            Some(events::SharedControl::FuseFile(_) | events::SharedControl::Fuse(_))
        ) {
            cursor
                .io
                .call(
                    &output,
                    v,
                    FileCommand::Write {
                        bytes: stage.bytes[..length].to_vec(),
                        offset: to,
                    },
                    transfer_io::Step::Write,
                )
                .and_then(transfer_io::Io::count)
        } else {
            v.control()
                .write_description(&output, &stage.bytes[..length])
        };
        let n = match written {
            Ok(n) => n,
            Err(error) if cursor.io.retained() || cursor.io.pending() => return Err(error),
            Err(Errno(11)) if to_seekable && dest.file_position.busy() => {
                let position = dest.file_position.clone();
                self.blocked(cursor, true);
                return cursor.io.wait_position(v, position);
            }
            Err(e) if cursor.io.blocked() => {
                self.blocked(cursor, true);
                return Err(e);
            }
            Err(Errno(11)) => {
                self.blocked(cursor, true);
                return Err(Errno(11));
            }
            Err(e) => return Err(e),
        };
        stage.written = Some(n);
        if self.mode != TransferMode::Tee {
            if let Some(lease) = stage.read.take() {
                lease.commit(n);
            }
        }
        if self.mode == TransferMode::Tee && n != 0 {
            if let Some(node) = &source.node {
                source.notify_file_io(node, inotify::ACCESS);
            }
            if let Some(node) = &dest.node {
                dest.notify_file_io(node, inotify::MODIFY);
            }
        }
        let position = stage.from + n as u64;
        if from_seekable && from.is_none() {
            if let Some(receipt) = &cursor.source_position {
                if n != 0 && !receipt.try_record(position) {
                    return cursor.io.wait_position(v, receipt.position());
                }
            } else {
                cursor.io.seek(
                    v,
                    &OpenHandle::Shared(self.input.open.clone()),
                    position as i64,
                    0,
                )?;
            }
            stage.source_committed = true;
        }
        if let Some(receipt) = &cursor.output_position {
            if n != 0 {
                receipt.record(cursor.io.write_end().unwrap_or(receipt.offset + n as u64));
            }
            stage.output_committed = true;
        }
        cursor.stage = None;
        Ok(FileValue::Transfer {
            count: n as u64,
            from: position,
            to: to.map(|offset| offset + n as u64),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn file(v: &Vfs, fd: u32) -> SharedFd {
        v.shared_files().lookup(fd).unwrap().unwrap()
    }
    fn command(v: &Vfs, input: u32, output: u32, n: u64) -> FileWork {
        let output = file(v, output);
        FileWork::from_vfs(
            v,
            output.filesystem_target(),
            FileCommand::Transfer(StreamTransfer::new(
                file(v, input),
                output,
                None,
                None,
                n,
                true,
                0,
            )),
        )
    }
    fn finish(work: FileWork) -> Result<u64> {
        match work.run() {
            FileOutcome::Complete(reply) => match reply.result? {
                FileValue::Transfer { count, .. } => Ok(count),
                _ => panic!("count"),
            },
            _ => panic!("ready transfer"),
        }
    }
    #[test]
    fn tee_duplicates_the_unread_prefix_and_never_consumes_input() {
        let mut v = Vfs::default();
        let [input, producer] = v.pipe(0).unwrap();
        let [consumer, output] = v.pipe(0).unwrap();
        assert_eq!(v.tee(u32::MAX, u32::MAX, 0, 0), Ok(0));
        assert_eq!(v.tee(u32::MAX, u32::MAX, 0, 16), Err(Errno(22)));
        v.write(producer, b"abcdef").unwrap();
        assert_eq!(v.tee(input, output, 2, 0), Ok(2));
        assert_eq!(v.read(input, 1).unwrap(), b"a");
        assert_eq!(v.tee(input, output, 20, 0), Ok(5));
        assert_eq!(v.read(consumer, 20).unwrap(), b"abbcdef");
        v.close(consumer).unwrap();
        assert_eq!(v.tee(input, output, 1, 0), Err(Errno(32)));
        assert_eq!(v.read(input, 20).unwrap(), b"bcdef");
        v.close(producer).unwrap();
        let [_reader, other_output] = v.pipe(0).unwrap();
        assert_eq!(v.tee(input, other_output, 20, 0), Ok(0));
    }
    #[test]
    fn splice_rejects_requested_overflow_before_reserving_a_pipe_prefix() {
        let mut v = Vfs::default();
        let [input, producer] = v.pipe(0).unwrap();
        v.import_file(b"/target", b"old".to_vec()).unwrap();
        let output = v.open_at(AT_FDCWD, b"/target", 2, 0).unwrap();
        v.write(producer, b"x").unwrap();
        let count = storage::MAX_TRANSFER + 8;
        let to = i64::MAX as u64 - storage::MAX_TRANSFER as u64;
        assert_eq!(
            v.splice(input, output, count, None, Some(to)),
            Err(Errno(22))
        );
        assert_eq!(v.read(input, 1).unwrap(), b"x");
        assert_eq!(v.seek(output, 0, 1), Ok(0));
        assert_eq!(v.pread(output, 3, 0).unwrap(), b"old");
    }
    #[test]
    fn reservations_preserve_prefix_capacity_and_wake_after_cancellation() {
        let mut v = Vfs::default();
        let [r, w] = v.pipe(0).unwrap();
        v.write(w, b"prefix").unwrap();
        let pipe = file(&v, r).open.pipe.as_ref().unwrap().data.clone();
        let (read, bytes) = ReadLease::take(pipe.clone(), 3).unwrap();
        assert_eq!(bytes, b"pre");
        assert_eq!(v.read(r, 2), Err(Errno(11)));
        assert_eq!(v.write(w, b"tail"), Ok(4));
        drop(read);
        assert_eq!(v.read(r, 10).unwrap(), b"prefixtail");
        let mut write = WriteLease::take(pipe.clone(), PIPE_CAPACITY - 2).unwrap();
        assert_eq!(v.write(w, b"abc"), Err(Errno(11)));
        assert_eq!(v.write(w, b"ab"), Err(Errno(11)));
        assert_eq!(
            write.commit(&vec![5; PIPE_CAPACITY - 2]),
            Ok(PIPE_CAPACITY - 2)
        );
        drop(write);
        assert_eq!(pipe.lock().buffered(), PIPE_CAPACITY - 2);
        assert_eq!(v.write(w, b"ab"), Ok(2));
        assert_eq!(v.read(r, 4096).unwrap(), vec![5; 4096]);
        let write = WriteLease::take(pipe.clone(), 2).unwrap();
        drop(write);
        assert_eq!(v.write(w, b"cd"), Ok(2));
    }
    #[test]
    fn concurrent_transfers_cannot_duplicate_or_overconsume_one_prefix() {
        for _ in 0..32 {
            let mut v = Vfs::default();
            let [r, w] = v.pipe(0).unwrap();
            let [ar, aw] = v.pipe(0).unwrap();
            let [br, bw] = v.pipe(0).unwrap();
            let bytes: Vec<_> = (0..2048u32).flat_map(u32::to_le_bytes).collect();
            v.write(w, &bytes).unwrap();
            let jobs = [command(&v, r, aw, 4096), command(&v, r, bw, 4096)];
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let jobs: Vec<_> = jobs
                .into_iter()
                .map(|work| {
                    let b = barrier.clone();
                    std::thread::spawn(move || {
                        b.wait();
                        work.run()
                    })
                })
                .collect();
            // Retire both concurrent attempts before retrying a parked one;
            // its peer may still own the input reservation until it returns.
            let outcomes: Vec<_> = jobs.into_iter().map(|job| job.join().unwrap()).collect();
            for outcome in outcomes {
                match outcome {
                    FileOutcome::Waiting(work) => assert_eq!(finish(work), Ok(4096)),
                    FileOutcome::Complete(reply) => assert!(matches!(
                        reply.result,
                        Ok(FileValue::Transfer { count: 4096, .. })
                    )),
                    _ => panic!("memory transfer"),
                }
            }
            let mut all = v.read(ar, 8192).unwrap();
            all.extend(v.read(br, 8192).unwrap());
            let mut records: Vec<_> = all
                .chunks_exact(4)
                .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
                .collect();
            records.sort();
            assert_eq!(records, (0..2048).collect::<Vec<_>>());
            assert_eq!(v.read(r, 1), Err(Errno(11)));
        }
    }
    #[test]
    fn socket_admission_preserves_both_splice_directions_across_close_and_retry() {
        struct Task;
        impl IoWake for Task {
            fn wake_io(&self, _: &Arc<IoSignal>) {}
        }
        let mut v = Vfs::default();
        v.configure_local_fabric(NetworkMode::Full).unwrap();
        let listener = v.socket(2, 1, 0).unwrap();
        let server = v.socket_fd(listener).unwrap();
        server.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        server.listen(1).unwrap();
        let peer = v.socket(2, 1, 0).unwrap();
        let tx = v.socket_fd(peer).unwrap();
        assert!(matches!(
            tx.connect(server.local_addr().unwrap()),
            Ok(()) | Err(trames_net::NetError(115))
        ));
        let (fd, _) = v.accept(listener, O_NONBLOCK).unwrap();
        let socket = v.socket_fd(fd).unwrap();
        let [r, w] = v.pipe(O_NONBLOCK).unwrap();
        let target: Arc<dyn IoWake> = Arc::new(Task);
        let owner = IoSignal::new(1, Arc::downgrade(&target));
        let reader = IoSignal::new(2, Arc::downgrade(&target));
        let (receive, send, _subscription) = socket
            .with_control(&owner, |_| {
                let blocked = |work: FileWork| {
                    let FileOutcome::Waiting(work) = work.run() else {
                        panic!("internal contention is not a nonblocking syscall result")
                    };
                    assert!(work.resource_pending() && !work.ready());
                    work
                };
                let receive = blocked(command(&v, fd, w, 4));
                let subscription = receive.wait_sources(&reader).unwrap();
                assert!(!reader.ready());
                // Neither destination capacity nor a source prefix can stay reserved.
                v.write(w, &vec![0; PIPE_CAPACITY]).unwrap();
                assert_eq!(v.read(r, PIPE_CAPACITY).unwrap().len(), PIPE_CAPACITY);
                v.write(w, b"old!").unwrap();
                drop(blocked(command(&v, r, fd, 4)));
                let send = blocked(command(&v, r, fd, 4));
                assert_eq!(v.read(r, 4).unwrap(), b"old!");
                (receive, send, subscription)
            })
            .ok()
            .unwrap();
        assert!(reader.ready() && receive.ready() && send.ready());
        // The release may precede registration. Retry even without data.
        let _late = send.wait_sources(&reader).unwrap();
        assert_eq!(finish(command(&v, fd, w, 4)), Err(Errno(11)));
        v.close(fd).unwrap();
        assert_eq!(v.socket(2, 2, 0).unwrap(), fd);
        assert_eq!(v.write(w, b"send"), Ok(4));
        assert_eq!(finish(send), Ok(4));
        assert_eq!(v.read(peer, 4).unwrap(), b"send");
        assert_eq!(v.write(peer, b"recv"), Ok(4));
        assert_eq!(finish(receive), Ok(4));
        assert_eq!(v.read(r, 8).unwrap(), b"recv");
        assert_eq!(v.read(r, 1), Err(Errno(11)));
    }
    #[test]
    fn full_pipe_wait_has_no_input_effect_and_retains_original_resources() {
        let mut v = Vfs::default();
        let [r, w] = v.pipe(0).unwrap();
        let [out, write] = v.pipe(0).unwrap();
        v.write(w, b"keep").unwrap();
        v.write(write, &vec![1; PIPE_CAPACITY]).unwrap();
        let work = command(&v, r, write, 4);
        let FileOutcome::Waiting(work) = work.run() else {
            panic!("backpressure")
        };
        assert!(!work.ready());
        assert_eq!(v.read(r, 4).unwrap(), b"keep");
        v.write(w, b"next").unwrap();
        let original = v.dup(write, 100, false).unwrap();
        v.close(write).unwrap();
        let [reused, _] = v.pipe(0).unwrap();
        assert_eq!(reused, write);
        v.read(out, PIPE_CAPACITY).unwrap();
        assert!(work.ready());
        assert_eq!(finish(work), Ok(4));
        assert_eq!(v.read(out, 4).unwrap(), b"next");
        v.write(original, b"x").unwrap();
        assert_eq!(v.read(out, 1).unwrap(), b"x");
    }
}
