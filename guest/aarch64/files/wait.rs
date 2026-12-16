// SPDX-License-Identifier: GPL-3.0-or-later
//! Continuations own their descriptor and user cursor across handoffs.
use super::{
    poll::Poll,
    transfer::{Step, Transfer},
    vectors::{Buffers, MAX},
    *,
};
use crate::schedule;
use alloc::boxed::Box;
use trames_kernel::files::status::{fd_can_read, fd_can_write};
// A demand read takes the same storage grant as an ordinary read.
// The sleeping task retains its exact faulting PC and registers. For
// syscall input the caller rewinds the SVC before handing off.
pub(crate) fn demand(
    source: memory::FileFrame,
    x0: u64,
    trap: Option<(u64, u64)>,
) -> Result<bool, u32> {
    let mut owner = FILES.0.borrow_mut();
    let files = owner.as_mut().unwrap();
    if source.supply(&files.root) {
        return Ok(false);
    }
    if files.root.pending() {
        // Nothing submitted. On wake retry against the live translation,
        // which may have been replaced while this task was sleeping.
        schedule::park_io(true);
    } else {
        let (id, pos) = source.source();
        files.root.fetch(id, pos)?;
        files.park_transfer(
            Call::Page {
                source,
                x0,
                trap,
                ready: false,
            },
            false,
        );
    }
    Ok(true)
}
// The device never parks itself on a storage grant. Returning Page
// drops the queue borrow and any temporary buffers before the handoff.
pub(super) enum Progress {
    Ready(ResultCode),
    Wait,
    Page(memory::FileFrame),
}
impl From<Option<ResultCode>> for Progress {
    fn from(result: Option<ResultCode>) -> Self {
        result.map_or(Self::Wait, Self::Ready)
    }
}
impl Files {
    pub(super) fn regular_target(&self, fd: u32) -> bool {
        self.table.get(&fd).is_some_and(|s| {
            matches!(s.open.object,
            Object::Node(id) if self.root.node(id).kind() == FILE)
        })
    }
    pub(super) fn begin(&self, n: u32, a: [u64; 6]) -> Option<Result<Call, u32>> {
        if n == 32 || n == 25 && matches!(a[1] as u32, 5..=7 | 36..=38) {
            return Some(locks::Request::new(self, n, a).map(Call::Lock));
        }
        if matches!(n, 217..=219) {
            return Some(
                process::keys::invoke(&self.keys, n, a, |fd| {
                    Some(self.slot(fd).ok()?.open.pipe_end()?.key_sink())
                })
                .map(Call::Keys),
            );
        }
        if n == 285 || n == 71 && self.regular_target(a[0] as u32) {
            return Some(copy::Copy::new(self, n, a).map(Call::Copy));
        }
        if n == 424 {
            return Some(pidfd::Signal::new(self, a).map(|s| Call::PidSignal(Box::new(s))));
        }
        if n == 27 {
            return Some(inotify::Add::new(self, a).map(Call::AddWatch));
        }
        if n == 222 {
            return Some(self.mapping(a).map(Call::Map));
        }
        if matches!(n, 22 | 441) {
            return Some(event::Wait::new(self, n, a).map(Call::Epoll));
        }
        if matches!(n, 201..=212 | 242 | 243 | 269)
            || matches!(n, 63..=66 | 71)
                && self
                    .slot(a[0] as u32)
                    .is_ok_and(|s| matches!(s.open.object, Object::Socket(_)))
        {
            return Some(unix::Request::new(self, n, a).map(|r| Call::Unix(Box::new(r))));
        }
        if matches!(n, 72 | 73) {
            return Some(Poll::new(n, a, self.table.select_capacity()).map(Call::Poll));
        }
        if matches!(n, 63..=68) {
            let open = &self.table.get(&(a[0] as u32))?.open;
            if matches!(open.object, Object::Info(_)) {
                return Some(fdinfo::Read::new(open, n, a).map(Call::FdInfo));
            }
            if let Object::Node(id) = open.object {
                if open.random().is_some()
                    || self.root.node(id).kind() == FILE
                        && (open.control.is_some()
                            || self.root.writable(id)
                            || (matches!(n, 63 | 65 | 67) && memory::has_cold()))
                {
                    return Some(Transfer::new(open, id, n, a).map(Call::Regular));
                }
            }
        }
        if !matches!(n, 63..=66 | 71) {
            return None;
        }
        let Some(output) = self.table.get(&(a[0] as u32)) else {
            return Some(Err(9));
        };
        let open = &output.open;
        let tty = self.is_tty(open);
        let console = self.console(open) && !tty;
        let stream = n != 71 && (console || matches!(open.object, Object::Stream(_)));
        if !tty
            && open.fifo().is_none()
            && !stream
            && !matches!(
                open.object,
                Object::Pipe(_) | Object::Event(_) | Object::Watch(_)
            )
        {
            if n == 71 {
                let discard = !console
                    && matches!(open.object,Object::Node(id) if self.root.node(id).kind()==NULL && open.flags.get()&3!=0);
                if !discard
                    && !(console && fd_can_write(open.flags.get()))
                    && !matches!(open.object, Object::Stream(1 | 2))
                {
                    return Some(Err(9));
                }
                let sink = if open.random().is_some() {
                    Sink::Random(open.clone())
                } else if discard {
                    Sink::Null
                } else {
                    Sink::Stream
                };
                return Some(Send::new(self, a).map(|file| Call::Sink(file, sink)));
            }
            return None;
        }
        let read = matches!(n, 63 | 65);
        let flags = open.flags.get();
        if !(if read {
            fd_can_read(flags)
        } else {
            fd_can_write(flags)
        }) {
            return Some(Err(9));
        }
        if matches!(n, 65 | 66) && a[2] <= 1024 && memory::has_cold() {
            return Some(Ok(Call::Vectors {
                open: open.clone(),
                read,
                at: a[1],
                count: a[2],
            }));
        }
        let source = if n == 71 {
            Send::new(self, a).map(Source::File)
        } else {
            Buffers::import(n == 65 || n == 66, a[1], a[2]).map(Source::User)
        };
        Some(source.map(|source| {
            Call::Io(Io {
                open: open.clone(),
                read,
                source,
                counter_value: None,
                done: 0,
            })
        }))
    }

