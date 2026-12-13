// SPDX-License-Identifier: GPL-3.0-or-later
//! Accepted calls that need a fresh executor context on every attempt.
//! Only owned state crosses a suspension. Neither execution, registration,
//! notification nor destruction of the previous binding holds the gate.
use super::Lock;
use core::convert::Infallible;

enum Attempt<C, V, O> {
    Waiting,
    Complete(C, V),
    Replay(O),
}

pub trait Source: PartialEq {
    type Target: Clone;
    type Subscription;
    /// Register and recheck. A true result requests a wake after publication.
    fn subscribe(&self, target: &Self::Target) -> (Self::Subscription, bool);
    fn notify(target: &Self::Target);
}

#[derive(Debug, PartialEq, Eq)]
pub struct Retired;

enum Phase<C, O> {
    Pending(C),
    Running,
    Finished(O),
    Retired,
}
pub struct Receipt<C, S: Source, O> {
    phase: Phase<C, O>,
    target: Option<S::Target>,
    revision: u64,
    subscription: Option<S::Subscription>,
}

impl<C, S: Source, O: Copy> Receipt<C, S, O> {
    pub fn new(call: C) -> Self {
        Self {
            phase: Phase::Pending(call),
            target: None,
            revision: 0,
            subscription: None,
        }
    }
    pub fn pending(&self) -> Option<&C> {
        match &self.phase {
            Phase::Pending(call) => Some(call),
            _ => None,
        }
    }
    pub fn terminal(&self) -> bool {
        matches!(self.phase, Phase::Finished(_) | Phase::Retired)
    }
    pub fn subscription(&self) -> Option<&S::Subscription> {
        self.subscription.as_ref()
    }
    fn advance(&mut self) -> u64 {
        self.revision = self.revision.wrapping_add(1);
        self.revision
    }
    fn detach(&mut self) -> (Option<S::Target>, Option<S::Subscription>) {
        (self.target.take(), self.subscription.take())
    }
    pub fn retire(lock: &impl Lock<Self>) -> Option<C> {
        let mut slot = lock.guard();
        let detached = slot.detach();
        let phase = core::mem::replace(&mut slot.phase, Phase::Retired);
        drop(slot);
        drop(detached);
        match phase {
            Phase::Pending(call) => Some(call),
            _ => None,
        }
    }
    fn publish(lock: &impl Lock<Self>, revision: u64, target: S::Target, source: S, wake: bool) {
        let (subscription, ready) = source.subscribe(&target);
        let mut slot = lock.guard();
        if slot.terminal() || slot.revision != revision {
            return;
        }
        let old = slot.subscription.replace(subscription);
        drop(slot);
        drop(old);
        if wake && ready {
            S::notify(&target);
        }
    }
    /// Snapshot functions only copy local state and owned resource handles.
    pub fn bind(lock: &impl Lock<Self>, target: S::Target, snapshot: fn(&C) -> S) {
        if let Err(target) = Self::bind_pending(lock, target, snapshot) {
            S::notify(&target);
        }
    }
    /// A single-consumer handoff has no result for a late observer.
    pub fn bind_pending(
        lock: &impl Lock<Self>,
        target: S::Target,
        snapshot: fn(&C) -> S,
    ) -> Result<(), S::Target> {
        Self::register(lock, target, snapshot, true)
    }
    pub(super) fn register(
        lock: &impl Lock<Self>,
        target: S::Target,
        snapshot: fn(&C) -> S,
        wake: bool,
    ) -> Result<(), S::Target> {
        let mut slot = lock.guard();
        if slot.terminal() {
            return Err(target);
        }
        let old = slot.target.replace(target.clone());
        let revision = slot.advance();
        let source = slot.pending().map(snapshot);
        drop(slot);
        drop(old);
        // A running attempt publishes its new source to the latest target.
        if let Some(source) = source {
            Self::publish(lock, revision, target, source, wake);
        }
        Ok(())
    }
    pub fn run(
        lock: &impl Lock<Self>,
        snapshot: fn(&C) -> S,
        fallback: Option<S::Target>,
        attempt: impl FnOnce(&mut C) -> Option<O>,
    ) -> Result<Option<O>, Retired> {
        match Self::drive(
            lock,
            snapshot,
            fallback,
            attempt,
            |value| Some(*value),
            drop,
        )? {
            Attempt::Waiting => Ok(None),
            Attempt::Complete(_, result) | Attempt::Replay(result) => Ok(Some(result)),
        }
    }
    fn drive<V>(
        lock: &impl Lock<Self>,
        snapshot: fn(&C) -> S,
        fallback: Option<S::Target>,
        attempt: impl FnOnce(&mut C) -> Option<V>,
        cache: fn(&V) -> Option<O>,
        cancel: impl FnOnce(C),
    ) -> Result<Attempt<C, V, O>, Retired> {
        let (mut call, started) = {
            let mut slot = lock.guard();
            match slot.phase {
                Phase::Retired => return Err(Retired),
                Phase::Running => return Ok(Attempt::Waiting),
                Phase::Finished(result) => return Ok(Attempt::Replay(result)),
                Phase::Pending(_) => {}
            }
            let Phase::Pending(call) = core::mem::replace(&mut slot.phase, Phase::Running) else {
                unreachable!()
            };
            (call, slot.revision)
        };
        let previous = snapshot(&call);
        let result = attempt(&mut call);
        let source = result.is_none().then(|| snapshot(&call));
        let changed = source.as_ref().is_some_and(|next| previous != *next);
        let cached = result.as_ref().and_then(cache);
        let mut slot = lock.guard();
        if slot.terminal() {
            drop(slot);
            // Only a suspended operation still owes provider cancellation.
            if result.is_none() {
                cancel(call);
            }
            return Err(Retired);
        }
        let rebound = started != slot.revision;
        if let Some(value) = result {
            // Other holders may observe this result after its original
            // descriptor was closed. Never replay the accepted operation.
            slot.phase = cached.map_or(Phase::Retired, Phase::Finished);
            let (target, old) = slot.detach();
            drop(slot);
            drop(old);
            if let Some(target) = target.filter(|_| rebound && cached.is_some()) {
                S::notify(&target);
            }
            return Ok(Attempt::Complete(call, value));
        }
        slot.phase = Phase::Pending(call);
        if !changed && !rebound {
            return Ok(Attempt::Waiting);
        }
        let old = if !rebound {
            fallback.and_then(|target| slot.target.replace(target))
        } else {
            None
        };
        let target = slot.target.clone();
        let revision = slot.advance();
        drop(slot);
        drop(old);
        if let (Some(target), Some(source)) = (target, source) {
            Self::publish(lock, revision, target, source, true);
        }
        Ok(Attempt::Waiting)
    }
}

