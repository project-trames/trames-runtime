// SPDX-License-Identifier: GPL-3.0-or-later
//! ARM64 Linux resource usage from the guest execution clock and resident mm.
use super::{ticks, times_bytes, Scope, TaskIo, Usage};
use crate::{children::Children, signal::IoTask};
use std::time::Duration;
use trames_memory::CpuMemory;
use trames_vfs::Errno;

impl TaskIo {
    #[inline]
    pub fn complete(&self, number: u32, position: u64, result: Result<u64, Errno>) {
        self.charge(number, position, result.map_err(|e| e.0))
    }
}
impl Usage {
    pub fn write(self, memory: &mut impl CpuMemory, address: u64) -> Result<(), Errno> {
        crate::user_copy::write_bytes(memory, address, &self.encode()).map_err(|_| Errno(14))
    }
}
pub fn getrusage(
    task: &IoTask,
    children: &Children,
    who: i32,
    address: u64,
    memory: &mut impl CpuMemory,
) -> Result<u64, Errno> {
    observe(task, children, Scope::parse(who).map_err(Errno)?).write(memory, address)?;
    Ok(0)
}
pub(crate) fn observe(task: &IoTask, children: &Children, who: Scope) -> Usage {
    match who {
        Scope::Children => children.usage(),
        Scope::Process | Scope::Thread => {
            let group = task.lifecycle();
            let cpu = if who == Scope::Thread {
                task.proc_view.elapsed()
            } else {
                group.cpu_time()
            };
            Usage {
                io: Default::default(),
                cpu,
                peak_bytes: group.image_peak().max(
                    task.proc_view
                        .memory_report()
                        .map_or(0, |mm| mm.peak_resident_bytes()),
                ),
            }
        }
    }
}

/// ARM64 USER_HZ is 100. The return clock and the four tms fields share this
/// unit. A null output pointer requests only the elapsed tick count.
pub fn times(
    task: &IoTask,
    children: &Children,
    elapsed: Duration,
    address: u64,
    memory: &mut impl CpuMemory,
) -> Result<u64, Errno> {
    if address != 0 {
        crate::user_copy::write_bytes(
            memory,
            address,
            &times_bytes(task.lifecycle().cpu_time(), children.usage().cpu),
        )
        .map_err(|_| Errno(14))?;
    }
    Ok(ticks(elapsed))
}
pub fn times_since(
    task: &IoTask,
    children: &Children,
    started: std::time::Instant,
    address: u64,
    memory: &mut impl CpuMemory,
) -> Result<u64, Errno> {
    times(task, children, Duration::ZERO, address, memory)?;
    Ok(ticks(started.elapsed()))
}
