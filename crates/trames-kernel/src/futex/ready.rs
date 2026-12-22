// SPDX-License-Identifier: GPL-3.0-or-later
//! A committed wake can outlive its executor. Keep it on the original table
//! until a driver can admit that exact task. The caller serializes edits with
//! the table's delivery lock (allocation is allowed), then notifies outside it.
use crate::sync::batch::Batch;
use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};
use core::mem;

/// Driver identity survives a stop, but a stopped driver cannot drain work.
pub trait Driver {
    type Signal;
    fn active(&self) -> Option<Arc<Self::Signal>>;
    fn owns(&self, signal: &Arc<Self::Signal>) -> bool;
}

struct Retry<T, S, H> {
    ticket: T,
    // Keep the identity alive until the indexed entry is detached.
    _signal: Arc<S>,
    _hold: H,
}

/// Drop subscriptions and their notification targets outside the delivery lock.
#[must_use]
pub struct Delivery<T, S, H, R = T> {
    direct: Vec<T>,
    retries: Vec<Retry<R, S, H>>,
}
impl<T, S, H> Delivery<T, S, H> {
    pub fn into_tickets(self) -> Vec<T> {
        self.resume(Some)
    }
}
impl<T, S, H, R> Delivery<T, S, H, R> {
    /// A deferred notification may still need bucket selection. Unsubscribe
    /// before retrying and never run a callback under the inbox lock.
    pub fn resume(mut self, mut retry: impl FnMut(R) -> Option<T>) -> Vec<T> {
        self.direct.extend(self.retries.into_iter().filter_map(|r| {
            let Retry {
                ticket,
                _hold,
                _signal,
            } = r;
            drop((_hold, _signal));
            retry(ticket)
        }));
        self.direct
    }
}

type Index<T, S, H> = BTreeMap<usize, Batch<Retry<T, S, H>>>;
pub struct Inbox<T, D: Driver, H, R = T> {
    driver: Option<D>,
    waiting: Index<R, D::Signal, H>,
    direct: Vec<T>,
    retries: Vec<Retry<R, D::Signal, H>>,
}
impl<T, D: Driver, H, R> Default for Inbox<T, D, H, R> {
    fn default() -> Self {
        Self {
            driver: None,
            waiting: BTreeMap::new(),
            direct: Vec::new(),
            retries: Vec::new(),
        }
    }
}
impl<T, D: Driver, H, R> Inbox<T, D, H, R> {
    pub fn active(&self) -> Option<Arc<D::Signal>> {
        self.driver.as_ref().and_then(Driver::active)
    }
    pub fn runnable(&self) -> bool {
        !self.direct.is_empty() || !self.retries.is_empty()
    }
    pub fn pending(&self) -> bool {
        self.runnable() || !self.waiting.is_empty()
    }
    pub fn bind(&mut self, driver: D) -> Option<D> {
        self.driver.replace(driver)
    }
    pub fn detach(&mut self, signal: &Arc<D::Signal>) -> Option<D> {
        if self.driver.as_ref()?.owns(signal) {
            self.driver.take()
        } else {
            None
        }
    }
    pub fn publish(&mut self, tickets: Vec<T>) {
        if self.direct.is_empty() {
            self.direct = tickets;
        } else {
            self.direct.extend(tickets);
        }
    }

    /// Sample the latch under the same lock as release. A notification before
    /// registration takes this path; a racing callback finds the entry or
    /// discovers the ticket already admitted. Never recheck unrelated latches.
    pub fn defer(
        &mut self,
        ticket: R,
        signal: Arc<D::Signal>,
        hold: H,
        fired: impl FnOnce(&D::Signal) -> bool,
    ) -> bool {
        let key = Arc::as_ptr(&signal).addr();
        let ready = fired(&signal);
        let retry = Retry {
            ticket,
            _signal: signal,
            _hold: hold,
        };
        if ready {
            self.retries.push(retry);
        } else {
            self.waiting.entry(key).or_default().append(retry);
        }
        ready
    }
    pub fn release(&mut self, signal: &Arc<D::Signal>) -> bool {
        let Some(batch) = self.waiting.remove(&Arc::as_ptr(signal).addr()) else {
            return false;
        };
        batch.drain(|retry| self.retries.push(retry));
        true
    }

