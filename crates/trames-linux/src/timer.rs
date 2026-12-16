// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared timerfd ABI over retained timers, including worker-created resources.
use core::time::Duration;
use trames_memory::CpuMemory;
use trames_shared::{time::Instant, time::SystemTime, time::UNIX_EPOCH};
use trames_vfs::{Errno, TimerFd};

pub(crate) fn restore_ticks(
    timer: &TimerFd,
    address: u64,
    memory: &impl CpuMemory,
) -> Result<u64, Errno> {
    // Import before taking the timer lock. The resumable reader owns any
    // already accepted prefix and keeps the original descriptor on retry.
    let bytes = memory.read_array::<8>(address).map_err(|_| Errno(14))?;
    timer.set_ticks(u64::from_le_bytes(bytes))
}

pub(crate) fn duration(memory: &impl CpuMemory, address: u64) -> Result<Duration, Errno> {
    let sec = memory.read_u64(address).map_err(|_| Errno(14))?;
    let ns = memory
        .read_u64(address.checked_add(8).ok_or(Errno(14))?)
        .map_err(|_| Errno(14))?;
    if sec > i64::MAX as u64 || ns >= 1_000_000_000 {
        return Err(Errno(22));
    }
    Ok(Duration::new(sec, ns as u32))
}
pub fn timerfd_control(
    timer: &TimerFd,
    number: u32,
    a: [u64; 6],
    memory: &mut impl CpuMemory,
    started: Instant,
) -> Result<u64, Errno> {
    timerfd_control_with_boot(timer, number, a, memory, started, None)
}
pub fn timerfd_control_with_boot(
    timer: &TimerFd,
    number: u32,
    a: [u64; 6],
    memory: &mut impl CpuMemory,
    started: Instant,
    boot: Option<trames_shared::boottime::Boottime>,
) -> Result<u64, Errno> {
    let output = if number == 87 { a[1] } else { a[3] };
    let new = timerfd_input(number, a, memory)?;
    let bytes = timerfd_update(timer, new, started, boot)?;
    if number == 87 || output != 0 {
        crate::time_read::copy_bytes(memory, output, &bytes)?;
    }
    Ok(0)
}
pub(crate) use trames_vfs::timerfd::TimerFdInput;
pub(crate) fn timerfd_input(
    number: u32,
    a: [u64; 6],
    memory: &impl CpuMemory,
) -> Result<Option<TimerFdInput>, Errno> {
    if number != 86 {
        return Ok(None);
    }
    // get_itimerspec64 precedes flags, duration validation and fdget. Read the
    // whole descriptor before interpreting either timespec.
    let bytes = memory.read_array::<32>(a[2]).map_err(|_| Errno(14))?;
    TimerFdInput::decode(a[1] as u32, &bytes).map(Some)
}
pub(crate) fn timerfd_update(
    timer: &TimerFd,
    input: Option<TimerFdInput>,
    started: Instant,
    boot: Option<trames_shared::boottime::Boottime>,
) -> Result<[u8; 32], Errno> {
    let new = input
        .map(|input| {
            let sample = || {
                if matches!(timer.clock, 0 | 8) {
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map_err(|_| Errno(5))
                } else if matches!(timer.clock, 7 | 9) {
                    Ok(boot.map_or_else(|| started.elapsed(), |b| b.elapsed()))
                } else {
                    Ok(timer
                        .monotonic
                        .now()
                        .saturating_duration_since(timer.monotonic.epoch(started)))
                }
            };
            input.resolve(timer.clock, sample, |delay| {
                timer.monotonic.now().checked_add(delay)
            })
        })
        .transpose()?;
    let (interval, remaining) = timer.update_program(new)?;
    Ok(trames_vfs::timerfd::encode(interval, remaining))
}
