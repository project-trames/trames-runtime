// SPDX-License-Identifier: GPL-3.0-or-later
extern crate std;
use super::*;
use crate::{executors, service_io, EmbeddingWait};
use alloc::vec::Vec;
use core::{cell::Cell, sync::atomic::AtomicUsize, time::Duration};
use std::{
    sync::{mpsc, Mutex, OnceLock},
    thread,
};

crate::thread_local! {static INDEX: Cell<usize> = const { Cell::new(0) };}
#[derive(Default)]
struct Events {
    interrupt: OnceLock<(mpsc::Sender<()>, Mutex<mpsc::Receiver<()>>)>,
    armed: Option<mpsc::Sender<()>>,
    kicks: AtomicUsize,
}
impl Events {
    fn event(&self) -> &(mpsc::Sender<()>, Mutex<mpsc::Receiver<()>>) {
        self.interrupt.get_or_init(|| {
            let (tx, rx) = mpsc::channel();
            (tx, Mutex::new(rx))
        })
    }
}
impl CpuEvents for Events {
    fn current(&self) -> usize {
        INDEX.with(Cell::get)
    }
    fn interrupt(&self, cpu: usize) {
        assert!(!crate::spin::current().disabled());
        assert_eq!(cpu, 72);
        self.kicks.fetch_add(1, Relaxed);
        self.event().0.send(()).unwrap();
    }
    fn sleep(&self, deadline: Option<Instant>, _: IdleReason) {
        assert!(!crate::spin::current().disabled());
        assert_eq!(self.current(), 72);
        assert_eq!(deadline, None);
        self.armed.as_ref().unwrap().send(()).unwrap();
        self.event()
            .1
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(5))
            .expect("missed armed wake");
    }
}
fn board(events: Arc<Events>) -> Arc<Resident> {
    Resident::new(NonZeroUsize::new(73).unwrap(), events)
}

#[test]
fn targeted_wake_and_concurrent_senders_drain_every_turn_on_the_owner() {
    let (tx, rx) = mpsc::channel();
    let events = Arc::new(Events {
        armed: Some(tx),
        ..Default::default()
    });
    let board = board(events.clone());
    let counters: Arc<[AtomicUsize]> = (0..4).map(|_| AtomicUsize::new(0)).collect();
    thread::scope(|scope| {
        scope.spawn(|| {
            INDEX.with(|c| c.set(72));
            board.serve().unwrap();
            assert!(executors().is_none());
        });
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        board
            .boot(|| {
                let handle = executors().unwrap();
                thread::scope(|producers| {
                    for id in 0..4 {
                        let handle = handle.clone();
                        let counters = counters.clone();
                        producers.spawn(move || {
                            for n in 0..512 {
                                let counters = counters.clone();
                                handle
                                    .dispatch(
                                        72,
                                        Box::new(move || {
                                            assert!(!crate::spin::current().disabled());
                                            INDEX.with(|c| assert_eq!(c.get(), 72));
                                            assert_eq!(counters[id].fetch_add(1, Relaxed), n);
                                        }),
                                    )
                                    .unwrap();
                            }
                        });
                    }
                });
            })
            .unwrap();
    });
    assert!(events.kicks.load(Relaxed) > 0);
    assert!(counters.iter().all(|n| n.load(Relaxed) == 512));
}

#[test]
fn nested_wait_services_devices_but_never_starts_a_second_epoch() {
    let events = Arc::<Events>::default();
    let board = board(events.clone());
    let order = Arc::new(Slot::new(Vec::with_capacity(4)));
    board
        .boot(|| {
            let handle = executors().unwrap();
            assert!(board.serve().is_err());
            assert!(handle.dispatch(73, Box::new(|| panic!())).is_err());
            let outer = EmbeddingWait::new().unwrap();
            let first = order.clone();
            handle
                .dispatch(
                    0,
                    Box::new(move || {
                        first.with(|v| v.push(1));
                        let inner = EmbeddingWait::new().unwrap();
                        let signal = inner.wake();
                        let callback = first.clone();
                        executors()
                            .unwrap()
                            .submit(Box::new(move || {
                                callback.with(|v| v.push(2));
                                signal.notify();
                            }))
                            .unwrap();
                        assert!(crate::io_pending());
                        inner.wait().unwrap();
                        assert!(!crate::io_pending());
                        first.with(|v| v.push(3));
                    }),
                )
                .unwrap();
            let second = order.clone();
            let complete = outer.wake();
            handle
                .dispatch(
                    0,
                    Box::new(move || {
                        second.with(|v| v.push(4));
                        complete.notify();
                    }),
                )
                .unwrap();
            outer.wait().unwrap();
        })
        .unwrap();
    assert_eq!(order.with(core::mem::take), [1, 2, 3, 4]);
    assert_eq!(events.kicks.load(Relaxed), 0);
}

