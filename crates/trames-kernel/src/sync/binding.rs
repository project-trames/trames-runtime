// SPDX-License-Identifier: GPL-3.0-or-later
//! A registration can call back into the same waiter. Only the latest
//! request may publish, even if an older provider returns last.
use super::Lock;
use core::convert::Infallible;

pub struct Binding<T> {
    revision: u64,
    current: Option<T>,
}
impl<T> Default for Binding<T> {
    fn default() -> Self {
        Self {
            revision: 0,
            current: None,
        }
    }
}
impl<T> Binding<T> {
    pub(super) fn current(&self) -> Option<&T> {
        self.current.as_ref()
    }
    pub(super) fn revision(&self) -> u64 {
        self.revision
    }
    pub(super) fn begin(&mut self) -> u64 {
        self.revision = self.revision.wrapping_add(1);
        self.revision
    }
    pub(super) fn detach(&mut self) -> Option<T> {
        self.begin();
        self.current.take()
    }
    // The caller drops the losing or replaced subscription outside the gate.
    pub(super) fn install(&mut self, revision: u64, candidate: &mut Option<T>) -> bool {
        if self.revision != revision {
            return false;
        }
        core::mem::swap(&mut self.current, candidate);
        true
    }
    /// False means a newer registration superseded this one. Don't notify
    /// the old target. The previous subscription stays live during setup.
    pub fn bind(lock: &impl Lock<Self>, register: impl FnOnce() -> Option<T>) -> bool {
        match Self::try_bind(lock, || Ok::<_, Infallible>(register())) {
            Ok(installed) => installed,
            Err(never) => match never {},
        }
    }
    /// Only the current executor sees setup failure. A failed replacement
    /// leaves the existing subscription intact until a retry or retirement.
    pub fn try_bind<E>(
        lock: &impl Lock<Self>,
        register: impl FnOnce() -> Result<Option<T>, E>,
    ) -> Result<bool, E> {
        let revision = lock.guard().begin();
        let mut candidate = match register() {
            Ok(candidate) => candidate,
            Err(error) => {
                return if lock.guard().revision() == revision {
                    Err(error)
                } else {
                    Ok(false)
                }
            }
        };
        let installed = lock.guard().install(revision, &mut candidate);
        drop(candidate);
        Ok(installed)
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use alloc::{sync::Arc, sync::Weak};
    use std::sync::Mutex;
    struct Subscription(Weak<Mutex<Binding<Subscription>>>, u8);
    impl Drop for Subscription {
        fn drop(&mut self) {
            if let Some(lock) = self.0.upgrade() {
                assert!(lock.try_lock().is_ok());
            }
        }
    }
    #[test]
    fn nested_install_wins_and_every_subscription_drops_outside_the_gate() {
        let slot = Arc::new(Mutex::new(Binding::default()));
        let sub = |n| Some(Subscription(Arc::downgrade(&slot), n));
        assert!(Binding::bind(&*slot, || sub(1)));
        assert!(!Binding::bind(&*slot, || {
            assert_eq!(slot.lock().unwrap().current().unwrap().1, 1);
            assert!(Binding::bind(&*slot, || sub(3)));
            sub(2)
        }));
        assert_eq!(slot.lock().unwrap().current().unwrap().1, 3);
        assert!(Binding::bind(&*slot, || None));
        assert!(slot.lock().unwrap().current().is_none());
    }
    #[test]
    fn an_obsolete_failure_cannot_cancel_a_later_success() {
        let slot = Mutex::new(Binding::default());
        let stale = Binding::try_bind(&slot, || {
            assert!(Binding::bind(&slot, || Some(8)));
            Err(12)
        });
        assert_eq!(stale, Ok(false));
        assert_eq!(Binding::try_bind(&slot, || Err(24)), Err(24));
        assert_eq!(slot.lock().unwrap().current(), Some(&8));
    }
}
