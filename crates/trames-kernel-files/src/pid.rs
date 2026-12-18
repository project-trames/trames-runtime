// SPDX-License-Identifier: GPL-3.0-or-later
//! Nested PID translation and publication. The caller serializes one Numbers
//! per namespace, including termination, and acquires ancestors root first.
//! Root PIDs are already global. No map is needed for a root-only birth.
pub mod descriptor;
mod limit;
use alloc::{
    collections::BTreeMap,
    sync::{Arc, Weak},
};
use core::{
    ops::DerefMut,
    sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed},
};
pub use limit::{TaskLimit, MAX_TASKS};

#[derive(Default)]
pub struct State {
    init: AtomicU32,
    dead: AtomicBool,
}

impl State {
    pub fn init(&self) -> u32 {
        self.init.load(Relaxed).max(1)
    }
    pub fn dead(&self) -> bool {
        self.dead.load(Relaxed)
    }
    /// Hold this namespace's allocation guard until the store completes.
    pub fn terminate(&self) {
        self.dead.store(true, Relaxed);
    }
}

struct Entry<T> {
    local: u32,
    owner: Weak<T>,
}

/// Both indices contain only current translations, including the permanent
/// namespace init. A sparse reverse map bounds space by live IDs, not churn.
pub struct Numbers<T> {
    next: u32,
    by_global: BTreeMap<u32, Entry<T>>,
    by_local: BTreeMap<u32, u32>,
}

impl<T> Default for Numbers<T> {
    fn default() -> Self {
        Self {
            next: 1,
            by_global: BTreeMap::new(),
            by_local: BTreeMap::new(),
        }
    }
}

impl<T> Numbers<T> {
    pub fn next_local(&self) -> u32 {
        self.next
    }
    pub fn global(&self, local: u32) -> Option<u32> {
        self.by_local.get(&local).copied()
    }
    pub fn local(&self, global: u32) -> u32 {
        self.by_global.get(&global).map_or(0, |id| id.local)
    }
    pub fn retain(&self, global: u32) -> Option<Arc<T>> {
        self.by_global.get(&global)?.owner.upgrade()
    }
    /// Old references must not tear down a later publication. Local PID 1
    /// stays visible even after the last live task reference has gone.
    pub fn retire(&mut self, global: u32, owner: &T) {
        if let Some(id) = self.by_global.get(&global) {
            if id.local != 1 && core::ptr::eq(id.owner.as_ptr(), owner) {
                self.by_local.remove(&id.local);
                self.by_global.remove(&global);
            }
        }
    }

    fn insert(&mut self, global: u32, owner: &Arc<T>, state: &State) {
        let local = self.next;
        self.next += 1;
        let entry = Entry {
            local,
            owner: Arc::downgrade(owner),
        };
        if let Some(old) = self.by_global.insert(global, entry) {
            self.by_local.remove(&old.local);
        }
        self.by_local.insert(local, global);
        if local == 1 {
            state.init.store(global, Relaxed);
        }
    }
}

/// Validate the complete locked path before charging the birth resource.
/// Hold root termination out with a shared loan and exclusively own each
/// non-root map. The commit closure must not reenter the maps,
/// wait or notify. Drop the returned owner only after releasing all guards.
pub fn publish<T, G: DerefMut<Target = Numbers<T>>>(
    root: &State,
    nested: &mut [(&State, G)],
    global: u32,
    commit: impl FnOnce() -> Result<Arc<T>, u32>,
) -> Result<Arc<T>, u32> {
    assert!(!nested.is_empty());
    if root.dead() || nested.iter().any(|(state, _)| state.dead()) {
        return Err(12);
    }
    if nested.iter().any(|(_, map)| map.next >= i32::MAX as u32) {
        return Err(11);
    }
    let owner = commit()?;
    for (state, map) in nested {
        map.insert(global, &owner, state);
    }
    Ok(owner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_birth_or_exhaustion_never_consumes_an_ancestor_number() {
        let root = State::default();
        let parent = State::default();
        let child = State::default();
        let mut path = [
            (&parent, &mut Numbers::<u32>::default()),
            (&child, &mut Numbers::default()),
        ];
        assert_eq!(publish(&root, &mut path, 8, || Err(13)), Err(13));
        assert_eq!(path[1].1.next_local(), 1);
        path[1].1.next = i32::MAX as u32;
        assert_eq!(publish(&root, &mut path, 9, || unreachable!()), Err(11));
        assert_eq!(path[0].1.next_local(), 1);
        child.terminate();
        assert_eq!(publish(&root, &mut path, 10, || unreachable!()), Err(12));
        assert!(path.iter().all(|(_, ids)| ids.global(1).is_none()));
    }
}
