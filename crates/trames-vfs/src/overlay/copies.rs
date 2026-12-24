// SPDX-License-Identifier: GPL-3.0-or-later
//! A lower inode is idle, being copied or already installed. The transition
//! to an upper inode and its notification to checkpoint are one publication.
use alloc::{
    collections::BTreeSet,
    sync::{Arc, Weak},
    vec::Vec,
};
use trames_shared::{collections::CatalogMap, state::Catalog};

struct Index<T> {
    lower: CatalogMap<usize, Weak<T>>,
    dirty: CatalogMap<usize, ()>,
}
impl<T> Default for Index<T> {
    fn default() -> Self {
        Self {
            lower: Default::default(),
            dirty: Default::default(),
        }
    }
}
impl<T> Clone for Index<T> {
    fn clone(&self) -> Self {
        Self {
            lower: self.lower.clone(),
            dirty: self.dirty.clone(),
        }
    }
}
pub(super) struct Copies<T>(Catalog<Index<T>>);
impl<T> Default for Copies<T> {
    fn default() -> Self {
        Self(Default::default())
    }
}
impl<T> Copies<T> {
    pub(super) fn register(&self, id: usize) {
        self.0.edit(|index| {
            index.dirty.remove(&id);
            index.lower.insert(id, Weak::new())
        });
    }
    pub(super) fn lower(&self, id: usize) -> bool {
        self.0.inspect(|index| index.lower.contains_key(&id))
    }
    /// Never build the candidate inside a replayable edit. It owns caller
    /// context and cancellation callbacks and may lose to another opener.
    pub(super) fn acquire(&self, id: usize, prepare: impl FnOnce() -> Arc<T>) -> Option<Arc<T>> {
        let live = self
            .0
            .inspect(|index| index.lower.get(&id).map(Weak::upgrade))?;
        if live.is_some() {
            return live;
        }
        let candidate = prepare();
        self.0.edit(|index| {
            let entry = index.lower.get_mut(&id)?;
            if let Some(original) = entry.upgrade() {
                return Some(original);
            }
            *entry = Arc::downgrade(&candidate);
            Some(candidate.clone())
        })
    }
    pub(super) fn finish(&self, id: usize, owner: &Weak<T>, installed: bool) {
        self.0.edit(|index| {
            if !index
                .lower
                .get(&id)
                .is_some_and(|entry| Weak::ptr_eq(entry, owner))
            {
                return;
            }
            if installed {
                index.lower.remove(&id);
                index.dirty.insert(id, ());
            } else {
                index.lower.insert(id, Weak::new());
            }
        });
    }
    pub(super) fn dirty(&self) -> BTreeSet<usize> {
        self.0
            .inspect(|index| index.dirty.iter().map(|(&id, _)| id).collect())
    }
    /// A checkpoint can race an independent copy after preparing its
    /// manifest. Only acknowledge the installations included in its snapshot.
    pub(super) fn checkpoint(&self, live: Option<&BTreeSet<usize>>, written: &BTreeSet<usize>) {
        self.0.edit(|index| {
            for id in written {
                index.dirty.remove(id);
            }
            let Some(live) = live else { return };
            let removed = index
                .lower
                .iter()
                .filter_map(|(&id, _)| (!live.contains(&id)).then_some(id))
                .collect::<Vec<_>>();
            for id in removed {
                index.lower.remove(&id);
            }
        })
    }
    #[cfg(test)]
    pub(super) fn pending(&self, id: usize) -> Option<Weak<T>> {
        self.0.inspect(|index| index.lower.get(&id).cloned())
    }
}
