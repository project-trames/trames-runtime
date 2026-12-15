// SPDX-License-Identifier: GPL-3.0-or-later
//! Structural transactions belong to one original mount namespace. A busy
//! namespace parks its caller on existing readiness; it never requests a
//! coordinator operation or occupies a guest CPU while waiting.
use super::*;

#[derive(Default)]
pub(crate) struct Admin {
    transaction: parking_lot::Mutex<()>,
    readiness: Arc<crate::readiness::Readiness>,
    // Only namespaces with real shared/slave mount relationships share this
    // structural transaction domain. Weak entries never retain a namespace.
    namespaces: std::sync::Mutex<Vec<alloc::sync::Weak<SharedCell<Table>>>>,
}
pub(crate) struct Lease<'a> {
    guard: Option<parking_lot::MutexGuard<'a, ()>>,
    admin: &'a Admin,
}
impl Admin {
    pub(super) fn register(&self, table: &Arc<SharedCell<Table>>) {
        let mut namespaces = self.namespaces.lock().unwrap();
        namespaces.retain(|n| n.strong_count() != 0);
        namespaces.push(Arc::downgrade(table));
    }
    pub(super) fn namespaces(&self) -> Vec<MountNamespace> {
        self.namespaces
            .lock()
            .unwrap()
            .iter()
            .filter_map(|n| n.upgrade().map(MountNamespace))
            .collect()
    }
    pub(crate) fn try_enter(&self) -> Option<Lease<'_>> {
        Some(Lease {
            guard: Some(self.transaction.try_lock()?),
            admin: self,
        })
    }
    pub(crate) fn enter(&self) -> Lease<'_> {
        Lease {
            guard: Some(self.transaction.lock()),
            admin: self,
        }
    }
    pub(crate) fn ready(&self) -> bool {
        // A probe must not reserve the namespace. Another waiter could see
        // that temporary guard and park without a real lease to wake it.
        !self.transaction.is_locked()
    }
    pub(crate) fn subscribe(&self, signal: &Arc<IoSignal>) -> IoSubscription {
        self.readiness.subscribe(signal)
    }
}
impl Drop for Lease<'_> {
    fn drop(&mut self) {
        drop(self.guard.take());
        // A waiting executor may fail try_lock without acquiring the mutex.
        // Pair the existing readiness subscription RMW with this real unlock.
        self.admin.readiness.notify_atomic();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn idle_admin_observers_cannot_block_each_other() {
        let admin = Admin::default();
        let start = std::sync::Barrier::new(4);
        let busy = std::thread::scope(|scope| {
            let workers = core::array::from_fn::<_, 4, _>(|_| {
                scope.spawn(|| {
                    start.wait();
                    (0..16384).filter(|_| !admin.ready()).count()
                })
            });
            workers
                .into_iter()
                .map(|w| w.join().unwrap())
                .sum::<usize>()
        });
        assert_eq!(busy, 0, "no transaction owns the namespace");
        let lease = admin.try_enter().unwrap();
        assert!(!admin.ready());
        drop(lease);
        assert!(admin.ready());
    }
}
