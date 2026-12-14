// SPDX-License-Identifier: GPL-3.0-or-later
//! Only prepare user pages for requests which actually carry a buffer.
use super::*;
use trames_kernel::files::terminal::control::{input_len, terminal_job_request};

const NUMBER: u32 = 0x80045430;
const LOCK: u32 = 0x40045431;
const LOCKED: u32 = 0x80045439;
const PACKET: u32 = 0x5420;
const PACKET_MODE: u32 = 0x80045438;
const PEER: u32 = 0x5441;
fn set_len(cmd: u32) -> usize {
    match cmd {
        LOCK | PACKET => 4,
        _ => input_len(cmd),
    }
}
impl End {
    pub(in crate::files) fn ioctl_buffer(&self, cmd: u32) -> Option<(usize, bool)> {
        if let Some(s) = self.pair.line.borrow().snapshot(cmd) {
            return Some((s.bytes().len(), true));
        }
        if matches!(
            cmd,
            NUMBER | LOCKED | PACKET_MODE | 0x540f | 0x5411 | 0x541b | 0x5429
        ) {
            return Some((4, true));
        }
        let len = set_len(cmd);
        (len != 0).then_some((len, false))
    }
    pub(in crate::files) fn ioctl(&self, files: &mut Files, cmd: u32, arg: u64) -> ResultCode {
        let p = &self.pair;
        if !self.master && matches!(cmd, NUMBER | LOCK | LOCKED | PACKET | PACKET_MODE | PEER) {
            return Err(25);
        }
        if !p.alive.get() {
            return Err(5);
        }
        match cmd {
            PEER => return files.peer(p, arg as u32),
            0x540e if !self.master => return files.acquire(p).map(|()| 0),
            0x5422 if !self.master => {
                let sid = family::ids().1;
                if p.line.borrow().session != sid {
                    return Err(25);
                }
                if schedule::current().tgid != sid {
                    return Err(95);
                }
                files.controllers.remove(&sid);
                p.hangup();
                return Ok(0);
            }
            _ => {}
        }
        let mut line = p.line.borrow_mut();
        if let Some(s) = line.snapshot(cmd) {
            memory::store(arg, s.bytes())?;
            return Ok(0);
        }
        if matches!(cmd, 0x540f | 0x5410 | 0x5429)
            && (!self.master || cmd == 0x5410)
            && family::ids().1 != line.session
        {
            return Err(25);
        }
        if !self.master && (terminal_job_request(cmd) || cmd == 0x540a) {
            family::background_signal(line.session, line.foreground, 22)?;
        }
        let query = match cmd {
            NUMBER => Some(p.number),
            PACKET_MODE => Some(p.packet.get() as u32),
            LOCKED => Some(p.locked.get() as u32),
            0x540f => Some(line.foreground),
            0x5411 => Some(0),
            0x541b => Some(line.readable_bytes(self.master) as u32),
            0x5429 if line.session == 0 => return Err(25),
            0x5429 => Some(line.session),
            _ => None,
        };
        if let Some(v) = query {
            memory::store(arg, &v.to_le_bytes())?;
            return Ok(0);
        }
        let mut input = [0; 44];
        let len = set_len(cmd);
        if len != 0 {
            memory::read(arg, &mut input[..len])?;
        }
        let word = u32::from_le_bytes(input[..4].try_into().unwrap());
        let mut status = 0;
        match cmd {
            LOCK => p.locked.set(word != 0),
            PACKET => {
                if p.packet.replace(word != 0) != (word != 0) {
                    p.status.set(0);
                }
            }
            0x5402..=0x5404 | 0x402c542b..=0x402c542d => {
                let software = |a: &[u8; 36]| a[1] & 4 != 0 && a[25] == 17 && a[26] == 19;
                let was = software(&line.attributes);
                line.set_termios(cmd, &input).map_err(|e| e.0)?;
                if was != software(&line.attributes) {
                    status = if was { 16 } else { 32 };
                }
            }
            0x540a if !self.master => match arg {
                0 | 1 => {
                    if line.flow_stopped != (arg == 0) {
                        line.flow_stopped = arg == 0;
                        status = if arg == 0 { 4 } else { 8 };
                    }
                }
                2 | 3 => {
                    let byte = line.attributes[if arg == 2 { 26 } else { 25 }];
                    if byte != 0 {
                        line.queue_output(&[byte]).map_err(|e| e.0)?;
                    }
                }
                _ => return Err(22),
            },
            0x540b => status = line.flush_queues(self.master, arg).map_err(|e| e.0)?,
            0x5410 => {
                family::foreground(line.session, word)?;
                line.foreground = word;
            }
            0x5414 => {
                if line.window != input[..8] {
                    line.window.copy_from_slice(&input[..8]);
                    family::terminal_signal(line.session, line.foreground, 28);
                }
            }
            _ => return Err(25),
        }
        drop(line);
        p.packet_status(status);
        p.notify.wake();
        Ok(0)
    }
}
