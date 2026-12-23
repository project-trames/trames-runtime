// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared weak identity for pages, mapped storage and proc readers. The
//! owner of the object is always external to this index. Prepare candidate
//! objects and validate their generation outside membership custody.
use crate::{queue::Gate, Lock};
use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use core::ops::Range;

#[cfg(not(feature = "hosted"))]
mod radix;
#[cfg(not(feature = "hosted"))]
use radix::Store;
#[cfg(feature = "hosted")]
type Store<T> = alloc::collections::BTreeMap<u128, T>;

/// A sparse collection of retained results, such as user-copy fragments.
/// Acquire a handle under membership and inspect bytes only after unlocking.
pub struct RetainedIndex<T: ?Sized>(Gate<Store<Arc<T>>>);
impl<T: ?Sized> Default for RetainedIndex<T> {
    fn default() -> Self {
        Self(Gate::from(Store::default()))
    }
}
impl<T: ?Sized> RetainedIndex<T> {
    pub fn get(&self, key: u128) -> Option<Arc<T>> {
        self.0.guard().get(&key).cloned()
    }
    /// Build outside membership custody. If another fault won meanwhile,
    /// destroy the unused candidate and spare nodes only after unlocking.
    pub fn get_or_insert_with(&self, key: u128, create: impl FnOnce() -> Arc<T>) -> Arc<T> {
        if let Some(found) = self.get(key) {
            return found;
        }
        let candidate = create();
        #[cfg(not(feature = "hosted"))]
        let mut spare = radix::prepare();
        let mut store = self.0.guard();
        if let Some(winner) = store.get(&key) {
            return winner.clone();
        }
        #[cfg(feature = "hosted")]
        let old = store.insert(key, candidate.clone());
        #[cfg(not(feature = "hosted"))]
        let old = store.put(key, candidate.clone(), &mut spare);
        drop(store);
        debug_assert!(old.is_none());
        candidate
    }
    pub fn insert(&self, key: u128, value: Arc<T>) -> Option<Arc<T>> {
        #[cfg(feature = "hosted")]
        {
            self.0.guard().insert(key, value)
        }
        #[cfg(not(feature = "hosted"))]
        {
            let mut spare = radix::prepare();
            let old = self.0.guard().put(key, value, &mut spare);
            old
        }
    }
    /// Diagnostic and RSS queries visit only reached objects. Release
    /// membership before consulting the resource or its accounting.
    pub fn visit(&self, mut visit: impl FnMut(&Arc<T>)) {
        let mut next = 0u128;
        loop {
            let item = {
                let store = self.0.guard();
                #[cfg(feature = "hosted")]
                let found = store.range(next..).next().map(|(&k, v)| (k, v));
                #[cfg(not(feature = "hosted"))]
                let found = store.lower(next);
                found.map(|(k, v)| (k, v.clone()))
            };
            let Some((key, page)) = item else { break };
            visit(&page);
            let Some(cursor) = key.checked_add(1) else {
                break;
            };
            next = cursor;
        }
    }
    pub fn clear(&self) {
        let retired = core::mem::take(&mut *self.0.guard());
        drop(retired);
    }
}

struct Members<T> {
    store: Store<Weak<T>>,
    next_sweep: usize,
}
pub struct WeakIndex<T>(Gate<Members<T>>);
/// The sweep interval grows with the live set. It never limits admission.
pub fn next_weak_sweep(live: usize) -> usize {
    4096.max(live.saturating_mul(2))
}
impl<T> Default for WeakIndex<T> {
    fn default() -> Self {
        Self(Gate::from(Members {
            store: Store::default(),
            next_sweep: next_weak_sweep(0),
        }))
    }
}

impl<T> WeakIndex<T> {
    /// Count includes dead weak references until pruning.
    pub fn slots(&self) -> usize {
        self.0.guard().store.len()
    }

    /// Separate a complete generation in O(1). New registrations immediately
    /// use a fresh index. Even an abandoned batch releases outside the gate.
    pub fn drain(&self) -> impl Iterator<Item = (u128, Weak<T>)> + use<T> {
        let detached = {
            let mut members = self.0.guard();
            members.next_sweep = next_weak_sweep(0);
            core::mem::take(&mut members.store)
        };
        #[cfg(feature = "hosted")]
        {
            detached.into_iter()
        }
        #[cfg(not(feature = "hosted"))]
        {
            let mut detached = detached;
            core::iter::from_fn(move || {
                let (key, _) = detached.lower(0)?;
                Some((key, detached.remove(key).0))
            })
        }
    }

