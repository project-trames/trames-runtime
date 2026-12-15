// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest-only endpoint lifetime, wait registration and user copies.
//! Byte queue, capacity, readiness and peer counts use the common pipe.
use super::{
    vectors::Buffers,
    wait::{Io, Source},
    *,
};
use crate::schedule;
use crate::schedule::TaskSet;
use trames_kernel::files::{
    pipe::{quota::Privileges, validate_flags, watch, PipeData, PAGE_BYTES},
    status::{O_ASYNC, O_DIRECT, O_NONBLOCK},
};

#[derive(Default)]
pub(super) struct Pipe {
    pub(super) attributes: metadata::Local,
    data: PipeData,
    readers: TaskSet,
    writers: TaskSet,
    poll: TaskSet,
    opening: TaskSet,
}
impl Pipe {
    pub fn subscribe(&mut self, waiter: usize) {
        self.poll.insert(waiter)
    }
    pub fn unsubscribe(&mut self, waiter: usize) {
        self.poll.remove(waiter)
    }
    fn wake(&self, readers: bool) {
        let side = if readers {
            &self.readers
        } else {
            &self.writers
        };
        schedule::wake_files(self.poll.iter().chain(side.iter()));
    }
}

pub(crate) struct KeySink(alloc::rc::Weak<RefCell<Pipe>>);
impl watch::Sink for KeySink {
    fn access<T>(&self, call: impl FnOnce(&mut PipeData) -> T) -> Option<T> {
        let pipe = self.0.upgrade()?;
        let mut pipe = pipe.borrow_mut();
        if !pipe.data.notification() {
            return None;
        }
        let before = pipe.data.io_epoch[0];
        let result = call(&mut pipe.data);
        if pipe.data.io_epoch[0] != before {
            pipe.wake(true);
        }
        Some(result)
    }
}

pub(super) struct End {
    pub pipe: Rc<RefCell<Pipe>>,
    reader: bool,
    writer: bool,
    epoch: u64,
    inode: u64,
}
impl End {
    fn slot(pipe: Rc<RefCell<Pipe>>, inode: u64, flags: u32) -> Slot {
        let admission = pipe.borrow_mut().data.open(flags, false).unwrap();
        Slot::new(
            Object::Pipe(Self {
                pipe,
                reader: admission.read,
                writer: admission.write,
                epoch: admission.initial_write_epoch,
                inode,
            }),
            flags,
        )
    }
    pub fn epochs(&self) -> [u64; 2] {
        self.pipe.borrow().data.io_epoch
    }
    pub fn events(&self, requested: u16) -> u16 {
        self.pipe
            .borrow()
            .data
            .poll(self.reader, self.writer, self.epoch, requested)
    }
    pub fn notification(&self) -> bool {
        self.pipe.borrow().data.notification()
    }
    pub fn key_sink(&self) -> KeySink {
        KeySink(Rc::downgrade(&self.pipe))
    }
    pub fn ioctl(&self, cmd: u32, at: u64) -> ResultCode {
        match cmd {
            0x541b => {
                let n = self.pipe.borrow().data.available() as u32;
                memory::store(at, &n.to_le_bytes())?;
                Ok(0)
            }
            watch::SET_SIZE => {
                let caps = Privileges::from_caps(process::has_cap);
                self.pipe
                    .borrow_mut()
                    .data
                    .set_watch_size(at as u32, caps)
                    .map_err(|e| e.0)?;
                Ok(0)
            }
            watch::SET_FILTER => {
                if !self.notification() {
                    return Err(19);
                }
                let filters = watch::Filters::import(at, |p, buf| {
                    memory::read(p, buf).map_err(trames_kernel::files::Errno)
                })
                .map_err(|e| e.0)?;
                self.pipe
                    .borrow_mut()
                    .data
                    .set_watch_filter(filters)
                    .map_err(|e| e.0)?;
                Ok(0)
            }
            _ => Err(25),
        }
    }
    pub fn stat(&self) -> [u8; 128] {
        let mut bytes = [0; 128];
        bytes[..8].copy_from_slice(&6u64.to_le_bytes());
        bytes[8..16].copy_from_slice(&self.inode.to_le_bytes());
        self.pipe.borrow().attributes.fill(&mut bytes);
        bytes[20..24].copy_from_slice(&1u32.to_le_bytes());
        bytes[56..60].copy_from_slice(&4096u32.to_le_bytes());
        bytes
    }
}
impl Drop for End {
    fn drop(&mut self) {
        // Only the final reference to this open description closes an
        // endpoint. A blocked syscall holds its own reference.
        let mut pipe = self.pipe.borrow_mut();
        pipe.data.close(self.reader, self.writer);
        if self.reader {
            pipe.wake(false);
        }
        if self.writer {
            pipe.wake(true);
        }
    }
}

impl Description {
    pub(super) fn pipe_end(&self) -> Option<&End> {
        match &self.object {
            Object::Pipe(end) => Some(end),
            _ => self.fifo(),
        }
    }
}

