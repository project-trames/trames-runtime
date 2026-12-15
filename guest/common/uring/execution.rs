// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest ownership and scheduler adapter for ring requests. No descriptor
//! borrow or ring guard is live during poll, page supply or task handoff.
use super::{registration::State, *};
use crate::{schedule, time};
use alloc::{
    collections::{BTreeMap, VecDeque},
    vec::Vec,
};
use core::{
    ops::{Deref, DerefMut},
    time::Duration,
};
use trames_kernel::files::{
    uring::{
        enter::Decision,
        execution::{Execution, Pass, Step},
        request::{Clock, Operation, Request, TimerInput},
        resources::{Failure, Import},
        Submission, UringRunning,
    },
    Errno,
};

struct Counter;
impl Clock for Counter {
    type Instant = Duration;
    fn now(&self) -> Duration {
        time::monotonic()
    }
    fn after(&self, base: Duration, delay: Duration) -> Option<Duration> {
        base.checked_add(delay)
    }
    fn realtime(&self, _: Duration) -> Result<Duration, Errno> {
        Ok(time::sample(0).0)
    }
}

type Open = Rc<Description>;
struct Issued {
    meta: Request<Duration>,
    file: Option<Open>,
    timer: TimerInput,
    direct: Option<Box<direct::Operation>>,
    deferred: bool,
    socket: Option<Box<socket::Control>>,
    path: Option<Box<paths::Path>>,
    bytes: Option<Box<bytes::Bytes>>,
    control_reply: Option<ResultCode>,
}
impl Deref for Issued {
    type Target = Request<Duration>;
    fn deref(&self) -> &Self::Target {
        &self.meta
    }
}
impl DerefMut for Issued {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.meta
    }
}
impl Operation for Issued {
    type Instant = Duration;
    fn key(&self) -> Option<usize> {
        self.file.as_ref().map(|f| Rc::as_ptr(f) as usize)
    }
    fn has_selection(&self) -> bool {
        self.bytes.as_deref().is_some_and(bytes::Bytes::selected)
    }
}
impl Issued {
    fn release(&mut self, ring: &Ring) {
        if let Some(io) = &mut self.bytes {
            if io.selected() {
                io.release(&mut ring.state.borrow_mut(), &self.meta.sqe, None);
            }
        }
    }
    fn capture(item: Submission, files: &Files, state: &State) -> Self {
        let task = schedule::slot() as u32;
        let mut this = Self {
            meta: Request::new(
                item.sqe,
                item.sequence,
                memory::space_identity(),
                task,
                item.dependency,
                |at, len| vectors::range(at, len as u64).is_ok(),
            ),
            file: None,
            timer: TimerInput::default(),
            direct: None,
            deferred: false,
            socket: None,
            path: None,
            bytes: None,
            control_reply: None,
        };
        if this.error.is_some() {
            return this;
        }
        let sqe = &this.meta.sqe;
        // The user entry remains closed until all file and socket issuers
        // have been attached. Only accept operations with an issuer.
        if !sqe.byte_io()
            && !sqe.socket_op()
            && !sqe.path_op()
            && !sqe.descriptor_op()
            && sqe.file_control().is_none()
            && !matches!(sqe.opcode(), 0 | 6 | 7 | 11 | 12 | 14 | 15 | 31 | 32)
        {
            this.error = Some(Errno(95));
            return this;
        }
        let fixed = sqe.flags() & 1 != 0;
        if sqe.defer_fixed(item.defer_file) {
            this.deferred = true;
        } else if sqe.takes_file() {
            let fd = sqe.fd() as u32;
            this.file = if fixed || sqe.opcode() == 14 && sqe.op_flags() & 8 != 0 {
                state
                    .files
                    .as_ref()
                    .and_then(|t| t.get(fd as usize))
                    .cloned()
            } else {
                files
                    .slot(fd)
                    .ok()
                    .map(|s| s.open.clone())
                    .filter(|f| !f.flags.path_only())
            };
            if this.file.is_none() {
                this.error = Some(Errno(9));
            } else if this
                .file
                .as_ref()
                .is_some_and(|f| matches!(f.object, Object::Ring(_)))
            {
                // A strong edge to another ring needs cycle tracking.
                this.error = Some(Errno(95));
            }
        } else if fixed {
            this.error = Some(Errno(22));
        }
        if this.error.is_none() && this.meta.sqe.path_op() {
            this.path = Some(Box::new(paths::Path::new(files, &this.meta.sqe)));
        }
        if this.error.is_none()
            && this.meta.sqe.socket_op()
            && !matches!(this.meta.sqe.opcode(), 26 | 27)
        {
            this.socket = Some(Box::new(socket::Control::new(files)));
        }
        if this.error.is_none()
            && (this.meta.sqe.byte_io() || matches!(this.meta.sqe.opcode(), 26 | 27))
        {
            match bytes::Bytes::new(&this.meta.sqe, state) {
                Ok(io) => this.bytes = Some(Box::new(io)),
                Err(e) => this.error = Some(e),
            }
        }
        if this.error.is_none() {
            this.import(files);
        }
        this
    }
    fn import(&mut self, files: &Files) -> Option<memory::FileFrame> {
        let mut page = None;
        let mut copy = |at, b: &mut [u8]| -> Import<()> {
            page = vectors::pending_range(&files.root, at, b.len(), false);
            if page.is_some() {
                return Err(Failure::Retry);
            }
            memory::read(at, b).map_err(|e| Errno(e).into())
        };
        let result = if let Some(path) = &mut self.path {
            path.import(&self.meta.sqe, &mut copy)
        } else if let Some(socket) = &mut self.socket {
            socket.import(&self.meta.sqe, &mut copy)
        } else if let Some(io) = &mut self.bytes {
            io.import(&self.meta.sqe, &mut copy)
                .map(|n| self.meta.requested = n)
        } else {
            self.meta
                .import_timer(&Counter, |now| now, |at| self.timer.read(at, &mut copy))
        };
        self.import_pending = matches!(result, Err(Failure::Retry));
        if let Err(Failure::Error(e)) = result {
            self.error = Some(e);
        }
        page
    }
}
#[derive(Default)]
pub(super) struct Requests {
    pending: VecDeque<Issued>,
    running: BTreeMap<u64, UringRunning>,
}
impl State {
    fn driver(&mut self) -> Execution<'_, Issued, Open, memory::DescriptorPages> {
        Execution {
            queue: &mut self.queue,
            pending: &mut self.requests.pending,
            running: &mut self.requests.running,
            provided: &mut self.provided,
            eventfd: &mut self.eventfd,
        }
    }
}

