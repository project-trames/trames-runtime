// SPDX-License-Identifier: GPL-3.0-or-later
//! One original work item moves between executors and wait registration.
//! The gate is per accepted operation. The resource's own admission remains
//! authoritative and is retried without holding this gate.
use super::{
    receipt::{Receipt, Source},
    Lock,
};
use alloc::sync::Arc;
use core::{convert::Infallible, marker::PhantomData, ops::ControlFlow};

pub trait Work: Sized {
    type Output;
    type Target: Clone;
    type Subscription;
    type Watch;
    /// Only snapshot an owned handle here. Registration and readiness are
    /// allowed to enter the resource after dropping the operation guard.
    fn watch(&self) -> Self::Watch;
    fn same(a: &Self::Watch, b: &Self::Watch) -> bool;
    fn ready(watch: &Self::Watch) -> bool;
    fn subscribe(watch: &Self::Watch, target: &Self::Target) -> Option<Self::Subscription>;
    fn attempt(self) -> ControlFlow<Self::Output, Self>;
    fn notify(target: &Self::Target);
}

pub struct Interest<W: Work>(W::Watch);
impl<W: Work> PartialEq for Interest<W> {
    fn eq(&self, other: &Self) -> bool {
        W::same(&self.0, &other.0)
    }
}
impl<W: Work> Source for Interest<W> {
    type Target = W::Target;
    type Subscription = Option<W::Subscription>;
    fn subscribe(&self, target: &Self::Target) -> (Self::Subscription, bool) {
        let sub = W::subscribe(&self.0, target);
        (sub, W::ready(&self.0))
    }
    fn notify(target: &Self::Target) {
        W::notify(target)
    }
}
pub type State<W> = Receipt<Option<W>, Interest<W>, Infallible>;
pub struct Operation<W: Work, L: Lock<State<W>>> {
    state: L,
    marker: PhantomData<fn() -> W>,
}
#[cfg(all(test, not(feature = "hosted")))]
extern crate std;
#[cfg(any(feature = "hosted", test))]
pub type HostedOperation<W> = Operation<W, std::sync::Mutex<State<W>>>;
/// Only the retained work slot and the identity of its watch are protected.
/// Registration, notification and running the call happen after release.
pub type TaskOperation<W> = Operation<W, trames_shared::queue::Gate<State<W>>>;
impl<W: Work, L: Lock<State<W>>> Operation<W, L> {
    pub fn new(work: impl Into<W>) -> Arc<Self> {
        Arc::new(Self {
            state: L::from(State::<W>::new(Some(work.into()))),
            marker: PhantomData,
        })
    }
    fn interest(work: &Option<W>) -> Interest<W> {
        Interest(work.as_ref().expect("pending work").watch())
    }
    pub fn ready(&self) -> bool {
        let snapshot = self.state.guard().pending().map(Self::interest);
        snapshot.is_some_and(|interest| W::ready(&interest.0))
    }
    /// The caller rechecks after binding. A running executor instead performs
    /// the late recheck and notifies the latest scheduler on suspension.
    pub fn bind(&self, target: &W::Target) {
        let _ = State::<W>::register(&self.state, target.clone(), Self::interest, false);
    }
    pub fn run(&self) -> Option<W::Output> {
        let (_, result) = State::<W>::consume(
            &self.state,
            Self::interest,
            |slot| {
                let work = slot.as_ref().expect("pending work");
                if !W::ready(&work.watch()) {
                    return None;
                }
                match slot.take().unwrap().attempt() {
                    ControlFlow::Break(output) => Some(output),
                    ControlFlow::Continue(work) => {
                        *slot = Some(work);
                        None
                    }
                }
            },
            drop,
        )
        .ok()??;
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
    use std::{sync::mpsc, thread};
    #[derive(Default)]
    struct Signal {
        registered: AtomicUsize,
        wakes: AtomicUsize,
    }
    struct Subscription(Arc<Signal>);
    impl Drop for Subscription {
        fn drop(&mut self) {
            self.0.registered.fetch_sub(1, Relaxed);
        }
    }
    struct Original {
        available: Arc<AtomicBool>,
        progress: u32,
        pause: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
    }
    impl Work for Original {
        type Target = Arc<Signal>;
        type Subscription = Subscription;
        type Output = u32;
        type Watch = Arc<AtomicBool>;
        fn watch(&self) -> Self::Watch {
            self.available.clone()
        }
        fn same(a: &Self::Watch, b: &Self::Watch) -> bool {
            Arc::ptr_eq(a, b)
        }
        fn ready(watch: &Self::Watch) -> bool {
            watch.load(Relaxed)
        }
        fn subscribe(_: &Self::Watch, target: &Self::Target) -> Option<Self::Subscription> {
            target.registered.fetch_add(1, Relaxed);
            Some(Subscription(target.clone()))
        }
        fn notify(target: &Self::Target) {
            assert_eq!(target.registered.load(Relaxed), 1);
            target.wakes.fetch_add(1, Relaxed);
        }
        fn attempt(mut self) -> ControlFlow<u32, Self> {
            self.progress += 1;
            if let Some((start, resume)) = self.pause.take() {
                start.send(()).unwrap();
                resume.recv().unwrap();
                return ControlFlow::Continue(self);
            }
            ControlFlow::Break(self.progress)
        }
    }
    #[test]
    fn rebind_during_an_attempt_keeps_latest_target_and_rechecks_before_sleep() {
        for ready in [true, false] {
            let (start, started) = mpsc::channel();
            let (resume, paused) = mpsc::channel();
            let available = Arc::new(AtomicBool::new(true));
            let wait = HostedOperation::<Original>::new(Original {
                available: available.clone(),
                progress: 0,
                pause: Some((start, paused)),
            });
            let [old, skipped, latest] = core::array::from_fn(|_| Arc::new(Signal::default()));
            wait.bind(&old);
            thread::scope(|scope| {
                let owner = scope.spawn(|| wait.run());
                started.recv().unwrap();
                assert!(!wait.ready());
                assert_eq!(wait.run(), None);
                wait.bind(&skipped);
                wait.bind(&latest);
                available.store(ready, Relaxed);
                resume.send(()).unwrap();
                assert_eq!(owner.join().unwrap(), None);
            });
            for stale in [old, skipped] {
                assert_eq!(stale.registered.load(Relaxed), 0);
                assert_eq!(stale.wakes.load(Relaxed), 0);
            }
            assert_eq!(latest.wakes.load(Relaxed), usize::from(ready));
            assert_eq!(latest.registered.load(Relaxed), 1);
            if !ready {
                assert_eq!(wait.run(), None);
            }
            available.store(true, Relaxed);
            assert_eq!(wait.run(), Some(2));
            wait.bind(&latest);
            assert!(!wait.ready());
            assert_eq!(wait.run(), None);
            assert_eq!(latest.registered.load(Relaxed), 0);
        }
    }
    #[test]
    fn cancelling_a_pending_operation_retires_the_current_subscription() {
        let signal = Arc::new(Signal::default());
        let wait = HostedOperation::<Original>::new(Original {
            available: Arc::new(AtomicBool::new(false)),
            progress: 0,
            pause: None,
        });
        for _ in 0..8 {
            wait.bind(&signal);
            assert_eq!(signal.registered.load(Relaxed), 1);
            assert_eq!(wait.run(), None);
        }
        drop(wait);
        assert_eq!(signal.registered.load(Relaxed), 0);
    }

    #[test]
    fn registration_can_reenter_and_publish_a_newer_target() {
        #[derive(Default)]
        struct Probe {
            owner: std::sync::OnceLock<alloc::sync::Weak<HostedOperation<Job>>>,
            next: Arc<Signal>,
            rebound: AtomicBool,
        }
        struct Job(Arc<Probe>);
        impl Work for Job {
            type Watch = Arc<Probe>;
            type Output = ();
            type Target = Arc<Signal>;
            type Subscription = Subscription;
            fn same(a: &Self::Watch, b: &Self::Watch) -> bool {
                Arc::ptr_eq(a, b)
            }
            fn watch(&self) -> Self::Watch {
                self.0.clone()
            }
            fn ready(watch: &Self::Watch) -> bool {
                let owner = watch.owner.get().unwrap().upgrade().unwrap();
                assert!(owner.state.try_lock().is_ok());
                true
            }
            fn subscribe(watch: &Self::Watch, target: &Self::Target) -> Option<Subscription> {
                let owner = watch.owner.get().unwrap().upgrade().unwrap();
                assert!(owner.state.try_lock().is_ok());
                if !watch.rebound.swap(true, Relaxed) {
                    owner.bind(&watch.next);
                }
                target.registered.fetch_add(1, Relaxed);
                Some(Subscription(target.clone()))
            }
            fn notify(_: &Self::Target) {
                unreachable!()
            }
            fn attempt(self) -> ControlFlow<(), Self> {
                ControlFlow::Break(())
            }
        }
        let probe = Arc::new(Probe::default());
        let wait = HostedOperation::<Job>::new(Job(probe.clone()));
        assert!(probe.owner.set(Arc::downgrade(&wait)).is_ok());
        let old = Arc::new(Signal::default());
        wait.bind(&old);
        assert_eq!(old.registered.load(Relaxed), 0);
        assert_eq!(probe.next.registered.load(Relaxed), 1);
        assert!(wait.ready());
        assert_eq!(wait.run(), Some(()));
        assert_eq!(probe.next.registered.load(Relaxed), 0);
        assert_eq!(wait.run(), None);
    }
}