    pub(super) fn drive(&mut self, mut call: Call) -> Outcome {
        let slot = schedule::slot();
        let waiter = slot;
        if let Call::Vectors {
            ref open,
            read,
            at,
            count,
        } = call
        {
            if let Some(page) = vectors::pending_range(&self.root, at, count as usize * 16, false) {
                return self.handoff(call, Step::Page(page));
            }
            let buffers = match Buffers::import(true, at, count) {
                Ok(b) => b,
                Err(e) => return Outcome::Ready(Err(e)),
            };
            call = Call::Io(Io {
                open: open.clone(),
                read,
                source: Source::User(buffers),
                counter_value: None,
                done: 0,
            });
        }
        let input = match &call {
            Call::Io(Io {
                source: Source::File(file),
                ..
            })
            | Call::Sink(file, _) => Some(file),
            Call::Unix(req) => req.input_file(),
            _ => None,
        };
        if let Some(file) = input {
            let pos = file.position as usize;
            if file.count != 0 && self.root.range(file.id, pos).is_none() {
                let id = file.id;
                return self.handoff(call, Step::Read(id, pos));
            }
        }
        let progress = match &mut call {
            Call::Exec(_) | Call::Vectors { .. } | Call::Page { .. } => unreachable!(),
            Call::RingSetup(setup) => setup.run(self),
            Call::Registration(reg) => reg.run(self),
            // One batch may hit many inaccessible metadata pages.
            // Latch synchronous failures iteratively, without nesting drive.
            Call::RingEnter(enter) => loop {
                let progress = enter.run(self);
                if let Some(step) = enter.storage.take() {
                    if let Step::Read(id, pos) = step {
                        if !self.root.pending() {
                            if let Err(e) = self.root.fetch(id, pos) {
                                enter.complete(Err(e));
                                continue;
                            }
                            self.park_transfer(call, false);
                            return Outcome::Blocked;
                        }
                    }
                    return self.handoff(call, step);
                }
                let Progress::Page(page) = progress else {
                    break progress;
                };
                if self.root.pending() {
                    break Progress::Page(page);
                }
                let (id, pos) = page.source();
                if self.root.fetch(id, pos).is_err() {
                    enter.complete(Err(14));
                    continue;
                }
                self.park(call, Some(Resume::Buffer(slot, page)));
                return Outcome::Blocked;
            },
            Call::Lock(request) => request.run(self, waiter),
            Call::FdInfo(read) => read.run(self),
            Call::PidSignal(send) => send.run(&self.root),
            Call::AddWatch(add) => Progress::Ready(add.run(self)),
            Call::Keys(reply) => {
                if let Some((at, bytes)) = &reply.output {
                    if memory::has_cold() {
                        if let Some(page) =
                            vectors::pending_range(&self.root, *at, bytes.len(), true)
                        {
                            return self.handoff(call, Step::Page(page));
                        }
                    }
                    if let Err(e) = memory::store(*at, bytes) {
                        return Outcome::Ready(Err(e));
                    }
                    reply.output = None;
                }
                while let Some((at, left)) = reply.zero {
                    let n = left.min(4096 - (at as usize & 4095));
                    if memory::has_cold() {
                        if let Some(page) = vectors::pending_range(&self.root, at, n, true) {
                            return self.handoff(call, Step::Page(page));
                        }
                    }
                    if let Err(e) = memory::store(at, &[0; 4096][..n]) {
                        return Outcome::Ready(Err(e));
                    }
                    reply.zero = (n < left).then(|| (at.wrapping_add(n as u64), left - n));
                }
                Progress::Ready(Ok(reply.value))
            }
            Call::Handle(export) => export.copy(&self.root),
            Call::Xattr(reply) => {
                if reply.pending() {
                    self.park_transfer(call, false);
                    return Outcome::Blocked;
                }
                reply.copy(&self.root)
            }
            Call::Filesystem(query) => {
                if query.needs_capacity() {
                    let wait = self.root.pending();
                    if !wait {
                        if let Err(e) = self.root.capacity() {
                            return Outcome::Ready(Err(e));
                        }
                    }
                    self.park_transfer(call, wait);
                    return Outcome::Blocked;
                }
                query.copy(&self.root)
            }
            Call::Map(map) => {
                let step = match map.advance(&mut self.root) {
                    Ok(Some((id, pos))) => Step::Read(id, pos),
                    Ok(None) => Step::Ready(map.commit()),
                    Err(e) => Step::Ready(Err(e)),
                };
                return self.handoff(call, step);
            }
            Call::Open(pending) => {
                return match pending.run(self) {
                    Outcome::Submit => {
                        schedule::park_io(false);
                        crate::store_notify();
                        Outcome::Blocked
                    }
                    outcome => outcome,
                }
            }
            Call::Path(n, args) => {
                // No user output or namespace change before a query.
                // Resolve again against the now-active descriptor table.
                return match self.dispatch(*n, *args) {
                    Outcome::Submit => {
                        schedule::park_io(false);
                        crate::store_notify();
                        Outcome::Blocked
                    }
                    Outcome::Wait => {
                        self.park_transfer(call, true);
                        Outcome::Blocked
                    }
                    outcome => outcome,
                };
            }
            Call::Copy(copy) => {
                let step = copy.drive(self);
                return self.handoff(call, step);
            }
            Call::Regular(io) => {
                let step = io.drive(
                    &mut self.root,
                    &self.keys,
                    &self.pipe_users.limits,
                    &mut self.unix,
                );
                return self.handoff(call, step);
            }
            Call::Sink(file, sink) => {
                Progress::Ready(file.progress(&self.root, |bytes| match sink {
                    Sink::Stream => memory::send(bytes),
                    Sink::Null => Ok(bytes.len() as u64),
                    Sink::Random(open) => {
                        memory::entropy::absorb(bytes);
                        open.modified();
                        Ok(bytes.len() as u64)
                    }
                }))
            }
            Call::Io(io) => io.attempt(self, Some(waiter)),
            Call::Unix(req) => {
                let result = req.progress(self, waiter);
                if let Some(page) = req.take_page() {
                    return self.handoff(call, Step::Page(page));
                }
                result.into()
            }
            Call::Epoll(wait) => wait.progress(self, waiter),
            Call::Fifo(pending) => pending.progress(self, waiter),
            Call::Poll(poll) => poll.progress(self, waiter),
        };
        if self.root.query_needed() {
            return self.query(call);
        }
        if let Progress::Page(page) = progress {
            return self.handoff(call, Step::Page(page));
        }
        if let Progress::Ready(result) = progress {
            // A socket timeout suppresses SA_RESTART, including when a
            // signal was already pending on initial entry.
            if result == Err(4)
                && (matches!(&call, Call::Io(_) | Call::Lock(_) | Call::Fifo(_))
                    || matches!(&call, Call::Unix(r) if r.restartable()))
                && process::restart()
            {
                return Outcome::Restart;
            }
            return Outcome::Ready(result);
        }
        assert!(self.waiting[slot].replace(call).is_none());
        schedule::park_files();
        Outcome::Blocked
    }
    fn handoff(&mut self, call: Call, step: Step) -> Outcome {
        let wait = match step {
            Step::Ready(result) => {
                if let Call::Regular(io) = call {
                    let outcome = self.finish_file(&io, result);
                    if matches!(outcome, Outcome::Submit) {
                        schedule::park_io(false);
                        crate::store_notify();
                        return Outcome::Blocked;
                    }
                    return outcome;
                }
                return Outcome::Ready(result);
            }
            Step::Read(id, pos) if !self.root.pending() => {
                if let Err(e) = self.root.fetch(id, pos) {
                    if let Call::Copy(mut copy) = call {
                        copy.fail(e);
                        return self.drive(Call::Copy(copy));
                    }
                    return Outcome::Ready(Err(e));
                }
                false
            }
            Step::Page(page) if !self.root.pending() => {
                let (id, pos) = page.source();
                if let Err(e) = self.root.fetch(id, pos) {
                    return Outcome::Ready(match call {
                        Call::Epoll(mut wait) => wait.mask.finish(Err(e)),
                        Call::Poll(mut wait) => wait.mask.finish(Err(e)),
                        _ => call.query_error(e),
                    });
                }
                self.park(call, Some(Resume::Buffer(schedule::slot(), page)));
                return Outcome::Blocked;
            }
            Step::Page(_) | Step::Read(..) | Step::Wait => true,
            Step::Write => false,
        };
        self.park_transfer(call, wait);
        Outcome::Blocked
    }
    pub(super) fn query(&mut self, call: Call) -> Outcome {
        match self.root.submit_query() {
            Ok(wait) => {
                self.park_transfer(call, wait);
                Outcome::Blocked
            }
            Err(e) => Outcome::Ready(call.query_error(e)),
        }
    }
    pub(super) fn defer_exec(&mut self, pending: Box<launch::Pending>, wait: bool) {
        self.park_transfer(Call::Exec(pending), wait);
    }
    pub(super) fn park_transfer(&mut self, call: Call, wait: bool) {
        self.park(call, (!wait).then(|| Resume::Transfer(schedule::slot())));
    }
    fn park(&mut self, call: Call, resume: Option<Resume>) {
        assert!(self.waiting[schedule::slot()].replace(call).is_none());
        schedule::park_io(resume.is_none());
        if let Some(resume) = resume {
            assert!(self.resume.replace(resume).is_none());
            crate::store_notify();
        }
    }

