// SPDX-License-Identifier: GPL-3.0-or-later
//! Timer policy over elapsed time supplied by the clock owner. CPU and wall
//! clocks must not drift when several periods expire before delivery.
use core::time::Duration;
mod counter;
pub use counter::CounterEpoch;
pub mod deadline;
pub mod sleep;

pub fn timespec_duration(bytes: [u8; 16]) -> Result<Duration, u32> {
    let sec = u64::from_le_bytes(bytes[..8].try_into().unwrap());
    let ns = u64::from_le_bytes(bytes[8..].try_into().unwrap());
    if sec > i64::MAX as u64 || ns >= 1_000_000_000 {
        return Err(22);
    }
    Ok(Duration::new(sec, ns as u32))
}

#[cfg(feature = "guest-amd64")]
pub fn alarm_remaining(left: Duration) -> u64 {
    // Linux alarm_setitimer rounds to the nearest second, but a nonzero
    // subsecond remainder must never report zero. The result is unsigned int.
    u64::from(
        (left.as_secs()
            + u64::from(
                (left.as_secs() == 0 && !left.is_zero()) || left.subsec_nanos() >= 500_000_000,
            )) as u32,
    )
}
/// A one-shot disarms. An exact period boundary advances to the next tick.
pub fn period_remaining(elapsed: Duration, interval: Duration) -> Option<Duration> {
    let period = interval.as_nanos();
    if period == 0 {
        return None;
    }
    let ns = period - elapsed.as_nanos() % period;
    Some(Duration::new(
        (ns / 1_000_000_000) as u64,
        (ns % 1_000_000_000) as u32,
    ))
}

pub fn overrun(elapsed: Duration, interval: Duration) -> i32 {
    let extra = elapsed
        .as_nanos()
        .checked_div(interval.as_nanos())
        .unwrap_or(0);
    extra.min(i32::MAX as u128) as i32
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn overdue_periods_keep_phase_and_saturate_the_overrun() {
        let ns = Duration::from_nanos;
        assert_eq!(period_remaining(ns(21), Duration::ZERO), None);
        assert_eq!(overrun(ns(21), Duration::ZERO), 0);
        assert_eq!(period_remaining(ns(20), ns(10)), Some(ns(10)));
        assert_eq!(period_remaining(ns(21), ns(10)), Some(ns(9)));
        assert_eq!(overrun(ns(21), ns(10)), 2);
        assert_eq!(overrun(Duration::MAX, ns(1)), i32::MAX);
    }
}
