// SPDX-License-Identifier: GPL-3.0-or-later
extern crate std;
use super::*;
use crate::sync::{
    mutex::{Park, Wake},
    Hosted, ShortLocks,
};
use alloc::{sync::Arc, vec::Vec};
use core::{
    cell::RefCell,
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
};
use std::{sync::Barrier, thread};

// Any reentry under a gate fails immediately rather than deadlocking.
struct Gates;
impl ShortLocks for Gates {
    type Gate<T> = RefCell<T>;
}
#[derive(Clone, Default)]
struct Counter(Arc<AtomicUsize>);
impl Wake for Counter {
    fn wake(&self) {
        self.0.fetch_add(1, Relaxed);
    }
}

#[test]
fn completion_before_park_or_registration_needs_no_scheduler_call() {
    let event = CompletionFor::<Local<Gates, Counter>, ()>::default();
    let wakes = Counter::default();
    assert!(!event.resumable(|| panic!("trace check before publication")));
    let wait = event.listen(&wakes).unwrap();
    event.finish();
    assert_eq!(wait.commit_park(), Park::Ready);
    assert!(!event.resumable(|| true));
    assert!(event.resumable(|| false));
    assert!(event.listen(&wakes).is_none());
    assert_eq!(wakes.0.load(Relaxed), 0);
}

#[test]
fn cancelled_waiters_unlink_without_waking_or_reordering_neighbors() {
    let event = CompletionFor::<Local<Gates, Counter>, ()>::default();
    let mut waiters: Vec<_> = (0..7)
        .map(|_| {
            let wakes = Counter::default();
            let wait = event.listen(&wakes).unwrap();
            assert_eq!(wait.commit_park(), Park::Sleep);
            (wakes, Some(wait))
        })
        .collect();
    for i in [3, 0, 6, 4] {
        drop(waiters[i].1.take());
        assert_eq!(Arc::strong_count(&waiters[i].0 .0), 1);
    }
    let tail = Counter::default();
    let last = event.listen(&tail).unwrap();
    assert_eq!(last.commit_park(), Park::Sleep);
    event.finish();
    event.finish();
    for (wakes, wait) in waiters {
        assert_eq!(wakes.0.load(Relaxed), usize::from(wait.is_some()));
        if let Some(wait) = wait {
            assert_eq!(wait.commit_park(), Park::Ready);
        }
    }
    assert_eq!(tail.0.load(Relaxed), 1);
}

#[test]
fn wake_can_cancel_a_later_waiter_on_the_same_queue() {
    use alloc::rc::Rc;
    #[derive(Clone)]
    struct Callback(Rc<dyn Fn()>);
    impl Wake for Callback {
        fn wake(&self) {
            (self.0)()
        }
    }
    let event = CompletionFor::<Local<Gates, Callback>, ()>::default();
    let later = Rc::new(RefCell::new(None));
    let cancel = later.clone();
    let first = event
        .listen(&Callback(Rc::new(move || drop(cancel.borrow_mut().take()))))
        .unwrap();
    assert_eq!(first.commit_park(), Park::Sleep);
    let second = event
        .listen(&Callback(Rc::new(|| panic!("cancelled listener"))))
        .unwrap();
    assert_eq!(second.commit_park(), Park::Sleep);
    *later.borrow_mut() = Some(second);
    event.finish();
    assert!(later.borrow().is_none());
}

#[test]
fn concurrent_registration_and_publish_leave_no_sleeping_waiter() {
    // Keep the tickets until both finishers have returned so cancellation
    // cannot account for a lost wake. Include one committed waiter per round.
    for _ in 0..16 {
        let event = CompletionFor::<Local<Hosted, Counter>, ()>::default();
        let wakes = Counter::default();
        let first = event.listen(&wakes).unwrap();
        assert_eq!(first.commit_park(), Park::Sleep);
        let gate = Barrier::new(6);
        thread::scope(|s| {
            for _ in 0..2 {
                s.spawn(|| {
                    gate.wait();
                    event.finish()
                });
            }
            let readers: Vec<_> = (0..4)
                .map(|_| {
                    s.spawn(|| {
                        let count = Counter::default();
                        gate.wait();
                        let wait = event.listen(&count);
                        let slept = wait
                            .as_ref()
                            .is_some_and(|wait| wait.commit_park() == Park::Sleep);
                        (count, wait, slept)
                    })
                })
                .collect();
            readers
                .into_iter()
                .map(|r| r.join().unwrap())
                .collect::<Vec<_>>()
        })
        .into_iter()
        .for_each(|(count, wait, slept)| {
            assert_eq!(count.0.load(Relaxed), usize::from(slept));
            if let Some(wait) = wait {
                assert_eq!(wait.commit_park(), Park::Ready);
            }
        });
        assert_eq!(wakes.0.load(Relaxed), 1);
    }
}

#[test]
fn finish_between_the_miss_and_registration_discards_the_late_ticket() {
    use alloc::rc::Rc;
    struct DuringClone(Rc<dyn Fn()>);
    impl Clone for DuringClone {
        fn clone(&self) -> Self {
            (self.0)();
            Self(self.0.clone())
        }
    }
    impl Wake for DuringClone {
        fn wake(&self) {
            panic!("not parked")
        }
    }
    let event = Rc::new(CompletionFor::<Local<Gates, DuringClone>, ()>::default());
    let finish = Rc::downgrade(&event);
    let hook = DuringClone(Rc::new(move || finish.upgrade().unwrap().finish()));
    assert!(event.listen(&hook).is_none());
    assert_eq!(Rc::strong_count(&hook.0), 1);
    assert!(event.finished());
}

#[cfg(feature = "hosted")]
#[test]
fn vfork_keeps_nested_pid_until_the_last_completion_owner_departs() {
    let mut vfs = trames_vfs::Vfs::default();
    vfs.unshare_pid().unwrap();
    vfs.activate_child_pid(41).unwrap();
    vfs.activate_child_pid(42).unwrap();
    let ns = vfs.pid_namespace().clone();
    assert_eq!(ns.local(42), 2);
    let release = Arc::new(Completion::for_vfork(42, &ns));
    let parent = release.clone();
    drop(vfs);
    release.finish();
    drop(release);
    assert_eq!(parent.vfork_child(), Some(42));
    assert_eq!(ns.global(2), Some(42));
    drop(parent);
    assert_eq!(ns.global(2), None);
    assert_eq!(ns.local(42), 0);
}
