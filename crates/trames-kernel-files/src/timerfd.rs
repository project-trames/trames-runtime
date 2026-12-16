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

pub const TFD_IOC_SET_TICKS: u32 = 0x4008_5400;

/// Resolved Linux timer request. Both the native wait adapter and a
/// hardware counter can project a duration onto their own deadline type.
/// Keep missed time separately when the target predates that time base.
pub struct Program<T> {
    pub interval: Duration,
    pub deadline: Option<T>,
    pub cancel: Option<Duration>,
    pub overdue: Duration,
}

pub struct TimerFdInput {
    pub interval: Duration,
    pub value: Duration,
    pub flags: u32,
}
impl TimerFdInput {
    pub fn resolve<T>(
        self,
        clock: u32,
        sample: impl FnOnce() -> Result<Duration, Errno>,
        project: impl FnOnce(Duration) -> Option<T>,
    ) -> Result<Program<T>, Errno> {
        let absolute = self.flags & 1 != 0;
        let mut overdue = Duration::ZERO;
        let deadline = if self.value.is_zero() {
            None
        } else {
            let delay = if absolute {
                let now = sample()?;
                overdue = now.saturating_sub(self.value);
                self.value.saturating_sub(now)
            } else {
                self.value
            };
            Some(project(delay).ok_or(Errno(22))?)
        };
        Ok(Program {
            interval: self.interval,
            deadline,
            cancel: (matches!(clock, 0 | 8) && self.flags & 3 == 3).then_some(self.value),
            overdue,
        })
    }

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
    // Linux forwards an expired periodic timer on read/gettime, after
    // TFD_IOC_SET_TICKS may have replaced the visible callback count.
    overruns: u64,
    overdue: Duration,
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
    pub fn install<T>(&mut self, next: &mut Option<T>, program: Program<T>) -> Result<(), Errno> {
        *next = program.deadline;
        let result = self.replace(program.interval, program.cancel);
        self.overdue = program.overdue;
        result
    }
    /// Account for every elapsed period in one step, preserving phase.
    pub fn advance<T: Copy + Ord + core::ops::Sub<Output = Duration>>(
        &mut self,
        next: &mut Option<T>,
        now: T,
        add: impl FnOnce(T, Duration) -> Option<T>,
    ) {
        if let Some(at) = next.filter(|at| *at <= now) {
            *next = self.expire(now - at).and_then(|left| add(now, left));
        }
    }
    pub fn deadline<T>(&self, next: Option<T>) -> Option<T> {
        next.filter(|_| !self.deferred)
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
        self.overdue = Duration::ZERO;
        self.pending = 0;
        self.overruns = 0;
        self.deferred = false;
        self.epoch = self.epoch.wrapping_add(1);
        self.absolute.filter(|d| !d.is_zero())
    }
    /// Account for the first callback and any overruns. A periodic timer
    /// stays readable but cannot signal another edge until read/gettime.
    /// Return the distance to the next phase boundary, even while deferred.
    pub fn expire(&mut self, elapsed: Duration) -> Option<Duration> {
        let elapsed = elapsed.saturating_add(core::mem::take(&mut self.overdue));
        if !self.deferred {
            self.epoch = self.epoch.wrapping_add(1);
        }
        let period = self.interval.as_nanos();
        if period == 0 {
            self.pending = self.pending.wrapping_add(1);
            self.absolute = None;
            return None;
        }
        let count = elapsed.as_nanos() / period + 1;
        let callback = u64::from(!self.deferred);
        self.pending = self.pending.wrapping_add(callback);
        self.overruns = self
            .overruns
            .wrapping_add((count as u64).wrapping_sub(callback));
        self.deferred = true;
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
        self.pending = self
            .pending
            .wrapping_add(core::mem::take(&mut self.overruns));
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
        self.pending.wrapping_add(self.overruns) != 0 && !self.cancelled
    }
    pub fn take_ticks(&mut self) -> Result<u64, Errno> {
        let pending =
            core::mem::take(&mut self.pending).wrapping_add(core::mem::take(&mut self.overruns));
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
    fn absolute_overruns_survive_projection_to_a_younger_counter() {
        let sec = Duration::from_secs;
        for clock in [0, 1, 7, 8, 9] {
            let request = TimerFdInput {
                interval: sec(2),
                value: sec(21),
                flags: 3,
            };
            let program = request
                .resolve(clock, || Ok(sec(30)), |delay| sec(1).checked_add(delay))
                .unwrap();
            assert_eq!(program.deadline, Some(sec(1)));
            assert_eq!(program.cancel, matches!(clock, 0 | 8).then_some(sec(21)));
            let mut next = None;
            let mut timer = Timer::default();
            timer.install(&mut next, program).unwrap();
            timer.advance(&mut next, sec(1), Duration::checked_add);
            assert_eq!(timer.deadline(next), None);
            assert_eq!(timer.take_ticks(), Ok(5));
            assert!(timer.rearm());
            assert_eq!(timer.deadline(next), Some(sec(2)));
            timer.advance(&mut next, sec(2), Duration::checked_add);
            assert_eq!(timer.take_ticks(), Ok(1));
        }
    }
    #[test]
    fn relative_deadlines_and_disarm_never_sample_realtime() {
        let delay = Duration::from_nanos(11);
        let request = |flags, value| TimerFdInput {
            interval: Duration::ZERO,
            flags,
            value,
        };
        assert_eq!(
            request(2, delay)
                .resolve(0, || panic!(), Some)
                .unwrap()
                .deadline,
            Some(delay)
        );
        let off = request(3, Duration::ZERO)
            .resolve::<Duration>(8, || panic!(), |_| panic!())
            .unwrap();
        assert_eq!(off.deadline, None);
        assert_eq!(off.cancel, Some(Duration::ZERO));
        assert!(matches!(
            request(0, delay).resolve::<Duration>(1, || panic!(), |_| None),
            Err(Errno(22))
        ));
    }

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
        assert_eq!(t.take_ticks(), Ok(11));
        assert_eq!(t.take_ticks(), Err(Errno(11)));
        t.clock_changed();
        assert_eq!(t.set_ticks(4), Err(Errno(125)));
        assert_eq!(t.take_ticks(), Err(Errno(125)));
    }

