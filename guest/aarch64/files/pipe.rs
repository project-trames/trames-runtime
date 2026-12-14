// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest-only endpoint lifetime, wait registration and user copies.
//! Byte queue, capacity, readiness and peer counts use the common pipe.
use super::{
    vectors::Buffers,
    wait::{Io, Source},
    *,
};
use crate::schedule;
use trames_kernel::files::{
    pipe::{PipeData, PAGE_BYTES, PIPE_CAPACITY},
    status::{O_ASYNC, O_DIRECT, O_NONBLOCK},
};

#[derive(Default)]
pub(super) struct Pipe {
    data: PipeData,
    readers: u16,
    writers: u16,
    poll: u16,
}
impl Pipe {
    pub fn subscribe(&mut self, bit: u16) {
        self.poll |= bit
    }
    pub fn unsubscribe(&mut self, bit: u16) {
        self.poll &= !bit
    }
    fn wake(&self, readers: bool) {
        schedule::wake_files(self.poll | if readers { self.readers } else { self.writers });
    }
}

pub(super) struct End {
    pub pipe: Rc<RefCell<Pipe>>,
    reader: bool,
    epoch: u64,
    inode: u64,
    uid: u32,
    gid: u32,
}
impl End {
    fn slot(pipe: Rc<RefCell<Pipe>>, inode: u64, flags: u32) -> Slot {
        let admission = pipe.borrow_mut().data.open(flags, false).unwrap();
        let [_, uid, _, gid] = process::ids();
        Slot::new(
            Object::Pipe(Self {
                pipe,
                reader: admission.read,
                epoch: admission.initial_write_epoch,
                inode,
                uid,
                gid,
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
            .poll(self.reader, !self.reader, self.epoch, requested)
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
        bytes[16..20].copy_from_slice(&0o10600u32.to_le_bytes());
        bytes[20..24].copy_from_slice(&1u32.to_le_bytes());
        bytes[24..28].copy_from_slice(&self.uid.to_le_bytes());
        bytes[28..32].copy_from_slice(&self.gid.to_le_bytes());
        bytes[56..60].copy_from_slice(&4096u32.to_le_bytes());
        bytes
    }
}
impl Drop for End {
    fn drop(&mut self) {
        // Only the final reference to this open description closes an
        // endpoint. A blocked syscall holds its own reference.
        let mut pipe = self.pipe.borrow_mut();
        pipe.data.close(self.reader, !self.reader);
        pipe.wake(!self.reader);
    }
}

impl Description {
    fn end(&self) -> &End {
        let Object::Pipe(end) = &self.object else {
            unreachable!()
        };
        end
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
            let mut pipe = open.end().pipe.borrow_mut();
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

impl Files {
    pub(super) fn pipe(&mut self, at: u64, flags: u32) -> ResultCode {
        if flags & !(O_NONBLOCK | O_CLOEXEC) != 0 {
            return Err(22);
        }
        let ticket = self.table.reserve::<2>(process::nofile())?;
        let mut pipe = Pipe::default();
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
        let end = self.open.end();
        let count = {
            let pipe = end.pipe.borrow();
            if end.reader {
                pipe.data.buffered()
            } else {
                pipe.data.write_count(buffers.remaining).ok()?
            }
        };
        buffers.pending(root, count, end.reader)
    }
    pub(super) fn pipe_progress(&mut self, root: &Root, bit: u16) -> Option<ResultCode> {
        let end = self.open.end();
        let mut pipe = end.pipe.borrow_mut();
        let data = &mut pipe.data;
        let before = data.buffered();
        let result = match &mut self.source {
            Source::File(send) => send.progress(root, |bytes| {
                data.write(bytes).map(|n| n as u64).map_err(|e| e.0)
            }),
            Source::User(buffers) => transfer(data, buffers, !end.reader, &mut self.done),
        };
        if before != data.buffered() {
            pipe.wake(!end.reader)
        }
        let waiting = if end.reader {
            &mut pipe.readers
        } else {
            &mut pipe.writers
        };
        *waiting &= !bit;
        if result == Err(11) && self.open.flags.get() & O_NONBLOCK == 0 {
            if process::interruptible() {
                return Some(if self.done > 0 {
                    Ok(self.done as u64)
                } else {
                    Err(4)
                });
            }
            *waiting |= bit;
            return None;
        }
        if result == Err(32) {
            process::broken_pipe()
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
