// SPDX-License-Identifier: GPL-3.0-or-later
//! One TSC epoch for this boot. Clock conversion and timeouts stay in Guest.
use super::{schedule, user, Frame};
use core::{
    arch::asm,
    cell::RefCell,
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
static WALL: AtomicU64 = AtomicU64::new(0);

fn counter() -> u64 {
    let (lo, hi): (u32, u32);
    // SAFETY: both CPUs share an invariant TSC for this run. Order the
    // sample after preceding work, including timespec import.
    unsafe {
        asm!("lfence", "rdtsc", out("eax") lo, out("edx") hi, options(nostack, preserves_flags))
    }
    u64::from(hi) << 32 | u64::from(lo)
}

pub fn init() {
    // SAFETY: immutable supervisor-only boot record. No migration or host
    // wall-clock adjustments during this fixed-memory boot profile.
    let (hz, wall) = unsafe {
        (
            (0x11f038 as *const u64).read(),
            (0x11f040 as *const u64).read(),
        )
    };
    if hz == 0 || hz > u64::MAX / SECOND || wall == 0 {
        super::finish(0xbadc);
    }
    HZ.store(hz, Relaxed);
    WALL.store(wall, Relaxed);
    START.store(counter(), Relaxed);
}

pub fn now() -> u64 {
    let delta = counter().wrapping_sub(START.load(Relaxed));
    let hz = HZ.load(Relaxed);
    delta / hz * SECOND + (delta % hz) * SECOND / hz
}

fn realtime(elapsed: u64) -> Duration {
    Duration::from_nanos(WALL.load(Relaxed).saturating_add(elapsed))
}

#[unsafe(no_mangle)]
pub fn trames_guest_clock(wall: bool) -> Duration {
    let elapsed = now();
    if wall {
        realtime(elapsed)
    } else {
        Duration::from_nanos(elapsed)
    }
}

pub fn deadline(timeout: Timeout) -> Result<u64, u32> {
    let at = now();
    timeout.resolve(
        || 0,
        || at,
        || Ok(realtime(at)),
        |origin, delay| origin.checked_add(delay.as_nanos().try_into().ok()?),
    )
}

pub fn get(clock: u32, address: u64) -> Result<u64, u32> {
    use trames_kernel::time::{Instant, SystemTime, UNIX_EPOCH};
    let value = match clock {
        0 => SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("boot wall time is unsigned"),
        1 | 7 => Instant::now().since_boot(),
        _ => return Err(22),
    };
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&value.as_secs().to_le_bytes());
    bytes[8..].copy_from_slice(&u64::from(value.subsec_nanos()).to_le_bytes());
    user::write(address, &bytes)?;
    Ok(0)
}

pub fn sleep(number: u32, args: [u64; 6], frame: &mut Frame) -> schedule::Action {
    let result = Sleep::new(number, args).and_then(|mut call| {
        let request = call.progress(user::read).map_err(|error| match error {
            Failure::Error(code) => code,
            Failure::Page(never) => match never {},
        })?;
        let timeout = match (request.clock, request.absolute) {
            (Clock::Process, _) => return Err(38),
            (_, false) => Timeout::Relative(request.value),
            (Clock::Realtime, true) => Timeout::Realtime(request.value),
            _ => Timeout::Monotonic(request.value),
        };
        deadline(timeout)
    });
    frame.rax = match result {
        Err(code) => 0u64.wrapping_sub(u64::from(code)),
        Ok(at) if at <= now() => 0,
        Ok(at) => {
            register(at, Kind::Sleep);
            return schedule::Action::Park;
        }
    };
    schedule::Action::Return
}

#[derive(Clone, Copy)]
pub enum Kind {
    Sleep,
    Futex(usize),
}

#[derive(Clone, Copy)]
struct Alarm {
    at: u64,
    owner: schedule::Key,
    kind: Kind,
}

// At most one blocked operation per task. Keep the earliest deadline at
// the front. Neither the timer interrupt nor cancellation allocates.
struct Timers(RefCell<[Option<Alarm>; schedule::TASKS]>);
// SAFETY: boot CPU only with IF clear. No borrow spans an idle instruction,
// callbacks into the wait object, or a task switch.
unsafe impl Sync for Timers {}
static TIMERS: Timers = Timers(RefCell::new([None; schedule::TASKS]));

pub fn register(at: u64, kind: Kind) {
    let owner = schedule::key();
    if super::smp::secondary() {
        // Resolve relative delays once, on entry. Transfer the absolute
        // deadline with the task, even if the boot CPU is descheduled.
        schedule::defer_alarm(owner, at, kind);
    } else {
        insert(owner, at, kind);
    }
}

pub fn insert(owner: schedule::Key, at: u64, kind: Kind) {
    let mut timers = TIMERS.0.borrow_mut();
    assert!(timers.last().unwrap().is_none());
    let i = timers.partition_point(|slot| slot.is_some_and(|v| v.at <= at));
    timers[i..].rotate_right(1);
    timers[i] = Some(Alarm { at, owner, kind });
}

pub fn cancel(owner: schedule::Key) {
    let mut timers = TIMERS.0.borrow_mut();
    let Some(i) = timers
        .iter()
        .position(|t| t.is_some_and(|t| t.owner == owner))
    else {
        // Untimed, or the deadline was consumed after a peer won.
        return;
    };
    timers[i] = None;
    timers[i..].rotate_left(1);
    // The earlier one-shot may still fire. It can only inspect the new head.
}

pub fn shutdown() {
    TIMERS.0.borrow_mut().fill(None);
}

fn next_task() -> Option<u64> {
    TIMERS.0.borrow()[0].map(|t| t.at)
}

pub fn next() -> Option<u64> {
    let task = next_task();
    #[cfg(elastic)]
    if let Some(limit) = super::anonymous::extent::deadline() {
        return Some(task.map_or(limit, |at| at.min(limit)));
    }
    task
}

pub fn expire() -> bool {
    let mut ready = false;
    #[cfg(elastic)]
    super::anonymous::extent::expire();
    while let Some(at) = next_task() {
        if at > now() {
            break;
        }
        let alarm = {
            let mut timers = TIMERS.0.borrow_mut();
            let alarm = timers[0].take().unwrap();
            timers.rotate_left(1);
            alarm
        };
        let code = match alarm.kind {
            Kind::Sleep => 0,
            Kind::Futex(shard) => {
                if !super::futex::timeout(shard, alarm.owner) {
                    continue;
                }
                (-110i64) as u64
            }
        };
        schedule::complete_wait(alarm.owner, code, false);
        ready = true;
    }
    ready
}
