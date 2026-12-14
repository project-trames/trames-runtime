// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux timerfd policy. The adapter projects deadlines onto its clock and
//! owns any physical alarm. All transitions run under the timer object's lock.
use crate::{open::O_CLOEXEC, status::O_NONBLOCK, Errno};
use core::time::Duration;

pub fn validate(clock: u32, flags: u32) -> Result<(), Errno> {
    if matches!(clock, 0 | 1 | 7..=9) && flags & !(O_CLOEXEC | O_NONBLOCK) == 0 {
        Ok(())
    } else {
        Err(Errno(22))
    }
}

pub fn check_alarm(clock: u32, wake_alarm: bool) -> Result<(), Errno> {
    if matches!(clock, 8 | 9) && !wake_alarm {
        Err(Errno(1))
    } else {
        Ok(())
    }
}

pub struct TimerFdInput {
    pub interval: Duration,
    pub value: Duration,
    pub flags: u32,
}
impl TimerFdInput {
    pub fn decode(flags: u32, bytes: &[u8; 32]) -> Result<Self, Errno> {
        if flags & !3 != 0 {
            return Err(Errno(22));
        }
        let decode = |offset: usize| {
            let seconds = u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap());
            let nanos = u64::from_le_bytes(bytes[offset + 8..offset + 16].try_into().unwrap());
            if seconds > i64::MAX as u64 || nanos >= 1_000_000_000 {
                return Err(Errno(22));
            }
            // Linux ktime_set saturates large, valid timespecs.
            Ok(if seconds >= i64::MAX as u64 / 1_000_000_000 {
                Duration::from_nanos(i64::MAX as u64)
            } else {
                Duration::new(seconds, nanos as u32)
            })
        };
        Ok(Self {
            interval: decode(0)?,
            value: decode(16)?,
            flags,
        })
    }
}
pub fn encode(interval: Duration, remaining: Duration) -> [u8; 32] {
    let mut bytes = [0; 32];
    for (offset, d) in [(0, interval), (16, remaining)] {
        bytes[offset..offset + 8].copy_from_slice(&d.as_secs().to_le_bytes());
        bytes[offset + 8..offset + 16].copy_from_slice(&(d.subsec_nanos() as u64).to_le_bytes());
    }
    bytes
}

