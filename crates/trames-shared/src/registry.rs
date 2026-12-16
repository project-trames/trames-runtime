// SPDX-License-Identifier: GPL-3.0-or-later
//! An indexed weak binding belongs to its owner, not to a namespace scan.
//! The last owner can race a new claim on the same key before its fields
//! are destroyed. Unregister only if the original allocation still matches.
use crate::{intervals::Ordered, state::Catalog};
use alloc::{rc, sync, sync::Arc, vec::Vec};

pub trait WeakHandle: Clone {
    type Owner;
    fn live(&self) -> bool;
    fn pin(&self) -> Option<Self::Owner>;
    fn same(&self, other: &Self) -> bool;
}
macro_rules! handle {
    ($module:ident, $owner:ident) => {
        impl<T> WeakHandle for $module::Weak<T> {
            type Owner = $module::$owner<T>;
            fn live(&self) -> bool {
                self.strong_count() != 0
            }
            fn pin(&self) -> Option<Self::Owner> {
                self.upgrade()
            }
            fn same(&self, other: &Self) -> bool {
                self.ptr_eq(other)
            }
        }
    };
}
handle!(sync, Arc);
handle!(rc, Rc);

pub struct Registry<K, W>(Arc<Catalog<Ordered<K, W>>>);
impl<K: Copy + Ord, W: WeakHandle> Default for Registry<K, W> {
    fn default() -> Self {
        Self(Arc::default())
    }
}

#[must_use = "keep the binding with its original owner"]
pub struct Registration<K: Copy + Ord, W: WeakHandle> {
    registry: Arc<Catalog<Ordered<K, W>>>,
    key: K,
    owner: W,
}
impl<K: Copy + Ord, W: WeakHandle> Registry<K, W> {
    /// Callers hold the owner until the returned registration is installed.
    pub fn claim(&self, key: K, owner: W) -> Option<Registration<K, W>> {
        let won = self.0.edit(|entries| {
            if entries.get(&key).is_some_and(WeakHandle::live) {
                return false;
            }
            entries.insert(key, owner.clone());
            true
        });
        won.then(|| Registration {
            registry: self.0.clone(),
            key,
            owner,
        })
    }
    pub fn lookup(&self, key: &K) -> Option<W::Owner> {
        self.0
            .inspect(|entries| entries.get(key).and_then(WeakHandle::pin))
    }
    /// Pin each owner at most once, outside the publication lock. The caller
    /// may inspect endpoints and release their final references independently.
    pub fn snapshot(&self) -> Vec<W::Owner> {
        self.0
            .with_snapshot(|entries| entries.iter().filter_map(|(_, weak)| weak.pin()).collect())
    }
}
impl<K: Copy + Ord, W: WeakHandle> Drop for Registration<K, W> {
    fn drop(&mut self) {
        self.registry.edit(|entries| {
            if entries
                .get(&self.key)
                .is_some_and(|current| current.same(&self.owner))
            {
                entries.remove(&self.key);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    #[test]
    fn delayed_release_does_not_unbind_the_replacement() {
        let names = Registry::default();
        let a = rc::Rc::new(1);
        let old = names.claim(5, rc::Rc::downgrade(&a)).unwrap();
        let b = rc::Rc::new(2);
        assert!(names.claim(5, rc::Rc::downgrade(&b)).is_none());
        drop(a);
        let new = names.claim(5, rc::Rc::downgrade(&b)).unwrap();
        drop(old);
        assert!(rc::Rc::ptr_eq(&names.lookup(&5).unwrap(), &b));
        drop(new);
        assert!(names.0.inspect(|entries| entries.is_empty()));
    }
    #[test]
    fn competing_claims_have_one_owner_per_key() {
        let names = Registry::default();
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for n in 0..8 {
                let (names, barrier) = (&names, &barrier);
                scope.spawn(move || {
                    let socket = Arc::new(n);
                    barrier.wait();
                    let owned = names.claim(0, Arc::downgrade(&socket));
                    barrier.wait();
                    assert_eq!(
                        Arc::ptr_eq(&names.lookup(&0).unwrap(), &socket),
                        owned.is_some()
                    );
                    barrier.wait();
                    drop(owned);
                });
            }
        });
        assert!(names.snapshot().is_empty());
    }
}