// The outer file owner keeps submitted work live even after the last
// numerical descriptor is closed. There is no ring -> self strong edge.
pub(in crate::files) type Work = BTreeMap<usize, Open>;
impl Ring {
    fn submit(&self, files: &Files, count: u32) -> Result<u32, Errno> {
        let mut state = self.state.borrow_mut();
        let mut batch = state.queue.batch(self.pages.layout, &self.pages, count);
        let mut prepared = Vec::new();
        let State {
            queue, requests, ..
        } = &mut *state;
        batch.reserve(queue, &mut requests.pending, &mut prepared)?;
        while let Some(item) = batch.take() {
            let cancelled = item.cancelled;
            let mut r = Issued::capture(item, files, &state);
            batch.prepared(&mut prepared, &mut r, cancelled);
            prepared.push(r);
        }
        for mut r in prepared {
            if r.error.is_none() && (r.file.is_some() || r.deferred) {
                let buffers = if matches!(r.sqe.opcode(), 4 | 5) {
                    state.buffers.as_ref()
                } else {
                    None
                };
                r.meta.retain_tags(
                    if r.deferred {
                        None
                    } else {
                        state.files.as_ref()
                    },
                    buffers,
                );
            }
            state.driver().insert(r);
        }
        let (submitted, freed) = batch.commit(&mut state.queue);
        drop(state);
        if freed {
            self.notify.wake();
        }
        Ok(submitted)
    }

