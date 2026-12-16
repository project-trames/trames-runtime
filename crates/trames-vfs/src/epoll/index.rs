// SPDX-License-Identifier: GPL-3.0-or-later
//! Forward interests and weak backlinks share the original open file.
//! The sorted traversal vector is built at most once per published version.
use super::*;
use alloc::sync::Weak;
use trames_shared::{collections::CatalogMap, state::Catalog, Published};
type Key = (u32, u64);

pub(crate) struct Interest {
    pub(crate) state: Slot<events::WatchState>,
    charge: Slot<Option<quota::Charge>>,
}
impl Interest {
    fn retire(&self) {
        self.state.with(|state| state.armed = false);
        drop(self.charge.replace(None));
    }
}
#[derive(Default)]
struct Index {
    items: CatalogMap<Key, (Arc<Interest>, WatchResource)>,
    ordered: Published<Arc<Vec<DirectWatch>>>,
}
impl Clone for Index {
    fn clone(&self) -> Self {
        Self {
            items: self.items.clone(),
            ordered: Default::default(),
        }
    }
}
#[derive(Default)]
pub(super) struct Watches(Catalog<Index>);
impl Watches {
    pub(super) fn snapshot(&self) -> Arc<Vec<DirectWatch>> {
        self.0.inspect(|index| {
            index
                .ordered
                .get_or_publish(|| {
                    Arc::new(
                        index
                            .items
                            .iter()
                            .map(|(&key, (watch, resource))| (key, watch.clone(), resource.clone()))
                            .collect(),
                    )
                })
                .clone()
        })
    }
    pub(super) fn get(&self, key: Key) -> Option<Arc<Interest>> {
        self.0
            .inspect(|index| index.items.get(&key).map(|item| item.0.clone()))
    }
    pub(super) fn add(
        &self,
        key: Key,
        resource: WatchResource,
        state: events::WatchState,
        charge: quota::Charge,
    ) {
        let interest = Arc::new(Interest {
            state: Slot::new(state),
            charge: Slot::new(Some(charge)),
        });
        // Only the admitted controller can add. A concurrent last close can
        // remove other keys, so the edit must not reserve or publish twice.
        let retired = self.0.edit(|index| {
            let old = index
                .items
                .insert(key, (interest.clone(), resource.clone()));
            debug_assert!(old.is_none());
            index.ordered.take()
        });
        drop(retired);
    }
    pub(super) fn remove(&self, key: Key) {
        let (removed, _previous) = self
            .0
            .edit(|index| (index.items.remove(&key), index.ordered.take()));
        if let Some((watch, _)) = removed {
            watch.retire();
        }
    }
    fn close(&self, owner: usize) {
        let retired = self.0.edit(core::mem::take);
        for (&(number, _), (watch, resource)) in retired.items.iter() {
            watch.retire();
            if let Some(target) = resource.original_open() {
                target.borrow().shared.epoll_parents.remove(owner, number);
            }
        }
    }
}

// The target owns only weak identities. Last close can release all watches
// even with stale reader snapshots or an epoll descriptor in another table.
#[derive(Default)]
pub(crate) struct Reverse(Published<Catalog<CatalogMap<(usize, u32), Weak<LiveEpoll>>>>);
impl Reverse {
    pub(super) fn add(&self, owner: &Arc<LiveEpoll>, number: u32) {
        let id = Arc::as_ptr(owner) as usize;
        self.0.get_or_publish(Default::default).edit(|map| {
            map.insert((id, number), Arc::downgrade(owner));
        });
    }
    pub(super) fn remove(&self, id: usize, number: u32) {
        if let Some(links) = self.0.get() {
            links.edit(|map| {
                map.remove(&(id, number));
            });
        }
    }
    pub(super) fn parents(&self) -> Vec<Arc<LiveEpoll>> {
        self.0.get().map_or_else(Vec::new, |links| {
            links.inspect(|map| {
                map.iter()
                    .filter_map(|(_, parent)| parent.upgrade())
                    .collect()
            })
        })
    }
    pub(crate) fn close(&self, target: u64) {
        if let Some(links) = self.0.get() {
            links.with_snapshot(|map| {
                for (&(_, number), parent) in map.iter() {
                    if let Some(parent) = parent.upgrade() {
                        parent.watches.remove((number, target));
                        parent.revision.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
    }
}
impl LiveEpoll {
    pub(crate) fn close(&self) {
        self.watches.close(self as *const _ as usize)
    }
}
