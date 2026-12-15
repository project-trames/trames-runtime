// SPDX-License-Identifier: GPL-3.0-or-later
//! One timeout importer for owner and worker execution.
use super::*;
use core::time::Duration;
use trames_memory::CpuMemory;

pub(crate) use trames_kernel::files::uring::enter::raw_ktime;

pub(crate) struct HostedClock;
impl uring::request::Clock for HostedClock {
    type Instant = Instant;
    fn now(&self) -> Instant {
        Instant::now()
    }
    fn after(&self, base: Instant, duration: Duration) -> Option<Instant> {
        base.checked_add(duration)
    }
    fn realtime(&self, _: Instant) -> Result<Duration> {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| Errno(5))
    }
}

pub(crate) fn enter_deadline(
    a: [u64; 6],
    memory: &impl CpuMemory,
    clock: Instant,
) -> Result<Option<Instant>> {
    let a = crate::direct::uring::enter_args(a)?;
    if a[3] & 1 == 0 {
        return Ok(None);
    }
    let mut input = uring::enter::Arguments::default();
    let copy = |at, out: &mut [u8]| memory.read(at, out).map_err(|_| Errno(14));
    let descriptor = input.descriptor(&a, copy)?;
    let start = Instant::now();
    let params =
        uring::enter::Arguments::timers(descriptor, start.saturating_duration_since(clock));
    Ok(params.timing(0, |d| start.checked_add(d))?.next())
}
