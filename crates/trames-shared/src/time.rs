// SPDX-License-Identifier: GPL-3.0-or-later
//! Clock values used by the kernel. Session suspension and timer policy remain
//! with their original owners. These are the underlying platform samples.
#[cfg(not(feature = "hosted"))]
pub use guest::{Instant, SystemTime, SystemTimeError, UNIX_EPOCH};
#[cfg(feature = "hosted")]
pub use std::time::{Instant, SystemTime, SystemTimeError, UNIX_EPOCH};

/// Unix wall time for packet metadata. Protocol timers use Instant separately.
#[inline]
pub fn unix_nanos() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .min(u128::from(u64::MAX)) as u64
}

#[cfg(not(feature = "hosted"))]
mod guest {
    use core::{
        fmt,
        ops::{Add, AddAssign, Sub, SubAssign},
        time::Duration,
    };

    // One statically linked provider per image. Both sides use the same Rust
    // toolchain and target. No host pointer or clock state lives in this crate.
    unsafe extern "Rust" {
        safe fn trames_guest_clock(wall: bool) -> Duration;
    }

    // Signed seconds allow deadlines before boot and wall times before 1970.
    // The difference between any two values fits in Duration.
    const NS: i128 = 1_000_000_000;
    const LIMIT: i128 = (i64::MAX as i128 + 1) * NS;
    fn span(nanos: i128) -> Duration {
        debug_assert!(nanos >= 0);
        Duration::new((nanos / NS) as u64, (nanos % NS) as u32)
    }
    macro_rules! clock {
        ($name:ident, $wall:literal) => {
            #[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
            pub struct $name(i128);
            impl $name {
                pub fn now() -> Self {
                    Self(0)
                        .checked_add(trames_guest_clock($wall))
                        .expect("clock out of range")
                }
                pub fn checked_add(self, by: Duration) -> Option<Self> {
                    let next = self.0 + by.as_nanos() as i128;
                    (next < LIMIT).then_some(Self(next))
                }
                pub fn checked_sub(self, by: Duration) -> Option<Self> {
                    let next = self.0 - by.as_nanos() as i128;
                    (next >= -LIMIT).then_some(Self(next))
                }
            }
            impl Add<Duration> for $name {
                type Output = Self;
                fn add(self, by: Duration) -> Self {
                    self.checked_add(by).expect("clock overflow")
                }
            }
            impl AddAssign<Duration> for $name {
                fn add_assign(&mut self, by: Duration) {
                    *self = *self + by;
                }
            }
            impl Sub<Duration> for $name {
                type Output = Self;
                fn sub(self, by: Duration) -> Self {
                    self.checked_sub(by).expect("clock underflow")
                }
            }
            impl SubAssign<Duration> for $name {
                fn sub_assign(&mut self, by: Duration) {
                    *self = *self - by;
                }
            }
        };
    }
    clock!(Instant, false);
    clock!(SystemTime, true);

    impl Instant {
        pub fn checked_duration_since(self, earlier: Self) -> Option<Duration> {
            (self >= earlier).then(|| span(self.0 - earlier.0))
        }
        pub fn saturating_duration_since(self, earlier: Self) -> Duration {
            self.checked_duration_since(earlier).unwrap_or_default()
        }
        pub fn duration_since(self, earlier: Self) -> Duration {
            self.saturating_duration_since(earlier)
        }
        pub fn elapsed(self) -> Duration {
            Self::now() - self
        }
        pub fn since_boot(self) -> Duration {
            self - Self(0)
        }
    }
    impl Sub for Instant {
        type Output = Duration;
        fn sub(self, earlier: Self) -> Duration {
            self.duration_since(earlier)
        }
    }
    pub const UNIX_EPOCH: SystemTime = SystemTime(0);
    impl SystemTime {
        pub const UNIX_EPOCH: Self = UNIX_EPOCH;
        pub fn duration_since(self, earlier: Self) -> Result<Duration, SystemTimeError> {
            if self < earlier {
                Err(SystemTimeError(span(earlier.0 - self.0)))
            } else {
                Ok(span(self.0 - earlier.0))
            }
        }
        pub fn elapsed(self) -> Result<Duration, SystemTimeError> {
            Self::now().duration_since(self)
        }
    }
    #[derive(Clone, Debug)]
    pub struct SystemTimeError(Duration);
    impl SystemTimeError {
        pub fn duration(&self) -> Duration {
            self.0
        }
    }
    impl fmt::Display for SystemTimeError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("second time provided was later than self")
        }
    }
    impl core::error::Error for SystemTimeError {}

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn differences_keep_the_sign_and_check_bounds() {
            let tick = Duration::from_nanos(1);
            let t = Instant(0);
            assert_eq!((t - tick).checked_duration_since(t), None);
            assert_eq!((t - tick) - t, Duration::ZERO);
            assert_eq!(t - (t - tick), tick);
            assert_eq!(Instant(LIMIT - 1).checked_add(tick), None);
            assert_eq!(Instant(-LIMIT).checked_sub(tick), None);
            assert_eq!(Instant(LIMIT - 1) - Instant(-LIMIT), Duration::MAX);
            assert_eq!(
                (UNIX_EPOCH - tick)
                    .duration_since(UNIX_EPOCH)
                    .unwrap_err()
                    .duration(),
                tick
            );
            assert_eq!(UNIX_EPOCH.duration_since(UNIX_EPOCH - tick).unwrap(), tick);
        }
    }
}