#[test]
fn shutdown_cancels_outside_the_gate_and_rejects_reentry() {
    struct Cancel(Arc<dyn Executors>, Arc<AtomicUsize>);
    impl Drop for Cancel {
        fn drop(&mut self) {
            assert!(!crate::spin::current().disabled());
            assert!(self.0.submit(Box::new(|| panic!())).is_err());
            assert!(self.0.dispatch(72, Box::new(|| panic!())).is_err());
            self.1.fetch_add(1, Relaxed);
        }
    }
    let board = board(Arc::default());
    let count = Arc::<AtomicUsize>::default();
    let handle = board
        .boot(|| {
            let handle = executors().unwrap();
            for _ in 0..32 {
                let count = count.clone();
                handle
                    .submit(Box::new(move || {
                        count.fetch_add(1, Relaxed);
                    }))
                    .unwrap();
            }
            service_io().unwrap();
            assert_eq!(count.load(Relaxed), 1);
            let cancel = Cancel(handle.clone(), count.clone());
            handle
                .submit(Box::new(move || {
                    drop(cancel);
                    panic!()
                }))
                .unwrap();
            handle
        })
        .unwrap();
    board.shutdown();
    assert_eq!(count.load(Relaxed), 2);
    assert!(handle.dispatch(0, Box::new(|| panic!())).is_err());
    assert!(board.boot(|| panic!()).is_err());
    assert!(executors().is_none());
}

#[test]
fn control_wait_preserves_early_notification_and_does_not_call_back() {
    let board = board(Arc::default());
    let count = Arc::<AtomicUsize>::default();
    board
        .boot(|| {
            let handle = executors().unwrap();
            let ran = count.clone();
            handle
                .dispatch(
                    0,
                    Box::new(move || {
                        ran.fetch_add(1, Relaxed);
                    }),
                )
                .unwrap();
            let wait = EmbeddingWait::new().unwrap();
            handle.wait_control(wait.signal());
            assert_eq!(count.load(Relaxed), 0);
            wait.wake().notify();
            handle.wait_control(wait.signal());
            assert_eq!(count.load(Relaxed), 0);
        })
        .unwrap();
    assert_eq!(count.load(Relaxed), 1);
}

#[test]
fn a_completion_wakes_its_waiting_cpu_while_another_turn_is_queued() {
    let (tx, rx) = mpsc::channel();
    let (signal, receive) = mpsc::channel();
    let events = Arc::new(Events {
        armed: Some(tx),
        ..Default::default()
    });
    let board = board(events.clone());
    let finished = Arc::<AtomicBool>::default();
    thread::scope(|scope| {
        board
            .boot(|| {
                let handle = executors().unwrap();
                let done = finished.clone();
                handle
                    .dispatch(
                        72,
                        Box::new(move || {
                            let wait = EmbeddingWait::new().unwrap();
                            signal.send(wait.wake()).unwrap();
                            wait.wait().unwrap();
                            assert!(wait.signal().ready());
                            done.store(true, Release);
                        }),
                    )
                    .unwrap();
                let check = finished.clone();
                let (ack, received) = mpsc::channel();
                handle
                    .dispatch(
                        72,
                        Box::new(move || {
                            assert!(check.load(Acquire));
                            ack.send(()).unwrap();
                        }),
                    )
                    .unwrap();
                scope.spawn(|| {
                    INDEX.with(|c| c.set(72));
                    board.serve().unwrap();
                });
                let wake = receive.recv_timeout(Duration::from_secs(5)).unwrap();
                rx.recv_timeout(Duration::from_secs(5)).unwrap();
                wake.notify();
                received.recv_timeout(Duration::from_secs(5)).unwrap();
            })
            .unwrap();
    });
    assert!(events.kicks.load(Relaxed) > 0);
}

#[test]
fn control_contention_waits_for_owner_without_recursive_dispatch() {
    use crate::sync::ControlMutex;
    let (armed, sleeping) = mpsc::channel();
    let events = Arc::new(Events {
        armed: Some(armed),
        ..Default::default()
    });
    let board = board(events);
    let state = Arc::new(ControlMutex::new(0usize));
    let (completed, done) = mpsc::channel();
    thread::scope(|scope| {
        scope.spawn(|| {
            INDEX.with(|c| c.set(72));
            board.serve().unwrap();
        });
        sleeping.recv_timeout(Duration::from_secs(5)).unwrap();
        board
            .boot(|| {
                let mut owner = state.lock().unwrap();
                let sender = executors().unwrap();
                let remote = state.clone();
                sender
                    .dispatch(
                        72,
                        Box::new(move || {
                            let mut next = remote.lock().unwrap();
                            assert_eq!(*next, 1);
                            *next = 2;
                        }),
                    )
                    .unwrap();
                sleeping.recv_timeout(Duration::from_secs(5)).unwrap();
                let later = state.clone();
                sender
                    .dispatch(
                        72,
                        Box::new(move || {
                            completed.send(*later.lock().unwrap()).unwrap();
                        }),
                    )
                    .unwrap();
                // An unrelated queued turn wakes WFI, but the same control
                // operation must rearm its wait before touching that turn.
                sleeping.recv_timeout(Duration::from_secs(5)).unwrap();
                *owner = 1;
                drop(owner);
                assert_eq!(done.recv_timeout(Duration::from_secs(5)).unwrap(), 2);
            })
            .unwrap();
    });
}

