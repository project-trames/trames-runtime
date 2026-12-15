// SPDX-License-Identifier: GPL-3.0-or-later
//! One virtual counter epoch per VM. Checkpoint restore keeps both
//! epochs and the absolute counter values used by CNTV_CVAL_EL0.
use super::{irq, memory, schedule};
use core::{
    arch::asm,
    convert::Infallible,
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    time::Duration,
};
use trames_kernel::{
    clock::sleep::{Clock, Sleep},
    futex::Timeout,
    user_access::Failure,
};

const SECOND: u64 = 1_000_000_000;
static START: AtomicU64 = AtomicU64::new(0);
static HZ: AtomicU64 = AtomicU64::new(0);

pub fn init() {
    let hz: u64;
    // SAFETY: the boot CPU initializes the epoch before publishing EL0 tasks.
    unsafe { asm!("mrs {}, cntfrq_el0", out(reg) hz, options(nostack)) }
    assert!((1..=u32::MAX as u64).contains(&hz));
    HZ.store(hz, Relaxed);
    START.store(irq::ticks(), Relaxed);
}

fn elapsed(now: u64) -> u64 {
    counter_ns(now - START.load(Relaxed))
}

pub(crate) fn counter_ns(delta: u64) -> u64 {
    let hz = HZ.load(Relaxed);
    delta / hz * SECOND + (delta % hz) * SECOND / hz
}

fn realtime(now: u64) -> Duration {
    // SAFETY: immutable supervisor-only boot record. The initial wall
    // sample remains unchanged when the runner restores the image.
    let wall = unsafe { (0x11f040 as *const u64).read() };
    Duration::from_nanos(wall.saturating_add(elapsed(now)))
}

// Return the clock and hardware counter from one sample. Absolute wall
// timers track the boot wall epoch, including already elapsed periods.
pub fn sample(clock: u32) -> (Duration, u64) {
    let now = irq::ticks();
    let value = match clock {
        0 | 8 => realtime(now),
        _ => Duration::from_nanos(elapsed(now)),
    };
    (value, now)
}

pub fn after(now: u64, delay: Duration) -> u64 {
    let hz = HZ.load(Relaxed);
    let fraction = (u64::from(delay.subsec_nanos()) * hz).div_ceil(SECOND);
    now.saturating_add(delay.as_secs().saturating_mul(hz))
        .saturating_add(fraction)
}

#[unsafe(no_mangle)]
pub fn trames_guest_clock(wall: bool) -> Duration {
    sample(if wall { 0 } else { 1 }).0
}

pub fn monotonic() -> Duration {
    trames_kernel::time::Instant::now().since_boot()
}

pub fn timestamp() -> [u64; 2] {
    let t = trames_kernel::time::SystemTime::now()
        .duration_since(trames_kernel::time::UNIX_EPOCH)
        .expect("boot wall time is unsigned");
    [t.as_secs(), t.subsec_nanos().into()]
}

pub fn file_now() -> trames_kernel::files::times::Stamp {
    timestamp().map(|x| x as i64)
}

pub fn deadline(timeout: Timeout) -> Result<u64, u32> {
    if !irq::enabled() {
        return Err(38);
    }
    let now = irq::ticks();
    let hz = HZ.load(Relaxed);
    timeout.resolve(
        || START.load(Relaxed),
        || now,
        || Ok(realtime(now)),
        |origin, delay| {
            // Round up. Zero is reserved for a disabled source.
            let partial = (u64::from(delay.subsec_nanos()) * hz).div_ceil(SECOND);
            Some(
                origin
                    .checked_add(delay.as_secs().checked_mul(hz)?)?
                    .checked_add(partial)?
                    .max(1),
            )
        },
    )
}

// Linux encoded CPU clocks use the complemented PID in bits 3..31.
// Selector 0 includes kernel time, 1 is virtual user time and 2 is
// scheduled time. Thread clocks are restricted to the current group.
fn cpu_clock(id: u32, resolution: bool) -> Result<Duration, u32> {
    let (target, thread, which) = match id {
        2 | 3 => (0, id == 3, 2),
        _ if (id as i32) < 0 && id & 3 != 3 => ((!id) >> 3, id & 4 != 0, id & 3),
        _ => return Err(22),
    };
    let usage = if thread {
        let slot = schedule::live(target).map_err(|_| 22u32)?;
        if !schedule::family::member(slot) {
            return Err(22);
        }
        super::interval::thread(slot)
    } else if target == 0 || (!resolution && target == schedule::current().tid) {
        super::interval::process(memory::bank()).own
    } else {
        schedule::family::cpu_usage(target).ok_or(22u32)?
    };
    Ok(if resolution {
        Duration::from_nanos(if which == 2 { 1 } else { 1_000_000 })
    } else if which == 1 {
        usage.user()
    } else {
        usage.cpu
    })
}

pub fn get(number: u32, clock: u32, address: u64) -> Result<u64, u32> {
    let value = if matches!(clock, 0 | 1 | 7) {
        if number == 114 {
            Duration::from_nanos(SECOND.div_ceil(HZ.load(Relaxed)))
        } else {
            sample(clock).0
        }
    } else if super::exec::enabled() {
        cpu_clock(clock, number == 114)?
    } else {
        return Err(22);
    };
    if number == 114 && address == 0 {
        return Ok(0);
    }
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&value.as_secs().to_le_bytes());
    bytes[8..].copy_from_slice(&u64::from(value.subsec_nanos()).to_le_bytes());
    memory::store(address, &bytes)?;
    Ok(0)
}

pub fn sleep(number: u32, args: [u64; 6]) -> Result<Option<u64>, u32> {
    let request = Sleep::new(number, args)?
        .progress::<Infallible>(|at, bytes| memory::read(at, bytes).map_err(Failure::Error))
        .map_err(|error| match error {
            Failure::Error(code) => code,
            Failure::Page(never) => match never {},
        })?;
    let at = deadline(match (request.clock, request.absolute) {
        (Clock::Process, _) => return Err(38),
        (_, false) => Timeout::Relative(request.value),
        (Clock::Realtime, true) => Timeout::Realtime(request.value),
        _ => Timeout::Monotonic(request.value),
    })?;
    if request.value.is_zero() || (request.absolute && at <= irq::ticks()) {
        return Ok(Some(0));
    }
    schedule::alarm(at, None);
    Ok(None)
}

pub fn timeofday(tv: u64, zone: u64) -> Result<u64, u32> {
    if tv != 0 {
        let now = realtime(irq::ticks());
        let mut out = [0; 16];
        out[..8].copy_from_slice(&now.as_secs().to_le_bytes());
        out[8..].copy_from_slice(&u64::from(now.subsec_micros()).to_le_bytes());
        memory::store(tv, &out)?;
    }
    if zone != 0 {
        memory::store(zone, &[0; 8])?;
    }
    Ok(0)
}