    pub(super) fn complete_transfer(&mut self, slot: usize, result: Result<usize, u32>) -> Outcome {
        // Publication may interrupt another task. Complete only kernel state
        // here. The original owner copies user data when its bank is active.
        let waiting = &mut self.waiting[slot];
        if let Some(Call::Page {
            source, x0, ready, ..
        }) = waiting
        {
            let original = *x0;
            // The source pins an inode, never a user VA. No publication
            // into the currently active (possibly unrelated) page table.
            *ready = result.is_ok() && source.supply(&self.root);
            // On error defer SIGBUS/EFAULT to the issuing task.
            return Outcome::Ready(Ok(original));
        }
        if let Some(Call::Copy(copy)) = waiting {
            copy.complete(result);
            return Outcome::Ready(Ok(0));
        }
        let result = match (waiting.as_mut(), result) {
            (Some(Call::Xattr(reply)), Ok(n)) => crate::root::xattr_reply(n).map(|bytes| {
                reply.receive(bytes);
                n
            }),
            (_, result) => result,
        };
        let done = match (waiting.as_mut(), result) {
            // A temporary signal mask belongs to the issuer, not the task
            // interrupted by completion. Restore it only on that task.
            (Some(Call::RingEnter(enter)), result) => {
                enter.complete(result);
                return Outcome::Ready(Ok(0));
            }
            (Some(Call::Epoll(wait)), Err(e)) => {
                wait.mask.fail(e);
                return Outcome::Ready(Ok(0));
            }
            (Some(Call::Poll(wait)), Err(e)) => {
                wait.mask.fail(e);
                return Outcome::Ready(Ok(0));
            }
            (Some(Call::Unix(req)), Err(e)) => {
                if req.defer_error(e) {
                    return Outcome::Ready(Ok(0));
                }
                let result = req.query_error(e);
                waiting.take();
                return Outcome::Ready(result);
            }
            (Some(Call::Io(io)), Err(_)) if io.done != 0 => {
                let done = io.done;
                waiting.take();
                return Outcome::Ready(Ok(done as u64));
            }
            (Some(Call::Regular(io)), Err(e)) => Some(io.failure(e)),
            (Some(Call::Regular(io)), Ok(n)) if io.writing() => io.written(n).map(Ok),
            (_, Err(e)) => {
                let result = waiting.take().map_or(Err(e), |call| call.query_error(e));
                return Outcome::Ready(result);
            }
            _ => None,
        };
        if let Some(result) = done {
            let Some(Call::Regular(io)) = waiting.take() else {
                unreachable!()
            };
            return self.finish_file(&io, result);
        }
        // drive() replaces the placeholder before returning to user mode.
        Outcome::Ready(Ok(0))
    }

