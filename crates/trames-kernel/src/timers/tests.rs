// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use alloc::collections::BTreeMap;
use core::{cell::RefCell, time::Duration};

fn ns(n: u64) -> Duration {
    Duration::from_nanos(n)
}
fn times(interval: u64, value: u64) -> Times {
    Times {
        interval: ns(interval),
        value: ns(value),
    }
}

#[test]
fn absolute_overdue_phase_and_overruns_survive_delayed_dispatch() {
    let mut timer = State::default();
    timer
        .set(Arm::new(times(10, 4), ns(2), Some(ns(25))).unwrap())
        .unwrap();
    assert_eq!(timer.deadline(), Some(ns(2)));
    assert_eq!(timer.read(ns(6), true, Duration::ZERO), times(10, 5));
    assert!(timer.expire(ns(2), ns(6)));
    assert_eq!(timer.overrun(), 2);
    assert_eq!(timer.deadline(), Some(ns(11)));
    timer.notify(7, 123, |info| {
        assert_eq!(info.timer, Some((7, 2, 123)));
        9
    });
    assert_eq!(timer.overrun(), 9);
    assert!(!timer.expire(ns(2), ns(7)));
    assert!(timer.expire(ns(11), ns(11)));
    assert_eq!(timer.overrun(), 0);
    assert_eq!(timer.deadline(), Some(ns(21)));
    assert!(timer.expire(ns(21), Duration::MAX));
    assert_eq!(timer.overrun(), i32::MAX);
    assert_eq!(timer.deadline(), None);
}

#[test]
fn disarm_rearm_and_delete_reject_detached_expirations() {
    let mut s = State::default();
    let set = |v| Arm::new(times(0, v), ns(2), None).unwrap();
    assert_eq!(s.set(set(3)), Ok(None));
    assert_eq!(s.set(set(0)), Ok(Some(ns(5))));
    assert!(!s.expire(ns(5), ns(5)));
    s.set(set(9)).unwrap();
    assert!(!s.expire(ns(5), ns(12)));
    assert!(!s.expire(ns(11), ns(10)));
    assert_eq!(s.read(ns(12), false, ns(1)), times(0, 1));
    assert!(s.expire(ns(11), ns(12)));
    assert!(!s.expire(ns(11), ns(12)));
    s.set(set(1)).unwrap();
    assert_eq!(s.retire(), Some(ns(3)));
    assert!(!s.expire(ns(3), ns(4)));
    assert_eq!(s.set(set(4)), Err(22));
    assert_eq!(Arm::new(times(1, 1), Duration::MAX, None), Err(22));
    assert_eq!(times(20, 0).real(), Times::default());
}

#[test]
fn reservation_invalidation_is_scoped_to_the_original_process() {
    let mut r = Registry::default();
    assert_eq!(*r.real(41, || 77), 77);
    let old = r.reserve(41).unwrap();
    let pending = r.reserve(41).unwrap();
    let other = r.reserve(42).unwrap();
    r.publish(old, 41, 8).unwrap();
    assert_eq!(r.lookup(42, old), None);
    assert_eq!(r.clear_process(41, true), [(old, 8)]);
    assert_eq!(r.lookup(41, -41), Some(&77));
    assert_eq!(r.publish(pending, 41, 9), Err(22));
    assert_eq!(r.publish(other, 41, 10), Err(22));
    r.publish(other, 42, 11).unwrap();
    assert_eq!(r.clear_process(41, false), [(-41, 77)]);
    assert_eq!(r.scheduled(other), Some(&11));
    for _ in 0..30 {
        r.reserve(42).unwrap();
    }
    let last = r.reserve(42).unwrap();
    assert_eq!(r.reserve(42), Err(11));
    r.cancel(last);
    assert!(r.reserve(42).unwrap() > last);
}

