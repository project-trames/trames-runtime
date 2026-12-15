// SPDX-License-Identifier: GPL-3.0-or-later
//! Ring adapter over the ordinary Guest file, socket and stream cursors.
//! Descriptors and vector metadata are captured at submission. A selected
//! destination belongs to one attempt until its last copy or storage reply.
use super::{registration::State, *};
use trames_kernel::files::{
    iovec,
    status::{fd_can_read, fd_can_write, O_NONBLOCK},
    uring::{buffers::Buffer, resources::Import, UringSqe},
    Errno,
};
use transfer::{Step, Transfer};
use vectors::Buffers;

#[derive(Default)]
pub(super) struct Bytes {
    input: iovec::Import,
    buffers: Option<Buffers>,
    selection: Option<(u64, Buffer)>,
    cursor: Option<Cursor>,
    reply: Option<ResultCode>,
    posted: bool,
    flushing: Option<ResultCode>,
    flushed: bool,
}
enum Cursor {
    File(Transfer),
    Null(u64),
    Info(fdinfo::Read),
    Device(wait::Io),
    Socket(Box<unix::Request>),
}
impl Bytes {
    pub fn new(s: &UringSqe, state: &State) -> Result<Self, Errno> {
        let mut io = Self::default();
        if !matches!(s.opcode(), 1 | 2) && s.flags() & 32 == 0 {
            let at = s.address();
            let n = s.length();
            io.buffers = Some(
                if matches!(s.opcode(), 4 | 5) {
                    let pin = state
                        .buffers
                        .as_ref()
                        .and_then(|t| t.get(s.buffer_group() as usize))
                        .ok_or(Errno(14))?;
                    Buffers::fixed(pin.clone(), at, n as usize)
                } else {
                    Buffers::import(false, at, n.into())
                }
                .map_err(Errno)?,
            );
        }
        Ok(io)
    }
    pub fn import(
        &mut self,
        s: &UringSqe,
        copy: impl FnMut(u64, &mut [u8]) -> Import<()>,
    ) -> Import<u64> {
        if matches!(s.opcode(), 1 | 2) {
            let vector = self.input.read(
                s.address(),
                s.length().into(),
                vectors::MAX,
                copy,
                |at, len, n| Ok(vectors::range(at, len).map(|()| n).map_err(Errno)?),
            )?;
            let requested = vector.requested;
            self.buffers = Some(Buffers::vector(vector));
            Ok(requested)
        } else {
            Ok(s.length().into())
        }
    }
    pub fn other(&self) -> Option<&Rc<event::Notify>> {
        match &self.cursor {
            Some(Cursor::Socket(socket)) => socket.ring_other(),
            _ => None,
        }
    }
    pub fn selected(&self) -> bool {
        self.selection.is_some()
    }
    pub fn release(
        &mut self,
        state: &mut State,
        s: &UringSqe,
        result: Option<Result<i32, Errno>>,
    ) -> u32 {
        if result == Some(Err(Errno(11)))
            && matches!(&self.cursor,Some(Cursor::Socket(socket)) if socket.ring_partial())
        {
            return 0;
        }
        let Some((key, buffer)) = self.selection.take() else {
            return 0;
        };
        let flags = match result {
            Some(r) if s.consumes_buffer(r) => {
                state.provided.commit(s.buffer_group(), key, buffer, r)
            }
            _ => 0,
        };
        state.provided.release(key);
        // No bytes consumed on EAGAIN. The next attempt may obtain a
        // different group generation, address or length.
        self.cursor = None;
        flags
    }
    fn start(
        &mut self,
        files: &Files,
        ring: &Ring,
        open: &Rc<Description>,
        s: &UringSqe,
        owner: u64,
        requested: &mut u64,
    ) -> Result<Cursor, u32> {
        let message = if matches!(s.opcode(), 26 | 27) {
            let (n, args) = s.socket_call().map_err(|e| e.0)?;
            open.socket()?;
            Some((n, args[3] as u32))
        } else {
            s.byte_flags().map_err(|e| e.0)?;
            None
        };
        let write = s.byte_write() || s.opcode() == 26;
        let flags = open.flags.get();
        if !(if write {
            fd_can_write(flags)
        } else {
            fd_can_read(flags)
        }) {
            return Err(9);
        }
        let device = matches!(
            open.object,
            Object::Stream(_) | Object::Event(_) | Object::Watch(_) | Object::Pipe(_)
        ) || open.fifo().is_some()
            || open.pty().is_some()
            || files.is_tty(open)
            || files.console(open);
        let pos = if message.is_none() {
            s.byte_position(device || matches!(open.object, Object::Socket(_)))
                .map_err(|e| e.0)?
        } else {
            None
        };
        let buffers = if let Some(b) = self.buffers.take() {
            b
        } else {
            let (key, b) = ring
                .state
                .borrow_mut()
                .provided
                .select(s.buffer_group(), owner)
                .map_err(|e| e.0)?;
            self.selection = Some((key, b));
            *requested = u64::from(b.selected_len(s.length()));
            Buffers::import(false, b.address, *requested)?
        };
        if let Some((n, flags)) = message {
            return Ok(Cursor::Socket(Box::new(unix::Request::ring_message(
                open, n, flags, buffers,
            )?)));
        }
        if device {
            return Ok(Cursor::Device(wait::Io {
                open: open.clone(),
                read: !write,
                source: wait::Source::User(buffers),
                counter_value: None,
                done: 0,
            }));
        }
        match open.object {
            Object::Node(id) if open.random().is_some() || files.root.node(id).kind() == FILE => {
                Ok(Cursor::File(Transfer::from_buffers(
                    open, id, write, pos, buffers,
                )))
            }
            Object::Node(id) if files.root.node(id).kind() == NULL => Ok(Cursor::Null(if write {
                buffers.remaining as u64
            } else {
                0
            })),
            Object::Node(_) => Err(21),
            Object::Info(_) if !write => {
                Ok(Cursor::Info(fdinfo::Read::from_buffers(open, pos, buffers)))
            }
            Object::Socket(_) => Ok(Cursor::Socket(Box::new(unix::Request::bytes(
                open, !write, buffers,
            )?))),
            Object::Fs(_) => Err(if write { 9 } else { 61 }),
            _ => Err(22),
        }
    }
    pub fn shares(&self, open: &Rc<Description>) -> bool {
        matches!(&self.cursor,Some(Cursor::File(io)) if io.shared() && Rc::ptr_eq(&io.open,open))
    }
    pub fn complete(&mut self, result: Result<usize, u32>) {
        if let Some(value) = self.flushing.take() {
            self.flushed = true;
            self.reply = Some(result.and(value));
            return;
        }
        let posted = core::mem::take(&mut self.posted);
        match (self.cursor.as_mut().unwrap(), result) {
            (Cursor::File(file), Ok(n)) if posted => self.reply = file.written(n).map(Ok),
            (Cursor::File(file), Err(e)) => self.reply = Some(file.failure(e)),
            (Cursor::Socket(socket), Err(e)) => self.reply = Some(socket.query_error(e)),
            (_, Err(e)) => self.reply = Some(Err(e)),
            _ => {}
        }
    }
    pub fn drive(
        &mut self,
        files: &mut Files,
        ring: &Ring,
        open: &Rc<Description>,
        s: &UringSqe,
        owner: u64,
        requested: &mut u64,
    ) -> Step {
        if self.cursor.is_none() {
            match self.start(files, ring, open, s, owner, requested) {
                Ok(cursor) => self.cursor = Some(cursor),
                Err(e) => return Step::Ready(Err(e)),
            }
        }
        let cursor = self.cursor.as_mut().unwrap();
        if let Cursor::File(file) = cursor {
            if self.flushed {
                return Step::Ready(self.reply.take().unwrap());
            }
            let step = if let Some(result) = self.reply.take() {
                Step::Ready(result)
            } else {
                file.drive(
                    &mut files.root,
                    &files.keys,
                    &files.pipe_users.limits,
                    &mut files.unix,
                )
            };
            let result = match step {
                Step::Ready(result) => result,
                Step::Write => {
                    self.posted = true;
                    return step;
                }
                Step::Wait | Step::Read(..) if s.op_flags() & 8 != 0 => file.failure(11),
                _ => return step,
            };
            // A final provider reply follows the same access notifications
            // and O_DSYNC/O_SYNC flush as an inline RAM completion.
            let step = files.commit_file(file, result);
            if matches!(step, Step::Write) {
                self.flushing = Some(result);
            }
            return step;
        }
        if let Some(result) = self.reply.take() {
            return Step::Ready(result);
        }
        let progress = match cursor {
            Cursor::Null(n) => return Step::Ready(Ok(*n)),
            Cursor::File(_) => unreachable!(),
            Cursor::Device(io) => io.attempt(files, None),
            Cursor::Info(info) => info.run(files),
            Cursor::Socket(socket) => {
                let result = socket.ring_attempt(files);
                if let Some(page) = socket.take_page() {
                    return Step::Page(page);
                }
                wait::Progress::Ready(result)
            }
        };
        match progress {
            wait::Progress::Ready(result) => Step::Ready(result),
            wait::Progress::Page(page) => Step::Page(page),
            wait::Progress::Wait => Step::Ready(Err(11)),
        }
    }
    pub fn nonblocking(&self, open: &Description) -> bool {
        open.flags.get() & O_NONBLOCK != 0
            && matches!(self.cursor, Some(Cursor::Device(_) | Cursor::Socket(_)))
    }
}
