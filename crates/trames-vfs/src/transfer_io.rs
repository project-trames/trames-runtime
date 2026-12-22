// SPDX-License-Identifier: GPL-3.0-or-later
//! Intermediate daemon replies belong to an accepted transfer, not its syscall
//! output. The enclosing FileWork owns request cancellation and layout admission.
use super::*;

/// The transfer owns its endpoints. Only control and daemon endpoints need a
/// namespace. Nested operations inherit the same acceptance, not a new task.
pub(super) enum Session<'a> {
    Data(DataAccess<'a>),
    Task(&'a mut Vfs),
}
impl Session<'_> {
    pub fn access(&self) -> DataAccess<'_> {
        match self {
            Self::Data(data) => *data,
            Self::Task(v) => v.file_access(),
        }
    }
    pub fn control(&mut self) -> &mut Vfs {
        match self {
            Self::Task(v) => v,
            Self::Data(_) => unreachable!("control file without its resolver"),
        }
    }
    fn child(&self, target: FileTarget, command: FileCommand) -> FileWork {
        match self {
            Self::Data(data) => FileWork::from_data(*data, target, command),
            Self::Task(v) => FileWork::from_vfs(v, target, command),
        }
    }
    pub fn stat(&self, file: &OpenHandle) -> Result<[u8; 128]> {
        let open = file.borrow();
        match self {
            Self::Task(v) => v.stat_open(&open),
            Self::Data(data) => data.stat_file(&open)?.resolve(),
        }
    }
    pub fn read(
        &mut self,
        file: &OpenHandle,
        count: usize,
        offset: Option<u64>,
    ) -> Result<Vec<u8>> {
        match self {
            Self::Task(v) => match offset {
                Some(at) => v.pread_description(file, count, at),
                None => v.read_description(file, count),
            },
            Self::Data(_) => {
                let open = file.borrow();
                if !fd_can_read(open.flags.get()) {
                    return Err(Errno(9));
                }
                match offset {
                    Some(at) => Vfs::pread_data(&open, count, at),
                    None => Vfs::read_data(&open, count),
                }
            }
        }
    }
    pub fn write(
        &mut self,
        file: &OpenHandle,
        bytes: &[u8],
        offset: Option<u64>,
        sync: Option<bool>,
    ) -> Result<usize> {
        match self {
            Self::Task(v) => match sync {
                Some(data) => v.file_write_sync_description(file, bytes, offset, data),
                None => v.file_write_description(file, bytes, offset),
            },
            Self::Data(data) => data.file_write_description_inner::<false>(
                file,
                bytes,
                offset,
                sync,
                (0, 0),
                &mut 0,
                None,
            ),
        }
    }
}

