// SPDX-License-Identifier: GPL-3.0-or-later
//! One external byte stream. Termios, input records, foreground group
//! and blocked operations belong to the Guest, including across exec.
use super::{
    vectors::Buffers,
    wait::{Io, Progress, Source},
    *,
};
use crate::schedule::TaskMask;
use crate::schedule::{self, family};
use core::{
    arch::asm,
    cell::Cell,
    sync::atomic::{AtomicU32, Ordering},
};
use trames_kernel::files::{
    status::O_NONBLOCK,
    terminal::{
        control::{input_len, terminal_job_request},
        Terminal,
    },
};

pub fn interactive() -> bool {
    // SAFETY: fixed immutable launch header, separate from boot stdin.
    unsafe { (0x11f098 as *const u64).read() == 1 }
}

pub(super) struct Device {
    pub id: usize,
    line: Terminal,
    waiters: Cell<TaskMask>,
    granted: bool,
}

impl Files {
    pub(super) fn console(&self, open: &Description) -> bool {
        matches!(open.object,Object::Node(id) if self.root.mounted(id).is_some() && self.root.node(id).name==b"/dev/console")
    }
    pub(super) fn terminal(&self, id: usize) -> bool {
        self.tty.as_ref().is_some_and(|d| {
            d.id == id
                || self.root.mounted(id).is_some()
                    && matches!(self.root.node(id).name, b"/dev/tty" | b"/dev/console")
        })
    }
    pub(super) fn is_tty(&self, open: &Description) -> bool {
        open.pty.is_some() || matches!(open.object,Object::Node(id) if self.terminal(id))
    }
}

pub fn listening() -> bool {
    FILES
        .0
        .borrow()
        .as_ref()
        .and_then(|f| f.tty.as_ref())
        .is_some_and(|d| d.granted && d.waiters.get() != 0)
}

fn bell(port: u64) {
    // SAFETY: EL1 device stores from W0. No preemption pin, queue
    // guard or user mapping is held across the external request.
    unsafe { asm!("dsb ish","str w0, [x1]","dmb ish",in("w0")1u32,in("x1")port,options(nostack)) }
}

pub fn receive() {
    let mut owner = FILES.0.borrow_mut();
    let device = owner.as_mut().unwrap().tty.as_mut().unwrap();
    if !core::mem::take(&mut device.granted) {
        return;
    }
    // SAFETY: one SPI per grant. The provider publishes the length
    // last and cannot write again until the next grant. EL0 has no map.
    let len = unsafe { (&*(0x122000 as *const AtomicU32)).load(Ordering::Acquire) } as usize;
    if len == 0 {
        device.line.eof = true;
        device.line.flow_stopped = false;
        device.flush();
    } else {
        assert!(len <= 128);
        // SAFETY: bytes are in the same immutable supervisor page.
        let bytes = unsafe { core::slice::from_raw_parts(0x122004 as *const u8, len) };
        let (used, signals, _) = device.line.master_input(bytes).unwrap();
        assert_eq!(used, len);
        for number in signals {
            family::terminal_signal(1, device.line.foreground, number);
        }
        device.flush();
        device.grant();
    }
    schedule::wake_files(device.waiters.get());
}

