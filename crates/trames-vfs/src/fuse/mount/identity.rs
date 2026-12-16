// SPDX-License-Identifier: GPL-3.0-or-later
//! One live incarnation per daemon node ID. All open files and dentries
//! keep their original inode. A generation or type change invalidates that
//! inode exactly when its replacement becomes visible.
use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use trames_shared::{collections::CatalogMap, state::Catalog};

pub(super) trait Identity {
    /// Only publish the persistent bad-inode bit. No waits or allocation.
    fn invalidate(self: &Arc<Self>);
}
struct Binding<T> {
    generation: u64,
    kind: u32,
    node: Weak<T>,
}
impl<T> Clone for Binding<T> {
    fn clone(&self) -> Self {
        Self {
            generation: self.generation,
            kind: self.kind,
            node: self.node.clone(),
        }
    }
}
pub(super) struct Index<T>(Catalog<CatalogMap<u64, Binding<T>>>);
impl<T> Default for Index<T> {
    fn default() -> Self {
        Self(Catalog::default())
    }
}
impl<T: Identity> Index<T> {
    pub(super) fn known(&self, (id, generation): (u64, u64), kind: Option<u32>) -> Option<Arc<T>> {
        self.0.inspect(|map| {
            let found = map.get(&id)?;
            if found.generation != generation || kind.is_some_and(|kind| kind != found.kind) {
                return None;
            }
            found.node.upgrade()
        })
    }
    pub(super) fn current(&self, id: u64) -> Option<Arc<T>> {
        self.0.inspect(|map| map.get(&id)?.node.upgrade())
    }
    pub(super) fn live(&self) -> Vec<Arc<T>> {
        self.0.inspect(|map| {
            map.iter()
                .filter_map(|(_, entry)| entry.node.upgrade())
                .collect()
        })
    }
    // The destructor of a retired or unpublished candidate may run after a
    // new inode has already been installed, even with the same generation.
    pub(super) fn release(&self, (id, generation): (u64, u64)) {
        self.0.edit(|map| {
            if map.get(&id).is_some_and(|entry| {
                entry.generation == generation && entry.node.strong_count() == 0
            }) {
                map.remove(&id);
            }
        });
    }
    /// An abandoned LOOKUP can still retire a conflicting identity or
    /// refresh an existing one, but may never install a new lookup lease.
    pub(super) fn reconcile(
        &self,
        (id, generation): (u64, u64),
        kind: u32,
        candidate: Option<&Arc<T>>,
    ) -> Option<Arc<T>> {
        let (existing, retired) = self.0.edit_with_commit(
            |map| {
                let old = map
                    .get(&id)
                    .and_then(|entry| entry.node.upgrade().map(|node| (entry, node)));
                let retired = if let Some((entry, node)) = old {
                    if entry.generation == generation && entry.kind == kind {
                        return (Some(node), None);
                    }
                    Some(node)
                } else {
                    None
                };
                if let Some(node) = candidate {
                    map.insert(
                        id,
                        Binding {
                            generation,
                            kind,
                            node: Arc::downgrade(node),
                        },
                    );
                } else {
                    map.remove(&id);
                }
                (None, retired)
            },
            |_, (_, retired)| {
                if let Some(old) = retired {
                    old.invalidate();
                }
            },
        );
        drop(retired);
        existing
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Barrier;
    #[derive(Default)]
    struct Node(AtomicBool);
    impl Identity for Node {
        fn invalidate(self: &Arc<Self>) {
            assert!(!self.0.swap(true, Ordering::Relaxed));
        }
    }
    #[test]
    fn concurrent_first_lookups_keep_one_inode_and_reused_ids_survive_old_drops() {
        let index = Index::default();
        let key = (u64::MAX, 17);
        let barrier = Barrier::new(8);
        let lookups = std::thread::scope(|scope| {
            (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        let local = Arc::new(Node::default());
                        barrier.wait();
                        index
                            .reconcile(key, 0o100000, Some(&local))
                            .unwrap_or(local)
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|job| job.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert!(lookups.iter().all(|node| Arc::ptr_eq(node, &lookups[0])));
        assert_eq!(index.live().len(), 1);
        let directory = Arc::new(Node::default());
        assert!(index.reconcile(key, 0o040000, Some(&directory)).is_none());
        assert!(lookups[0].0.load(Ordering::Relaxed));
        drop(lookups);
        index.release(key);
        assert!(Arc::ptr_eq(&index.current(key.0).unwrap(), &directory));
        let next = (key.0, key.1 + 1);
        assert!(index.reconcile(next, 0o040000, None).is_none());
        assert!(directory.0.load(Ordering::Relaxed));
        assert!(index.current(key.0).is_none());
        let replacement = Arc::new(Node::default());
        assert!(index
            .reconcile(next, 0o040000, Some(&replacement))
            .is_none());
        drop(replacement);
        index.release(next);
        assert!(index.0.inspect(|map| map.iter().next().is_none()));
    }
}