/// A daemon that has accepted a request owns the cancellation receipt until
/// its terminal reply. Ordinary completion drops the cursor without boxing it.
pub(super) fn retire(request: Option<Arc<fuse::Request>>, lease: impl Send + 'static) {
    if let Some(request) = request {
        drop(request.retain_cancellation(Box::new(lease)));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Step {
    SourceStat,
    TargetStat,
    Read,
    Write,
}
#[derive(Default)]
pub(super) struct Io {
    pending: Option<Step>,
    reply: Option<Result<FileValue>>,
    blocked: Option<Blocked>,
    child: Option<Box<Child>>,
    write: WriteReport,
}
/// The parent owns these values. The child borrows them only during execution;
/// on suspension the parent still has the exact prefix needed for cancellation.
#[derive(Default)]
pub(super) struct WriteReport {
    pub offered: usize,
    pub end: Option<u64>,
}
struct Child {
    step: Step,
    outcome: FileOutcome,
}
/// A transfer publishes its local offset without holding an OFD position lease.
pub(super) struct Position {
    file: SharedFd,
    pub offset: u64,
    end: core::cell::Cell<Option<u64>>,
}
impl Position {
    pub(super) fn capture(file: SharedFd, offset: Option<u64>) -> Self {
        let offset = offset.unwrap_or_else(|| file.open.file_position.snapshot());
        Self {
            file,
            offset,
            end: core::cell::Cell::new(None),
        }
    }
    pub(super) fn record(&self, end: u64) {
        if !self.try_record(end) {
            self.end.set(Some(end));
        }
    }
    pub(super) fn try_record(&self, end: u64) -> bool {
        let Some(mut position) = self.file.open.file_position.try_acquire() else {
            return false;
        };
        position.value = end;
        self.end.set(None);
        true
    }
    pub(super) fn position(&self) -> Arc<file_data::FilePosition> {
        self.file.open.file_position.clone()
    }
}
impl Drop for Position {
    fn drop(&mut self) {
        if let Some(end) = self.end.get() {
            self.file.open.file_position.publish(end);
        }
    }
}
enum Blocked {
    Fuse(Arc<fuse::File>, FileCommand),
    Position(Arc<file_data::FilePosition>),
}
impl Io {
    pub(super) fn resource_pending(&self) -> bool {
        self.child
            .as_ref()
            .is_some_and(|child| match &child.outcome {
                FileOutcome::Waiting(work) => work.resource_pending(),
                _ => false,
            })
    }
    pub(super) fn pending(&self) -> bool {
        self.pending.is_some() && self.reply.is_none()
    }
    pub(super) fn complete(&mut self, reply: Result<FileValue>) {
        assert!(self.pending() && self.reply.is_none());
        self.reply = Some(reply);
    }
    pub(super) fn blocked(&self) -> bool {
        self.blocked.is_some()
            || self
                .child
                .as_ref()
                .is_some_and(|child| matches!(child.outcome, FileOutcome::Waiting(_)))
    }
    pub(super) fn ready(&self) -> bool {
        if let Some(child) = &self.child {
            return match &child.outcome {
                FileOutcome::Waiting(work) => work.ready(),
                _ => true,
            };
        }
        self.blocked.as_ref().is_none_or(|blocked| match blocked {
            Blocked::Fuse(file, command) => !file.waiting_for(command),
            Blocked::Position(position) => !position.busy(),
        })
    }
    pub(super) fn wait_sources(
        &self,
        signal: &Arc<IoSignal>,
    ) -> trames_shared::io::Result<TransferWait> {
        if let Some(child) = &self.child {
            return match &child.outcome {
                FileOutcome::Waiting(work) => work.wait_sources(signal),
                _ => Ok(TransferWait {
                    subscriptions: vec![],
                    ..Default::default()
                }),
            };
        }
        let subscriptions = self
            .blocked
            .as_ref()
            .map_or_else(Vec::new, |blocked| match blocked {
                Blocked::Fuse(file, command) => file.subscribe_operation(command, signal),
                Blocked::Position(position) => vec![position.subscribe_pending(signal)],
            });
        Ok(TransferWait {
            subscriptions,
            ..Default::default()
        })
    }
    /// The accepted command may be resumed by a provider, an OFD, a daemon
    /// reply or a layout change. A Linux errno alone is not a suspension.
    pub(super) fn suspended(&self, session: &Session<'_>) -> bool {
        self.child.is_some()
            || self.blocked.is_some()
            || self.pending()
            || session.access().deferred()
            || resource_io::waiting()
    }
    pub(super) fn retained(&self) -> bool {
        self.child.is_some()
    }
    pub(super) fn owner(&self) -> bool {
        self.child
            .as_ref()
            .is_some_and(|child| matches!(child.outcome, FileOutcome::Owner(_)))
    }
    pub(super) fn layout(&self) -> Option<Arc<trames_memory::layout::Layout>> {
        match &self.child.as_ref()?.outcome {
            FileOutcome::Layout(work) => work.admission_layout(),
            _ => None,
        }
    }
    pub(super) fn layout_domains(&self) -> Vec<u64> {
        self.child
            .as_ref()
            .map_or_else(Vec::new, |child| match &child.outcome {
                FileOutcome::Waiting(work)
                | FileOutcome::Layout(work)
                | FileOutcome::Owner(work) => work.layout_domains(),
                FileOutcome::Complete(_) => Vec::new(),
            })
    }
    pub(super) fn host_work(&self) -> bool {
        self.child
            .as_ref()
            .is_some_and(|child| match &child.outcome {
                FileOutcome::Waiting(work) => work.host_work(),
                _ => false,
            })
    }
    pub(super) fn fuse_signal_request(&self) -> Option<Arc<fuse::Request>> {
        match &self.child.as_ref()?.outcome {
            FileOutcome::Waiting(work) | FileOutcome::Layout(work) | FileOutcome::Owner(work) => {
                work.fuse_signal_request()
            }
            _ => None,
        }
    }
    pub(super) fn fuse_interrupt_needed(&self) -> bool {
        self.child
            .as_ref()
            .is_some_and(|child| match &child.outcome {
                FileOutcome::Waiting(work)
                | FileOutcome::Layout(work)
                | FileOutcome::Owner(work) => work.fuse_interrupt_needed(),
                _ => false,
            })
    }
    pub(super) fn cancelled_write_progress(&self) -> usize {
        self.child.as_ref().map_or(0, |child| {
            if child.step != Step::Write {
                return 0;
            }
            match &child.outcome {
                FileOutcome::Waiting(work)
                | FileOutcome::Layout(work)
                | FileOutcome::Owner(work) => work.cancelled_write_progress(),
                FileOutcome::Complete(reply) => match &reply.result {
                    Ok(FileValue::Count(count)) => *count as usize,
                    _ => 0,
                },
            }
        })
    }
    pub(super) fn resume_owner(&mut self, vfs: &mut Vfs) {
        if let Some(child) = self.child.take() {
            let Child { step, outcome } = *child;
            let outcome = match outcome {
                FileOutcome::Owner(work) => work.resume_owner(vfs),
                other => other,
            };
            self.child = Some(Box::new(Child { step, outcome }));
        }
    }
    fn run_child(
        &mut self,
        v: &mut Session<'_>,
        work: Option<FileWork>,
        step: Step,
        bytes: Option<&mut Vec<u8>>,
    ) -> Result<FileValue> {
        self.blocked = None;
        let outcome = if let Some(child) = self.child.take() {
            assert!(child.step == step, "original intermediate file operation");
            child.outcome
        } else {
            FileOutcome::Waiting(work.expect("accepted intermediate file work"))
        };
        let exclusive = v.access().exclusive;
        let report = (step == Step::Write).then_some(&mut self.write);
        let outcome = match outcome {
            FileOutcome::Waiting(work) => {
                if exclusive { work.exclusive() } else { work }.run_reporting(report)
            }
            FileOutcome::Layout(work) if exclusive => work.exclusive().run_reporting(report),
            other => other,
        };
        if let FileOutcome::Complete(mut reply) = outcome {
            if let (Some(bytes), Some(scratch)) = (bytes, reply.scratch.take()) {
                *bytes = scratch;
            }
            if reply.file_size_signal {
                v.access().file_size_signal.set(true);
            }
            return reply.result;
        }
        self.child = Some(Box::new(Child { step, outcome }));
        v.access().defer()
    }
    /// Transfer ownership once. The parent keeps an empty Vec while this
    /// request owns its original buffer, then receives the same scratch back.
    pub(super) fn write(
        &mut self,
        file: &OpenHandle,
        v: &mut Session<'_>,
        bytes: &mut Vec<u8>,
        offset: Option<u64>,
        tail: Option<(u64, usize)>,
    ) -> Result<usize> {
        let work = if self.child.is_none() {
            let original = FileTarget(SharedFd::new(file.borrow().shared.clone()));
            self.write = WriteReport {
                offered: bytes.len(),
                end: None,
            };
            let mut work = v.child(
                original,
                FileCommand::Write {
                    bytes: core::mem::take(bytes),
                    offset,
                },
            );
            if let Some((from, count)) = tail {
                work = work.copy_tail(from, count);
            }
            Some(work)
        } else {
            None
        };
        let result = self
            .run_child(v, work, Step::Write, Some(bytes))
            .and_then(Self::count);
        if let Ok(count) = &result {
            self.write
                .end
                .get_or_insert_with(|| offset.unwrap_or(0) + *count as u64);
        }
        result
    }
    pub(super) fn offered(&self) -> usize {
        self.write.offered
    }
    pub(super) fn write_end(&self) -> Option<u64> {
        self.write.end
    }
    fn defer<T>(
        &mut self,
        v: &Session<'_>,
        pending: Option<fuse::Metadata>,
        step: Step,
    ) -> Result<T> {
        if let Some(pending) = pending {
            let query = v
                .access()
                .task
                .and_then(|v| v.query.as_ref())
                .ok_or(Errno(95))?;
            self.pending = Some(step);
            query.prepare(|p| &mut p.fuse, Some(Box::new(pending)));
        }
        v.access().defer()
    }
    pub(super) fn call(
        &mut self,
        file: &OpenHandle,
        v: &mut Session<'_>,
        command: FileCommand,
        step: Step,
    ) -> Result<FileValue> {
        if self.child.is_some() {
            return self.run_child(v, None, step, None);
        }
        if let Some(reply) = self.reply.take() {
            assert!(self.pending.take() == Some(step), "original transfer step");
            return reply;
        }
        self.blocked = None;
        let open = file.borrow().shared.clone();
        let original = SharedFd::new(open.clone());
        if let Some(events::SharedControl::FuseFile(file)) = &open.control {
            match file.operation(v.control(), &command, &original)? {
                Some(pending) => return self.defer(v, Some(pending), step),
                None => {
                    self.blocked = Some(Blocked::Fuse(file.clone(), command));
                    return self.defer(v, None, step);
                }
            }
        }
        if let (Some(events::SharedControl::Fuse(device)), FileCommand::Write { bytes, .. }) =
            (&open.control, &command)
        {
            if !fd_can_write(open.flags.get()) {
                return Err(Errno(9));
            }
            if let Some(pending) = device.notification(v.control(), bytes)? {
                return self.defer(v, Some(pending), step);
            }
        }
        let target = FileTarget(original);
        if target.regular_file()
            && !target.daemon_backed()
            && matches!(command, FileCommand::Read { .. })
        {
            let work = v.child(target, command);
            return self.run_child(v, Some(work), step, None);
        }
        match command {
            FileCommand::Stat => v.stat(file).map(FileValue::Stat),
            FileCommand::Read { count, offset } => {
                v.read(file, count, offset).map(FileValue::Bytes)
            }
            FileCommand::Write { bytes, offset } => match offset {
                Some(at) => v.write(file, &bytes, Some(at), None),
                None => v.control().write_description(file, &bytes),
            }
            .map(|n| FileValue::Count(n as u64)),
            _ => unreachable!("typed intermediate transfer operation"),
        }
    }
    pub(super) fn seek(
        &mut self,
        v: &Session<'_>,
        file: &OpenHandle,
        offset: i64,
        whence: u32,
    ) -> Result<u64> {
        let open = file.borrow();
        if let Some(events::SharedControl::FuseFile(file)) = &open.control {
            match file.seek(&open.file_position, offset, whence)? {
                Some(value) => {
                    self.blocked = None;
                    Ok(value)
                }
                None => {
                    self.blocked = Some(Blocked::Fuse(
                        file.clone(),
                        FileCommand::Seek { offset, whence },
                    ));
                    self.defer(v, None, Step::Read)
                }
            }
        } else {
            match Vfs::seek_description(file, offset, whence) {
                Err(Errno(11)) => self.wait_position(v, open.file_position.clone()),
                result => {
                    self.blocked = None;
                    result
                }
            }
        }
    }
    pub(super) fn wait_position<T>(
        &mut self,
        v: &Session<'_>,
        position: Arc<file_data::FilePosition>,
    ) -> Result<T> {
        self.blocked = Some(Blocked::Position(position));
        v.access().defer()
    }
    pub(super) fn regular(file: &SharedFd) -> bool {
        file.open.is_regular_file()
            || matches!(&file.open.control, Some(events::SharedControl::FuseFile(file)) if file.regular())
    }
    pub(super) fn stat(value: FileValue) -> Result<[u8; 128]> {
        match value {
            FileValue::Stat(stat) | FileValue::FuseStat(stat, _) => Ok(stat),
            _ => Err(Errno(5)),
        }
    }
    pub(super) fn bytes(value: FileValue) -> Result<Vec<u8>> {
        value.into_bytes().ok_or(Errno(5))
    }
    pub(super) fn count(value: FileValue) -> Result<usize> {
        match value {
            FileValue::Count(count) => usize::try_from(count).map_err(|_| Errno(5)),
            _ => Err(Errno(5)),
        }
    }
}