    /// None requests the original owner path when no active driver exists.
    pub fn take(
        &mut self,
        source: Option<&Arc<D::Signal>>,
    ) -> Option<Delivery<T, D::Signal, H, R>> {
        match (source, self.active()) {
            (Some(requested), Some(current)) if Arc::ptr_eq(requested, &current) => {}
            (None, None) => {}
            _ => return None,
        }
        Some(Delivery {
            direct: mem::take(&mut self.direct),
            retries: mem::take(&mut self.retries),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::{Cell, RefCell};

    struct Route(Arc<u32>, bool);
    impl Driver for Route {
        type Signal = u32;
        fn active(&self) -> Option<Arc<u32>> {
            self.1.then(|| self.0.clone())
        }
        fn owns(&self, signal: &Arc<u32>) -> bool {
            Arc::ptr_eq(signal, &self.0)
        }
    }

    #[test]
    fn release_matches_identity_and_ignores_early_duplicate_and_unrelated_signals() {
        let mut q = Inbox::<u32, Route, ()>::default();
        let signals: Vec<_> = (0..1024).map(|_| Arc::new(7)).collect();
        let checked = Cell::new(0);
        let asleep = |_: &u32| {
            checked.set(checked.get() + 1);
            false
        };
        for (id, signal) in signals.iter().enumerate() {
            assert!(!q.defer(id as u32, signal.clone(), (), asleep));
        }
        assert!(q.pending() && !q.runnable());
        assert!(!q.release(&Arc::new(7)));
        assert!(!q.defer(1234, signals[811].clone(), (), asleep));
        assert!(q.release(&signals[811]));
        assert!(!q.release(&signals[811]));
        assert_eq!(q.take(None).unwrap().into_tickets(), [811, 1234]);
        assert!(q.pending() && !q.runnable());
        let early = Arc::new(7);
        assert!(!q.release(&early));
        assert!(q.defer(2345, early.clone(), (), |_| true));
        assert!(!q.release(&early));
        assert_eq!(q.take(None).unwrap().into_tickets(), [2345]);
        for (index, signal) in signals.iter().enumerate() {
            assert_eq!(q.release(signal), index != 811);
        }
        assert_eq!(q.take(None).unwrap().into_tickets().len(), 1023);
        assert!(!q.pending());
        assert_eq!(checked.get(), 1025);
    }

    #[test]
    fn stale_driver_cannot_consume_or_detach_successor_and_stop_allows_owner() {
        let mut q = Inbox::<u32, Route, ()>::default();
        let old = Arc::new(5);
        let next = Arc::new(5);
        q.bind(Route(old.clone(), true));
        q.publish(alloc::vec![1, 2]);
        q.bind(Route(next.clone(), true));
        assert!(q.detach(&old).is_none());
        assert!(q.take(Some(&old)).is_none());
        assert!(q.take(None).is_none());
        assert_eq!(q.take(Some(&next)).unwrap().into_tickets(), [1, 2]);
        q.publish(alloc::vec![3]);
        q.bind(Route(next.clone(), false));
        assert!(q.take(Some(&next)).is_none());
        assert_eq!(q.take(None).unwrap().into_tickets(), [3]);
        assert!(q.detach(&next).is_some());
    }

    #[test]
    fn subscriptions_retire_after_detachment_without_lock_or_ticket_clone() {
        use alloc::rc::{Rc, Weak};
        struct Hold(Weak<RefCell<Inbox<u32, Route, Hold>>>);
        impl Drop for Hold {
            fn drop(&mut self) {
                self.0
                    .upgrade()
                    .unwrap()
                    .borrow_mut()
                    .publish(alloc::vec![9]);
            }
        }
        let q = Rc::new(RefCell::new(Inbox::default()));
        let signal = Arc::new(8);
        assert!(!q
            .borrow_mut()
            .defer(4, signal.clone(), Hold(Rc::downgrade(&q)), |_| false));
        assert!(q.borrow_mut().release(&signal));
        let delivery = q.borrow_mut().take(None).unwrap();
        assert!(!q.borrow().pending());
        assert_eq!(delivery.into_tickets(), [4]);
        assert_eq!(q.borrow_mut().take(None).unwrap().into_tickets(), [9]);
    }
}