    fn progress(
        &self,
        files: &mut Files,
        active: &mut Option<Issued>,
    ) -> Option<(u64, transfer::Step)> {
        let mut pass = Pass::new(
            &self.state.borrow().queue,
            memory::space_identity(),
            schedule::slot() as u32,
        );
        let mut retired = Vec::new();
        let pages = &self.pages;
        loop {
            let step = if let Some(r) = active.take() {
                Step::Issue(r)
            } else {
                self.state.borrow_mut().driver().next(
                    &mut pass,
                    pages.layout,
                    pages,
                    &Counter,
                    &mut retired,
                )
            };
            for mut request in retired.drain(..) {
                request.release(self);
            }
            let mut r = match step {
                Step::Idle => return None,
                Step::Posted(mut request) => {
                    if let Some(request) = &mut request {
                        request.release(self);
                    }
                    continue;
                }
                Step::Issue(r) => r,
            };
            if r.import_pending {
                let page = r.import(files);
                let mut state = self.state.borrow_mut();
                let id = r.sequence;
                state.requests.running.remove(&id);
                state.requests.pending.push_front(r);
                if let Some(page) = page {
                    return Some((id, transfer::Step::Page(page)));
                }
                continue;
            }
            if r.deferred {
                // Earlier links can create or replace the fixed source.
                // Refresh the running key before exposing any wait.
                let mut state = self.state.borrow_mut();
                let index = r.sqe.fd() as usize;
                r.file = state
                    .files
                    .as_ref()
                    .and_then(|table| table.acquire(index, &mut r.meta.file_tag))
                    .cloned();
                if r.file.is_none() {
                    r.error = Some(Errno(9));
                }
                r.deferred = false;
                state.requests.running.remove(&r.sequence);
                state.requests.pending.push_front(r);
                continue;
            }
            let (result, flags) = if let Some(socket) = &mut r.socket {
                let step = socket.issue(
                    files,
                    self,
                    r.file.as_ref().unwrap(),
                    &r.meta.sqe,
                    r.control_reply.take(),
                );
                let transfer::Step::Ready(value) = step else {
                    let id = r.sequence;
                    *active = Some(r);
                    return Some((id, step));
                };
                if value == Err(11) && !matches!(r.sqe.opcode(), 13 | 16) {
                    r.error = Some(Errno(11));
                }
                (value.map(|n| (n as i32, true)).map_err(Errno), 0)
            } else if r.sqe.descriptor_op() || r.path.is_some() {
                let step = if let Some(path) = &mut r.path {
                    path.issue(files, self, &r.meta.sqe, r.control_reply.take())
                } else {
                    direct::issue(
                        self,
                        files,
                        &r.meta.sqe,
                        r.file.as_ref(),
                        &mut r.direct,
                        r.control_reply.take(),
                    )
                };
                let transfer::Step::Ready(value) = step else {
                    let id = r.sequence;
                    *active = Some(r);
                    return Some((id, step));
                };
                if value == Err(11) && r.path.as_deref().and_then(paths::Path::fifo).is_none() {
                    r.error = Some(Errno(11));
                }
                (value.map(|n| (n as i32, true)).map_err(Errno), 0)
            } else if let Some(control) = r.sqe.file_control() {
                let open = r.file.as_ref().unwrap();
                let result = if let Some(reply) = r.control_reply.take() {
                    reply
                } else {
                    match files.control_step(open, control) {
                        transfer::Step::Ready(value) => value,
                        step => {
                            let id = r.sequence;
                            *active = Some(r);
                            return Some((id, step));
                        }
                    }
                };
                // A provider error, including EAGAIN, is terminal. Reissuing
                // a completed truncate could destroy a later writer's data.
                if result == Err(11) {
                    r.error = Some(Errno(11));
                }
                (result.map(|_| (0, true)).map_err(Errno), 0)
            } else if let Some(io) = &mut r.bytes {
                let open = r.file.as_ref().unwrap();
                let meta = &mut r.meta;
                let step = io.drive(
                    files,
                    self,
                    open,
                    &meta.sqe,
                    meta.owner,
                    &mut meta.requested,
                );
                let transfer::Step::Ready(value) = step else {
                    let id = r.sequence;
                    *active = Some(r);
                    return Some((id, step));
                };
                let result = value.map(|n| n as i32).map_err(Errno);
                if result == Err(Errno(11)) && meta.sqe.byte_io() && io.nonblocking(open) {
                    meta.error = Some(Errno(11));
                }
                let flags = io.release(&mut self.state.borrow_mut(), &meta.sqe, Some(result));
                (
                    result.map(|n| (n, meta.sqe.successful(Ok(n), meta.requested))),
                    flags,
                )
            } else {
                let open = r.file.as_ref().unwrap();
                let (events, epoch) =
                    event::Sources::default().events(files, open, r.events(), memory::eof());
                (r.observe_poll(events, epoch).map(|n| (n, true)), 0)
            };
            r.started = true;
            let (_, finished) = self.state.borrow_mut().driver().resume(
                &mut pass,
                (pages.layout, pages),
                &Counter,
                r,
                Some(result),
                flags,
            );
            drop(finished);
        }
    }
}

