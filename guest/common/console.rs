// SPDX-License-Identifier: GPL-3.0-or-later
//! Optional supervisor console. The original Session owns the PTY, foreground
//! process group and line discipline. This device only moves bytes and events.
use super::{time, word, DIRECT, LOW};
use alloc::{sync::Arc, vec, vec::Vec};
use core::sync::atomic::{
    AtomicBool, AtomicU32,
    Ordering::{AcqRel, Acquire, Relaxed, Release},
};
use trames_linux::TerminalEvent;
use trames_shared::{IoSignal, IoSubscription, Published, Readiness};
use trames_vfs::{ConsoleIo, ConsoleStream, Errno};

const VERSION: u64 = 0x54524d5354545931;
const INPUT: usize = 0;
const OUTPUT: usize = 1;
const EVENTS: usize = 2;
const INPUT_WAIT: usize = 9;
const EVENT_WAIT: usize = 10;
const RUNNING: u32 = 1;
static DEVICE: Published<Arc<Device>> = Published::new();

// A foreground Session may have separate diagnostics and a private
// command channel. They use identical rings and the same interrupt line.
const SPLIT: u64 = 0x54524d5354545932;
static ERROR: Published<Arc<Device>> = Published::new();
static COMMANDS: Published<Arc<Device>> = Published::new();
pub(super) fn enabled() -> bool {
    word(27) == VERSION
}
pub(super) fn interrupt() {
    for dev in [DEVICE.get(), ERROR.get(), COMMANDS.get()]
        .into_iter()
        .flatten()
    {
        if dev.field(7).swap(0, AcqRel) != 0 {
            dev.ready.notify_atomic();
        }
    }
}

