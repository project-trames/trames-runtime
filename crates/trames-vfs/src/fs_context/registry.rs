// SPDX-License-Identifier: GPL-3.0-or-later
//! Fork registration and pivot_root share a family of fs_struct objects.
//! Each pivot visits a finite snapshot. A new copy must either be in that
//! snapshot or inherit the change before it can become visible.
use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicU64, Ordering};
use trames_shared::{collections::CatalogMap, state::Catalog};

// The only work permitted inside the path slot is this scalar store.
#[derive(Clone, Copy)]
pub(super) struct Progress<'a> {
    through: &'a AtomicU64,
    id: u64,
}
impl Progress<'_> {
    pub(super) fn complete(self) {
        self.through.store(self.id, Ordering::Release);
    }
}

struct Visit<P> {
    change: Arc<P>,
    last: u64,
    through: AtomicU64,
}
impl<P> Visit<P> {
    fn pending(&self, id: u64) -> bool {
        id <= self.last && self.through.load(Ordering::Acquire) < id
    }
}
struct Index<T, P> {
    entries: CatalogMap<u64, Weak<Member<T, P>>>,
    visits: Arc<Vec<Arc<Visit<P>>>>,
}
impl<T, P> Clone for Index<T, P> {
    fn clone(&self) -> Self {
        Self {
            entries: self.entries.clone(),
            visits: self.visits.clone(),
        }
    }
}
impl<T, P> Default for Index<T, P> {
    fn default() -> Self {
        Self {
            entries: Default::default(),
            visits: Default::default(),
        }
    }
}
struct Family<T, P> {
    index: Catalog<Index<T, P>>,
    next: AtomicU64,
}
pub(super) struct Member<T, P> {
    family: Arc<Family<T, P>>,
    id: u64,
    pub(super) value: T,
}
impl<T, P> Member<T, P> {
    pub(super) fn new(value: T) -> Arc<Self> {
        let family = Arc::new(Family {
            index: Default::default(),
            next: AtomicU64::new(2),
        });
        let root = Arc::new(Self {
            family,
            id: 1,
            value,
        });
        root.family
            .index
            .edit(|index| index.entries.insert(1, Arc::downgrade(&root)));
        root
    }

    /// No table lock during path cloning, lease acquisition or destruction.
    /// A fork racing only other forks never has to repeat the copy.
    pub(super) fn fork(&self, copy: impl Fn(&T, &[&P]) -> T) -> Arc<Self> {
        let family = &self.family;
        loop {
            let visits = family.index.inspect(|index| index.visits.clone());
            let pending: Vec<_> = visits.iter().filter(|v| v.pending(self.id)).collect();
            let changes: Vec<_> = pending.iter().map(|v| v.change.as_ref()).collect();
            let value = copy(&self.value, &changes);
            // If the transition crossed this parent while we sampled it,
            // resample so a later explicit chdir to the old root wins.
            if pending.iter().any(|v| !v.pending(self.id)) {
                continue;
            }
            let id = family.next.fetch_add(1, Ordering::Relaxed);
            let member = Arc::new(Self {
                value,
                id,
                family: family.clone(),
            });
            let installed = family.index.edit(|index| {
                if !Arc::ptr_eq(&index.visits, &visits) {
                    return false;
                }
                index.entries.insert(id, Arc::downgrade(&member));
                true
            });
            if installed {
                return member;
            }
        }
    }

    /// The caller marks each visit while publishing that member's updated
    /// paths. The cursor is advanced in ID order even for a nonmatching pair.
    pub(super) fn visit(&self, change: P, apply: impl Fn(&T, &P, Progress<'_>)) {
        let index = &self.family.index;
        let change = Arc::new(change);
        let (visit, members) = index.edit(|index| {
            let last = *index.entries.last_key_value().unwrap().0;
            let visit = Arc::new(Visit {
                change: change.clone(),
                last,
                through: AtomicU64::new(0),
            });
            Arc::make_mut(&mut index.visits).push(visit.clone());
            let members = index
                .entries
                .iter()
                .map(|(id, member)| (*id, member.clone()))
                .collect::<Vec<_>>();
            (visit, members)
        });
        for (id, weak) in members {
            if let Some(member) = weak.upgrade() {
                apply(
                    &member.value,
                    &visit.change,
                    Progress {
                        through: &visit.through,
                        id,
                    },
                );
                debug_assert_eq!(visit.through.load(Ordering::Relaxed), id);
            }
        }
        index.edit(|index| Arc::make_mut(&mut index.visits).retain(|v| !Arc::ptr_eq(v, &visit)));
    }
}
impl<T, P> Drop for Member<T, P> {
    fn drop(&mut self) {
        self.family
            .index
            .edit(|index| index.entries.remove(&self.id));
    }
}
