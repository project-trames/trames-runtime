// SPDX-License-Identifier: GPL-3.0-or-later
//! Immutable relationship between one hardware counter, monotonic time and
//! the wall sample at boot. Read the counter once for each clock sample.
use core::time::Duration;

const SECOND: u64 = 1_000_000_000;

pub struct CounterEpoch {
    start: u64,
    hz: u64,
    wall_ns: u64,
}

impl CounterEpoch {
    /// The fractional products in both directions must fit in one word.
    pub fn new(start: u64, hz: u64, wall_ns: u64) -> Option<Self> {
        (1..=u64::MAX / SECOND)
            .contains(&hz)
            .then_some(Self { start, hz, wall_ns })
    }

    pub fn origin(&self) -> u64 {
        self.start
    }

    pub fn resolution(&self) -> Duration {
        Duration::from_nanos(SECOND.div_ceil(self.hz))
    }

    #[inline]
    pub fn counter_ns(&self, ticks: u64) -> u64 {
        let seconds = ticks / self.hz;
        let partial = (ticks % self.hz) * SECOND / self.hz;
        seconds.saturating_mul(SECOND).saturating_add(partial)
    }

    #[inline]
    pub fn elapsed_ns(&self, counter: u64) -> u64 {
        self.counter_ns(counter.wrapping_sub(self.start))
    }

    pub fn realtime(&self, elapsed_ns: u64) -> Duration {
        Duration::from_nanos(self.wall_ns.saturating_add(elapsed_ns))
    }

    pub fn sample(&self, counter: u64, wall: bool) -> Duration {
        let elapsed = self.elapsed_ns(counter);
        if wall {
            self.realtime(elapsed)
        } else {
            Duration::from_nanos(elapsed)
        }
    }

    /// Round up to avoid delivering a timer before the requested instant.
    /// Keep overflow visible so the caller can apply its own timeout policy.
    pub fn checked_after(&self, origin: u64, delay: Duration) -> Option<u64> {
        let partial = (u64::from(delay.subsec_nanos()) * self.hz).div_ceil(SECOND);
        origin
            .checked_add(delay.as_secs().checked_mul(self.hz)?)?
            .checked_add(partial)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversion_preserves_counter_wrap_fraction_and_wall_origin() {
        assert!(CounterEpoch::new(0, 0, 0).is_none());
        let epoch = CounterEpoch::new(u64::MAX - 1, 3, 77).unwrap();
        assert_eq!(epoch.origin(), u64::MAX - 1);
        assert_eq!(epoch.resolution(), Duration::from_nanos(333_333_334));
        assert_eq!(epoch.sample(0, false), Duration::from_nanos(666_666_666));
        assert_eq!(epoch.sample(1, true), Duration::from_nanos(SECOND + 77));
        assert_eq!(
            epoch.checked_after(10, Duration::from_nanos(333_333_334)),
            Some(12)
        );
        assert_eq!(epoch.checked_after(10, Duration::ZERO), Some(10));
        assert_eq!(epoch.checked_after(u64::MAX, Duration::from_nanos(1)), None);
        assert_eq!(epoch.checked_after(0, Duration::MAX), None);
        assert_eq!(epoch.counter_ns(u64::MAX), u64::MAX);
        assert_eq!(epoch.realtime(u64::MAX), Duration::from_nanos(u64::MAX));
    }

    #[test]
    fn deadlines_are_the_first_tick_at_or_after_the_requested_time() {
        for hz in [
            1,
            3,
            24_000_000,
            1_000_000_000,
            3_200_000_001,
            u64::MAX / SECOND,
        ] {
            let epoch = CounterEpoch::new(100, hz, 0).unwrap();
            for ns in [1, 41, 42, 999_999_999, SECOND, SECOND + 1, 912_345_678_912] {
                let at = epoch.checked_after(100, Duration::from_nanos(ns)).unwrap();
                assert!(epoch.elapsed_ns(at) >= ns);
                assert!(epoch.elapsed_ns(at - 1) < ns);
            }
        }
    }
}