#[test]
fn ready_protocol_runs_on_busy_turn_and_in_nested_wait() {
    struct Device {
        ready: Arc<crate::Readiness>,
        calls: AtomicUsize,
        release: Arc<crate::EmbeddingWake>,
    }
    impl Protocol for Device {
        fn identity(&self) -> usize {
            self as *const Self as usize
        }
        fn alive(&self) -> bool {
            self.calls.load(Relaxed) < 3
        }
        fn changed(&self) -> Arc<crate::Readiness> {
            self.ready.clone()
        }
        fn progress(&self, _: &Arc<IoSignal>) -> io::Result<crate::ProtocolTurn> {
            assert!(!crate::spin::current().disabled());
            if self.calls.fetch_add(1, Relaxed) == 2 {
                self.release.notify();
            }
            Ok(crate::ProtocolTurn::Observed((Vec::new(), None)))
        }
    }
    board(Arc::default())
        .boot(|| {
            let outer = EmbeddingWait::new().unwrap();
            let done = outer.wake();
            executors()
                .unwrap()
                .dispatch(
                    0,
                    Box::new(move || {
                        let inner = EmbeddingWait::new().unwrap();
                        let device = Arc::new(Device {
                            ready: Arc::default(),
                            calls: AtomicUsize::new(0),
                            release: inner.wake(),
                        });
                        inner.wake().register_protocol(device.clone()).unwrap();
                        service_io().unwrap();
                        service_io().unwrap();
                        assert_eq!(device.calls.load(Relaxed), 1);
                        device.ready.notify_atomic();
                        service_io().unwrap();
                        assert_eq!(device.calls.load(Relaxed), 2);
                        device.ready.notify_atomic();
                        inner.wait().unwrap();
                        assert_eq!(device.calls.load(Relaxed), 3);
                        done.notify();
                    }),
                )
                .unwrap();
            outer.wait().unwrap();
        })
        .unwrap();
}

/// A protocol belongs to the CPU, even after the turn that registered it
/// returns. The test clock is fixed; inject a device edge at the actual idle
/// boundary instead of relying on the host scheduler.
struct IdleProtocol {
    changed: Arc<crate::Readiness>,
    calls: AtomicUsize,
    deadline: Instant,
    board: Weak<Resident>,
    fail: bool,
}
impl Protocol for IdleProtocol {
    fn identity(&self) -> usize {
        self as *const Self as usize
    }
    fn alive(&self) -> bool {
        true
    }
    fn changed(&self) -> Arc<crate::Readiness> {
        self.changed.clone()
    }
    fn progress(&self, _: &Arc<IoSignal>) -> io::Result<crate::ProtocolTurn> {
        assert!(!crate::spin::current().disabled());
        if self.fail {
            return Err(io::Error::from_raw_os_error(5));
        }
        let count = self.calls.fetch_add(1, Relaxed);
        if count == 0 {
            return Ok(crate::ProtocolTurn::Observed((
                Vec::new(),
                Some(Instant::now()),
            )));
        }
        if count == 2 {
            self.board.upgrade().unwrap().shutdown();
        }
        Ok(crate::ProtocolTurn::Observed((
            Vec::new(),
            Some(self.deadline),
        )))
    }
}
struct IdleEvents {
    edge: Arc<crate::Readiness>,
    deadline: Instant,
    sleeps: AtomicUsize,
}
impl CpuEvents for IdleEvents {
    fn current(&self) -> usize {
        0
    }
    fn interrupt(&self, cpu: usize) {
        assert_eq!(cpu, 0)
    }
    fn sleep(&self, deadline: Option<Instant>, reason: IdleReason) {
        assert!(matches!(reason, IdleReason::Executor));
        assert_eq!(deadline, Some(self.deadline));
        assert_eq!(self.sleeps.fetch_add(1, Relaxed), 0);
        self.edge.notify_atomic();
    }
}

