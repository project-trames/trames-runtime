// SPDX-License-Identifier: GPL-3.0-or-later
//! Host continuous time includes sleep; Linux MONOTONIC keeps its existing Instant.
use crate::time::Instant;
use core::time::Duration;
#[derive(Clone, Copy)]
pub struct Boottime {
    origin: Duration,
    #[cfg(feature = "hosted")]
    started: Instant,
}
impl Default for Boottime {
    fn default() -> Self {
        Self::from_start(Instant::now())
    }
}
impl Boottime {
    pub fn from_start(started: Instant) -> Self {
        // Both guest clocks use the same counter. An independent calibration
        // would charge its sampling latency against every BOOTTIME read.
        #[cfg(not(feature = "hosted"))]
        let origin = started.since_boot();
        // Sample continuous first so the adjustment includes the elapsed
        // interval up to that reading, even if the clocks use different epochs.
        #[cfg(feature = "hosted")]
        let origin = continuous().saturating_sub(started.elapsed());
        Self {
            origin,
            #[cfg(feature = "hosted")]
            started,
        }
    }
    pub fn elapsed(self) -> Duration {
        let elapsed = continuous().saturating_sub(self.origin);
        // Independent host counters can drift after calibration (notably
        // Windows interrupt time vs QPC). Suspend adds to elapsed time and
        // can never make BOOTTIME shorter than the session's awake time.
        #[cfg(feature = "hosted")]
        let elapsed = elapsed.max(self.started.elapsed());
        elapsed
    }
}

#[cfg(all(test, feature = "hosted"))]
#[test]
fn continuous_clock_preserves_session_floor_and_suspend_delta() {
    let started = Instant::now();
    let lagging = Boottime {
        started,
        origin: Duration::MAX,
    };
    let before = started.elapsed();
    assert!(lagging.elapsed() >= before);
    let ahead = Boottime {
        started,
        origin: Duration::ZERO,
    };
    let continuous_before = continuous();
    assert!(ahead.elapsed() >= continuous_before);
}
/// The virtual counter runs independently of the session's MONOTONIC
/// suspension adjustment. This is the raw elapsed epoch on both guest ISAs.
#[cfg(not(feature = "hosted"))]
pub fn continuous() -> Duration {
    Instant::now().since_boot()
}

#[cfg(feature = "hosted")]
pub fn continuous() -> Duration {
    #[cfg(target_vendor = "apple")]
    {
        #[repr(C)]
        struct Timebase {
            numer: u32,
            denom: u32,
        }
        unsafe extern "C" {
            fn mach_continuous_time() -> u64;
            fn mach_timebase_info(info: *mut Timebase) -> i32;
        }
        static SCALE: crate::Published<(u32, u32)> = crate::Published::new();
        let &(numer, denom) = SCALE.get_or_publish(|| {
            let mut info = Timebase { numer: 0, denom: 0 };
            // Public host clock metadata; no guest memory or retained pointer.
            assert_eq!(unsafe { mach_timebase_info(&mut info) }, 0);
            (info.numer, info.denom)
        });
        let ns = unsafe { mach_continuous_time() } as u128 * numer as u128 / denom as u128;
        Duration::new((ns / 1_000_000_000) as u64, (ns % 1_000_000_000) as u32)
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // The native clock is independent of guest clock IDs and address spaces.
        assert_eq!(
            unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut time) },
            0
        );
        Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
    }
    #[cfg(windows)]
    {
        trames_platform::continuous_time()
    }
    #[cfg(not(any(
        target_vendor = "apple",
        target_os = "linux",
        target_os = "android",
        windows
    )))]
    {
        static START: crate::Published<Instant> = crate::Published::new();
        START.get_or_publish(Instant::now).elapsed()
    }
}