impl<C, S: Source> Receipt<C, S, Infallible> {
    /// Transfer the accepted call and its non-copyable output to exactly one
    /// executor. Retirement during a wait cancels the provider outside the gate.
    pub fn consume<V>(
        lock: &impl Lock<Self>,
        snapshot: fn(&C) -> S,
        attempt: impl FnOnce(&mut C) -> Option<V>,
        cancel: impl FnOnce(C),
    ) -> Result<Option<(C, V)>, Retired> {
        match Self::drive(lock, snapshot, None, attempt, |_| None, cancel)? {
            Attempt::Waiting => Ok(None),
            Attempt::Complete(call, value) => Ok(Some((call, value))),
            Attempt::Replay(never) => match never {},
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::{
        sync::{
            atomic::{AtomicUsize, Ordering::Relaxed},
            Arc, Barrier, Mutex,
        },
        thread,
    };
    #[derive(Clone)]
    struct Target {
        wake: Arc<AtomicUsize>,
        pause: Option<Arc<Barrier>>,
    }
    impl Target {
        fn new() -> Self {
            Self {
                wake: Arc::default(),
                pause: None,
            }
        }
    }
    #[derive(PartialEq)]
    struct Watch(u8);
    impl Source for Watch {
        type Target = Target;
        type Subscription = (u8, Arc<AtomicUsize>);
        fn subscribe(&self, target: &Target) -> (Self::Subscription, bool) {
            if let Some(barrier) = &target.pause {
                barrier.wait();
                barrier.wait();
            }
            ((self.0, target.wake.clone()), true)
        }
        fn notify(target: &Target) {
            target.wake.fetch_add(1, Relaxed);
        }
    }
    type Slot = Receipt<u8, Watch, u32>;
    fn snapshot(v: &u8) -> Watch {
        Watch(*v)
    }

    #[test]
    fn observers_get_the_same_result_without_repeating_side_effects() {
        let slot = Mutex::new(Slot::new(0));
        assert_eq!(Slot::run(&slot, snapshot, None, |_| Some(17)), Ok(Some(17)));
        assert_eq!(
            Slot::run(&slot, snapshot, None, |_| unreachable!()),
            Ok(Some(17))
        );
        assert!(Slot::retire(&slot).is_none());
        assert_eq!(
            Slot::run(&slot, snapshot, None, |_| unreachable!()),
            Err(Retired)
        );
    }
    #[test]
    fn latest_binding_wins_over_a_late_subscription_and_an_old_executor() {
        let slot = Mutex::new(Slot::new(0));
        let barrier = Arc::new(Barrier::new(2));
        let mut old = Target::new();
        old.pause = Some(barrier.clone());
        let last = Target::new();
        thread::scope(|scope| {
            scope.spawn(|| Slot::bind(&slot, old.clone(), snapshot));
            barrier.wait();
            let result = Slot::run(&slot, snapshot, Some(old.clone()), |call| {
                assert_eq!(Slot::run(&slot, snapshot, None, |_| Some(7)), Ok(None));
                Slot::bind(&slot, Target::new(), snapshot);
                Slot::bind(&slot, last.clone(), snapshot);
                *call = 1;
                None
            });
            assert_eq!(result, Ok(None));
            barrier.wait();
        });
        let guard = slot.lock().unwrap();
        let (n, wake) = guard.subscription().unwrap();
        assert_eq!(*n, 1);
        assert!(Arc::ptr_eq(wake, &last.wake));
        assert_eq!(last.wake.load(Relaxed), 1);
        assert_eq!(old.wake.load(Relaxed), 0);
    }

    #[test]
    fn retirement_during_copy_or_registration_prevents_republication() {
        for output in [None, Some(5)] {
            let slot = Mutex::new(Slot::new(0));
            let result = Slot::run(&slot, snapshot, None, |_| {
                assert!(Slot::retire(&slot).is_none());
                output
            });
            assert_eq!(result, Err(Retired));
            assert!(slot.lock().unwrap().terminal());
        }
        let slot = Mutex::new(Slot::new(1));
        let barrier = Arc::new(Barrier::new(2));
        let mut target = Target::new();
        target.pause = Some(barrier.clone());
        thread::scope(|scope| {
            scope.spawn(|| Slot::bind(&slot, target.clone(), snapshot));
            barrier.wait();
            assert_eq!(Slot::retire(&slot), Some(1));
            barrier.wait();
        });
        assert_eq!(target.wake.load(Relaxed), 0);
        assert!(slot.lock().unwrap().subscription().is_none());
    }

    type Single = Receipt<u8, Watch, Infallible>;
    #[test]
    fn consuming_the_owner_never_replays_or_wakes_a_late_observer() {
        let slot = Mutex::new(Single::new(4));
        let target = Target::new();
        let progress = Single::consume(
            &slot,
            snapshot,
            |n| {
                assert!(Single::consume::<()>(
                    &slot,
                    snapshot,
                    |_| unreachable!(),
                    |_| unreachable!()
                )
                .unwrap()
                .is_none());
                assert!(Single::bind_pending(&slot, target.clone(), snapshot).is_ok());
                *n += 1;
                Some(std::boxed::Box::new(7))
            },
            |_| unreachable!(),
        )
        .unwrap()
        .unwrap();
        assert_eq!((progress.0, *progress.1), (5, 7));
        assert!(Single::bind_pending(&slot, target.clone(), snapshot).is_err());
        assert_eq!(target.wake.load(Relaxed), 0);
        assert_eq!(
            Single::consume::<()>(&slot, snapshot, |_| unreachable!(), |_| unreachable!()),
            Err(Retired)
        );
    }

    #[test]
    fn retiring_the_running_owner_only_cancels_a_suspended_provider() {
        for complete in [false, true] {
            let slot = Mutex::new(Single::new(4));
            let mut cancelled = false;
            let outcome = Single::consume(
                &slot,
                snapshot,
                |n| {
                    assert_eq!(Single::retire(&slot), None);
                    *n += 1;
                    complete.then_some(())
                },
                |n| {
                    assert!(slot.try_lock().unwrap().terminal());
                    assert_eq!(n, 5);
                    cancelled = true;
                },
            );
            assert_eq!(outcome, Err(Retired));
            assert_eq!(cancelled, !complete);
        }
    }
}
