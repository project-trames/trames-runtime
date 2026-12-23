// SPDX-License-Identifier: GPL-3.0-or-later
//! A committed wake belongs to the original table across executor changes.
//! Only driver selection and detachment share a gate. Producers append before
//! looking up the current driver. A racing bind therefore observes the work
//! or is observed by the producer.
use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use trames_shared::{
    queue::{Completed, Completions, Gate, Receipt},
    IoSignal, IoWake, Lock,
};

pub trait Driver {
    type Signal;
    /// Return a borrowed handle so a stale selection never releases the
    /// last control or signal reference under the selection gate.
    fn active(&self) -> Option<&Arc<Self::Signal>>;
    fn owns(&self, signal: &Arc<Self::Signal>) -> bool;
}

enum Work<T, H, R> {
    Direct(Vec<T>),
    Retry(R, Arc<IoSignal>, H),
}

#[must_use]
pub struct Deferred<T, H, R = T>(Receipt<Work<T, H, R>>);
impl<T: Send + 'static, H: Send + 'static, R: Send + 'static> Deferred<T, H, R> {
    pub fn target(&self) -> Weak<dyn IoWake> {
        self.0.target()
    }
    pub fn submit(self, ticket: R, signal: Arc<IoSignal>, hold: H) {
        self.0
            .submit(signal.clone(), Work::Retry(ticket, signal, hold));
    }
}

#[must_use]
pub struct Delivery<T, H, R = T>(Completed<Work<T, H, R>>);
impl<T, H> Delivery<T, H> {
    pub fn into_tickets(self) -> Vec<T> {
        self.resume(Some)
    }
}
impl<T, H, R> Delivery<T, H, R> {
    pub fn resume(self, mut retry: impl FnMut(R) -> Option<T>) -> Vec<T> {
        let mut tickets = Vec::new();
        for item in self.0 {
            match item {
                Work::Direct(batch) if tickets.is_empty() => tickets = batch,
                Work::Direct(batch) => tickets.extend(batch),
                Work::Retry(ticket, signal, hold) => {
                    drop((hold, signal));
                    tickets.extend(retry(ticket));
                }
            }
        }
        tickets
    }
}

pub struct Inbox<T, D: Driver, H, R = T> {
    driver: Gate<Option<D>>,
    work: Completions<Work<T, H, R>>,
}
impl<T, D: Driver, H, R> Default for Inbox<T, D, H, R> {
    fn default() -> Self {
        Self {
            driver: Gate::default(),
            work: Completions::default(),
        }
    }
}
impl<T, D: Driver, H, R> Inbox<T, D, H, R> {
    pub fn active(&self) -> Option<Arc<D::Signal>> {
        self.driver
            .guard()
            .as_ref()
            .and_then(Driver::active)
            .cloned()
    }
    pub fn runnable(&self) -> bool {
        self.work.runnable()
    }
    pub fn pending(&self) -> bool {
        self.work.pending()
    }
    pub fn bind(&self, driver: D) -> Option<D> {
        self.driver.guard().replace(driver)
    }
    pub fn detach(&self, signal: &Arc<D::Signal>) -> Option<D> {
        let mut driver = self.driver.guard();
        if driver.as_ref()?.owns(signal) {
            driver.take()
        } else {
            None
        }
    }
    pub fn publish(&self, tickets: Vec<T>) {
        if !tickets.is_empty() {
            self.work.push(Work::Direct(tickets));
        }
    }
    pub fn prepare(&self, target: Weak<dyn IoWake>) -> Deferred<T, H, R> {
        Deferred(self.work.prepare(target))
    }
    pub fn take(&self, source: Option<&Arc<D::Signal>>) -> Option<Delivery<T, H, R>> {
        let driver = self.driver.guard();
        match (source, driver.as_ref().and_then(Driver::active)) {
            (Some(requested), Some(current)) if Arc::ptr_eq(requested, current) => {}
            (None, None) => {}
            _ => return None,
        }
        Some(Delivery(self.work.take()))
    }
    #[cfg(feature = "hosted")]
    pub fn selection_available(&self) -> bool {
        self.driver.try_lock().is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Route(Arc<u32>, bool);
    impl Driver for Route {
        type Signal = u32;
        fn active(&self) -> Option<&Arc<u32>> {
            self.1.then_some(&self.0)
        }
        fn owns(&self, signal: &Arc<u32>) -> bool {
            Arc::ptr_eq(&self.0, signal)
        }
    }
    struct Wake;
    impl IoWake for Wake {
        fn wake_io(&self, _: &Arc<IoSignal>) {}
    }
    #[test]
    fn one_resource_release_delivers_each_original_registration_once() {
        let q = Inbox::<u32, Route, trames_shared::IoSubscription>::default();
        let wake: Arc<dyn IoWake> = Arc::new(Wake);
        let shared = Arc::new(trames_shared::Readiness::default());
        let unrelated = Arc::new(trames_shared::Readiness::default());
        for id in 0..3 {
            let receipt = q.prepare(Arc::downgrade(&wake));
            let signal = IoSignal::new(7, receipt.target());
            let resource = if id == 1 { &unrelated } else { &shared };
            let hold = resource.subscribe(&signal);
            receipt.submit(id, signal, hold);
        }
        shared.notify_atomic();
        shared.notify_atomic();
        let mut batch = q.take(None).unwrap().into_tickets();
        batch.sort_unstable();
        assert_eq!(batch, [0, 2]);
        assert!(q.pending() && !q.runnable());
        unrelated.notify_atomic();
        assert_eq!(q.take(None).unwrap().into_tickets(), [1]);
        assert!(!q.pending());
    }
    #[test]
    fn stale_driver_cannot_consume_or_detach_successor_and_stop_allows_owner() {
        let q = Inbox::<u32, Route, ()>::default();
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
        struct Hold(Weak<Inbox<u32, Route, Hold>>);
        impl Drop for Hold {
            fn drop(&mut self) {
                let q = self.0.upgrade().unwrap();
                q.publish(alloc::vec![9]);
                assert!(q.active().is_none());
            }
        }
        let q = Arc::new(Inbox::default());
        let wake: Arc<dyn IoWake> = Arc::new(Wake);
        let receipt = q.prepare(Arc::downgrade(&wake));
        let signal = IoSignal::new(8, receipt.target());
        receipt.submit(4, signal.clone(), Hold(Arc::downgrade(&q)));
        signal.notify();
        let delivery = q.take(None).unwrap();
        assert!(!q.pending());
        assert_eq!(delivery.into_tickets(), [4]);
        assert_eq!(q.take(None).unwrap().into_tickets(), [9]);
    }
}
