// SPDX-License-Identifier: GPL-3.0-or-later
//! Task accounting and Linux 64-bit rusage/tms representations.
use crate::files::Errno;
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
/// Capture the normalized operation before the result overwrites the
/// register bank. Only positioned operations need to read the offset.
#[must_use]
pub enum IoEntry {
    ScalarRead,
    ScalarWrite,
    VectorRead,
    VectorWrite,
    Transfer,
}
impl IoEntry {
    #[inline]
    pub fn capture(number: u32, position: impl FnOnce() -> u64) -> Option<Self> {
        match number {
            63 => Some(Self::ScalarRead),
            64 => Some(Self::ScalarWrite),
            65 => Some(Self::VectorRead),
            66 => Some(Self::VectorWrite),
            67..=70 | 286..=287 => {
                let offset = position() as i64;
                if offset < 0 && !(number >= 286 && offset == -1) {
                    return None;
                }
                Some(match number {
                    67 => Self::ScalarRead,
                    68 => Self::ScalarWrite,
                    69 | 286 => Self::VectorRead,
                    _ => Self::VectorWrite,
                })
            }
            71 | 285 => Some(Self::Transfer),
            _ => None,
        }
    }
    #[inline]
    pub fn complete_return(self, task: &TaskIo, raw: u64) {
        self.complete(task, Errno::decode_return(raw));
    }
    #[inline]
    fn complete(self, task: &TaskIo, result: Result<u64, Errno>) {
        let (read, write) = match self {
            // Scalar operations reject bad descriptors and unseekable
            // positioned accesses before entering vfs_read/vfs_write.
            Self::ScalarRead | Self::ScalarWrite if matches!(result, Err(Errno(9 | 29))) => return,
            Self::ScalarRead | Self::VectorRead => (true, false),
            Self::ScalarWrite | Self::VectorWrite => (false, true),
            Self::Transfer if result.is_ok() => (true, true),
            Self::Transfer => return,
        };
        let bytes = result.unwrap_or(0);
        if read {
            task.syscr.fetch_add(1, Relaxed);
            if bytes != 0 {
                task.rchar.fetch_add(bytes, Relaxed);
            }
        }
        if write {
            task.syscw.fetch_add(1, Relaxed);
            if bytes != 0 {
                task.wchar.fetch_add(bytes, Relaxed);
            }
        }
    }
}