pub(in crate::files) struct Enter {
    open: Open,
    submitted: u32,
    events: input::Events,
    sources: event::Sources,
    subscribed: bool,
    fault: Option<u64>,
    // Issued storage I/O remains in running until the issuer consumes the
    // reply. Cancellation must never discard an already published write.
    active: Option<Issued>,
    pub(in crate::files) storage: Option<transfer::Step>,
}
impl Files {
    #[cfg_attr(not(ring_probe), allow(dead_code))]
    pub(in crate::files) fn ring_enter(&mut self, args: [u64; 6]) -> Result<wait::Call, u32> {
        let args = trames_kernel::files::uring::enter::normalize(args).map_err(|e| e.0)?;
        let open = self.ring_target(args, false).map_err(|e| e.0)?;
        let Object::Ring(ring) = &open.object else {
            unreachable!()
        };
        let submitted = ring.submit(self, args[1] as u32).map_err(|e| e.0)?;
        if submitted != 0 {
            self.ring_work
                .entry(Rc::as_ptr(&open) as usize)
                .or_insert_with(|| open.clone());
        }
        let events = input::Events::new(args, submitted, ring.pages.layout.cq_entries());
        Ok(wait::Call::RingEnter(Box::new(Enter {
            open,
            submitted,
            events,
            sources: Default::default(),
            subscribed: false,
            fault: None,
            active: None,
            storage: None,
        })))
    }
    pub(super) fn cancel_ring_work(&mut self, slot: usize) {
        if matches!(self.waiting[slot], Some(wait::Call::RingEnter(_))) {
            let Some(wait::Call::RingEnter(mut enter)) = self.waiting[slot].take() else {
                unreachable!()
            };
            enter.clear(self, slot);
            if let (Some(mut r), Object::Ring(ring)) = (enter.active.take(), &enter.open.object) {
                if let Some(socket) = r.socket.as_mut() {
                    socket.cancel(self, slot);
                }
                if let Some(path) = r.path.as_mut() {
                    path.cancel(self, slot);
                }
                if let Some(op) = r.direct.as_mut() {
                    op.cancel(ring, self, slot);
                }
                let mut state = ring.state.borrow_mut();
                if let Some(io) = r.bytes.as_mut() {
                    io.release(&mut state, &r.meta.sqe, None);
                }
                state.requests.running.remove(&r.sequence);
                state.requests.pending.push_front(r);
            }
        }
        self.ring_work.retain(|_, open| {
            let Object::Ring(ring) = &open.object else {
                unreachable!()
            };
            let mut retired = Vec::new();
            let mut state = ring.state.borrow_mut();
            if let Some(owner) = state
                .requests
                .pending
                .iter()
                .find(|r| r.task == slot as u32)
                .map(|r| r.owner)
            {
                state.driver().cancel_task(owner, slot as u32, &mut retired);
            }
            let live = !state.queue.active.is_empty();
            drop(state);
            if !retired.is_empty() {
                for mut request in retired {
                    request.release(ring);
                }
                let _ = ring.publish();
            }
            live
        });
    }
}
impl Enter {
    pub(in crate::files) fn take_binding(&mut self) -> Option<unix::Binding> {
        self.active.as_mut()?.socket.as_mut()?.binding.take()
    }
    pub(in crate::files) fn opening(&self) -> bool {
        self.active.as_ref().is_some_and(|r| r.path.is_some())
    }
    pub(in crate::files) fn opening_resize(&mut self) {
        self.active
            .as_mut()
            .unwrap()
            .path
            .as_mut()
            .unwrap()
            .truncated = true;
    }
    pub(in crate::files) fn shares(&self, open: &Open) -> bool {
        self.active
            .as_ref()
            .and_then(|r| r.bytes.as_deref())
            .is_some_and(|io| io.shares(open))
    }
    fn clear(&mut self, files: &Files, slot: usize) {
        if core::mem::take(&mut self.subscribed) {
            self.sources.clear(files, slot);
        }
    }
    // A storage completion may run on a different task. Latch the
    // error on this accepted SQE, then let its issuer post it and drive
    // dependent requests with the original address space active.
    pub(in crate::files) fn complete(&mut self, result: Result<usize, u32>) {
        if let Some(r) = &mut self.active {
            if let Some(io) = r.bytes.as_mut() {
                io.complete(result);
            } else {
                r.control_reply = Some(result.map(|_| 0));
            }
            return;
        }
        if result.is_ok() {
            return;
        }
        if let (Some(id), Object::Ring(ring)) = (self.fault.take(), &self.open.object) {
            let mut state = ring.state.borrow_mut();
            if let Some(r) = state.requests.pending.iter_mut().find(|r| r.sequence == id) {
                r.error = Some(Errno(14));
                r.import_pending = false;
            }
        } else {
            self.events.fail();
        }
    }
    pub(in crate::files) fn failure(&self, e: u32) -> ResultCode {
        if self.submitted != 0 {
            Ok(self.submitted.into())
        } else {
            Err(e)
        }
    }
    pub(in crate::files) fn run(&mut self, files: &mut Files) -> wait::Progress {
        match self.advance(files) {
            wait::Progress::Ready(result) => wait::Progress::Ready(self.events.finish(result)),
            progress => progress,
        }
    }
    fn advance(&mut self, files: &mut Files) -> wait::Progress {
        use wait::Progress;
        let slot = schedule::slot();
        self.clear(files, slot);
        self.fault = None;
        let Object::Ring(ring) = &self.open.object else {
            unreachable!()
        };
        let fault = ring.progress(files, &mut self.active);
        if ring.state.borrow().queue.active.is_empty() {
            files.ring_work.remove(&(Rc::as_ptr(&self.open) as usize));
        }
        let published = ring.publish();
        if let Some((id, step)) = fault {
            self.fault = Some(id);
            if let transfer::Step::Page(page) = step {
                return Progress::Page(page);
            }
            self.storage = Some(step);
            return Progress::Wait;
        }
        if let Err(e) = published {
            return Progress::Ready(self.failure(e.0));
        }
        let state = ring.state.borrow();
        let count = ring.pages.layout.ready(&ring.pages, state.queue.tail);
        let (now, tick) = time::sample(1);
        let decision = match self
            .events
            .poll(files, count, state.queue.timeout_completions, now)
        {
            Ok(decision) => decision,
            Err(page) => return Progress::Page(page),
        };
        let mut deadline = match decision {
            Decision::Ready(Ok(())) => return Progress::Ready(Ok(self.submitted.into())),
            Decision::Ready(Err(e)) => return Progress::Ready(self.failure(e.0)),
            Decision::Pending(d) => d,
        };
        self.sources.track(&ring.notify);
        for r in &state.requests.pending {
            if r.owner != memory::space_identity()
                || r.task != slot as u32
                || !r.started
                || !state.queue.eligible(r.entry())
            {
                continue;
            }
            if let Some(at) = r.deadline {
                deadline = Some(deadline.map_or(at, |old| old.min(at)));
            }
            if let Some(other) = r.bytes.as_deref().and_then(bytes::Bytes::other) {
                self.sources.track(other);
            }
            if let Some(other) = r.socket.as_ref().and_then(|s| s.other.as_ref()) {
                self.sources.track(other);
            }
            if let Some(open) = r
                .file
                .as_deref()
                .or_else(|| r.path.as_deref().and_then(paths::Path::fifo))
            {
                self.sources.events(files, open, r.events(), memory::eof());
            }
        }
        drop(state);
        if self.sources.exhausted {
            return Progress::Ready(self.failure(12));
        }
        self.sources.subscribe(
            files,
            slot,
            deadline.map(|d| time::after(tick, d.saturating_sub(now))),
        );
        self.subscribed = true;
        Progress::Wait
    }
}