#[test]
fn deadlines_batch_ties_and_rearms_without_host_locks() {
    type Local = RefCell<BTreeMap<(Duration, i32), u32>>;
    let index = DeadlineQueue::<i32, u32, Local>::default();
    assert!(index.update(9, None, Some((ns(8), 90))));
    assert!(!index.update(8, None, Some((ns(8), 80))));
    assert!(index.update(7, None, Some((ns(3), 70))));
    assert_eq!(index.next(), Some(ns(3)));
    assert!(!index.update(7, Some(ns(3)), None));
    assert_eq!(index.next(), Some(ns(8)));
    let due = index.take_due(ns(8));
    assert!(index.next().is_none());
    assert_eq!(due, [((ns(8), 8), 80), ((ns(8), 9), 90)]);
    for ((_, id), value) in due {
        index.update(id, None, Some((ns(9), value)));
    }
    assert!(index.take_due(ns(8)).is_empty());
    assert_eq!(index.keys(), [(ns(9), 8), (ns(9), 9)]);
    assert_eq!(index.take_due(ns(9)).len(), 2);
}

#[test]
fn timer_abi_validates_subseconds_and_preserves_ktime_boundary() {
    let max = Duration::from_nanos(i64::MAX as u64);
    let t = Times {
        interval: max - ns(1),
        value: max + ns(1),
    }
    .bounded();
    assert_eq!(t.value, max);
    assert_eq!(t.interval, max - ns(1));
    assert_eq!(Times::decode(t.encode(false), false), Ok(t));
    let micros = times(1001, 2345);
    assert_eq!(
        Times::decode(micros.encode(true), true),
        Ok(times(1000, 2000))
    );
    for (us, sub) in [(true, 1_000_000u64), (false, 1_000_000_000)] {
        let mut buf = [0; 32];
        buf[24..].copy_from_slice(&sub.to_le_bytes());
        assert_eq!(Times::decode(buf, us), Err(22));
    }
    let mut event = [0; 64];
    event[8] = 10;
    event[12] = 4;
    event[16] = 42;
    assert_eq!(Event::parse(1, Some(event), |_| None), Err(22));
    assert_eq!(
        Event::parse(1, Some(event), |id| Some(id + 1))
            .unwrap()
            .thread,
        Some(43)
    );
    assert!(matches!(
        Input::parse(110, [0; 6], |_| panic!(), |_| panic!()),
        Err(22)
    ));
    assert!(
        matches!(Input::parse(103,[0;6],|_|panic!(),|_|panic!()),Ok(Input::Interval(Some(t))) if t==Times::default())
    );
}

#[test]
fn event_and_interval_keep_completed_pages_and_units() {
    use crate::user_access::{Failure, UserMemory};
    struct Split(bool);
    impl UserMemory for Split {
        type Fault = ();
        fn load(&mut self, at: u64, b: &mut [u8]) -> Result<(), Failure<()>> {
            b.fill(0);
            match (self.0, at) {
                (false, 0x1ff0) => b[8] = 9,
                (false, 0x2000) => return Err(Failure::Page(())),
                (true, 0x2000) => b[8] = 7,
                _ => panic!(),
            }
            Ok(())
        }
        fn store(&mut self, _: u64, _: &[u8]) -> Result<(), Failure<()>> {
            panic!()
        }
    }
    for number in [103, 107, 110] {
        let mut op = Import::default();
        let args = [0, 0x1ff0, 0x1ff0, 0, 0, 0];
        assert!(matches!(
            op.progress(number, args, &mut Split(false)),
            Err(Failure::Page(()))
        ));
        match op.progress(number, args, &mut Split(true)).unwrap() {
            Input::Interval(Some(t)) => assert_eq!((number, t), (103, times(9000, 7000))),
            Input::Posix(Some(t)) => assert_eq!((number, t), (110, times(9, 7))),
            Input::Create(Some(event)) => assert_eq!((number, event[8], event[24]), (107, 9, 7)),
            _ => panic!(),
        }
    }
}
