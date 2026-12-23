// SPDX-License-Identifier: GPL-3.0-or-later
//! A device completion can call wake_io on the same executor, even while
//! waiting for a lane with a sleeper bucket held. The signal is already
//! latched. Dispatch the callback after the last scheduler lock is released.
use alloc::sync::{Arc, Weak};
use core::cell::RefCell;
use core::marker::PhantomData;
use core::ops::{Deref, DerefMut};
use trames_kernel::sync::batch::Batch;
use trames_shared::{IoSignal, IoWake};

struct Local {
    depth: usize,
    draining: bool,
    pending: Batch<(Weak<dyn IoWake>, Arc<IoSignal>)>,
}

trames_shared::thread_local! {
    static LOCAL: RefCell<Local> = const { RefCell::new(Local {
        depth: 0, draining: false, pending: Batch::Empty,
    }) };
}

// Queue guards cannot migrate. Other CPUs still publish directly. Keep only
// owned signals here, never a queue borrow or a pointer into a task stack.
pub(super) struct Scope(PhantomData<*mut ()>);
impl Scope {
    pub(super) fn enter() -> Self {
        LOCAL.with_borrow_mut(|local| local.depth += 1);
        Self(PhantomData)
    }
}

// Field order matters. Release the actual lock, including any synchronous
// unlock notification, before re-entering the scheduler on this executor.
pub(super) struct Guard<G>(G, Scope);
impl<G> Guard<G> {
    pub(super) fn new(inner: G) -> Self {
        Self(inner, Scope::enter())
    }
}
impl<G: Deref> Deref for Guard<G> {
    type Target = G::Target;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl<G: DerefMut> DerefMut for Guard<G> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

pub(super) fn defer<T: IoWake + 'static>(target: &Weak<T>, signal: &Arc<IoSignal>) -> bool {
    LOCAL.with_borrow_mut(|local| {
        if local.depth == 0 {
            return false;
        }
        local.pending.append((target.clone(), signal.clone()));
        true
    })
}

impl Drop for Scope {
    fn drop(&mut self) {
        let mut pending = LOCAL.with_borrow_mut(|local| {
            local.depth -= 1;
            if local.depth != 0 || local.draining {
                return None;
            }
            let batch = local.pending.take()?;
            local.draining = true;
            Some(batch)
        });
        while let Some(batch) = pending {
            // notify() would coalesce with the original fired bit. Deliver the
            // original signal identity, including for affinity notifications.
            batch.drain(|(target, signal)| {
                if let Some(target) = target.upgrade() {
                    target.wake_io(&signal);
                }
            });
            pending = LOCAL.with_borrow_mut(|local| {
                let next = local.pending.take();
                local.draining = next.is_some();
                next
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    struct Target {
        me: Weak<Self>,
        calls: AtomicUsize,
    }
    impl IoWake for Target {
        fn wake_io(&self, signal: &Arc<IoSignal>) {
            if defer(&self.me, signal) {
                return;
            }
            assert!(signal.ready());
            let n = self.calls.fetch_add(1, Relaxed);
            if n == 0 {
                let _scope = Scope::enter();
                IoSignal::new(2, self.me.clone()).notify();
            }
            assert_eq!(self.calls.load(Relaxed), n + 1);
        }
    }

    #[test]
    fn latched_wake_survives_unlock_and_nested_publication() {
        let target = Arc::new_cyclic(|me| Target {
            me: me.clone(),
            calls: AtomicUsize::new(0),
        });
        let signal = IoSignal::new(1, Arc::downgrade(&target) as Weak<dyn IoWake>);
        let scope = Scope::enter();
        {
            let _nested = Scope::enter();
            signal.notify();
            signal.notify();
        }
        assert!(signal.ready());
        assert_eq!(target.calls.load(Relaxed), 0);
        drop(scope);
        assert_eq!(target.calls.load(Relaxed), 2);
        signal.reset();
        signal.notify();
        assert_eq!(target.calls.load(Relaxed), 3);
    }

    #[test]
    fn local_delivery_defers_reentry_through_bucket_lane_and_unlock() {
        use std::sync::Mutex;
        struct Scheduler {
            me: Weak<Self>,
            bucket: Mutex<u32>,
            lane: Mutex<u32>,
        }
        impl IoWake for Scheduler {
            fn wake_io(&self, signal: &Arc<IoSignal>) {
                if defer(&self.me, signal) {
                    return;
                }
                let mut bucket = self.bucket.try_lock().expect("bucket still held");
                let mut lane = self.lane.try_lock().expect("lane still held");
                *bucket += signal.pid;
                *lane += signal.pid;
            }
        }
        let s = Arc::new_cyclic(|me| Scheduler {
            me: me.clone(),
            bucket: Mutex::new(0),
            lane: Mutex::new(0),
        });
        // No epoch guard. A device completion while acquiring the lane
        // re-enters the very bucket that directed delivery already owns.
        let bucket = Guard::new(s.bucket.lock().unwrap());
        let signal = IoSignal::new(1, s.me.clone());
        signal.notify();
        let lane = Guard::new(s.lane.try_lock().unwrap());
        assert!(signal.ready());
        IoSignal::new(2, s.me.clone()).notify();
        drop(bucket);
        assert_eq!(*lane, 0);
        drop(lane);
        assert_eq!(*s.bucket.lock().unwrap(), 3);
        assert_eq!(*s.lane.lock().unwrap(), 3);
    }

    #[test]
    fn only_local_callbacks_wait_and_retired_targets_are_not_kept_alive() {
        let make = || {
            Arc::new_cyclic(|me| Target {
                me: me.clone(),
                calls: AtomicUsize::new(1),
            })
        };
        let live = make();
        let retired = make();
        let scope = Scope::enter();
        IoSignal::new(1, retired.me.clone()).notify();
        IoSignal::new(1, live.me.clone()).notify();
        let weak = retired.me.clone();
        drop(retired);
        assert!(weak.upgrade().is_none());
        let peer = IoSignal::new(2, live.me.clone());
        std::thread::spawn(move || peer.notify()).join().unwrap();
        assert_eq!(live.calls.load(Relaxed), 2);
        drop(scope);
        assert_eq!(live.calls.load(Relaxed), 3);
    }
}
