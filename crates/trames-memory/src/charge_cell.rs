// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-object admission for cold page accounting. Reserving RSS, consulting
//! a pager or reclaiming memory can allocate and re-enter the memory system.
//! Only one contender may do that work. Structural edits can still revoke
//! its snapshot. No spin guard spans the work or the wait.
use crate::MemoryError;
#[cfg(any(test, target_os = "none"))]
use crate::PageWait;
#[cfg(any(test, target_os = "none"))]
use alloc::sync::Arc;
use trames_shared::state::Slot;

#[derive(Default)]
struct State<T> {
    value: T,
    busy: bool,
    changed: bool,
    #[cfg(any(test, target_os = "none"))]
    wait: Option<Arc<PageWait>>,
}
#[derive(Default)]
pub(super) struct Cell<T> {
    state: Slot<State<T>>,
    #[cfg(not(target_os = "none"))]
    serial: parking_lot::Mutex<()>,
}
#[must_use]
pub(super) struct Permit<'a, T> {
    cell: &'a Cell<T>,
    #[cfg(not(target_os = "none"))]
    guard: Option<parking_lot::MutexGuard<'a, ()>>,
}

impl<T> Cell<T> {
    pub(super) fn new(value: T) -> Self {
        Self {
            state: Slot::new(State {
                value,
                busy: false,
                changed: false,
                #[cfg(any(test, target_os = "none"))]
                wait: None,
            }),
            #[cfg(not(target_os = "none"))]
            serial: Default::default(),
        }
    }
    pub(super) fn read<R>(&self, f: impl FnOnce(&T) -> R) -> R {
        self.state.with(|s| f(&s.value))
    }
    // A pre-admitted lease needs no new reservation. Never bypass an
    // in-flight admission or invalidate its snapshot on a failed attempt.
    pub(super) fn edit_idle<R>(&self, f: impl FnOnce(&mut T) -> R) -> Option<R> {
        self.state.with(|s| (!s.busy).then(|| f(&mut s.value)))
    }
    // Synchronous reclaim must skip a page already attempting admission.
    pub(super) fn idle<R>(&self, f: impl FnOnce(&T) -> R) -> Option<R> {
        self.state.with(|s| (!s.busy).then(|| f(&s.value)))
    }
    // Only move scalars or existing handles here. Retired references must
    // leave the slot before drop. Order: RSS owner -> cache -> bytes.
    pub(super) fn edit<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        self.state.with(|s| {
            s.changed = s.busy;
            f(&mut s.value)
        })
    }
    pub(super) fn claim(&self) -> Result<Permit<'_, T>, MemoryError> {
        #[cfg(not(target_os = "none"))]
        let guard = Some(self.serial.lock());
        #[cfg(any(test, target_os = "none"))]
        self.reserve()?;
        #[cfg(not(any(test, target_os = "none")))]
        self.state.with(|s| {
            s.busy = true;
            s.changed = false;
        });
        Ok(Permit {
            cell: self,
            #[cfg(not(target_os = "none"))]
            guard,
        })
    }
    #[cfg(any(test, target_os = "none"))]
    fn reserve(&self) -> Result<(), MemoryError> {
        fn attempt<T>(
            s: &mut State<T>,
            prepared: &mut Option<Arc<PageWait>>,
        ) -> Option<Result<(), Arc<PageWait>>> {
            if !s.busy {
                s.busy = true;
                s.changed = false;
                return Some(Ok(()));
            }
            if s.wait.is_none() {
                s.wait = prepared.take();
            }
            s.wait.clone().map(Err)
        }
        // Prepare a waiter only on the first collision. A release before
        // installation gives us the cell, never an orphaned subscription.
        let result = self
            .state
            .with(|s| attempt(s, &mut None))
            .unwrap_or_else(|| {
                let mut candidate = Some(Arc::default());
                self.state
                    .with(|s| attempt(s, &mut candidate))
                    .expect("waiter prepared")
            });
        result.map_err(|wait| wait.fault(0))
    }
    #[cfg(any(test, target_os = "none"))]
    fn release(&self) -> Option<Arc<PageWait>> {
        self.state.with(|s| {
            s.busy = false;
            s.wait.take()
        })
    }
}
impl<T> Permit<'_, T> {
    pub(super) fn sample<R>(&mut self, f: impl FnOnce(&T) -> R) -> R {
        self.cell.state.with(|s| {
            s.changed = false;
            f(&s.value)
        })
    }
    pub(super) fn commit<R>(&mut self, f: impl FnOnce(&mut T) -> R) -> Option<R> {
        self.cell
            .state
            .with(|s| (!s.changed).then(|| f(&mut s.value)))
    }
}
impl<T> Drop for Permit<'_, T> {
    fn drop(&mut self) {
        #[cfg(not(any(test, target_os = "none")))]
        self.cell.state.with(|s| s.busy = false);
        #[cfg(any(test, target_os = "none"))]
        let wait = self.cell.release();
        #[cfg(not(target_os = "none"))]
        drop(self.guard.take());
        #[cfg(any(test, target_os = "none"))]
        if let Some(wait) = wait {
            wait.finish();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Wake;
    impl trames_shared::IoWake for Wake {
        fn wake_io(&self, _: &Arc<trames_shared::IoSignal>) {}
    }
    #[test]
    fn contenders_share_only_the_current_completion_and_cancel_independently() {
        let cell = Cell::new(0usize);
        let pending = || {
            let Err(MemoryError::Pending(fault)) = cell.reserve() else {
                panic!("occupied")
            };
            fault.wait
        };
        let mut owner = cell.claim().unwrap();
        let first = pending();
        let peer = pending();
        assert!(Arc::ptr_eq(&first, &peer));
        let wake: Arc<dyn trames_shared::IoWake> = Arc::new(Wake);
        let signal = trames_shared::IoSignal::new(1, Arc::downgrade(&wake));
        let _subscription = peer.subscribe(&signal);
        drop(first);
        assert!(!peer.ready());
        assert!(!signal.ready());
        assert!(cell.idle(|_| ()).is_none());
        owner.sample(|n| assert_eq!(*n, 0));
        cell.edit(|n| *n = 7);
        assert!(owner.commit(|n| *n = 9).is_none());
        drop(owner);
        assert!(peer.ready() && signal.ready());
        let mut next = cell.claim().unwrap();
        let second = pending();
        assert!(!second.ready() && !Arc::ptr_eq(&peer, &second));
        assert_eq!(next.sample(|n| *n), 7);
        next.commit(|n| *n = 8).unwrap();
        drop(next);
        assert!(second.ready());
        assert_eq!(cell.idle(|n| *n), Some(8));
    }
}
