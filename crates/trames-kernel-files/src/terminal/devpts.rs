// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-mount PTY policy and readiness shared by both deployments.
use super::{Errno, Terminal};
use alloc::sync::Arc;
use core::sync::atomic::{AtomicU32, Ordering::Relaxed};

/// Linux minor-number space. This is independent of kernel.pty.max.
pub const MAX_PTYS: u32 = 1 << 20;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Setting {
    Max,
    Reserve,
    Count,
}
impl Setting {
    pub fn at(path: &[u8]) -> Option<Self> {
        match path {
            b"/proc/sys/kernel/pty/max" => Some(Self::Max),
            b"/proc/sys/kernel/pty/reserve" => Some(Self::Reserve),
            b"/proc/sys/kernel/pty/nr" => Some(Self::Count),
            _ => None,
        }
    }
}
pub struct Limits {
    max: AtomicU32,
    reserve: AtomicU32,
    count: AtomicU32,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max: AtomicU32::new(4096),
            reserve: AtomicU32::new(1024),
            count: AtomicU32::new(0),
        }
    }
}
impl Limits {
    pub fn read(&self, setting: Setting) -> u32 {
        match setting {
            Setting::Max => &self.max,
            Setting::Reserve => &self.reserve,
            Setting::Count => &self.count,
        }
        .load(Relaxed)
    }
    pub fn write(&self, setting: Setting, bytes: &[u8], offset: u64) -> Result<usize, Errno> {
        let field = match setting {
            Setting::Max => &self.max,
            Setting::Reserve => &self.reserve,
            Setting::Count => return Err(Errno(13)),
        };
        let (value, n) = crate::sysctl::unsigned(bytes, offset, 0, i32::MAX as u64)?;
        if let Some(value) = value {
            field.store(value as u32, Relaxed);
        }
        Ok(n)
    }
    pub fn acquire(self: &Arc<Self>, initial: bool) -> Result<Charge, Errno> {
        // devpts_new_index compares the incremented count against the
        // exclusive threshold. An unprivileged mount cannot use the reserve.
        self.count
            .try_update(Relaxed, Relaxed, |count| {
                let reserved = if initial {
                    0
                } else {
                    self.reserve.load(Relaxed)
                };
                let ceiling = self.max.load(Relaxed).saturating_sub(reserved);
                count.checked_add(1).filter(|&next| next < ceiling)
            })
            .map_err(|_| Errno(28))?;
        Ok(Charge(self.clone()))
    }
}
pub struct Charge(Arc<Limits>);
impl Drop for Charge {
    fn drop(&mut self) {
        self.0.count.fetch_sub(1, Relaxed);
    }
}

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
        let mut max = MAX_PTYS;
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
            let value = if key == b"max" {
                crate::sysctl::parse_kernel_i32(text).map_err(|_| Errno(22))? as u32
            } else {
                u32::from_str_radix(text, radix).map_err(|_| Errno(22))?
            };
            match key {
                b"uid" if value != u32::MAX => uid = Some(value),
                b"gid" if value != u32::MAX => gid = Some(value),
                b"mode" => mode = value & 0o7777,
                b"ptmxmode" => ptmxmode = value & 0o7777,
                b"max" if value <= MAX_PTYS => max = value,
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
            (None, Some(5), 5000, 0o620, 0o666)
        );
        for bad in [
            b"mode=8".as_slice(),
            b"uid=4294967295",
            b"max=-1",
            b"max=1048577",
            b"bad",
        ] {
            assert_eq!(DevptsOptions::parse(bad), Err(Errno(22)));
        }
    }
    #[test]
    fn mount_range_and_global_threshold_are_independent() {
        assert_eq!(DevptsOptions::parse(b"").unwrap().max, MAX_PTYS);
        assert_eq!(DevptsOptions::parse(b"max=0x100000").unwrap().max, MAX_PTYS);
        let limits = Arc::new(Limits::default());
        assert_eq!(limits.write(Setting::Count, b"0", 0), Err(Errno(13)));
        assert_eq!(limits.write(Setting::Max, b"2147483648", 0), Err(Errno(22)));
        assert_eq!(limits.write(Setting::Reserve, b"-1", 0), Err(Errno(22)));
        limits.write(Setting::Max, b"3", 0).unwrap();
        assert!(limits.acquire(false).is_err());
        limits.write(Setting::Reserve, b"1", 0).unwrap();
        let a = limits.acquire(false).unwrap();
        assert!(limits.acquire(false).is_err());
        let b = limits.acquire(true).unwrap();
        assert!(limits.acquire(true).is_err());
        limits.write(Setting::Max, b"0", 0).unwrap();
        assert_eq!(limits.read(Setting::Count), 2);
        drop((a, b));
        assert_eq!(limits.read(Setting::Count), 0);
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
