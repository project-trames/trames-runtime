// SPDX-License-Identifier: GPL-3.0-or-later
//! A single process CPU sleep. The deadline owner removes the queue entry
//! before expiration. Only a weak executor target survives suspension.
use crate::{sync::ShortLocks, wake::Binding};
use alloc::sync::Arc;
use core::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
pub struct CpuWait<P: ShortLocks, W> {
    deadline: Duration,
    expired: AtomicBool,
    wake: Binding<P, W>,
}
impl<P: ShortLocks, W> CpuWait<P, W> {
    pub fn new(now: Duration, value: Duration, absolute: bool) -> Result<Self, u32> {
        let deadline = if absolute {
            value
        } else {
            now.checked_add(value).ok_or(22u32)?
        };
        Ok(Self {
            deadline,
            expired: AtomicBool::new(deadline <= now),
            wake: Binding::default(),
        })
    }
    pub fn ready(&self) -> bool {
        self.expired.load(Ordering::Relaxed)
    }
    pub fn deadline(&self) -> Duration {
        self.deadline
    }
    pub fn remaining(&self, now: Duration) -> Duration {
        self.deadline.saturating_sub(now)
    }
    /// The scheduler must recheck readiness before parking after binding.
    pub fn bind(&self, target: &Arc<W>) {
        self.wake.bind(target);
    }
    pub fn expire(&self, now: Duration, notify: impl FnOnce(&Arc<W>)) {
        if now >= self.deadline && !self.expired.swap(true, Ordering::Relaxed) {
            self.wake.notify(notify);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::Hosted;
    #[test]
    fn sleep_latches_expiry_once_and_releases_gate_before_waking() {
        let ns = Duration::from_nanos;
        let wait = CpuWait::<Hosted, u32>::new(ns(1), ns(4), false).unwrap();
        let a = Arc::new(7);
        let b = Arc::new(9);
        wait.bind(&a);
        wait.expire(ns(4), |_| panic!());
        assert!(!wait.ready());
        wait.bind(&b);
        let mut count = 0;
        wait.expire(ns(5), |target| {
            assert!(Arc::ptr_eq(target, &b));
            wait.bind(&a);
            assert!(wait.ready());
            count += 1;
        });
        wait.expire(ns(6), |_| panic!());
        assert_eq!(count, 1);
        assert!(CpuWait::<Hosted, u32>::new(Duration::MAX, ns(1), false).is_err());
        let past = CpuWait::<Hosted, u32>::new(ns(6), ns(2), true).unwrap();
        past.bind(&b);
        assert!(past.ready());
    }
}
