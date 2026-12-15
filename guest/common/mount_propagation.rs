// SPDX-License-Identifier: GPL-3.0-or-later
//! Namespace events run under the existing Guest file owner. Plan against
//! the old tree, pin unpublished copies, then commit without yielding.
use super::*;
pub(super) type State = propagation::State<u64>;

struct Publication {
    space: u64,
    target: usize,
    root: usize,
    guard: Option<Rc<()>>,
    _hold: Rc<()>,
    above: Option<usize>,
}

fn allocate(last: &mut u64) -> Result<u64, u32> {
    *last = last.checked_add(1).ok_or(28u32)?;
    Ok(*last)
}

impl Mounts {
    pub(super) fn normalize_groups(&mut self) {
        let alive: Vec<_> = self
            .slots
            .iter()
            .flatten()
            .filter_map(|m| m.state.shared)
            .chain(self.views.values().filter_map(|v| v.archive.shared))
            .collect();
        for view in self.views.values_mut() {
            if view.archive.master.is_some() {
                view.archive = core::mem::take(&mut view.archive).resolved(|g| alive.contains(g));
            }
        }
        for m in self.slots.iter_mut().flatten() {
            if m.state.master.is_some() {
                m.state = core::mem::take(&mut m.state).resolved(|g| alive.contains(g));
            }
        }
    }
}

impl Root {
    pub(super) fn parent_state(&self, at: usize) -> &State {
        self.parent_in(self.3.current, at)
    }
    fn parent_in(&self, space: u64, at: usize) -> &State {
        self.mounted(at)
            .map_or_else(|| &self.3.views[&space].archive, |m| &m.state)
    }

    pub(super) fn selected(&self, id: usize, recursive: bool) -> Result<u64, u32> {
        if id != 0 && !self.mount_root(id) {
            return Err(22);
        }
        let mut mask = 0;
        for (i, m) in self.3.slots.iter().enumerate() {
            if m.is_none() || i == SHMEM {
                continue;
            }
            let take = match slot(id) {
                Some(root) => i == root || recursive && self.3.inside(i, root),
                None => recursive && self.3.local(i),
            };
            if take {
                mask |= 1 << i;
            }
        }
        Ok(mask)
    }

    pub fn propagation(&mut self, id: usize, recursive: bool, change: Change) -> Result<(), u32> {
        if id != 0 {
            self.attached(id)?;
        }
        let selected = self.selected(id, recursive)?;
        self.apply_change(id, selected, change)
    }

    pub(super) fn apply_change(&mut self, id: usize, mask: u64, change: Change) -> Result<(), u32> {
        self.3.collect();
        let mut updates = Vec::new();
        let mut last = self.3.next_group;
        for (i, m) in self.3.slots.iter().enumerate() {
            if mask & (1 << i) == 0 {
                continue;
            }
            let state = m.as_ref().unwrap().state.clone().changed(
                change,
                |g| {
                    self.3.slots.iter().enumerate().any(|(j, other)| {
                        j != i && other.as_ref().is_some_and(|p| p.state.shared == Some(*g))
                    })
                },
                || allocate(&mut last),
            )?;
            updates.push((i, state));
        }
        if id == 0 {
            let space = self.3.current;
            let state = self.3.views[&space].archive.clone().changed(
                change,
                |g| {
                    self.3
                        .views
                        .iter()
                        .any(|(&other, v)| other != space && v.archive.shared == Some(*g))
                },
                || allocate(&mut last),
            )?;
            self.3.views.get_mut(&space).unwrap().archive = state;
        }
        self.3.next_group = last;
        for (i, state) in updates {
            self.3.slots[i].as_mut().unwrap().state = state;
        }
        self.3.normalize_groups();
        Ok(())
    }

    // Peer views always share a filesystem, but a bind of a subdirectory
    // receives only events reachable from that subdirectory. A slave can
    // itself be shared. Visit it after its nearest participating master.
    fn recipients(&self, at: usize) -> Vec<(u64, usize)> {
        let mut routes = Vec::new();
        let Some(origin) = self.parent_state(at).shared else {
            return routes;
        };
        if slot(at).is_none() {
            for (&space, v) in &self.3.views {
                if space != self.3.current
                    && (v.archive.shared == Some(origin)
                        || v.archive.masters().any(|&g| g == origin))
                {
                    routes.push((space, at));
                }
            }
            routes.sort_unstable_by_key(|&(space, _)| {
                let state = &self.3.views[&space].archive;
                if state.shared == Some(origin) {
                    0
                } else {
                    1 + state.lineage.len()
                }
            });
            return routes;
        }
        for (i, item) in self.3.slots.iter().enumerate() {
            let Some(m) = item else {
                continue;
            };
            if Some(i) == slot(at) || self.3.group(i).is_some() {
                continue;
            }
            if m.state.shared != Some(origin) && !m.state.masters().any(|&g| g == origin) {
                continue;
            }
            let dst = base(i) + index(at);
            if self.within(dst, base(i) + m.first) {
                routes.push((self.3.owner(i).unwrap(), dst));
            }
        }
        routes.sort_unstable_by_key(|&(_, dst)| {
            let state = self.parent_state(dst);
            if state.shared == Some(origin) {
                0
            } else {
                1 + state.lineage.len()
            }
        });
        routes
    }