impl Device {
    pub fn new(id: usize) -> Self {
        let mut device = Self {
            id,
            line: Terminal::default(),
            waiters: Cell::new(0),
            granted: false,
        };
        device.grant();
        device
    }
    fn grant(&mut self) {
        // Bound per-record allocation even for a stream of empty VEOFs.
        // Allow a full editing line and every legal VMIN before throttling.
        if !self.granted && !self.line.eof && self.line.queued_input() < 256 {
            self.granted = true;
            bell(crate::ENDPOINT + 0x28);
        }
    }
    pub fn subscribe(&self, bit: TaskMask) {
        self.waiters.set(self.waiters.get() | bit);
    }
    pub fn unsubscribe(&self, bit: TaskMask) {
        self.waiters.set(self.waiters.get() & !bit);
    }
    pub fn events(&self, requested: u16) -> u16 {
        let mut mask = 0;
        if self.line.readable()
            && (self.line.eof
                || self.line.lflag() & 2 != 0
                || self.line.available() >= self.line.attributes[23] as usize)
        {
            mask |= 0x41;
        }
        if !self.line.flow_stopped && self.line.output_writable() {
            mask |= 0x104;
        }
        (mask & requested) | if self.line.eof { 0x10 } else { 0 }
    }
    fn flush(&mut self) {
        while !self.line.flow_stopped && !self.line.output_queue.is_empty() {
            let bytes = self.line.drain_output(4092);
            // SAFETY: only this single-CPU profile uses the console
            // page. The provider consumes the bounded prefix on exit.
            unsafe {
                core::ptr::copy_nonoverlapping(bytes.as_ptr(), 0x6004 as *mut u8, bytes.len());
                (0x6000 as *mut u32).write_volatile(bytes.len() as u32);
                bell(crate::ENDPOINT + 0x20);
                (0x6000 as *mut u32).write_volatile(0);
            }
        }
    }
    fn send(&mut self, data: &[u8]) -> ResultCode {
        if self.line.lflag() & 256 != 0 && !data.is_empty() {
            family::background_signal(1, self.line.foreground, 22)?;
        }
        if self.line.flow_stopped && !data.is_empty() {
            return Err(11);
        }
        let sent = self
            .line
            .queue_output(&data[..data.len().min(2046)])
            .map_err(|e| e.0)?;
        self.flush();
        Ok(sent as u64)
    }
    #[inline(never)]
    fn transfer(&mut self, b: &mut Buffers, read: bool, root: &Root) -> Progress {
        let left = b.remaining;
        if left == 0 {
            return Progress::Ready(Ok(0));
        }
        let mut buf = [0; 4096];
        let n = if read {
            if let Err(e) = family::background_signal(1, self.line.foreground, 21) {
                return Progress::Ready(Err(e));
            }
            match self.line.peek_input(&mut buf[..left.min(4096)]) {
                Ok(n) => n,
                Err(e) => return Progress::Ready(Err(e.0)),
            }
        } else {
            if self.line.flow_stopped {
                return Progress::Ready(Err(11));
            }
            left.min(2046)
        };
        if let Some(page) = b.pending(root, n, read) {
            return Progress::Page(page);
        }
        let result = b.copy(!read, &mut buf[..n]);
        let copied = left - b.remaining;
        if copied == 0 {
            if let Err(e) = result {
                return Progress::Ready(Err(e));
            }
        }
        if read {
            // A successful zero-length canonical VEOF is still a record.
            self.line.consume_input(copied);
            self.grant();
            Progress::Ready(Ok(copied as u64))
        } else {
            Progress::Ready(self.send(&buf[..copied]))
        }
    }
    pub fn progress(&mut self, io: &mut Io, root: &Root, bit: TaskMask) -> Progress {
        self.unsubscribe(bit);
        let result = match &mut io.source {
            Source::User(buffers) => self.transfer(buffers, io.read, root),
            Source::File(send) => Progress::Ready(send.progress(root, |bytes| self.send(bytes))),
        };
        if matches!(result, Progress::Ready(Err(11))) && io.open.flags.get() & O_NONBLOCK == 0 {
            if process::interruptible() {
                return Progress::Ready(Err(4));
            }
            self.subscribe(bit);
            return Progress::Wait;
        }
        result
    }
    pub fn ioctl_buffer(&self, cmd: u32) -> Option<(usize, bool)> {
        if let Some(snapshot) = self.line.snapshot(cmd) {
            return Some((snapshot.bytes().len(), true));
        }
        if matches!(cmd, 0x540f | 0x5411 | 0x541b | 0x5429) {
            return Some((4, true));
        }
        let len = input_len(cmd);
        (len != 0).then_some((len, false))
    }
    pub fn ioctl(&mut self, cmd: u32, arg: u64) -> ResultCode {
        if let Some(snapshot) = self.line.snapshot(cmd) {
            memory::store(arg, snapshot.bytes())?;
            return Ok(0);
        }
        if matches!(cmd, 0x540f | 0x5410 | 0x5429) && family::ids().1 != self.line.session {
            return Err(25);
        }
        if terminal_job_request(cmd) {
            family::background_signal(1, self.line.foreground, 22)?;
        }
        let mut input = [0; 44];
        let len = input_len(cmd);
        if len > 0 {
            memory::read(arg, &mut input[..len])?;
        }
        match cmd {
            0x5402..=0x5404 | 0x402c542b..=0x402c542d => {
                self.line.set_termios(cmd, &input).map_err(|e| e.0)?
            }
            0x540b => {
                self.line.flush_queues(false, arg).map_err(|e| e.0)?;
            }
            0x540f | 0x5411 | 0x541b | 0x5429 => {
                let value = match cmd {
                    0x540f => self.line.foreground,
                    0x5411 => self.line.output_queue.len() as u32,
                    0x541b => self.line.available() as u32,
                    _ => self.line.session,
                };
                memory::store(arg, &value.to_le_bytes())?;
                return Ok(0);
            }
            0x5410 => {
                let group = u32::from_le_bytes(input[..4].try_into().unwrap());
                family::foreground(1, group)?;
                self.line.foreground = group;
            }
            0x5414 => {
                if self.line.window != input[..8] {
                    self.line.window.copy_from_slice(&input[..8]);
                    family::terminal_signal(1, self.line.foreground, 28);
                }
            }
            _ => return Err(25),
        }
        self.grant();
        schedule::wake_files(self.waiters.get());
        Ok(0)
    }
}