    // A later fault or quota error may have left a committed prefix.
    // Honor O_DSYNC/O_SYNC before reporting that prefix to the caller.
    fn finish_file(&mut self, io: &Transfer, result: ResultCode) -> Outcome {
        match self.commit_file(io, result) {
            Step::Write => {
                self.resume = Some(Resume::Return(result.unwrap()));
                Outcome::Submit
            }
            Step::Ready(result) => Outcome::Ready(result),
            _ => unreachable!(),
        }
    }
    pub(super) fn commit_file(&mut self, io: &Transfer, result: ResultCode) -> Step {
        let flags = io.open.flags.get();
        if let Ok(total) = result {
            if total != 0 {
                if io.writing() {
                    io.open.modified()
                } else {
                    io.open.accessed()
                }
            }
            if total != 0 && io.writing() && flags & 0x1000 != 0 && io.open.control.is_none() {
                let Object::Node(id) = io.open.object else {
                    unreachable!()
                };
                if self.root.ram(id).is_some() || io.open.random().is_some() {
                    return Step::Ready(result);
                }
                if let Err(e) = self.root.flush(id, flags & 0x100000 == 0) {
                    return Step::Ready(Err(e));
                }
                return Step::Write;
            }
        }
        Step::Ready(result)
    }
}

pub(super) enum Sink {
    Stream,
    Null,
    Random(Rc<Description>),
}

