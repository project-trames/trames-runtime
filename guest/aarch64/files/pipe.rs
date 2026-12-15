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
    pipe::{PipeData, PAGE_BYTES, PIPE_CAPACITY},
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
    pub fn ioctl(&self, cmd: u32, at: u64) -> ResultCode {
        match cmd {
            0x541b => {
                let n = self.pipe.borrow().data.buffered() as u32;
                memory::store(at, &n.to_le_bytes())?;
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
            if arg & (O_DIRECT | O_ASYNC) != 0 {
                return Err(22);
            }
            open.flags.replace(arg);
            Ok(0)
        }
        1031 | 1032 => {
            let mut pipe = open.pipe_end().unwrap().pipe.borrow_mut();
            if cmd == 1031 {
                if arg > i32::MAX as u32 {
                    return Err(22);
                }
                if arg as usize > PIPE_CAPACITY {
                    return Err(1);
                }
                pipe.data.resize(arg.into(), || false).map_err(|e| e.0)?;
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
        if !ready {
            files.table.cancel(ticket);
            return wait::Progress::Ready(Err(4));
        }
        let [n] = ticket.numbers();
        files.hub.open(&files.root, &mut slot);
        files.table.publish(ticket, [slot]);
        wait::Progress::Ready(Ok(n.into()))
    }
}

impl Files {
    pub(super) fn open_fifo(&mut self, id: usize, flags: u32) -> Result<Opened, u32> {
        if flags & O_DIRECT != 0 {
            return Err(22);
        }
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
            let mut p = Pipe::default();
            p.data.provision().map_err(|e| e.0)?;
            let p = Rc::new(RefCell::new(p));
            self.fifos.insert(key, Rc::downgrade(&p));
            p
        };
        let ticket = self.table.reserve::<1>(process::nofile())?;
        let admission = {
            let mut p = pipe.borrow_mut();
            let a = match p.data.open(flags, true) {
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
        let [n] = ticket.numbers();
        self.hub.open(&self.root, &mut slot);
        self.table.publish(ticket, [slot]);
        Ok(Opened::Fd(n))
    }

    pub(super) fn pipe(&mut self, at: u64, flags: u32) -> ResultCode {
        if flags & !(O_NONBLOCK | O_CLOEXEC) != 0 {
            return Err(22);
        }
        crate::files::sysctl::admit(2)?;
        let ticket = self.table.reserve::<2>(process::nofile())?;
        let mut pipe = Pipe {
            attributes: metadata::Local::new(0o10600),
            ..Pipe::default()
        };
        let [r, w] = ticket.numbers();
        let pair = (r as u64) | ((w as u64) << 32);
        let result = pipe
            .data
            .provision()
            .map_err(|e| e.0)
            .and_then(|_| memory::store(at, &pair.to_le_bytes()));
        if let Err(e) = result {
            self.table.cancel(ticket);
            return Err(e);
        }
        let pipe = Rc::new(RefCell::new(pipe));
        let id = self.next_pipe;
        self.next_pipe += 1;
        let ends = [
            End::slot(pipe.clone(), id, flags),
            End::slot(pipe, id, flags | 1),
        ];
        self.table.publish(ticket, ends);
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
                pipe.data.buffered()
            } else {
                pipe.data.write_count(buffers.remaining).ok()?
            }
        };
        buffers.pending(root, count, self.read)
    }
    pub(super) fn pipe_progress(&mut self, root: &Root, waiter: usize) -> Option<ResultCode> {
        let end = self.open.pipe_end().unwrap();
        let mut pipe = end.pipe.borrow_mut();
        let data = &mut pipe.data;
        let before = data.buffered();
        let mut result = match &mut self.source {
            Source::File(send) => send.progress(root, |bytes| {
                data.write(bytes).map(|n| n as u64).map_err(|e| e.0)
            }),
            Source::User(buffers) => transfer(data, buffers, !self.read, &mut self.done),
        };
        if before != data.buffered() {
            pipe.wake(!self.read)
        }
        let waiting = if self.read {
            &mut pipe.readers
        } else {
            &mut pipe.writers
        };
        waiting.remove(waiter);
        if result == Err(11) && self.open.flags.get() & O_NONBLOCK == 0 {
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
    done: &mut usize,
) -> ResultCode {
    let mut scratch = [0; PAGE_BYTES];
    while buffers.remaining > 0 {
        if write {
            let n = data
                .write_count(buffers.remaining)
                .map_err(|e| e.0)?
                .min(PAGE_BYTES);
            buffers.copy(true, &mut scratch[..n])?;
            data.append(&scratch[..n]);
            *done += n;
        } else {
            if !data.readable() {
                if *done == 0 && !data.eof() {
                    return Err(11);
                }
                break;
            }
            let left = buffers.remaining;
            let n = data.peek(&mut scratch[..left.min(PAGE_BYTES)]);
            let copied = buffers.copy(false, &mut scratch[..n]);
            data.consume(left - buffers.remaining);
            *done += left - buffers.remaining;
            copied?;
        }
    }
    Ok(*done as u64)
}