#[derive(Default)]
pub struct Timer {
    interval: Duration,
    pending: u64,
    epoch: u64,
    cancelled: bool,
    absolute: Option<Duration>,
    deferred: bool,
}
impl Timer {
    pub fn interval(&self) -> Duration {
        self.interval
    }
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
    pub fn deferred(&self) -> bool {
        self.deferred
    }
    pub fn replace(&mut self, interval: Duration, absolute: Option<Duration>) -> Result<(), Errno> {
        let cancelled = self.cancelled;
        *self = Self {
            interval,
            absolute,
            epoch: self.epoch.wrapping_add(1),
            ..Self::default()
        };
        if cancelled {
            Err(Errno(125))
        } else {
            Ok(())
        }
    }
    pub fn clock_changed(&mut self) -> Option<Duration> {
        self.cancelled = true;
        self.pending = 0;
        self.deferred = false;
        self.epoch = self.epoch.wrapping_add(1);
        self.absolute.filter(|d| !d.is_zero())
    }
    /// Account for the first callback and any overruns. A periodic timer
    /// stays readable but cannot signal another edge until read/gettime.
    /// Return the distance to the next phase boundary, even while deferred.
    pub fn expire(&mut self, elapsed: Duration) -> Option<Duration> {
        if !self.deferred {
            self.epoch = self.epoch.wrapping_add(1);
        }
        let period = self.interval.as_nanos();
        if period == 0 {
            self.pending = self.pending.saturating_add(1);
            self.absolute = None;
            return None;
        }
        self.deferred = true;
        let count = elapsed.as_nanos() / period + 1;
        self.pending = self
            .pending
            .saturating_add(count.min(u64::MAX as u128) as u64);
        let ns = period - elapsed.as_nanos() % period;
        let left = Duration::new((ns / 1_000_000_000) as u64, (ns % 1_000_000_000) as u32);
        self.absolute = self
            .absolute
            .and_then(|t| t.checked_add(elapsed)?.checked_add(left));
        Some(left)
    }
    /// Called after accounting for any elapsed periods. A previously parked
    /// edge waiter must now recompute its deadline even if epoch is unchanged.
    pub fn rearm(&mut self) -> bool {
        core::mem::take(&mut self.deferred)
    }
    pub fn poll(&self, events: u16) -> (u16, [u64; 2]) {
        (
            if self.pending != 0 || self.cancelled {
                events & 1
            } else {
                0
            },
            [self.epoch, 0],
        )
    }
    /// TFD_IOC_SET_TICKS restores the unread count without changing
    /// the timer's phase or arming a disarmed timer.
    pub fn set_ticks(&mut self, ticks: u64) -> Result<(), Errno> {
        if ticks == 0 {
            return Err(Errno(22));
        }
        if self.cancelled {
            return Err(Errno(125));
        }
        self.pending = ticks;
        self.epoch = self.epoch.wrapping_add(1);
        Ok(())
    }
    /// Cancellation is readable for poll, but returns an error without
    /// copying a count into the caller's buffer.
    pub fn has_ticks(&self) -> bool {
        self.pending != 0 && !self.cancelled
    }
    pub fn take_ticks(&mut self) -> Result<u64, Errno> {
        let pending = core::mem::take(&mut self.pending);
        if core::mem::take(&mut self.cancelled) {
            Err(Errno(125))
        } else if pending == 0 {
            Err(Errno(11))
        } else {
            Ok(pending)
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_needs_no_output_buffer() {
        let mut t = Timer::default();
        assert!(!t.has_ticks());
        t.set_ticks(2).unwrap();
        assert!(t.has_ticks());
        t.clock_changed();
        assert_eq!(t.poll(1).0, 1);
        assert!(!t.has_ticks());
        assert_eq!(t.take_ticks(), Err(Errno(125)));
    }
    #[test]
    fn restored_count_replaces_pending_without_rearming() {
        let mut t = Timer::default();
        assert_eq!(t.set_ticks(0), Err(Errno(22)));
        t.replace(Duration::from_secs(1), None).unwrap();
        t.expire(Duration::from_secs(2));
        let epoch = t.epoch();
        t.set_ticks(9).unwrap();
        assert!(t.deferred());
        assert_ne!(t.epoch(), epoch);
        assert_eq!(t.take_ticks(), Ok(9));
        assert_eq!(t.take_ticks(), Err(Errno(11)));
        t.clock_changed();
        assert_eq!(t.set_ticks(4), Err(Errno(125)));
        assert_eq!(t.take_ticks(), Err(Errno(125)));
    }

    #[test]
    fn periodic_expirations_keep_phase_accumulate_and_saturate() {
        let mut timer = Timer::default();
        let ms = Duration::from_millis;
        timer.replace(ms(2), Some(ms(30))).unwrap();
        assert_eq!(timer.expire(ms(9)), Some(ms(1)));
        assert_eq!(timer.pending, 5);
        let epoch = timer.epoch();
        assert_eq!(timer.expire(ms(4)), Some(ms(2)));
        assert_eq!(timer.pending, 8);
        assert_eq!(timer.absolute, Some(ms(46)));
        assert_eq!(timer.epoch(), epoch);
        timer.pending = u64::MAX - 1;
        assert_eq!(timer.expire(ms(4)), Some(ms(2)));
        assert!(timer.rearm());
        assert_eq!(timer.take_ticks(), Ok(u64::MAX));
        assert_eq!(timer.take_ticks(), Err(Errno(11)));
    }
    #[test]
    fn cancellation_keeps_absolute_phase_and_does_not_undo_replacement() {
        let mut timer = Timer::default();
        let sec = Duration::from_secs;
        timer.replace(sec(3), Some(sec(100))).unwrap();
        assert_eq!(timer.expire(sec(13)), Some(sec(2)));
        assert_eq!(timer.clock_changed(), Some(sec(115)));
        assert!(!timer.deferred());
        assert_eq!(timer.poll(1).0, 1);
        assert_eq!(timer.take_ticks(), Err(Errno(125)));
        assert_eq!(timer.poll(1).0, 0);
        timer.clock_changed();
        assert_eq!(timer.replace(sec(0), None), Err(Errno(125)));
        assert_eq!(timer.expire(sec(9)), None);
        assert_eq!(timer.take_ticks(), Ok(1));
    }
    #[test]
    fn timespec_validation_precedes_saturation() {
        let limit = Duration::from_nanos(i64::MAX as u64);
        let mut bytes = encode(
            Duration::from_secs(i64::MAX as u64),
            Duration::from_nanos(14),
        );
        let input = TimerFdInput::decode(3, &bytes).unwrap();
        assert_eq!(
            (input.interval, input.value),
            (limit, Duration::from_nanos(14))
        );
        assert!(TimerFdInput::decode(4, &bytes).is_err());
        bytes[8..16].copy_from_slice(&1_000_000_000u64.to_le_bytes());
        assert!(TimerFdInput::decode(0, &bytes).is_err());
        assert_eq!(validate(3, 0), Err(Errno(22)));
        assert_eq!(validate(9, O_NONBLOCK | O_CLOEXEC), Ok(()));
        assert_eq!(check_alarm(9, false), Err(Errno(1)));
    }
}
