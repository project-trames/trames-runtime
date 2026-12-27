//! Monotonic protocol time. Wall-clock arrival timestamps travel separately.
pub use core::time::Duration;
/// Microseconds from an arbitrary origin. Use the same origin for all queues
/// on an interface. Conversions and arithmetic saturate at the clock limits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Instant(u64);
impl Instant {
    pub const ZERO: Self = Self(0);
    pub const fn from_millis(millis: u64) -> Self {
        Self(millis.saturating_mul(1000))
    }
    pub const fn from_micros(micros: u64) -> Self {
        Self(micros)
    }
    /// Read an elapsed clock, truncating fractions of a microsecond.
    pub fn from_duration(elapsed: Duration) -> Self {
        Self(u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX))
    }
    /// Whole milliseconds. Round deadlines up on a coarser event loop
    /// with `at.total_micros().div_ceil(1000)`.
    pub const fn total_millis(self) -> u64 {
        self.0 / 1000
    }
    pub const fn total_micros(self) -> u64 {
        self.0
    }
    pub fn elapsed_since(self, other: Self) -> Duration {
        Duration::from_micros(self.0.saturating_sub(other.0))
    }
}
impl core::ops::Add<Duration> for Instant {
    type Output = Self;
    fn add(self, d: Duration) -> Self {
        // Never schedule a nonzero timeout in the current tick.
        let us = d.as_nanos().div_ceil(1000);
        Self(self.0.saturating_add(u64::try_from(us).unwrap_or(u64::MAX)))
    }
}
impl core::ops::Sub for Instant {
    type Output = Duration;
    fn sub(self, t: Self) -> Duration {
        self.elapsed_since(t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elapsed_reads_round_down_deadlines_round_up_and_never_wrap() {
        let t = Instant::from_duration(Duration::from_nanos(1_999_999));
        assert_eq!(t.total_micros(), 1999);
        assert_eq!(t.total_millis(), 1);
        let end = t + Duration::from_nanos(1);
        assert_eq!(end, Instant::from_millis(2));
        assert_eq!(t - end, Duration::ZERO);
        assert_eq!(end - t, Duration::from_micros(1));
        let max = Instant::from_micros(u64::MAX);
        assert_eq!(Instant::from_millis(u64::MAX), max);
        assert_eq!(t + Duration::MAX, max);
        assert_eq!(Instant::from_duration(Duration::MAX), max);
    }
}
