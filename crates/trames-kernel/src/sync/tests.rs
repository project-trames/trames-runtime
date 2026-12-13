// SPDX-License-Identifier: GPL-3.0-or-later
extern crate std;
use super::{
    mutex::{Mutex, Park, Waiting, Wake},
    try_or_wait, Hosted, ShortLocks,
};
use alloc::sync::Arc;
use core::{
    cell::{Cell, RefCell},
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
};
use std::{
    sync::{mpsc, Barrier},
    thread,
    time::Duration,
};

#[test]
fn readiness_retry_neither_leaks_a_subscription_nor_registers_on_success() {
    let busy = Cell::new(true);
    let subscribers = Cell::new(0);
    struct Registration<'a>(&'a Cell<u32>);
    impl Drop for Registration<'_> {
        fn drop(&mut self) {
            self.0.set(self.0.get() - 1);
        }
    }
    let acquire = || (!busy.get()).then_some(1);
    let register = || {
        subscribers.set(subscribers.get() + 1);
        Registration(&subscribers)
    };
    let wait = try_or_wait(acquire, register).err().unwrap();
    assert_eq!(subscribers.get(), 1);
    drop(wait);
    assert_eq!(
        try_or_wait(acquire, || {
            busy.set(false);
            register()
        })
        .ok(),
        Some(1)
    );
    assert_eq!(subscribers.get(), 0);
    assert_eq!(try_or_wait::<_, ()>(acquire, || panic!()), Ok(1));
}

impl<T> super::Lock<T> for RefCell<T> {
    fn guard(&self) -> impl core::ops::DerefMut<Target = T> {
        self.borrow_mut()
    }
}

struct Local;
impl ShortLocks for Local {
    type Gate<T> = RefCell<T>;
}
struct Count(Arc<AtomicUsize>);
impl Wake for Count {
    fn wake(&self) {
        self.0.fetch_add(1, Relaxed);
    }
}
type LocalMutex = Mutex<Local, Count>;
fn queued(m: &Arc<LocalMutex>, count: &Arc<AtomicUsize>) -> Waiting<Local, Count> {
    m.enter(
        || Count(count.clone()),
        || panic!("stole a held or reserved mutex"),
    )
    .err()
    .unwrap()
}

#[test]
fn release_before_park_and_spurious_resume_do_not_replay_the_operation() {
    let m = Arc::<LocalMutex>::default();
    let wakes = Arc::new(AtomicUsize::new(0));
    let wait = m
        .enter(
            || panic!(),
            || {
                let w = queued(&m, &wakes);
                w.resume(|| panic!("early execution")).err().unwrap()
            },
        )
        .ok()
        .unwrap();
    assert_eq!(wait.commit_park(), Park::Ready);
    assert_eq!(wakes.load(Relaxed), 0);
    let late = queued(&m, &wakes);
    assert_eq!(late.commit_park(), Park::Sleep);
    assert_eq!(wait.resume(|| 42).ok(), Some(42));
    assert_eq!(wakes.load(Relaxed), 1);
    assert_eq!(late.resume(|| 43).ok(), Some(43));
    assert!(m.enter(|| panic!(), || ()).is_ok());
}

#[test]
fn unlink_middle_tail_and_cancel_selected_hands_off_to_exactly_one_successor() {
    let m = Arc::<LocalMutex>::default();
    let wakes = Arc::new(AtomicUsize::new(0));
    let (a, b, c) = m
        .enter(
            || panic!(),
            || {
                let a = queued(&m, &wakes);
                let middle = queued(&m, &wakes);
                let b = queued(&m, &wakes);
                let tail = queued(&m, &wakes);
                drop(middle);
                drop(tail);
                let c = queued(&m, &wakes);
                for wait in [&a, &b, &c] {
                    assert_eq!(wait.commit_park(), Park::Sleep);
                }
                (a, b, c)
            },
        )
        .ok()
        .unwrap();
    assert_eq!(wakes.load(Relaxed), 1);
    drop(a);
    assert_eq!(wakes.load(Relaxed), 2);
    let c = c.resume(|| panic!()).err().unwrap();
    assert!(b.resume(|| ()).is_ok());
    assert_eq!(wakes.load(Relaxed), 3);
    drop(c);
    assert!(m
        .enter(
            || panic!(),
            || {
                drop(queued(&m, &wakes));
                drop(queued(&m, &wakes));
            }
        )
        .is_ok());
    assert!(m.enter(|| panic!(), || ()).is_ok());
}