#[test]
fn outer_executor_honors_protocol_timer_edge_and_error_after_turn() {
    for fail in [false, true] {
        let events = Arc::new(IdleEvents {
            edge: Arc::default(),
            deadline: Instant::now() + Duration::from_secs(1),
            sleeps: AtomicUsize::new(0),
        });
        let board = Resident::new(NonZeroUsize::MIN, events.clone());
        let device = Arc::new(IdleProtocol {
            changed: events.edge.clone(),
            calls: AtomicUsize::new(0),
            deadline: events.deadline,
            board: Arc::downgrade(&board),
            fail,
        });
        let entry = device.clone();
        board
            .enqueue(
                0,
                Box::new(move || {
                    EmbeddingWait::new()
                        .unwrap()
                        .wake()
                        .register_protocol(entry)
                        .unwrap();
                }),
                false,
            )
            .unwrap();
        let result = board.serve();
        if fail {
            assert_eq!(result.unwrap_err().raw_os_error(), Some(5));
            assert_eq!(events.sleeps.load(Relaxed), 0);
        } else {
            result.unwrap();
            assert_eq!(device.calls.load(Relaxed), 3);
            assert_eq!(events.sleeps.load(Relaxed), 1);
        }
    }
}

#[test]
fn idle_signal_reuses_delivered_generations_and_isolates_late_timer_races() {
    INDEX.with(|i| i.set(0));
    board(Arc::new(Events::default()))
        .boot(|| {
            let mut slot = None;
            let arm = |slot: &mut Option<EmbeddingWait>, at| {
                EmbeddingWait::arm_idle(slot, at).unwrap();
                let signal = slot.as_ref().unwrap().signal();
                assert!(!signal.ready());
                signal.clone()
            };
            let first = arm(&mut slot, None);
            first.notify();
            let second = arm(&mut slot, Some(Instant::now()));
            assert!(
                Arc::ptr_eq(&first, &second),
                "no new allocation for completed delivery"
            );
            drop(first);
            slot.as_ref().unwrap().wait().unwrap();
            let third = arm(&mut slot, None);
            assert!(!Arc::ptr_eq(&second, &third));
            second.notify();
            assert!(
                !third.ready(),
                "late signal completed a different idle generation"
            );
            let ptr = Arc::as_ptr(&third);
            drop(third);
            assert_eq!(
                ptr,
                Arc::as_ptr(&arm(&mut slot, None)),
                "withdrawal without selection"
            );
        })
        .unwrap();
}

#[test]
fn task_mutex_returns_the_lane_before_unlock_and_resumes_after_release() {
    let (armed, sleeping) = mpsc::channel();
    let board = board(Arc::new(Events {
        armed: Some(armed),
        ..Default::default()
    }));
    let state = Arc::new(crate::sync::Mutex::new(0usize));
    let (park, parked) = mpsc::channel();
    let (later, ran) = mpsc::channel();
    let (completed, done) = mpsc::channel();
    thread::scope(|scope| {
        scope.spawn(|| {
            INDEX.with(|c| c.set(72));
            board.serve().unwrap();
        });
        let limit = Duration::from_secs(5);
        sleeping.recv_timeout(limit).unwrap();
        board
            .boot(|| {
                let mut owner = state.lock().unwrap();
                let sender = executors().unwrap();
                let remote = state.clone();
                sender
                    .dispatch(
                        72,
                        Box::new(move || {
                            let release = remote.lock_or_wait().err().unwrap();
                            let mut waiting = EmbeddingWait::new().unwrap();
                            waiting.retain(release.subscribe(waiting.signal()));
                            park.send((waiting, release)).unwrap();
                        }),
                    )
                    .unwrap();
                let (waiting, release) = parked.recv_timeout(limit).unwrap();
                sender
                    .dispatch(
                        72,
                        Box::new(move || later.send(INDEX.with(Cell::get)).unwrap()),
                    )
                    .unwrap();
                assert_eq!(ran.recv_timeout(limit).unwrap(), 72);
                assert!(!release.ready() && !waiting.signal().ready());
                *owner = 41;
                drop(owner);
                let remote = state.clone();
                sender
                    .dispatch(
                        72,
                        Box::new(move || {
                            assert!(release.ready() && waiting.signal().ready());
                            let mut value = remote.lock_or_wait().unwrap();
                            *value += 1;
                            completed.send(*value).unwrap();
                        }),
                    )
                    .unwrap();
                assert_eq!(done.recv_timeout(limit).unwrap(), 42);
            })
            .unwrap();
    });
}

#[test]
fn shutdown_consumed_by_nested_control_wait_cannot_park_the_outer_executor() {
    // Events::sleep rejects any attempt to sleep on CPU 0.
    let board = board(Arc::default());
    board
        .enter(|driver| {
            let owner = board.clone();
            driver
                .submit(Box::new(move || {
                    let wait = EmbeddingWait::new().unwrap();
                    owner.shutdown();
                    executors().unwrap().wait_control(wait.signal());
                    assert!(!owner.lanes[0].idle.has_pending());
                }))
                .unwrap();
            driver.serve().unwrap();
        })
        .unwrap();
}
