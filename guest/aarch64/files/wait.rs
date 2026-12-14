// SPDX-License-Identifier: GPL-3.0-or-later
//! Continuations own their descriptor and user cursor across handoffs.
use super::{
    poll::Poll,
    vectors::{Buffers, MAX},
    *,
};
use crate::schedule;
use trames_kernel::files::status::{fd_can_read, fd_can_write};
impl Files {
    pub(super) fn begin(&self, n: u32, a: [u64; 6]) -> Option<Result<Call, u32>> {
        if n == 73 {
            return Some(Poll::new(a).map(Call::Poll));
        }
        if !matches!(n, 63..=66 | 71) {
            return None;
        }
        let open = &self.table.get(&(a[0] as u32))?.open;
        let tty = self.is_tty(open);
        if !tty && !matches!(open.object, Object::Pipe(_)) {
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
                done: 0,
            })
        }))
    }

    pub(super) fn drive(&mut self, mut call: Call) -> Outcome {
        let slot = schedule::slot();
        let bit = 1u16 << slot;
        let result = match &mut call {
            Call::Io(io) if self.is_tty(&io.open) => {
                self.tty.as_mut().unwrap().progress(io, &self.root, bit)
            }
            Call::Io(io) => io.pipe_progress(&self.root, bit),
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
    pub(super) open: Rc<Description>,
    pub(super) source: Source,
    pub(super) done: usize,
    pub(super) read: bool,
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
        let bytes = root.data(self.id).get(pos as usize..).unwrap_or_default();
        let n = bytes.len().min(self.count);
        if n == 0 {
            return Ok(0);
        }
        let count = write(&bytes[..n])?;
        if self.offset == 0 {
            self.input.pos.borrow_mut().value = pos + count
        } else {
            memory::store(self.offset, &(pos + count).to_le_bytes())?
        }
        Ok(count)
    }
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
