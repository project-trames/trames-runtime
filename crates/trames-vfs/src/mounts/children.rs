// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-parent weak lookup order. The child's attachment remains authoritative.
//! Pin a version before resolving names: path lookup may allocate, enter other
//! objects, and release the last reference to a non-matching mount.
use super::Mount;
use alloc::sync::{Arc, Weak};
use trames_shared::{intervals::Ordered, state::Catalog};

#[derive(Default)]
pub(super) struct Children(Catalog<Index>);

// Keep the newest (usually only) child inline. Both trees share their roots
// with readers, so adding a sibling copies at most the edited paths. A weak
// entry pins its allocation, making the pointer key unique until removal.
#[derive(Clone, Default)]
struct Index {
    head: Option<Weak<Mount>>,
    older: Ordered<u64, Weak<Mount>>,
    positions: Ordered<usize, u64>,
    sweep: usize,
}

impl Index {
    fn remove(&mut self, key: usize) {
        if let Some(position) = self.positions.remove(&key) {
            self.older.remove(&position);
        }
    }

    fn push(&mut self, child: &Arc<Mount>) {
        let Some(head) = self.head.replace(Arc::downgrade(child)) else {
            return;
        };
        if head.as_ptr() == Arc::as_ptr(child) {
            return;
        }
        self.remove(Arc::as_ptr(child) as usize);
        // Sweep expired weak handles geometrically, including ones from
        // discarded namespace drafts. Rebase the order on counter wrap.
        let mut last = self.older.last_key_value().map_or(0, |(&pos, _)| pos);
        if last == u64::MAX || self.older.len() >= self.sweep {
            let old = core::mem::take(&mut self.older);
            self.positions = Ordered::default();
            last = 0;
            for entry in old.values().filter(|w| w.strong_count() != 0) {
                last += 1;
                self.insert(last, entry.clone());
            }
            self.sweep = self.older.len().saturating_mul(2).max(16);
        }
        if head.strong_count() != 0 {
            self.insert(last + 1, head);
        }
    }

    fn insert(&mut self, position: u64, child: Weak<Mount>) {
        self.positions.insert(child.as_ptr() as usize, position);
        self.older.insert(position, child);
    }
}

impl Children {
    #[cfg(test)]
    pub(super) fn count_slots(&self) -> usize {
        self.0.with_snapshot(|index| {
            assert_eq!(index.older.len(), index.positions.len());
            index.older.len() + usize::from(index.head.is_some())
        })
    }

    pub(super) fn push(&self, child: &Arc<Mount>) {
        self.0.edit(|index| index.push(child));
    }

    pub(super) fn remove(&self, child: &Arc<Mount>) {
        self.0.edit(|index| {
            if index
                .head
                .as_ref()
                .is_some_and(|w| w.as_ptr() == Arc::as_ptr(child))
            {
                index.head = index.older.last_key_value().map(|(_, w)| w.clone());
                if let Some(next) = &index.head {
                    index.remove(next.as_ptr() as usize);
                }
            } else {
                index.remove(Arc::as_ptr(child) as usize);
            }
        });
    }

    pub(super) fn find(&self, matches: impl FnMut(&Arc<Mount>) -> bool) -> Option<Arc<Mount>> {
        self.0.with_snapshot(|index| {
            index
                .head
                .iter()
                .chain(index.older.values().rev())
                .filter_map(Weak::upgrade)
                .find(matches)
        })
    }
}
