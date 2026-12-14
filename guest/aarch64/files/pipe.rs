// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest-only endpoint lifetime, wait registration and user copies.
//! Byte queue, capacity, readiness and peer counts use the common pipe.
use super::{
    poll::Poll,
    vectors::{Buffers, MAX},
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
        let ticket = self.table.reserve::<2>(LIMIT)?;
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

    pub(super) fn begin(&self, n: u32, a: [u64; 6]) -> Option<Result<Call, u32>> {
        if n == 73 {
            return Some(Poll::new(a).map(Call::Poll));
        }
        if !matches!(n, 63..=66 | 71) {
            return None;
        }
        let open = &self.table.get(&(a[0] as u32))?.open;
        let Object::Pipe(end) = &open.object else {
            return None;
        };
        if end.reader != matches!(n, 63 | 65) {
            return Some(Err(9));
        }
        let source = if n == 71 {
            Send::new(self, a).map(Source::File)
        } else {
            Buffers::import(n == 65 || n == 66, a[1], a[2]).map(Source::User)
        };
        Some(source.map(|source| {
            Call::Io(Io {
                open: open.clone(),
                source,
                done: 0,
            })
        }))
    }

    pub(super) fn drive(&mut self, mut call: Call) -> Outcome {
        let slot = schedule::slot();
        let bit = 1u16 << slot;
        let result = match &mut call {
            Call::Io(io) => io.progress(&self.root, bit),
            Call::Poll(poll) => poll.progress(self, bit),
        };
        if let Some(result) = result {
            return Outcome::Ready(result);
        }
        assert!(self.waiting[slot].replace(call).is_none());
        schedule::park_files();
        Outcome::Blocked
    }
}

pub(super) enum Call {
    Io(Io),
    Poll(Poll),
}
pub(super) struct Io {
    open: Rc<Description>,
    source: Source,
    done: usize,
}
enum Source {
    User(Buffers),
    File(Send),
}

struct Send {
    input: Rc<Description>,
    id: usize,
    offset: u64,
    position: u64,
    count: usize,
}
impl Send {
    fn new(files: &Files, a: [u64; 6]) -> Result<Self, u32> {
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
    fn progress(&self, root: &Root, data: &mut PipeData) -> ResultCode {
        let pos = self.position;
        let bytes = root.data(self.id).get(pos as usize..).unwrap_or_default();
        let n = bytes.len().min(self.count);
        if n == 0 {
            return Ok(0);
        }
        let count = data.write(&bytes[..n]).map_err(|e| e.0)? as u64;
        if self.offset == 0 {
            self.input.pos.borrow_mut().value = pos + count
        } else {
            memory::store(self.offset, &(pos + count).to_le_bytes())?
        }
        Ok(count)
    }
}

impl Io {
    fn progress(&mut self, root: &Root, bit: u16) -> Option<ResultCode> {
        let end = self.open.end();
        let mut pipe = end.pipe.borrow_mut();
        let data = &mut pipe.data;
        let before = data.buffered();
        let result = match &mut self.source {
            Source::File(send) => send.progress(root, data),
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

// Called after the task's address space has been restored. Losing a
// readiness race just parks the same continuation, with its cursor intact.
pub fn resume(frame: &mut crate::Frame) -> bool {
    let mut owner = FILES.0.borrow_mut();
    let files = owner.as_mut().unwrap();
    let Some(call) = files.waiting[schedule::slot()].take() else {
        return true;
    };
    let restart = matches!(&call, Call::Io(_));
    match files.drive(call) {
        Outcome::Ready(r) => {
            if restart && r == Err(4) && process::restart() {
                // No transferred bytes. Signal delivery saves the SVC
                // address and original arguments for SA_RESTART.
                frame.pc -= 4;
            } else {
                frame.x[0] = r.unwrap_or_else(|e| 0u64.wrapping_sub(e.into()));
            }
            true
        }
        Outcome::Blocked => false,
        _ => unreachable!(),
    }
}