    pub(super) fn publish_tree(
        &mut self,
        id: usize,
        target: usize,
        guard: Option<Rc<()>>,
    ) -> Result<(), u32> {
        let Some(group) = self.parent_state(target).shared else {
            self.link_tree(id, target, guard);
            return Ok(());
        };
        let source = slot(id).unwrap();
        let _hold = self.mounted(id).unwrap().pin.clone();
        self.3.collect();
        let mask = self.selected(id, true)?;
        let mut last = self.3.next_group;
        // At most SLOTS views. Index planned child states by the receiving
        // parent group and original slot. There is no separate group registry.
        let mut updates = Vec::new();
        for (i, item) in self.3.slots.iter().enumerate() {
            if mask & (1 << i) == 0 {
                continue;
            }
            let m = item.as_ref().unwrap();
            if m.state.unbindable {
                return Err(22);
            }
            let state =
                m.state
                    .clone()
                    .changed(Change::Shared, |_| false, || allocate(&mut last))?;
            updates.push((i, Some(group), i, state));
        }
        let routes = self.recipients(target);
        let free = SLOTS - self.3.slots.iter().take(SLOTS).flatten().count();
        if routes.len() * mask.count_ones() as usize > free {
            return Err(28);
        }
        let mut plans = Vec::new();
        for (space, dst) in routes {
            if slot(dst).is_some_and(|i| self.3.inside(i, source)) {
                return Err(22);
            }
            let above = self.3.edges.get(&Mounts::key(space, dst)).copied();
            let pin = if let Some(old) = above {
                if self.3.inside(source, slot(old).unwrap()) {
                    return Err(22);
                }
                self.mounted(old).unwrap()._target.clone()
            } else {
                self.target_pin(dst)?
            };
            let views = self.copy_views(id, true)?;
            let root = views[0].1;
            plans.push(Publication {
                space,
                target: dst,
                root,
                guard: pin,
                _hold: self.mounted(root).unwrap().pin.clone(),
                above,
            });
            let parent = self.parent_in(space, dst);
            for (from, to) in views {
                let original = slot(from).unwrap();
                let planned = |group| {
                    updates.iter().find_map(|(_, peer, src, state)| {
                        (*peer == Some(group) && *src == original).then_some(state)
                    })
                };
                let state = if let Some(existing) = parent.shared.and_then(planned) {
                    existing.clone()
                } else {
                    let mut downstream = parent
                        .masters()
                        .copied()
                        .find_map(planned)
                        .ok_or(22u32)?
                        .clone()
                        .inherited_slave();
                    if parent.shared.is_some() {
                        downstream.shared = Some(allocate(&mut last)?);
                    }
                    downstream
                };
                updates.push((slot(to).unwrap(), parent.shared, original, state));
            }
        }
        self.3.next_group = last;
        for (i, _, _, state) in updates {
            self.3.slots[i].as_mut().unwrap().state = state;
        }
        self.link_tree(id, target, guard);
        for p in plans {
            // Propagated mounts slide under a preexisting local overmount.
            if let Some(old) = p.above {
                self.link_tree(old, self.cover(p.root), None);
            }
            self.link_in(p.space, p.root, p.target, p.guard);
            self.3.notify_peer(p.space);
        }
        Ok(())
    }

    pub fn detach_tree(&mut self, id: usize, lazy: bool) -> Result<(), u32> {
        self.attached(id)?;
        let mut removed = self.selected(id, true)?;
        if !lazy && removed.count_ones() != 1 {
            return Err(16);
        }
        let mut candidates = 0u64;
        for (i, item) in self.3.slots.iter().enumerate() {
            if removed & (1 << i) == 0 {
                continue;
            }
            let at = item.as_ref().unwrap().covered.unwrap();
            for (space, dst) in self.recipients(at) {
                if let Some(&child) = self.3.edges.get(&Mounts::key(space, dst)) {
                    candidates |= 1 << slot(child).unwrap();
                }
            }
        }
        // Drop peers bottom up. Independent children keep their parent,
        // except for an overmount at its root which can slide back down.
        loop {
            let before = removed;
            for i in 0..SLOTS {
                if candidates & !removed & (1 << i) == 0 {
                    continue;
                }
                if !self.3.edges.iter().any(|(&(_, key), &child)| {
                    slot(key) == Some(i)
                        && !self.mount_root(key)
                        && removed & (1 << slot(child).unwrap()) == 0
                }) {
                    removed |= 1 << i;
                }
            }
            if before == removed {
                break;
            }
        }
        let mut restore = Vec::new();
        for (i, item) in self.3.slots.iter().enumerate() {
            let Some(m) = item else {
                continue;
            };
            if removed & (1 << i) != 0 {
                if !lazy && m.busy() {
                    return Err(16);
                }
                continue;
            }
            let Some(mut at) = m.covered else {
                continue;
            };
            let mut pin = None;
            while let Some(parent) = slot(at).filter(|&j| removed & (1 << j) != 0) {
                let old = self.3.slots[parent].as_ref().unwrap();
                pin = old._target.clone();
                at = old.covered.unwrap();
            }
            if Some(at) != m.covered {
                restore.push((self.3.owner(i).unwrap(), base(i) + m.first, at, pin));
            }
        }
        let mut pending = removed;
        while pending != 0 {
            let i = pending.trailing_zeros() as usize;
            pending &= pending - 1;
            if let Some(space) = self.3.owner(i) {
                self.3.notify_peer(space);
            }
        }
        for (i, item) in self.3.slots.iter_mut().enumerate() {
            if removed & (1 << i) == 0 {
                continue;
            }
            let m = item.as_mut().unwrap();
            m.state = State::default();
            m.movable = false;
            if !m
                .covered
                .and_then(slot)
                .is_some_and(|j| removed & (1 << j) != 0)
            {
                self.3
                    .edges
                    .remove(&Mounts::key(m.space, m.covered.take().unwrap()));
                m._target = None;
            }
        }
        for (space, child, at, pin) in restore {
            self.link_in(space, child, at, pin);
        }
        self.3.normalize_groups();
        self.3.collect();
        Ok(())
    }
}
