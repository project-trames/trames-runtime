// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-process ITIMER_VIRTUAL and ITIMER_PROF. Both clocks currently charge
//! execution as user time. No signals or user copies run under this lock.
use super::{index::Hint, Arm, State, Times};
use crate::sync::Lock;
use core::time::Duration;

pub struct CpuIntervals<L: Lock<[State; 2]>> {
    hint: Hint,
    entries: L,
}
impl<L: Lock<[State; 2]>> Default for CpuIntervals<L> {
    fn default() -> Self {
        Self {
            hint: Hint::default(),
            entries: L::from(Default::default()),
        }
    }
}
impl<L: Lock<[State; 2]>> CpuIntervals<L> {
    pub fn armed(&self) -> bool {
        self.hint.next().is_some()
    }
    fn publish(&self, entries: &[State; 2]) {
        self.hint
            .set(entries.iter().filter_map(State::deadline).min());
    }
    /// Sample the process clock inside the update transaction. The clock
    /// may take the accounting lock, so this need not be a short spin lock.
    pub fn update(
        &self,
        which: u32,
        now: impl FnOnce() -> Duration,
        new: Option<Times>,
        read_old: bool,
    ) -> Result<Option<Times>, u32> {
        let index = match which {
            1 => 0,
            2 => 1,
            _ => return Err(22),
        };
        let mut entries = self.entries.guard();
        // A concurrent charge after our clock sample must not skip a
        // shortened deadline using the old hint. Force it to recheck.
        if new.is_some() {
            self.hint.set(Some(Duration::ZERO));
        }
        let now = now();
        let entry = &mut entries[index];
        let prior = read_old.then(|| entry.read(now, false, Duration::from_micros(1)));
        if let Some(times) = new {
            let result = Arm::new(times, now, None).and_then(|arm| entry.set(arm));
            self.publish(&entries);
            result?;
        }
        Ok(prior)
    }
    /// Return independent signal claims. The caller delivers after unlock.
    pub fn charge(&self, now: impl FnOnce() -> Duration) -> [bool; 2] {
        let mut expired = [false; 2];
        if !self.armed() {
            return expired;
        }
        let now = now();
        if self.hint.next().is_none_or(|d| now < d) {
            return expired;
        }
        let mut entries = self.entries.guard();
        for (entry, due) in entries.iter_mut().zip(&mut expired) {
            *due = entry.deadline().is_some_and(|d| entry.expire(d, now));
        }
        if expired.contains(&true) {
            self.publish(&entries);
        }
        expired
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::RefCell;
    fn us(n: u64) -> Duration {
        Duration::from_micros(n)
    }
    fn setting(period: u64, left: u64) -> Option<Times> {
        Some(Times {
            interval: us(period),
            value: us(left),
        })
    }
    #[test]
    fn unarmed_skips_clock_and_future_deadline_skips_lock() {
        let timers = CpuIntervals::<RefCell<_>>::default();
        assert_eq!(timers.charge(|| panic!()), [false; 2]);
        assert_eq!(timers.update(0, || panic!(), None, false), Err(22));
        timers.update(1, || us(0), setting(10, 100), false).unwrap();
        timers.update(2, || us(0), setting(0, 50), false).unwrap();
        // Any attempted access to the state in a pre-deadline charge panics.
        let held = timers.entries.borrow_mut();
        for n in 0..50 {
            assert_eq!(timers.charge(|| us(n)), [false; 2]);
        }
        drop(held);
        assert_eq!(timers.charge(|| us(50)), [false, true]);
        assert_eq!(timers.charge(|| us(50)), [false, false]);
        assert_eq!(timers.charge(|| us(133)), [true, false]);
        assert_eq!(
            timers.update(1, || us(133), setting(0, 0), true),
            Ok(setting(10, 7))
        );
        assert!(!timers.armed());
    }
    #[test]
    fn recheck_after_sampling_honors_a_shortened_deadline_and_rolls_back_failed_arm() {
        let timers = CpuIntervals::<RefCell<_>>::default();
        timers.update(1, || us(0), setting(0, 100), false).unwrap();
        assert_eq!(
            timers.charge(|| {
                timers.update(1, || us(1), setting(0, 4), false).unwrap();
                us(5)
            }),
            [true, false]
        );
        assert_eq!(
            timers.update(1, || Duration::MAX, setting(0, 1), false),
            Err(22)
        );
        assert!(!timers.armed());
        timers.update(2, || us(0), setting(0, 7), false).unwrap();
        assert_eq!(
            timers.update(2, || Duration::MAX, setting(0, 1), false),
            Err(22)
        );
        assert_eq!(timers.hint.next(), Some(us(7)));
        assert_eq!(timers.charge(|| us(7)), [false, true]);
    }

    #[cfg(feature = "hosted")]
    #[test]
    fn parallel_charges_claim_each_expiration_once() {
        use std::sync::{Barrier, Mutex};
        let timers = CpuIntervals::<Mutex<_>>::default();
        let start = Barrier::new(8);
        for which in [1, 2] {
            timers
                .update(
                    which,
                    || {
                        assert_eq!(timers.hint.next(), Some(Duration::ZERO));
                        us(0)
                    },
                    setting(7, 10),
                    false,
                )
                .unwrap();
        }
        std::thread::scope(|scope| {
            let workers: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        timers.charge(|| us(25))
                    })
                })
                .collect();
            let mut totals = [0, 0];
            for worker in workers {
                for (count, claimed) in totals.iter_mut().zip(worker.join().unwrap()) {
                    *count += u32::from(claimed);
                }
            }
            assert_eq!(totals, [1, 1]);
        });
        assert_eq!(timers.hint.next(), Some(us(31)));
        assert_eq!(timers.charge(|| us(31)), [true, true]);
    }
}
