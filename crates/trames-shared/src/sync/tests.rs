// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
extern crate std;
use crate::IoWake;
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::{sync::Barrier, thread};

#[derive(Default)]
struct Wake(AtomicUsize);
impl IoWake for Wake {
    fn wake_io(&self, _: &Arc<IoSignal>) {
        assert!(!current().disabled());
        self.0.fetch_add(1, Relaxed);
    }
}
fn waiter() -> (Arc<dyn IoWake>, Arc<IoSignal>) {
    let owner: Arc<dyn IoWake> = Arc::new(Wake::default());
    let signal = IoSignal::new(1, Arc::downgrade(&owner));
    (owner, signal)
}
#[test]
fn nested_reservations_do_not_grant_conflicting_borrows_or_release_a_live_loan() {
    let lock = RwLock::new(alloc::vec![3]);
    let (_task, signal) = waiter();
    let a = lock.reserve_on(&signal).ok().unwrap();
    let b = lock.reserve_on(&signal).ok().unwrap();
    let r = lock.read().unwrap();
    assert_eq!(r.len(), lock.read().unwrap().len());
    assert!(lock.write().is_err());
    drop(r);
    let mut w = lock.write().unwrap();
    assert!(!current().disabled());
    w.push(4);
    assert!(lock.write().is_err() && lock.read().is_err());
    let waiting = thread::scope(|s| {
        s.spawn(|| lock.read_on(&signal).err().unwrap())
            .join()
            .unwrap()
    });
    drop((a, b));
    assert!(!signal.ready());
    assert!(lock.read().is_err());
    drop(w);
    assert!(signal.ready());
    drop(waiting);
    assert_eq!(lock.read().unwrap().as_slice(), [3, 4]);
}
#[test]
fn shared_reads_can_outlive_admission_and_wake_their_own_waiters() {
    let lock = RwLock::new(1);
    let (_rt, r) = waiter();
    let (_wt, w) = waiter();
    let hold = lock.reserve_on(&r).ok().unwrap();
    let loan = lock.read().unwrap();
    let pending = thread::scope(|s| s.spawn(|| lock.read_on(&r).err().unwrap()).join().unwrap());
    drop(hold);
    assert!(r.ready());
    drop(pending);
    let more = lock.read_on(&r).ok().unwrap();
    let writer = lock.write_on(&w).err().unwrap();
    drop(loan);
    assert!(!w.ready());
    drop(more);
    assert!(w.ready());
    drop(writer);
    *lock.write_on(&w).ok().unwrap() = 2;
    assert_eq!(lock.into_inner().unwrap(), 2);
}
#[test]
fn mutex_waiter_cancels_or_retries_without_replaying_the_owner() {
    let lock = Mutex::new(core::cell::Cell::new(0));
    let (_owner, me) = waiter();
    let (_other, remote) = waiter();
    let (_canceled, canceled) = waiter();
    let admission = lock.reserve_on(&me).ok().unwrap();
    let pending = thread::scope(|s| {
        s.spawn(|| {
            assert!(lock.lock().is_err());
            drop(lock.lock_on(&canceled).err().unwrap());
            lock.reserve_on(&remote).err().unwrap()
        })
        .join()
        .unwrap()
    });
    {
        let state = lock.lock().unwrap();
        state.set(state.get() + 1);
        assert!(lock.lock().is_err());
    }
    assert!(!remote.ready());
    drop(admission);
    assert!(remote.ready() && !canceled.ready());
    drop(pending);
    let state = lock.lock_on(&remote).ok().unwrap();
    assert_eq!(state.get(), 1);
}
#[test]
fn publication_racing_last_unlock_has_a_guard_or_a_live_notification() {
    for _ in 0..128 {
        let (_owner, signal) = waiter();
        let lock = RwLock::new(0);
        let mut writer = lock.write().unwrap();
        let barrier = Barrier::new(2);
        let pending = thread::scope(|s| {
            let reader = s.spawn(|| {
                barrier.wait();
                match lock.read_on(&signal) {
                    Ok(value) => {
                        assert_eq!(*value, 9);
                        None
                    }
                    Err(waiting) => Some(waiting),
                }
            });
            *writer = 9;
            barrier.wait();
            drop(writer);
            reader.join().unwrap()
        });
        if pending.is_some() {
            assert!(signal.ready());
        }
    }
}

#[test]
fn resource_wait_detaches_only_after_last_reader_and_survives_reacquisition() {
    let lock = RwLock::new(7);
    let a = lock.read_or_wait().ok().unwrap();
    let b = lock.read_or_wait().ok().unwrap();
    let first = lock.write_or_wait().err().unwrap();
    let other = lock.write_or_wait().err().unwrap();
    assert!(Arc::ptr_eq(&first, &other));
    let (_task, signal) = waiter();
    let (_task2, canceled) = waiter();
    let _watch = first.subscribe(&signal);
    drop(other.subscribe(&canceled));
    drop(a);
    assert!(!first.ready() && !signal.ready());
    drop(b);
    let mut writer = lock.write_or_wait().ok().unwrap();
    assert!(first.ready() && signal.ready() && !canceled.ready());
    let next = lock.read_or_wait().err().unwrap();
    assert!(!Arc::ptr_eq(&first, &next));
    assert!(!next.ready());
    *writer += 1;
    drop(writer);
    let _late = next.subscribe(&canceled);
    assert!(next.ready() && canceled.ready());
    assert_eq!(*lock.read_or_wait().ok().unwrap(), 8);
}

#[test]
fn resource_wait_subscribe_races_release_without_a_lost_notification() {
    for _ in 0..128 {
        let (_owner, signal) = waiter();
        let lock = RwLock::new(0);
        let mut writer = lock.write().unwrap();
        let wait = lock.read_or_wait().err().unwrap();
        let barrier = Barrier::new(2);
        let _watch = thread::scope(|s| {
            let subscribe = s.spawn(|| {
                barrier.wait();
                wait.subscribe(&signal)
            });
            *writer = 13;
            barrier.wait();
            drop(writer);
            subscribe.join().unwrap()
        });
        assert!(wait.ready() && signal.ready());
        assert_eq!(*lock.read().unwrap(), 13);
    }
}

#[test]
fn control_metadata_and_resumable_operations_share_admission_and_release() {
    let graph = ControlRwLock::new(1);
    let (_reader, read) = waiter();
    let (_editor, edit) = waiter();
    let snapshot = graph.read().unwrap();
    let blocked = graph.reserve_on(&edit).err().unwrap();
    assert!(!edit.ready());
    drop(snapshot);
    assert!(edit.ready());
    drop(blocked);
    let turn = graph.reserve_on(&edit).ok().unwrap();
    let pending = thread::scope(|scope| {
        scope
            .spawn(|| graph.read_on(&read).err().unwrap())
            .join()
            .unwrap()
    });
    *graph.write().unwrap() = 2;
    assert!(!read.ready());
    drop(turn);
    assert!(read.ready());
    drop(pending);
    assert_eq!(*graph.read_on(&read).ok().unwrap(), 2);
}