// RefCell gates turn any callback under the queue lock into an immediate error.
struct Reenter(alloc::sync::Weak<Mutex<Local, Reenter>>);
impl Wake for Reenter {
    fn wake(&self) {
        let m = self.0.upgrade().unwrap();
        let late = m.enter(|| Reenter(Arc::downgrade(&m)), || panic!());
        assert!(late.is_err());
        drop(late);
    }
}
#[test]
fn wake_can_reenter_the_same_queue() {
    let m = Arc::<Mutex<Local, Reenter>>::default();
    let w = m
        .enter(
            || panic!(),
            || {
                let w = m
                    .enter(|| Reenter(Arc::downgrade(&m)), || panic!())
                    .err()
                    .unwrap();
                assert_eq!(w.commit_park(), Park::Sleep);
                w
            },
        )
        .ok()
        .unwrap();
    assert!(w.resume(|| ()).is_ok());
}

struct Channel(mpsc::Sender<()>);
impl Wake for Channel {
    fn wake(&self) {
        self.0.send(()).unwrap();
    }
}
#[test]
fn release_during_registration_acquires_without_sleeping() {
    let m = Arc::new(Mutex::<Hosted, Channel>::default());
    let (started, ready) = mpsc::channel();
    let (release, held) = mpsc::channel();
    let locked = m.clone();
    let owner = thread::spawn(move || {
        assert!(locked
            .enter(
                || panic!(),
                || {
                    started.send(()).unwrap();
                    held.recv_timeout(Duration::from_secs(5)).unwrap();
                }
            )
            .is_ok());
    });
    ready.recv_timeout(Duration::from_secs(5)).unwrap();
    let value = m.enter(
        || {
            release.send(()).unwrap();
            owner.join().unwrap();
            Channel(mpsc::channel().0)
        },
        || 42,
    );
    assert_eq!(value.ok(), Some(42));
}

#[test]
fn competing_executors_never_overlap_or_miss_a_parked_handoff() {
    let m = Arc::new(Mutex::<Hosted, Channel>::default());
    let active = AtomicUsize::new(0);
    let barrier = Barrier::new(6);
    let total = AtomicUsize::new(0);
    thread::scope(|scope| {
        for _ in 0..6 {
            scope.spawn(|| {
                let (tx, rx) = mpsc::channel();
                barrier.wait();
                let work = || {
                    assert_eq!(active.fetch_add(1, Relaxed), 0);
                    total.fetch_add(1, Relaxed);
                    assert_eq!(active.fetch_sub(1, Relaxed), 1);
                };
                for _ in 0..512 {
                    if let Err(wait) = m.enter(|| Channel(tx.clone()), work) {
                        if wait.commit_park() == Park::Sleep {
                            rx.recv_timeout(Duration::from_secs(5)).unwrap();
                        }
                        assert!(wait.resume(work).is_ok());
                    }
                }
                assert!(rx.try_recv().is_err());
            });
        }
    });
    assert_eq!(total.load(Relaxed), 3072);
}

struct Delayed {
    generation: usize,
    notices: mpsc::Sender<usize>,
    delay: Option<Arc<Barrier>>,
}
impl Wake for Delayed {
    fn wake(&self) {
        self.notices.send(self.generation).unwrap();
        if let Some(delay) = &self.delay {
            delay.wait();
        }
    }
}

#[test]
fn cancel_in_flight_offer_lets_the_next_task_run_before_the_old_wake_returns() {
    let m = Arc::new(Mutex::<Hosted, Delayed>::default());
    let gate = Arc::new(Barrier::new(2));
    let (tx, rx) = mpsc::channel();
    let (pending, waits) = mpsc::channel();
    let lock = m.clone();
    let barrier = gate.clone();
    let owner = thread::spawn(move || {
        assert!(lock
            .enter(
                || panic!(),
                || {
                    let queue = |generation, delay| {
                        let w = lock
                            .enter(
                                || Delayed {
                                    generation,
                                    notices: tx.clone(),
                                    delay,
                                },
                                || panic!(),
                            )
                            .err()
                            .unwrap();
                        assert_eq!(w.commit_park(), Park::Sleep);
                        w
                    };
                    pending
                        .send((queue(7, Some(barrier)), queue(8, None)))
                        .unwrap();
                }
            )
            .is_ok());
    });
    let (old, new) = waits.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), 7);
    drop(old);
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), 8);
    assert_eq!(new.resume(|| 8).ok(), Some(8));
    assert!(m.enter(|| panic!(), || ()).is_ok());
    gate.wait();
    owner.join().unwrap();
}
