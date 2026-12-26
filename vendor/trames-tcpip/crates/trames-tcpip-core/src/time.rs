//! Monotonic protocol time. Wall-clock arrival timestamps travel separately.
pub use core::time::Duration;
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Instant(u64);
impl Instant {
    pub const ZERO: Self = Self(0);
    pub const fn from_millis(millis: u64) -> Self {
        Self(millis)
    }
    pub const fn total_millis(self) -> u64 {
        self.0
    }
    pub fn elapsed_since(self, other: Self) -> Duration {
        Duration::from_millis(self.0.saturating_sub(other.0))
    }
}
impl core::ops::Add<Duration> for Instant {
    type Output = Self;
    fn add(self, d: Duration) -> Self {
        let ms = d.as_nanos().div_ceil(1_000_000);
        Self(self.0.saturating_add(u64::try_from(ms).unwrap_or(u64::MAX)))
    }
}
impl core::ops::Sub for Instant {
    type Output = Duration;
    fn sub(self, t: Self) -> Duration {
        self.elapsed_since(t)
    }
}
