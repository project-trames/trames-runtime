// SPDX-License-Identifier: GPL-3.0-or-later
//! One original work item moves between executors and wait registration.
//! The gate is per accepted operation. The resource's own admission remains
//! authoritative and is retried without holding this gate.
use super::Lock;
use alloc::sync::Arc;
use core::{marker::PhantomData, ops::ControlFlow};

pub trait Work: Sized {
    type Output;
    type Target: Clone;
    type Subscription;
    /// Hints and local registration must not run a scheduler callback.
    fn ready(&self) -> bool;
    fn subscribe(&self, target: &Self::Target) -> Option<Self::Subscription>;
    fn attempt(self) -> ControlFlow<Self::Output, Self>;
    fn notify(target: &Self::Target);
}

enum Phase<W: Work> {
    Pending(W),
    Running(Option<W::Target>),
    Complete,
}
pub struct State<W: Work> {
    phase: Phase<W>,
    subscription: Option<W::Subscription>,
}
pub struct Operation<W: Work, L: Lock<State<W>>> {
    state: L,
    marker: PhantomData<fn() -> W>,
}
#[cfg(all(test, not(feature = "hosted")))]
extern crate std;
#[cfg(any(feature = "hosted", test))]
pub type HostedOperation<W> = Operation<W, std::sync::Mutex<State<W>>>;
impl<W: Work, L: Lock<State<W>>> Operation<W, L> {
    pub fn new(work: impl Into<W>) -> Arc<Self> {
        Arc::new(Self {
            state: L::from(State {
                phase: Phase::Pending(work.into()),
                subscription: None,
            }),
            marker: PhantomData,
        })
    }
    pub fn ready(&self) -> bool {
        matches!(&self.state.guard().phase,Phase::Pending(w) if w.ready())
    }
    /// The caller rechecks readiness after binding. If another executor
    /// already owns the work, that executor must perform the late recheck.
    pub fn bind(&self, target: &W::Target) {
        let mut state = self.state.guard();
        match &mut state.phase {
            Phase::Pending(w) => {
                let sub = w.subscribe(target);
                let old = core::mem::replace(&mut state.subscription, sub);
                drop(state);
                drop(old);
            }
            Phase::Running(next) => {
                let old = next.replace(target.clone());
                drop(state);
                drop(old);
            }
            Phase::Complete => {}
        }
    }
    pub fn run(&self) -> Option<W::Output> {
        let work = {
            let mut state = self.state.guard();
            if !matches!(&state.phase,Phase::Pending(w) if w.ready()) {
                return None;
            }
            let Phase::Pending(w) = core::mem::replace(&mut state.phase, Phase::Running(None))
            else {
                unreachable!()
            };
            w
        };
        // No guard, reference into the original frame or temporary borrow
        // crosses the attempt. Only this executor may return its work.
        let outcome = work.attempt();
        let mut state = self.state.guard();
        let Phase::Running(next) = core::mem::replace(&mut state.phase, Phase::Complete) else {
            unreachable!()
        };
        match outcome {
            ControlFlow::Break(value) => {
                let retired = state.subscription.take();
                drop(state);
                drop(retired);
                Some(value)
            }
            ControlFlow::Continue(work) => {
                let mut retired = None;
                let mut notify = false;
                if let Some(target) = &next {
                    retired = core::mem::replace(&mut state.subscription, work.subscribe(target));
                    notify = work.ready();
                }
                state.phase = Phase::Pending(work);
                drop(state);
                drop(retired);
                if notify {
                    W::notify(next.as_ref().unwrap());
                }
                None
            }
        }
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
        fn ready(&self) -> bool {
            self.available.load(Relaxed)
        }
        fn subscribe(&self, target: &Self::Target) -> Option<Self::Subscription> {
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
}
