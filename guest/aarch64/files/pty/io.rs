// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::files::{
    vectors::Buffers,
    wait::{Io, Progress, Source},
};
use trames_kernel::files::status::O_NONBLOCK;

// Each completed line, including an empty VEOF, owns a queue entry.
// Backpressure the writer before that queue outgrows one 128 KiB pool.
// An unfinished canonical line must still be able to accept a delimiter.
fn room(line: &Terminal) -> usize {
    line.input_capacity()
        .min(4096usize.saturating_sub(line.queued_input()))
}

impl End {
    pub(in crate::files) fn events(&self, mask: u16) -> (u16, [u64; 2]) {
        let p = &self.pair;
        let line = p.line.borrow();
        let mut requested = mask;
        let blocked = if self.master {
            room(&line) == 0
        } else {
            line.flow_stopped
        };
        if blocked {
            requested &= !0x104;
        }
        if !self.master
            && line.lflag() & 2 == 0
            && p.alive.get()
            && line.available() < line.attributes[23] as usize
        {
            requested &= !0x41;
        }
        line.pty_poll(
            self.master,
            requested,
            p.alive.get(),
            p.closed(),
            p.status.get() != 0,
        )
    }
    fn send(&self, bytes: &[u8]) -> ResultCode {
        if bytes.is_empty() {
            return Ok(0);
        }
        let p = &self.pair;
        if !p.alive.get() || !self.master && p.slave_error.get() {
            return Err(5);
        }
        // Bound both expansion of cooked output and the number of new
        // canonical records allocated before returning to the scheduler.
        if crate::arena::metadata_room() < 262144 {
            return Err(12);
        }
        let bytes = &bytes[..bytes.len().min(1024)];
        let mut line = p.line.borrow_mut();
        let n = if self.master {
            let size = bytes.len().min(room(&line));
            if size == 0 {
                return Err(11);
            }
            let (used, signals, status) = line.master_input(&bytes[..size]).map_err(|e| e.0)?;
            let (session, group) = (line.session, line.foreground);
            drop(line);
            p.packet_status(status);
            for signal in signals {
                family::terminal_signal(session, group, signal);
            }
            used
        } else {
            if line.lflag() & 256 != 0 {
                family::background_signal(line.session, line.foreground, 22)?;
            }
            if line.flow_stopped {
                return Err(11);
            }
            line.queue_output(bytes).map_err(|e| e.0)?
        };
        p.notify.wake();
        Ok(n as u64)
    }
    fn peek(&self, out: &mut [u8]) -> Result<usize, u32> {
        let p = &self.pair;
        let line = p.line.borrow();
        if self.master {
            if p.status.get() != 0 {
                out[0] = p.status.get();
                return Ok(1);
            }
            line.peek_master(out, p.packet.get(), p.closed())
                .map_err(|e| e.0)
        } else {
            family::background_signal(line.session, line.foreground, 21)?;
            line.peek_input(out).map_err(|e| e.0)
        }
    }
    #[inline(never)]
    fn transfer(&self, b: &mut Buffers, read: bool, root: &Root) -> Progress {
        let left = b.remaining;
        if left == 0 {
            return Progress::Ready(Ok(0));
        }
        let p = &self.pair;
        if !self.master && p.alive.get() && p.slave_error.get() {
            return Progress::Ready(Err(5));
        }
        let mut buf = [0; 4096];
        let n = if read {
            match self.peek(&mut buf[..left.min(4096)]) {
                Ok(n) => n,
                Err(e) => return Progress::Ready(Err(e)),
            }
        } else {
            let line = p.line.borrow();
            if !p.alive.get() {
                return Progress::Ready(Err(5));
            }
            let space = if self.master {
                room(&line)
            } else if line.flow_stopped || !line.output_writable() {
                0
            } else {
                1024
            };
            if space == 0 {
                return Progress::Ready(Err(11));
            }
            left.min(1024).min(space)
        };
        if let Some(page) = b.pending(root, n, read) {
            return Progress::Page(page);
        }
        if !read {
            // Translation may find insufficient space for the first
            // character. Retrying must start at the original iovec.
            return Progress::Ready(
                b.peek_prefix(&mut buf[..n])
                    .and_then(|k| self.send(&buf[..k])),
            );
        }
        let result = b.copy(false, &mut buf[..n]);
        let copied = left - b.remaining;
        if copied == 0 {
            if let Err(e) = result {
                return Progress::Ready(Err(e));
            }
        }
        if self.master {
            if p.status.replace(0) == 0 {
                p.line.borrow_mut().consume_master(copied, p.packet.get());
            }
        } else {
            p.line.borrow_mut().consume_input(copied);
        }
        p.notify.wake();
        Progress::Ready(Ok(copied as u64))
    }
    pub(in crate::files) fn progress(
        &self,
        io: &mut Io,
        root: &Root,
        waiter: Option<usize>,
    ) -> Progress {
        if let Some(waiter) = waiter {
            self.pair.notify.remove(waiter);
        }
        let result = match &mut io.source {
            Source::User(b) => self.transfer(b, io.read, root),
            Source::File(send) => Progress::Ready(send.progress(root, |bytes| self.send(bytes))),
        };
        if matches!(result, Progress::Ready(Err(11))) && io.open.flags.get() & O_NONBLOCK == 0 {
            let Some(waiter) = waiter else {
                return result;
            };
            if process::interruptible() {
                return Progress::Ready(Err(4));
            }
            self.pair.notify.add(waiter);
            return Progress::Wait;
        }
        result
    }
}
