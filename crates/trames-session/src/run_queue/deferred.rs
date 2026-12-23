// SPDX-License-Identifier: GPL-3.0-or-later
//! A release or completion inside an epoch transaction can synchronously call
//! wake_io on the same executor. The event is already latched. Dispatch that
//! callback after publication, without trying to borrow the epoch twice.
use alloc::sync::{Arc, Weak};
use core::cell::RefCell;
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
pub(super) struct Scope;
impl Scope {
    pub(super) fn enter() -> Self {
        LOCAL.with_borrow_mut(|local| local.depth += 1);
        Self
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