pub(super) fn control(open: &Description, cmd: u32, arg: u32) -> ResultCode {
    match cmd {
        4 => {
            if arg & O_ASYNC != 0 || arg & O_DIRECT != 0 && open.pipe_end().is_none() {
                return Err(22);
            }
            open.flags.replace(arg);
            Ok(0)
        }
        1031 | 1032 => {
            let mut pipe = open.pipe_end().unwrap().pipe.borrow_mut();
            if cmd == 1031 {
                pipe.data
                    .resize(arg.into(), Privileges::from_caps(process::has_cap))
                    .map_err(|e| e.0)?;
                pipe.wake(false);
            }
            Ok(pipe.data.capacity() as u64)
        }
        _ => unreachable!(),
    }
}

// Names and open files keep their filesystem identity. The byte queue
// lives only while a reader, writer or opening syscall holds a reference.
pub(super) type Fifos = alloc::collections::BTreeMap<(u64, u64), alloc::rc::Weak<RefCell<Pipe>>>;

pub(super) enum Opened {
    Fd(u32),
    Wait(Opening),
}
pub(super) struct Opening {
    pending: Option<(Reservation<1>, Slot)>,
    epoch: u64,
}
impl Opening {
    pub(super) fn progress(&mut self, files: &mut Files, waiter: usize) -> wait::Progress {
        let (_, slot) = self.pending.as_ref().unwrap();
        let end = slot.open.fifo().unwrap();
        let mut pipe = end.pipe.borrow_mut();
        pipe.opening.remove(waiter);
        let ready = pipe.data.open_ready(end.reader, self.epoch);
        if !ready && !process::interruptible() {
            pipe.opening.insert(waiter);
            return wait::Progress::Wait;
        }
        drop(pipe);
        let (ticket, mut slot) = self.pending.take().unwrap();
        if !ready || slot.open.flags.get() & O_DIRECT != 0 {
            files.table.cancel(ticket);
            return wait::Progress::Ready(Err(if ready { 22 } else { 4 }));
        }
        let [n] = ticket.numbers();
        files.hub.open(&files.root, &mut slot);
        files.table.publish(ticket, [slot]);
        wait::Progress::Ready(Ok(n.into()))
    }
}

impl Files {
    pub(super) fn open_fifo(&mut self, id: usize, flags: u32) -> Result<Opened, u32> {
        let key = (self.device(id), self.root.number(id));
        // Poll registrations can outlive the last open file. In that
        // case a fresh group must not inherit its capacity or epochs.
        let active = self.fifos.get(&key).and_then(|p| p.upgrade()).filter(|p| {
            let state = p.borrow();
            state.data.readers != 0 || state.data.writers != 0
        });
        let pipe = if let Some(pipe) = active {
            pipe
        } else {
            self.fifos.retain(|_, p| p.strong_count() != 0);
            let p = Rc::new(RefCell::new(Pipe::default()));
            self.fifos.insert(key, Rc::downgrade(&p));
            p
        };
        let ticket = self.table.reserve::<1>(process::nofile())?;
        let admission = {
            let mut p = pipe.borrow_mut();
            let user = self.pipe_users.get(process::ids()[0]);
            let a = match p
                .data
                .open_fifo(flags, user, Privileges::from_caps(process::has_cap))
            {
                Ok(a) => a,
                Err(e) => {
                    self.table.cancel(ticket);
                    return Err(e.0);
                }
            };
            // Wake after incrementing epochs. A short-lived peer still
            // completes an opener even if it closes before rescheduling.
            schedule::wake_files(p.opening.iter().chain(p.poll.iter()));
            a
        };
        let mut slot = self.node_slot(id, flags, None);
        let open = Rc::get_mut(&mut slot.open).unwrap();
        open._writer = None;
        open.endpoint = Some(alloc::boxed::Box::new(Endpoint::Fifo(End {
            pipe,
            reader: admission.read,
            writer: admission.write,
            epoch: admission.initial_write_epoch,
            inode: key.1,
        })));
        if let Some(epoch) = admission.waiting {
            return Ok(Opened::Wait(Opening {
                pending: Some((ticket, slot)),
                epoch,
            }));
        }
        if flags & O_DIRECT != 0 {
            self.table.cancel(ticket);
            return Err(22);
        }
        let [n] = ticket.numbers();
        self.hub.open(&self.root, &mut slot);
        self.table.publish(ticket, [slot]);
        Ok(Opened::Fd(n))
    }