pub(super) struct Device {
    base: usize,
    size: usize,
    pub(super) ready: Arc<Readiness>,
    // The embedding adapter normally owns both ends. A direct console
    // descriptor can also try an end, but must never spin on the adapter.
    initial: trames_vfs::CapturedBytes,
    hung_up: AtomicBool,
    reading: AtomicBool,
    writing: AtomicBool,
}
impl Device {
    pub(super) fn attach(initial: trames_vfs::CapturedBytes) -> Option<Arc<Self>> {
        if word(27) == 0 {
            return None;
        }
        let (start, size) = (word(28), word(29));
        let end = if word(19) != 0 { word(20) } else { word(5) };
        let split = word(60) == SPLIT;
        let stride = 4096 + 3 * size;
        assert!(
            enabled()
                && size.is_power_of_two()
                && (4096..=1 << 30).contains(&size)
                && start.is_multiple_of(4096)
                && word(3).checked_add(word(4)).is_some_and(|n| n <= start)
                && start.checked_add(if split { 3 * stride } else { stride }) == Some(end)
                && end <= word(5)
                && end <= word(2)
                && (start >= LOW || end <= LOW)
        );
        let make = |index: u64, initial, ready| {
            Arc::new(Self {
                base: (DIRECT + start + stride * index) as usize,
                size: size as usize,
                ready,
                initial,
                hung_up: AtomicBool::new(false),
                reading: AtomicBool::new(false),
                writing: AtomicBool::new(false),
            })
        };
        let dev = make(0, initial, Arc::default());
        if split {
            assert!(ERROR
                .set(make(1, Default::default(), dev.ready.clone()))
                .is_ok());
            assert!(COMMANDS
                .set(make(2, Default::default(), Arc::default()))
                .is_ok());
        }
        assert!(DEVICE.set(dev.clone()).is_ok());
        // An early socket event may predate GIC or APIC setup.
        interrupt();
        Some(dev)
    }
    #[cfg(session_product)]
    pub(super) fn commands() -> Option<Arc<Self>> {
        COMMANDS.get().cloned()
    }
    #[cfg(session_product)]
    pub(super) fn started(&self) {
        self.field(11).store(1, Release);
        self.kick();
    }
    fn field(&self, index: usize) -> &AtomicU32 {
        // SAFETY: permanently mapped, cache-line separated device registers.
        unsafe { &*((self.base + 64 * index) as *const AtomicU32) }
    }
    fn count(&self, ring: usize) -> usize {
        let head = self.field(2 * ring).load(Acquire);
        self.field(2 * ring + 1).load(Acquire).wrapping_sub(head) as usize
    }
    fn address(&self, ring: usize, pos: u32) -> (*mut u8, usize) {
        let offset = pos as usize & (self.size - 1);
        (
            (self.base + 4096 + ring * self.size + offset) as *mut u8,
            self.size - offset,
        )
    }
    fn release_space(&self, ring: usize, next: u32) {
        self.field(2 * ring).store(next, Release);
        let wait = self.field(if ring == INPUT {
            INPUT_WAIT
        } else {
            EVENT_WAIT
        });
        // A zero register identifies an older monitor that always needs
        // a doorbell. Input consumption can stall at any byte on PTY space.
        if wait.load(Relaxed) != 0 {
            // The Session continues to dispatch pending terminal events
            // independently of stdin capacity. Let it drain before waking
            // a blocked producer, even across multiple dispatch turns.
            if ring == EVENTS && self.field(2 * ring + 1).load(Acquire) != next {
                return;
            }
            // Pair with the producer's arm and recheck even if it appeared
            // to be running. A load-only fast path could miss its sleep.
            if wait.swap(RUNNING, AcqRel) == RUNNING {
                return;
            }
        }
        self.kick();
    }
    fn kick(&self) {
        // Coalesce kicks until the monitor re-arms before inspecting queues.
        if self.field(8).swap(1, AcqRel) == 0 {
            time::notify_console();
        }
    }
    fn take(&self, ring: usize, bytes: &mut [u8]) -> Result<usize, Errno> {
        let eof = self.field(6).load(Acquire) != 0;
        let n = self.count(ring);
        if n > self.size {
            return Err(Errno(5));
        }
        if n == 0 && !eof && !bytes.is_empty() {
            return Err(Errno(11));
        }
        let head = self.field(2 * ring).load(Acquire);
        let (src, remaining) = self.address(ring, head);
        let n = n.min(remaining).min(bytes.len());
        if n != 0 {
            // SAFETY: publication transfers these bytes to the sole consumer.
            unsafe { core::ptr::copy_nonoverlapping(src, bytes.as_mut_ptr(), n) }
            self.release_space(ring, head.wrapping_add(n as u32));
        }
        Ok(n)
    }
    pub(super) fn receive(&self, buf: &mut [u8]) -> Result<usize, Errno> {
        if self.reading.swap(true, Acquire) {
            return Err(Errno(11));
        }
        let r = if self.initial.is_empty() {
            self.take(INPUT, buf)
        } else {
            let head = self.initial.read(buf.len());
            buf[..head.len()].copy_from_slice(&head);
            Ok(head.len())
        };
        self.reading.store(false, Release);
        r
    }
    pub(super) fn send(&self, bytes: &[u8]) -> Result<usize, Errno> {
        if self.field(6).load(Acquire) == 2 {
            return Ok(bytes.len());
        }
        let tail = self.field(3).load(Acquire);
        let (dst, remaining) = self.address(OUTPUT, tail);
        let free = self.size.checked_sub(self.count(OUTPUT)).ok_or(Errno(5))?;
        let n = free.min(remaining).min(bytes.len());
        if n == 0 && !bytes.is_empty() {
            return Err(Errno(11));
        }
        if n != 0 {
            // SAFETY: only the producer writes free bytes, never across wrap.
            unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, n) }
            self.field(3).store(tail.wrapping_add(n as u32), Release);
            self.kick();
        }
        Ok(n)
    }
    pub(super) fn drained(&self) -> bool {
        let empty = |dev: &Device| dev.count(OUTPUT) == 0 || dev.field(6).load(Acquire) == 2;
        empty(self) && ERROR.get().is_none_or(|err| empty(err))
    }
    pub(super) fn has_event(&self) -> bool {
        self.count(EVENTS) != 0 || (self.field(6).load(Acquire) == 2 && !self.hung_up.load(Acquire))
    }
    pub(super) fn event(&self) -> Option<TerminalEvent> {
        if self.field(6).load(Acquire) == 2
            && self.count(EVENTS) == 0
            && !self.hung_up.swap(true, AcqRel)
        {
            return Some(TerminalEvent::Signal(1));
        }
        // Only the Session driver reads these naturally aligned 8-byte records.
        let mut buf = [0; 8];
        if self.take(EVENTS, &mut buf).ok()? != 8 {
            return None;
        }
        let value = u32::from_le_bytes(buf[4..].try_into().unwrap());
        match buf[0] {
            1 => Some(TerminalEvent::Resize {
                rows: (value >> 16) as u16,
                columns: value as u16,
            }),
            2 => Some(TerminalEvent::Signal(value)),
            _ => None,
        }
    }
}
impl ConsoleIo for Device {
    fn read(&self, count: usize) -> Result<Vec<u8>, Errno> {
        let mut buf = vec![0; count.min(self.size)];
        let n = self.receive(&mut buf)?;
        buf.truncate(n);
        Ok(buf)
    }
    fn write(&self, stream: ConsoleStream, bytes: &[u8]) -> Result<usize, Errno> {
        if stream == ConsoleStream::Error {
            if let Some(err) = ERROR.get() {
                return err.write(ConsoleStream::Output, bytes);
            }
        }
        if stream == ConsoleStream::Input {
            return Err(Errno(9));
        }
        if self.writing.swap(true, Acquire) {
            return Err(Errno(11));
        }
        let r = self.send(bytes);
        self.writing.store(false, Release);
        r
    }
    fn poll(&self, stream: ConsoleStream, events: u16) -> (u16, [u64; 2]) {
        if stream == ConsoleStream::Error {
            if let Some(err) = ERROR.get() {
                return err.poll(ConsoleStream::Output, events);
            }
        }
        let state = self.field(6).load(Acquire);
        let bits = match stream {
            ConsoleStream::Input
                if !self.initial.is_empty() || self.count(INPUT) != 0 || state != 0 =>
            {
                1
            }
            ConsoleStream::Input => 0,
            _ if self.count(OUTPUT) < self.size || state == 2 => 4,
            _ => 0,
        };
        (events & bits, [0; 2])
    }
    fn subscribe(&self, signal: &Arc<IoSignal>) -> Vec<IoSubscription> {
        vec![self.ready.subscribe(signal)]
    }
}