impl TaskIo {
    /// Charge a terminal operation to its original task. A retained retry
    /// supplies its saved arguments instead of reading the live CPU bank.
    #[inline]
    pub fn complete(&self, number: u32, position: u64, result: Result<u64, Errno>) {
        if let Some(entry) = IoEntry::capture(number, || position) {
            entry.complete(self, result);
        }
    }
    #[inline]
    pub fn charge(&self, number: u32, position: u64, result: Result<u64, u32>) {
        self.complete(number, position, result.map_err(Errno));
    }
    #[inline]
    pub fn complete_return(&self, number: u32, position: u64, raw: u64) {
        if let Some(entry) = IoEntry::capture(number, || position) {
            entry.complete_return(self, raw);
        }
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
    /// Total execution time. Backends with separate EL1 samples also
    /// supply the system component. It is already included in cpu.
    pub cpu: Duration,
    pub system: Duration,
    pub minor: u64,
    pub major: u64,
    pub read_bytes: u64,
    pub written_bytes: u64,
    pub voluntary: u64,
    pub involuntary: u64,
    pub peak_bytes: usize,
}
impl Usage {
    pub fn write(
        self,
        memory: &mut impl trames_memory::CpuMemory,
        address: u64,
    ) -> Result<(), Errno> {
        crate::user_copy::write_bytes(memory, address, &self.encode()).map_err(|_| Errno(14))
    }
}

impl Usage {
    pub fn include(&mut self, other: Self) {
        self.include_thread(other.cpu, other.io);
        self.system = self.system.saturating_add(other.system);
        self.minor = self.minor.saturating_add(other.minor);
        self.major = self.major.saturating_add(other.major);
        self.read_bytes = self.read_bytes.saturating_add(other.read_bytes);
        self.written_bytes = self.written_bytes.saturating_add(other.written_bytes);
        self.voluntary = self.voluntary.saturating_add(other.voluntary);
        self.involuntary = self.involuntary.saturating_add(other.involuntary);
        self.peak_bytes = self.peak_bytes.max(other.peak_bytes);
    }
    pub(crate) fn include_thread(&mut self, cpu: Duration, io: IoUsage) {
        self.io.include(io);
        self.cpu = self.cpu.saturating_add(cpu);
    }
    pub fn user(&self) -> Duration {
        self.cpu.saturating_sub(self.system)
    }
    pub fn encode(self) -> [u8; 144] {
        // Linux LP64 timeval fields, then fourteen long counters. The
        // obsolete integral memory, swap, IPC and signal fields stay zero.
        let mut bytes = [0; 144];
        let user = self.user();
        for (index, value) in [
            (0, user.as_secs()),
            (1, u64::from(user.subsec_micros())),
            (2, self.system.as_secs()),
            (3, u64::from(self.system.subsec_micros())),
            (4, (self.peak_bytes / 1024) as u64),
            (8, self.minor),
            (9, self.major),
            (11, self.read_bytes >> 9),
            (12, self.written_bytes >> 9),
            (16, self.voluntary),
            (17, self.involuntary),
        ] {
            bytes[index * 8..index * 8 + 8].copy_from_slice(&value.to_le_bytes());
        }
        bytes
    }
    pub fn times(&self, children: &Self) -> [u8; 32] {
        encode_times([self.user(), self.system, children.user(), children.system])
    }
}
pub fn ticks(time: Duration) -> u64 {
    (time.as_millis() / 10) as u64
}
pub fn times_bytes(own: Duration, children: Duration) -> [u8; 32] {
    encode_times([own, Duration::ZERO, children, Duration::ZERO])
}

fn encode_times(values: [Duration; 4]) -> [u8; 32] {
    let mut bytes = [0; 32];
    for (chunk, value) in bytes.chunks_exact_mut(8).zip(values) {
        chunk.copy_from_slice(&ticks(value).to_le_bytes());
    }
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
    fn accumulate_cpu_blocks_and_peak_across_generations() {
        let mut own = Usage {
            cpu: Duration::from_millis(120),
            system: Duration::from_millis(20),
            peak_bytes: 8192,
            minor: 1,
            read_bytes: 511,
            ..Default::default()
        };
        let child = Usage {
            cpu: Duration::from_millis(60),
            system: Duration::from_millis(30),
            peak_bytes: 4096,
            minor: 2,
            major: 4,
            read_bytes: 513,
            written_bytes: 1023,
            voluntary: 7,
            involuntary: 8,
            ..Default::default()
        };
        let words = |bytes: &[u8]| {
            bytes
                .chunks_exact(8)
                .map(|s| u64::from_le_bytes(s.try_into().unwrap()))
                .collect::<Vec<_>>()
        };
        assert_eq!(words(&own.times(&child)), [10, 2, 3, 3]);
        own.include(child);
        assert_eq!(
            words(&own.encode()),
            [0, 130000, 0, 50000, 8, 0, 0, 0, 3, 4, 0, 2, 1, 0, 0, 0, 7, 8]
        );
    }
    #[test]
    fn result_register_and_retained_calls_have_the_same_terminal_counts() {
        for (raw, expected) in [
            (0, Ok(0)),
            (7, Ok(7)),
            (u64::MAX, Err(Errno(1))),
            ((-9i64) as u64, Err(Errno(9))),
            ((-29i64) as u64, Err(Errno(29))),
            ((-4095i64) as u64, Err(Errno(4095))),
            ((-4096i64) as u64, Ok((-4096i64) as u64)),
        ] {
            assert_eq!(Errno::decode_return(raw), expected);
            for number in [63, 64, 65, 66, 67, 68, 69, 70, 71, 285, 286, 287] {
                let cpu = TaskIo::default();
                let saved = TaskIo::default();
                cpu.complete_return(number, 0, raw);
                saved.complete(number, 0, expected);
                let a = cpu.snapshot();
                let b = saved.snapshot();
                assert_eq!(
                    (a.rchar, a.wchar, a.syscr, a.syscw),
                    (b.rchar, b.wchar, b.syscr, b.syscw)
                );
                if expected.is_err() {
                    assert_eq!((a.rchar, a.wchar), (0, 0));
                }
            }
        }
    }

    #[test]
    fn capture_reads_only_meaningful_offsets_and_handles_v2_current_position() {
        for n in 0..=512 {
            match n {
                63..=66 | 71 | 285 => assert!(IoEntry::capture(n, || panic!()).is_some()),
                67..=70 | 286..=287 => {
                    assert!(IoEntry::capture(n, || 0).is_some());
                    assert!(IoEntry::capture(n, || u64::MAX - 1).is_none());
                    assert_eq!(IoEntry::capture(n, || u64::MAX).is_some(), n >= 286);
                }
                _ => assert!(IoEntry::capture(n, || panic!()).is_none()),
            }
        }
    }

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