    #[test]
    fn periodic_expirations_keep_phase_accumulate_and_wrap() {
        let mut timer = Timer::default();
        let ms = Duration::from_millis;
        timer.replace(ms(2), Some(ms(30))).unwrap();
        assert_eq!(timer.expire(ms(9)), Some(ms(1)));
        assert_eq!(timer.pending + timer.overruns, 5);
        let epoch = timer.epoch();
        assert_eq!(timer.expire(ms(4)), Some(ms(2)));
        assert_eq!(timer.pending + timer.overruns, 8);
        assert_eq!(timer.absolute, Some(ms(46)));
        assert_eq!(timer.epoch(), epoch);
        assert!(timer.rearm());
        timer.set_ticks(u64::MAX - 1).unwrap();
        assert_eq!(timer.expire(ms(4)), Some(ms(2)));
        assert!(timer.rearm());
        assert_eq!(timer.take_ticks(), Ok(1));
        assert_eq!(timer.take_ticks(), Err(Errno(11)));
    }
    #[test]
    fn restoring_an_expired_timer_keeps_unforwarded_periods_until_gettime_or_read() {
        let sec = Duration::from_secs;
        for (gettime, restored, expected) in [
            (false, 73, Ok(77)),
            (true, 73, Ok(73)),
            (false, u64::MAX, Ok(3)),
            (false, u64::MAX - 3, Err(Errno(11))),
        ] {
            let mut timer = Timer::default();
            timer.replace(sec(2), None).unwrap();
            assert_eq!(timer.expire(sec(9)), Some(sec(1)));
            if gettime {
                assert!(timer.rearm());
            }
            timer.set_ticks(19).unwrap();
            timer.set_ticks(restored).unwrap();
            assert_eq!(timer.poll(1).0, 1);
            assert_eq!(timer.has_ticks(), expected.is_ok());
            timer.rearm();
            assert_eq!(timer.take_ticks(), expected);
            assert_eq!(timer.poll(1).0, 0);
        }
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
