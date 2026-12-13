// SPDX-License-Identifier: GPL-3.0-or-later
use super::Times;
use crate::{
    clock::{overrun, period_remaining},
    signal::Info,
};
use core::time::Duration;

/// A validated setting in the owner's time domain. Absolute timestamps can
/// predate the index origin (in particular the Unix epoch vs session start).
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Arm {
    interval: Duration,
    deadline: Option<Duration>,
    overdue: Duration,
}
impl Arm {
    /// absolute_now is the reading on the requested absolute clock at now.
    /// A past deadline is due immediately but must retain its original phase.
    pub fn new(times: Times, now: Duration, absolute_now: Option<Duration>) -> Result<Self, u32> {
        let Times { interval, value } = times;
        if value.is_zero() {
            return Ok(Self {
                interval,
                ..Self::default()
            });
        }
        let reference = absolute_now.unwrap_or_default();
        let deadline = now
            .checked_add(value.saturating_sub(reference))
            .ok_or(22u32)?;
        Ok(Self {
            interval,
            deadline: Some(deadline),
            overdue: reference.saturating_sub(value),
        })
    }
    pub fn deadline(&self) -> Option<Duration> {
        self.deadline
    }
}

/// Serialize changes at the original timer. Detached batches may hold an
/// obsolete deadline, so expiry must claim it again before signalling.
#[derive(Default)]
pub struct State {
    pub(crate) deleted: bool,
    pub(crate) interval: Duration,
    pub(crate) deadline: Option<Duration>,
    overdue: Duration,
    pub(crate) overrun: i32,
}
impl State {
    pub fn deleted(&self) -> bool {
        self.deleted
    }
    pub fn deadline(&self) -> Option<Duration> {
        self.deadline
    }
    pub fn overrun(&self) -> i32 {
        self.overrun
    }
    pub fn retire(&mut self) -> Option<Duration> {
        self.deleted = true;
        self.deadline.take()
    }
    pub fn set(&mut self, arm: Arm) -> Result<Option<Duration>, u32> {
        if self.deleted {
            return Err(22);
        }
        let old = self.deadline;
        self.interval = arm.interval;
        self.deadline = arm.deadline;
        self.overdue = arm.overdue;
        self.overrun = 0;
        Ok(old)
    }
    pub fn read(&self, now: Duration, silent: bool, minimum: Duration) -> Times {
        let value = self.deadline.map_or(Duration::ZERO, |d| {
            if silent && d <= now {
                period_remaining((now - d).saturating_add(self.overdue), self.interval)
                    .unwrap_or_default()
            } else {
                d.saturating_sub(now).max(minimum)
            }
        });
        Times {
            interval: self.interval,
            value,
        }
    }
    /// Advance at most once in this batch. Periodic timers skip missed
    /// periods and the new deadline is strictly after the sample.
    pub fn expire(&mut self, expected: Duration, now: Duration) -> bool {
        if self.deleted || self.deadline != Some(expected) || now < expected {
            return false;
        }
        let elapsed = (now - expected).saturating_add(core::mem::take(&mut self.overdue));
        self.overrun = overrun(elapsed, self.interval);
        self.deadline =
            period_remaining(elapsed, self.interval).and_then(|left| now.checked_add(left));
        true
    }
    /// One pending POSIX notification per timer ID. The recipient folds
    /// further expirations into that notification and returns the total.
    pub fn notify(&mut self, id: i32, value: u64, enqueue: impl FnOnce(Info) -> i32) {
        self.overrun = enqueue(self.notification(id, value));
    }
    pub fn notification(&self, id: i32, value: u64) -> Info {
        Info {
            code: if id < 0 { 128 } else { -2 },
            timer: (id >= 0).then_some((id, self.overrun, value)),
            ..Info::default()
        }
    }
}