pub(super) enum Call {
    Registration(Box<uring::Registration>),
    RingSetup(Box<uring::Setup>),
    RingEnter(Box<uring::Enter>),
    Fifo(pipe::Opening),
    Lock(locks::Request),
    Exec(Box<launch::Pending>),
    Map(memory::Mapping),
    AddWatch(inotify::Add),
    PidSignal(Box<pidfd::Signal>),
    FdInfo(fdinfo::Read),
    Filesystem(statfs::Query),
    Handle(handle::Export),
    Keys(process::keys::Answer),
    Xattr(xattr::Reply),
    Page {
        source: memory::FileFrame,
        x0: u64,
        trap: Option<(u64, u64)>,
        ready: bool,
    },
    Open(Box<opening::Retry>),
    Path(u32, [u64; 6]),
    Regular(Transfer),
    Copy(copy::Copy),
    Sink(Send, Sink),
    Vectors {
        open: Rc<Description>,
        read: bool,
        at: u64,
        count: u64,
    },
    Io(Io),
    Unix(Box<unix::Request>),
    Epoll(event::Wait),
    Poll(Poll),
}
impl Call {
    fn query_error(&self, error: u32) -> ResultCode {
        match self {
            Call::Registration(reg) => reg.failure(error),
            Call::RingEnter(enter) => enter.failure(error),
            Call::Unix(req) => req.query_error(error),
            _ => Err(error),
        }
    }
}
pub(super) struct Io {
    pub(super) open: Rc<Description>,
    pub(super) source: Source,
    pub(super) counter_value: Option<[u8; 8]>,
    pub(super) done: usize,
    pub(super) read: bool,
}
impl Io {
    // A ring owns a single subscription set for all of its requests.
    // Individual endpoints only install waiters for blocking syscalls.
    pub(super) fn attempt(&mut self, files: &mut Files, waiter: Option<usize>) -> Progress {
        let root = &files.root;
        let open = self.open.clone();
        if let Some(pty) = open.pty() {
            return pty.progress(self, root, waiter);
        }
        if files.is_tty(&open) {
            return files.tty.as_mut().unwrap().progress(self, root, waiter);
        }
        match open.object {
            Object::Stream(_) => self.stream(root),
            Object::Node(_) if files.console(&open) => self.stream(root),
            Object::Watch(_) => self.watch(root, waiter),
            Object::Event(_) => self.counter(root, waiter),
            _ => {
                if let Some(page) = self.pipe_page(root) {
                    Progress::Page(page)
                } else {
                    self.pipe_progress(root, waiter).into()
                }
            }
        }
    }
    fn stream(&self, root: &Root) -> Progress {
        let channel = match self.open.object {
            Object::Stream(channel) => channel,
            // A noninteractive /dev/console shares the boot input/output queues.
            Object::Node(_) => u32::from(!self.read),
            _ => unreachable!(),
        };
        let Source::User(b) = &self.source else {
            unreachable!()
        };
        if memory::has_cold() {
            if let Some(page) = b.pending(root, memory::stream_capacity(self.read), self.read) {
                return Progress::Page(page);
            }
        }
        Progress::Ready(b.stream(channel))
    }
}
pub(super) enum Source {
    User(Buffers),
    File(Send),
}

