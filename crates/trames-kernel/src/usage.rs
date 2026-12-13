// SPDX-License-Identifier: GPL-3.0-or-later
//! Task accounting and Linux 64-bit rusage/tms representations.
use alloc::{format, vec::Vec};
use core::{
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    time::Duration,
};
#[cfg(feature = "hosted")]
mod hosted;
#[cfg(feature = "hosted")]
pub(crate) use hosted::observe;
#[cfg(feature = "hosted")]
pub use hosted::{getrusage, times, times_since};

#[derive(Default, Copy, Clone)]
pub struct IoUsage {
    rchar: u64,
    wchar: u64,
    syscr: u64,
    syscw: u64,
}
impl IoUsage {
    pub fn include(&mut self, other: Self) {
        self.rchar = self.rchar.wrapping_add(other.rchar);
        self.wchar = self.wchar.wrapping_add(other.wchar);
        self.syscr = self.syscr.wrapping_add(other.syscr);
        self.syscw = self.syscw.wrapping_add(other.syscw);
    }
    pub fn text(self) -> Vec<u8> {
        // Only logical VFS counters are tracked. Host writeback is not
        // attributable to the thread completing a guest write syscall.
        format!(
            "rchar: {}\nwchar: {}\nsyscr: {}\nsyscw: {}\n",
            self.rchar, self.wchar, self.syscr, self.syscw
        )
        .into_bytes()
    }
}
#[derive(Default)]
pub struct TaskIo {
    rchar: AtomicU64,
    wchar: AtomicU64,
    syscr: AtomicU64,
    syscw: AtomicU64,
}
impl TaskIo {
    /// Charge a completed guest operation on its original task. Checkpoint,
    /// retry and seccomp-denied entries never call this hook.
    #[inline]
    pub fn charge(&self, number: u32, position: u64, result: Result<u64, u32>) {
        let (read, write) = match number {
            // Scalar operations reject invalid descriptors and positioned
            // arguments before entering vfs_read/vfs_write.
            63 | 64 | 67 | 68 => {
                if result.is_err_and(|e| matches!(e, 9 | 29))
                    || matches!(number, 67 | 68) && (position as i64) < 0
                {
                    return;
                }
                (number == 63 || number == 67, number == 64 || number == 68)
            }
            65 | 66 => (number == 65, number == 66),
            69 | 70 | 286 | 287 => {
                if (position as i64) < 0 && !(number >= 286 && position == u64::MAX) {
                    return;
                }
                (number == 69 || number == 286, number == 70 || number == 287)
            }
            71 | 285 if result.is_ok() => (true, true),
            _ => return,
        };
        let bytes = result.unwrap_or(0);
        if read {
            self.syscr.fetch_add(1, Relaxed);
            if bytes != 0 {
                self.rchar.fetch_add(bytes, Relaxed);
            }
        }
        if write {
            self.syscw.fetch_add(1, Relaxed);
            if bytes != 0 {
                self.wchar.fetch_add(bytes, Relaxed);
            }
        }
    }
    #[inline]
    pub fn complete_return(&self, number: u32, position: u64, raw: u64) {
        let result = if raw >= (-4095i64) as u64 {
            Err(raw.wrapping_neg() as u32)
        } else {
            Ok(raw)
        };
        self.charge(number, position, result);
    }
    pub fn snapshot(&self) -> IoUsage {
        IoUsage {
            rchar: self.rchar.load(Relaxed),
            wchar: self.wchar.load(Relaxed),
            syscr: self.syscr.load(Relaxed),
            syscw: self.syscw.load(Relaxed),
        }
    }
}

#[derive(Clone, Copy, Default)]
pub struct Usage {
    pub io: IoUsage,
    pub cpu: Duration,
    pub peak_bytes: usize,
}
impl Usage {
    pub fn include(&mut self, other: Self) {
        self.include_thread(other.cpu, other.io);
        self.peak_bytes = self.peak_bytes.max(other.peak_bytes);
    }
    pub(crate) fn include_thread(&mut self, cpu: Duration, io: IoUsage) {
        self.io.include(io);
        self.cpu = self.cpu.saturating_add(cpu);
    }
    pub fn encode(self) -> [u8; 144] {
        rusage_bytes(self.cpu, self.peak_bytes)
    }
}
pub(crate) fn rusage_bytes(cpu: Duration, peak_bytes: usize) -> [u8; 144] {
    // timeval utime/stime, followed by fourteen signed long counters.
    // The virtual execution clock currently attributes CPU time to utime.
    let mut bytes = [0; 144];
    bytes[..8].copy_from_slice(&cpu.as_secs().to_le_bytes());
    bytes[8..16].copy_from_slice(&u64::from(cpu.subsec_micros()).to_le_bytes());
    bytes[32..40].copy_from_slice(&((peak_bytes / 1024) as u64).to_le_bytes());
    bytes
}
pub fn ticks(time: Duration) -> u64 {
    (time.as_millis() / 10) as u64
}
pub fn times_bytes(own: Duration, children: Duration) -> [u8; 32] {
    let mut bytes = [0; 32];
    bytes[..8].copy_from_slice(&ticks(own).to_le_bytes());
    bytes[16..24].copy_from_slice(&ticks(children).to_le_bytes());
    bytes
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Scope {
    Children,
    Process,
    Thread,
}
impl Scope {
    pub fn parse(who: i32) -> Result<Self, u32> {
        match who {
            -1 => Ok(Self::Children),
            0 => Ok(Self::Process),
            1 => Ok(Self::Thread),
            _ => Err(22),
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn io_counts_operations_and_only_transferred_bytes() {
        let io = TaskIo::default();
        io.charge(63, 0, Ok(0));
        io.charge(63, 0, Err(9));
        io.charge(65, 0, Err(9));
        io.charge(68, 0, Ok(7));
        io.charge(71, 0, Ok(5));
        io.charge(69, u64::MAX, Err(22));
        io.charge(286, u64::MAX, Ok(11));
        let got = io.snapshot();
        assert_eq!((got.syscr, got.rchar, got.syscw, got.wchar), (4, 16, 2, 12));
    }
}
