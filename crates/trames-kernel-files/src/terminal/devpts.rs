// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-mount PTY policy and readiness shared by both deployments.
use super::{Errno, Terminal};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DevptsOptions {
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub mode: u32,
    pub ptmxmode: u32,
    pub max: u32,
}
impl DevptsOptions {
    pub fn parse(data: &[u8]) -> Result<Self, Errno> {
        let mut uid = None;
        let mut gid = None;
        let mut mode = 0o600;
        let mut ptmxmode = 0;
        let mut max = 4096;
        for item in data.split(|b| *b == b',').filter(|s| !s.is_empty()) {
            if item == b"newinstance" {
                continue;
            }
            let at = item.iter().position(|b| *b == b'=').ok_or(Errno(22))?;
            let key = &item[..at];
            let text = core::str::from_utf8(&item[at + 1..]).map_err(|_| Errno(22))?;
            let radix = if matches!(key, b"mode" | b"ptmxmode") {
                8
            } else {
                10
            };
            let value = u32::from_str_radix(text, radix).map_err(|_| Errno(22))?;
            match key {
                b"uid" if value != u32::MAX => uid = Some(value),
                b"gid" if value != u32::MAX => gid = Some(value),
                b"mode" => mode = value & 0o777,
                b"ptmxmode" => ptmxmode = value & 0o777,
                b"max" => max = value.min(4096),
                _ => return Err(Errno(22)),
            }
        }
        Ok(DevptsOptions {
            uid,
            gid,
            mode,
            ptmxmode,
            max,
        })
    }
}

impl Terminal {
    pub fn pty_poll(
        &self,
        master: bool,
        events: u16,
        alive: bool,
        closed: bool,
        status: bool,
    ) -> (u16, [u64; 2]) {
        let (read, write, extra, epochs) = if master {
            (
                (!self.flow_stopped && !self.output_queue.is_empty()) || status,
                self.input_capacity() != 0,
                if closed { 16 } else { 0 },
                [self.output_epoch, self.input_space_epoch],
            )
        } else {
            (
                self.readable() || !alive,
                self.output_writable() && alive,
                if alive { 0 } else { 24 },
                [self.input_epoch, self.output_space_epoch],
            )
        };
        let mut bits = 0;
        if read {
            bits |= 0x41;
        }
        if write {
            bits |= 0x104;
        }
        if master && status {
            bits |= 2;
        }
        ((bits & events) | extra, epochs)
    }

    pub(super) fn master_ready(&self, closed: bool) -> Result<(), Errno> {
        if self.flow_stopped {
            return Err(Errno(11));
        }
        if self.output_queue.is_empty() {
            return Err(Errno(if closed { 5 } else { 11 }));
        }
        Ok(())
    }
    /// Copyout may fault or pause. Commit only bytes actually delivered,
    /// excluding the per-read packet header from the output queue count.
    pub fn peek_master(&self, out: &mut [u8], packet: bool, closed: bool) -> Result<usize, Errno> {
        if out.is_empty() {
            return Ok(0);
        }
        self.master_ready(closed)?;
        let header = usize::from(packet);
        if packet {
            out[0] = 0;
        }
        let n = (out.len() - header).min(self.output_queue.len());
        for (a, b) in out[header..].iter_mut().zip(&self.output_queue) {
            *a = *b;
        }
        Ok(n + header)
    }
    pub fn consume_master(&mut self, copied: usize, packet: bool) {
        let n = copied.saturating_sub(usize::from(packet));
        if n != 0 {
            self.output_queue.drain(..n);
            self.output_space_epoch = self.output_space_epoch.wrapping_add(1);
            self.flush_echo();
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mount_options_and_overflow() {
        let o = DevptsOptions::parse(b"newinstance,gid=5,max=5000,mode=620,ptmxmode=666").unwrap();
        assert_eq!(
            (o.uid, o.gid, o.max, o.mode, o.ptmxmode),
            (None, Some(5), 4096, 0o620, 0o666)
        );
        for bad in [b"mode=8".as_slice(), b"uid=4294967295", b"max=-1", b"bad"] {
            assert_eq!(DevptsOptions::parse(bad), Err(Errno(22)));
        }
    }
    #[test]
    fn packet_prefix_and_hangup() {
        let mut tty = Terminal::default();
        let mut buf = [1; 4];
        tty.queue_output(b"abc").unwrap();
        assert_eq!(tty.peek_master(&mut buf, true, true), Ok(4));
        assert_eq!(&buf, b"\0abc");
        tty.consume_master(1, true);
        tty.consume_master(2, true);
        assert_eq!(tty.pty_poll(true, 3, true, true, true).0, 19);
        assert_eq!(tty.master_data(8, false, true).unwrap(), b"bc");
        assert_eq!(tty.peek_master(&mut buf, true, true), Err(Errno(5)));
        assert_eq!(tty.pty_poll(false, 0, false, false, false).0, 24);
    }
}