pub(super) struct Send {
    input: Rc<Description>,
    id: usize,
    offset: u64,
    position: u64,
    count: usize,
}
impl Send {
    pub(super) fn new(files: &Files, a: [u64; 6]) -> Result<Self, u32> {
        let input = files.slot(a[1] as u32)?.open.clone();
        if input.flags.get() & (O_PATH | 1) != 0 {
            return Err(9);
        }
        let Object::Node(id) = input.object else {
            return Err(22);
        };
        if files.root.node(id).kind() != FILE {
            return Err(22);
        }
        let position = if a[2] == 0 {
            input.pos.borrow().value
        } else {
            let mut bytes = [0; 8];
            memory::read(a[2], &mut bytes)?;
            u64::from_le_bytes(bytes)
        };
        if position > i64::MAX as u64 {
            return Err(22);
        }
        Ok(Self {
            input,
            id,
            position,
            offset: a[2],
            count: (a[3] as usize).min(MAX),
        })
    }
    pub(super) fn progress(
        &self,
        root: &Root,
        write: impl FnOnce(&[u8]) -> ResultCode,
    ) -> ResultCode {
        let pos = self.position;
        if self.count == 0 {
            return Ok(0);
        }
        let bytes = root.range(self.id, pos as usize).ok_or(5u32)?;
        let n = bytes.len().min(self.count);
        if n == 0 {
            return Ok(0);
        }
        let count = write(&bytes[..n])?;
        if count != 0 {
            self.input.accessed()
        }
        if self.offset == 0 {
            self.input.pos.borrow_mut().value = pos + count
        } else {
            memory::store(self.offset, &(pos + count).to_le_bytes())?
        }
        Ok(count)
    }
}

pub enum Resumed {
    Ready,
    Parked,
    Exec(crate::exec::Start),
    Unmappable,
}

// Called after the task's address space has been restored. Losing a
// readiness race just parks the same continuation, with its cursor intact.
pub fn resume(frame: &mut crate::Frame) -> Resumed {
    let mut owner = FILES.0.borrow_mut();
    let files = owner.as_mut().unwrap();
    let Some(call) = files.waiting[schedule::slot()].take() else {
        return Resumed::Ready;
    };
    if let Call::Page {
        trap,
        source,
        ready,
        ..
    } = call
    {
        if let Some((va, esr)) = trap {
            memory::finish_fault(va, esr, &source, ready);
        } else if !ready {
            frame.pc += 4;
            frame.x[0] = (-14i64) as u64;
        }
        return Resumed::Ready;
    }
    let result = if let Call::Exec(pending) = call {
        match pending.advance(files) {
            Ok(Launch::Started(start)) => return Resumed::Exec(start),
            Ok(Launch::Parked) => return Resumed::Parked,
            Ok(Launch::Unmappable) => return Resumed::Unmappable,
            Err(e) => Outcome::Ready(Err(e)),
        }
    } else {
        files.drive(call)
    };
    match result {
        Outcome::Restart => {
            // No transferred bytes. Signal delivery saves the SVC
            // address and original arguments for SA_RESTART.
            frame.pc -= 4;
            Resumed::Ready
        }
        Outcome::Ready(r) => {
            frame.x[0] = r.unwrap_or_else(|e| 0u64.wrapping_sub(e.into()));
            Resumed::Ready
        }
        Outcome::Blocked => Resumed::Parked,
        _ => unreachable!(),
    }
}