    fn get(&self, key: u128) -> Option<Arc<T>> {
        self.0.guard().store.get(&key).and_then(Weak::upgrade)
    }

    /// One live winner per key. A stale page may be replaced, but only
    /// if it is still the exact object examined by the caller.
    pub fn intern(
        &self,
        key: u128,
        matches: impl Fn(&T) -> bool,
        make: impl FnOnce() -> Arc<T>,
    ) -> (Arc<T>, bool) {
        let mut observed = self.get(key);
        if observed.as_deref().is_some_and(&matches) {
            return (observed.unwrap(), false);
        }
        let candidate = make();
        loop {
            match self.install(key, &candidate, Some(observed.as_ref())) {
                Ok(()) => return (candidate, true),
                Err(Some(winner)) if matches(&winner) => return (winner, false),
                Err(next) => observed = next,
            }
        }
    }

    /// Explicit relocation under exclusive ownership of the old byte domain.
    pub fn replace(&self, key: u128, value: &Arc<T>) {
        assert!(self.install(key, value, None).is_ok());
    }

    fn install(
        &self,
        key: u128,
        value: &Arc<T>,
        expected: Option<Option<&Arc<T>>>,
    ) -> Result<(), Option<Arc<T>>> {
        #[cfg(not(feature = "hosted"))]
        let mut spare = radix::prepare();
        let mut members = self.0.guard();
        if let Some(expected) = expected {
            let now = members.store.get(&key).and_then(Weak::upgrade);
            let same = match (&now, expected) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                _ => false,
            };
            if !same {
                return Err(now);
            }
            // A matching Arc is retained by the caller.
        }
        #[cfg(feature = "hosted")]
        let old = members.store.insert(key, Arc::downgrade(value));
        #[cfg(not(feature = "hosted"))]
        let old = members.store.put(key, Arc::downgrade(value), &mut spare);
        let sweep = members.store.len() >= members.next_sweep;
        if sweep {
            members.next_sweep = usize::MAX;
        }
        drop(members);
        drop(old);
        if sweep {
            self.prune();
        }
        Ok(())
    }

    pub fn prune(&self) {
        #[cfg(not(feature = "hosted"))]
        {
            // Walk one key per critical section. Recheck liveness under
            // the same guard that unlinks the leaf. A new insertion behind
            // the cursor simply participates in the next collection.
            let mut start = 0;
            loop {
                let mut members = self.0.guard();
                let Some((key, weak)) = members.store.lower(start) else {
                    break;
                };
                let removed = (weak.strong_count() == 0).then(|| members.store.remove(key));
                drop(members);
                drop(removed);
                let Some(next) = key.checked_add(1) else {
                    break;
                };
                start = next;
            }
        }
        let mut members = self.0.guard();
        #[cfg(feature = "hosted")]
        members.store.retain(|_, v| v.strong_count() != 0);
        // A large live set must not trigger a full sweep at each insertion.
        members.next_sweep = next_weak_sweep(members.store.len());
    }

    pub fn range(&self, keys: Range<u128>) -> Vec<Arc<T>> {
        if keys.is_empty() {
            return Vec::new();
        }
        #[cfg(feature = "hosted")]
        {
            self.0
                .guard()
                .store
                .range(keys)
                .filter_map(|(_, item)| item.upgrade())
                .collect()
        }
        #[cfg(not(feature = "hosted"))]
        {
            let mut result = Vec::new();
            let mut cursor = keys.start;
            while cursor < keys.end {
                let (key, live) = {
                    let members = self.0.guard();
                    let Some((key, weak)) = members.store.lower(cursor) else {
                        break;
                    };
                    if key >= keys.end {
                        break;
                    }
                    (key, weak.upgrade())
                };
                if let Some(value) = live {
                    result.push(value);
                }
                cursor = key + 1;
            }
            result
        }
    }

    #[cfg(feature = "hosted")]
    pub fn has_live(&self) -> bool {
        self.0
            .guard()
            .store
            .values()
            .any(|item| item.strong_count() != 0)
    }
}
#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use alloc::collections::BTreeMap;
    use std::sync::Barrier;

    #[test]
    fn draining_separates_same_key_and_discarded_owners() {
        let ids = WeakIndex::default();
        let owner = Arc::new(1);
        ids.replace(1, &owner);
        ids.replace(2, &Arc::new(2));
        ids.replace(u128::MAX, &owner);
        let mut batch = ids.drain();
        let fresh = Arc::new(3);
        ids.replace(1, &fresh);
        assert_eq!(batch.next().unwrap().1.upgrade().unwrap(), owner);
        assert!(batch.next().unwrap().1.upgrade().is_none());
        assert_eq!(batch.next().unwrap().0, u128::MAX);
        assert!(batch.next().is_none());
        assert!(Arc::ptr_eq(&ids.get(1).unwrap(), &fresh));
        let fragments = RetainedIndex::<[u8]>::default();
        fragments.insert(1, Arc::from(&b"old"[..]));
        let old = fragments.get(1).unwrap();
        fragments.insert(1, Arc::from(&b"new"[..]));
        assert_eq!(&*fragments.get(1).unwrap(), b"new");
        fragments.clear();
        assert!(fragments.get(1).is_none());
        assert_eq!(&*old, b"old");
    }
    #[test]
    fn sparse_ranges_and_replacement_follow_the_ordered_map() {
        let index = WeakIndex::default();
        let mut oracle = BTreeMap::new();
        let mut seed = 0x9e3779b97f4a7c15u128;
        for round in 0..8192 {
            seed ^= seed << 23;
            seed ^= seed >> 17;
            seed ^= seed << 26;
            let key = match round {
                0 => 0,
                1 => u128::MAX,
                2..=129 => 1 << (round - 2),
                _ if round % 2 == 0 => seed,
                _ => seed & 2047,
            };
            let value = Arc::new(round);
            index.replace(key, &value);
            oracle.insert(key, value);
            if round % 97 == 0 {
                oracle.retain(|_, v| **v % 7 != 0);
                index.prune();
                assert_eq!(index.slots(), oracle.len());
                for range in [0..2048, seed..u128::MAX, seed >> 1..seed] {
                    let expected: Vec<_> = oracle
                        .range(range.clone())
                        .map(|(_, v)| v.clone())
                        .collect();
                    assert_eq!(index.range(range), expected);
                }
            }
        }
        assert!(Arc::ptr_eq(
            &index.get(u128::MAX).unwrap(),
            &oracle[&u128::MAX]
        ));
        drop(oracle);
        index.prune();
        assert_eq!(index.slots(), 0);
    }

    #[test]
    fn live_growth_does_not_repeatedly_sweep_the_whole_index() {
        let index = WeakIndex::default();
        let mut owners: Vec<_> = (0..5000u128)
            .map(|i| index.intern(i, |_| true, || Arc::new(i)).0)
            .collect();
        assert_eq!(index.0.guard().next_sweep, 8192);
        owners.drain(..4096);
        for i in 5000..8192 {
            owners.push(index.intern(i, |_| true, || Arc::new(i)).0);
        }
        assert_eq!(index.slots(), owners.len());
    }

    #[test]
    fn preparation_is_reentrant_and_does_not_overwrite_a_newer_matching_owner() {
        let index = WeakIndex::default();
        let first = Arc::new(10);
        let replacement = Arc::new(20);
        index.replace(1, &first);
        let (actual, created) = index.intern(
            1,
            |v| *v == 20,
            || {
                index.replace(1, &replacement);
                Arc::new(20)
            },
        );
        assert!(!created && Arc::ptr_eq(&actual, &replacement));
    }

    #[test]
    fn all_concurrent_creators_observe_one_owner() {
        let index = WeakIndex::default();
        let start = Barrier::new(8);
        std::thread::scope(|scope| {
            let workers: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        index.intern(
                            42,
                            |_| true,
                            || {
                                start.wait();
                                Arc::new(42)
                            },
                        )
                    })
                })
                .collect();
            let pages: Vec<_> = workers.into_iter().map(|t| t.join().unwrap()).collect();
            assert_eq!(pages.iter().filter(|(_, won)| *won).count(), 1);
            assert!(pages.iter().all(|(v, _)| Arc::ptr_eq(v, &pages[0].0)));
        });
    }
}
