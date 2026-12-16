// SPDX-License-Identifier: GPL-3.0-or-later
//! Process limits shared by syscall dispatch and procfs.
pub const DEFAULT_STACK: u64 = 8 << 20;
pub const MESSAGE_QUEUE_BYTES: u64 = 819_200;
/// Current mutable pairs from one original process-limit transaction.
#[derive(Clone, Copy, Debug)]
pub struct MutableLimits(pub [(u64, u64); 11]);
impl MutableLimits {
    pub fn index(resource: u64) -> Option<usize> {
        match resource {
            1 => Some(0),
            4 => Some(1),
            7 => Some(2),
            13 => Some(3),
            2 => Some(4),
            9 => Some(5),
            8 => Some(6),
            12 => Some(7),
            0 => Some(8),
            3 => Some(9),
            6 => Some(10),
            _ => None,
        }
    }

    pub fn get(&self, resource: u64) -> Option<(u64, u64)> {
        // Before the first explicit NPROC change, report the session's
        // dynamic task ceiling, including later threads-max updates.
        Self::index(resource)
            .map(|index| self.0[index])
            .filter(|pair| resource != 6 || *pair != (u64::MAX, u64::MAX))
    }
}
#[derive(Clone, Copy)]
pub struct FixedLimits {
    pub address_space: u64,
    pub stack: u64,
    pub tasks: u64,
}
impl FixedLimits {
    pub fn value(self, resource: u64) -> Result<u64, u32> {
        Ok(match resource {
            0 | 1 | 8 | 10 | 15 => u64::MAX,
            2 | 5 | 9 => self.address_space,
            3 => self.stack,
            4 | 14 => 0,
            12 => MESSAGE_QUEUE_BYTES,
            13 => 40,
            6 => self.tasks,
            7 => crate::MAX_FDS as u64,
            11 => 64,
            _ => return Err(22),
        })
    }
}