    pub(super) fn make_pipe(&mut self, flags: u32) -> Result<[Slot; 2], u32> {
        validate_flags(flags).map_err(|e| e.0)?;
        crate::files::sysctl::admit(2)?;
        let user = self.pipe_users.get(process::ids()[0]);
        let mut data =
            PipeData::charged(user, Privileges::from_caps(process::has_cap)).map_err(|e| e.0)?;
        if flags & watch::FLAG != 0 {
            data.enable_notifications();
        }
        let flags = flags & !watch::FLAG;
        let pipe = Pipe {
            data,
            attributes: metadata::Local::new(0o10600),
            ..Pipe::default()
        };
        let pipe = Rc::new(RefCell::new(pipe));
        let id = self.next_pipe;
        self.next_pipe += 1;
        Ok([
            End::slot(pipe.clone(), id, flags & !O_DIRECT),
            End::slot(pipe, id, flags | 1),
        ])
    }
    pub(super) fn prepare_pipe(&mut self, flags: u32) -> Result<Pair, u32> {
        let ends = self.make_pipe(flags)?;
        let ticket = self.table.reserve::<2>(process::nofile())?;
        Ok(Pair { ends, ticket })
    }
    pub(super) fn pipe(&mut self, at: u64, flags: u32) -> ResultCode {
        self.prepare_pipe(flags)?.publish(self, at)
    }
}

/// The issuing table owns the reservation. The ends remain private until
/// both numbers have been copied out. A parked issuer may be torn down
/// while another task's descriptor table is selected.
pub(super) struct Pair {
    ends: [Slot; 2],
    ticket: Reservation<2>,
}
impl Pair {
    pub(super) fn cancel(self, files: &mut Files, task: usize) {
        files.table.issuing(task).cancel(self.ticket);
    }
    pub(super) fn publish(self, files: &mut Files, at: u64) -> ResultCode {
        let [r, w] = self.ticket.numbers();
        let pair = u64::from(r) | (u64::from(w) << 32);
        if let Err(e) = memory::store(at, &pair.to_le_bytes()) {
            files.table.cancel(self.ticket);
            return Err(e);
        }
        files.table.publish(self.ticket, self.ends);
        Ok(0)
    }
}

impl Io {
    pub(super) fn pipe_page(&self, root: &Root) -> Option<memory::FileFrame> {
        let Source::User(buffers) = &self.source else {
            return None;
        };
        let end = self.open.pipe_end().unwrap();
        let count = {
            let pipe = end.pipe.borrow();
            if self.read {
                pipe.data.read_limit(buffers.remaining)
            } else {
                pipe.data.write_count(buffers.remaining).ok()?
            }
        };
        buffers.pending(root, count, self.read)
    }
    pub(super) fn pipe_progress(
        &mut self,
        root: &Root,
        waiter: Option<usize>,
    ) -> Option<ResultCode> {
        let end = self.open.pipe_end().unwrap();
        let mut pipe = end.pipe.borrow_mut();
        let data = &mut pipe.data;
        let before = data.buffered();
        let mut result = match &mut self.source {
            Source::File(send) => send.progress(root, |bytes| {
                let mut reserved = data.reserve_write(bytes.len()).map_err(|e| e.0)?;
                let count = reserved;
                let result = data.commit_transfer(&mut reserved, &bytes[..count], None);
                if reserved != 0 {
                    data.release_write(reserved);
                }
                result.map(|n| n as u64).map_err(|e| e.0)
            }),
            Source::User(buffers) => transfer(
                data,
                buffers,
                !self.read,
                self.open.flags.get() & O_DIRECT != 0,
                &mut self.done,
            ),
        };
        if before != data.buffered() {
            pipe.wake(!self.read)
        }
        let waiting = if self.read {
            &mut pipe.readers
        } else {
            &mut pipe.writers
        };
        if let Some(waiter) = waiter {
            waiting.remove(waiter);
        }
        if let Some(waiter) =
            waiter.filter(|_| result == Err(11) && self.open.flags.get() & O_NONBLOCK == 0)
        {
            if !process::interruptible() {
                waiting.insert(waiter);
                return None;
            }
            result = Err(4);
        }
        drop(pipe);
        if result == Err(32) {
            process::broken_pipe()
        }
        if self.open.fifo().is_some() && (self.done != 0 || matches!(result, Ok(n) if n>0)) {
            if self.read {
                self.open.accessed()
            } else {
                self.open.modified()
            }
        }
        Some(if self.done != 0 {
            Ok(self.done as u64)
        } else {
            result
        })
    }
}

#[inline(never)]
fn transfer(
    data: &mut PipeData,
    buffers: &mut Buffers,
    write: bool,
    packet: bool,
    done: &mut usize,
) -> ResultCode {
    if write && data.notification() {
        return Err(18);
    }
    let mut scratch = [0; PAGE_BYTES];
    while buffers.remaining > 0 {
        if write {
            let n = data.write_chunk(buffers.remaining).map_err(|e| e.0)?;
            buffers.copy(true, &mut scratch[..n])?;
            data.write_mode(&scratch[..n], packet).map_err(|e| e.0)?;
            *done += n;
        } else {
            if !data.readable() {
                if *done == 0 && !data.eof() {
                    return Err(11);
                }
                break;
            }
            if *done != 0 && data.available() == 0 {
                break;
            }
            let (len, packet) = data.front().unwrap();
            if data.notification() && buffers.remaining < len {
                return Err(105);
            }
            let n = data.peek(&mut scratch[..buffers.remaining.min(len)]);
            buffers.copy(false, &mut scratch[..n])?;
            data.consume_read(n);
            *done += n;
            if packet {
                break;
            }
        }
    }
    Ok(*done as u64)
}
