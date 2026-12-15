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
            .chain(
                self.views
                    .values()
                    .flat_map(|v| &v.launch)
                    .filter_map(|s| s.shared),
            )
            .collect();
        for state in self.views.values_mut().flat_map(|view| &mut view.launch) {
            if state.master.is_some() {
                *state = core::mem::take(state).resolved(|g| alive.contains(g));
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
        self.mounted(at).map_or_else(
            || &self.3.views[&space].launch[lane(self.launch_index(at).0)],
            |m| &m.state,
        )
    }

    pub(super) fn selected(&self, id: usize, recursive: bool) -> Result<Vec<bool>, u32> {
        if !self.launch_root(id) && !self.mount_root(id) {
            return Err(22);
        }
        let mut mask = alloc::vec![false;self.3.slots.len()];
        if let Some(src) = slot(id) {
            let mut pending = Vec::from([src]);
            while let Some(i) = pending.pop() {
                mask[i] = true;
                if recursive {
                    pending.extend(self.3.children(i));
                }
            }
        } else if recursive {
            for (i, root) in self.3.roots().into_iter().enumerate() {
                mask[i] = self.3.owner(root) == Some(self.3.current)
                    && (id == 0
                        || self
                            .launch_index(self.3.slots[root].as_ref().unwrap().covered.unwrap())
                            .0
                            == self.launch_index(id).0);
            }
        }
        Ok(mask)
    }

    pub fn propagation(&mut self, id: usize, recursive: bool, change: Change) -> Result<(), u32> {
        if !self.launch_root(id) {
            self.attached(id)?;
        }
        let selected = self.selected(id, recursive)?;
        self.apply_change(id, recursive, &selected, change)
    }

    pub(super) fn apply_change(
        &mut self,
        id: usize,
        recursive: bool,
        mask: &[bool],
        change: Change,
    ) -> Result<(), u32> {
        self.3.collect();
        let mut updates = Vec::new();
        let mut last = self.3.next_group;
        for (i, m) in self.3.slots.iter().enumerate() {
            if !mask[i] {
                continue;
            }
            let state = m.as_ref().unwrap().state.clone().changed(
                change,
                |g| {
                    self.3.slots.iter().enumerate().any(|(j, other)| {
                        j != i && other.as_ref().is_some_and(|p| p.state.shared == Some(*g))
                    }) || self
                        .3
                        .views
                        .values()
                        .flat_map(|v| &v.launch)
                        .any(|s| s.shared == Some(*g))
                },
                || allocate(&mut last),
            )?;
            updates.push((i, state));
        }
        if self.launch_root(id) {
            let space = self.3.current;
            let mut launch = self.3.views[&space].launch.clone();
            for (i, state) in launch.iter_mut().enumerate() {
                if i != lane(self.launch_index(id).0) && !(id == 0 && recursive) {
                    continue;
                }
                if (i == 1 && self.1.is_none()) || (i == 2 && !self.3.builtin_proc) {
                    continue;
                }
                *state = core::mem::take(state).changed(
                    change,
                    |g| {
                        self.3
                            .views
                            .iter()
                            .any(|(&other, v)| other != space && v.launch[i].shared == Some(*g))
                            || self
                                .3
                                .slots
                                .iter()
                                .flatten()
                                .any(|p| p.state.shared == Some(*g))
                    },
                    || allocate(&mut last),
                )?;
            }
            self.3.views.get_mut(&space).unwrap().launch = launch;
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
        let raw = slot(at).is_none();
        let (device, offset) = if raw {
            self.launch_index(at)
        } else {
            (self.mounted(at).unwrap().tree.device, index(at))
        };
        if let Some(dst) = self.launch_target(device, offset) {
            for (&space, v) in &self.3.views {
                let state = &v.launch[lane(device)];
                if (!raw || space != self.3.current)
                    && (state.shared == Some(origin) || state.masters().any(|&g| g == origin))
                {
                    routes.push((space, dst));
                }
            }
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
            if m.tree.device != device {
                continue;
            }
            let dst = base(i) + offset;
            if self.within(dst, base(i) + m.first) {
                routes.push((self.3.owner(i).unwrap(), dst));
            }
        }
        routes.sort_unstable_by_key(|&(space, dst)| {
            let state = self.parent_in(space, dst);
            if state.shared == Some(origin) {
                0
            } else {
                1 + state.lineage.len()
            }
        });
        routes
    }

    // Only visible attachments consume fs.mount-max. Detached clones,
    // moves inside a namespace and the internal shmem tree do not.
    // Admit every recipient before publishing the first propagation edge.
    fn plan_charges(
        &self,
        id: usize,
        target: usize,
        routes: &[(u64, usize)],
    ) -> Result<BTreeMap<u64, usize>, u32> {
        let mut additions = BTreeMap::new();
        let source = slot(id).unwrap();
        if self.3.group(source).is_some()
            && !slot(target).is_some_and(|i| self.3.group(i).is_some())
        {
            additions.insert(self.3.current, 1usize);
        }
        for &(peer, _) in routes {
            *additions.entry(peer).or_default() += 1;
        }
        if additions.is_empty() {
            return Ok(additions);
        }
        let limit = crate::files::sysctl::mount_max();
        // Walk just the incoming tree, not every other namespace or
        // detached descriptor in the VM. Edges are ordered by parent slot.
        let mut pending = Vec::from([source]);
        let mut size = 0;
        while let Some(i) = pending.pop() {
            size += 1;
            pending.extend(self.3.children(i));
        }
        for (&peer, extra) in &mut additions {
            *extra = extra.checked_mul(size).ok_or(28u32)?;
            let implicit = if self.3.edges.contains_key(&(peer, TOP)) {
                0
            } else {
                1 + usize::from(self.3.builtin_proc) + usize::from(self.1.is_some())
            };
            if self.3.views[&peer].attached + implicit + *extra > limit {
                return Err(28);
            }
        }
        Ok(additions)
    }
    fn charge(&mut self, changes: BTreeMap<u64, usize>) {
        for (space, extra) in changes {
            self.3.views.get_mut(&space).unwrap().attached += extra;
        }
    }

    pub(super) fn publish_tree(
        &mut self,
        id: usize,
        target: usize,
        guard: Option<Rc<()>>,
    ) -> Result<(), u32> {
        let Some(group) = self.parent_state(target).shared else {
            let charges = self.plan_charges(id, target, &[])?;
            self.charge(charges);
            self.link_tree(id, target, guard);
            return Ok(());
        };
        let source = slot(id).unwrap();
        let _hold = self.mounted(id).unwrap().pin.clone();
        self.3.collect();
        let mask = self.selected(id, true)?;
        let mut last = self.3.next_group;
        // Index planned child states by the receiving
        // parent group and original slot. There is no separate group registry.
        let mut updates = Vec::new();
        for (i, item) in self.3.slots.iter().enumerate() {
            if !mask[i] {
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
        let charges = self.plan_charges(id, target, &routes)?;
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
                self.target_pin_in(space, dst)?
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
        self.charge(charges);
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
        if id == self.namespace_root() {
            return Err(16);
        }
        let mut removed = self.selected(id, true)?;
        if !lazy && removed.iter().filter(|&&v| v).count() != 1 {
            return Err(16);
        }
        let mut candidates = alloc::vec![false;removed.len()];
        for (i, item) in self.3.slots.iter().enumerate() {
            if !removed[i] {
                continue;
            }
            let at = item.as_ref().unwrap().covered.unwrap();
            for (space, dst) in self.recipients(at) {
                if let Some(&child) = self.3.edges.get(&Mounts::key(space, dst)) {
                    candidates[slot(child).unwrap()] = true;
                }
            }
        }
        // Drop peers bottom up. Independent children keep their parent,
        // except for an overmount at its root which can slide back down.
        loop {
            let mut changed = false;
            for i in 0..removed.len() {
                if !candidates[i] || removed[i] {
                    continue;
                }
                if !self.3.edges.iter().any(|(&(_, key), &child)| {
                    slot(key) == Some(i) && !self.mount_root(key) && !removed[slot(child).unwrap()]
                }) {
                    removed[i] = true;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        let mut restore = Vec::new();
        for (i, item) in self.3.slots.iter().enumerate() {
            let Some(m) = item else {
                continue;
            };
            if removed[i] {
                if !lazy && m.busy() {
                    return Err(16);
                }
                continue;
            }
            let Some(mut at) = m.covered else {
                continue;
            };
            let mut pin = None;
            while let Some(parent) = slot(at).filter(|&j| removed[j]) {
                let old = self.3.slots[parent].as_ref().unwrap();
                pin = old._target.clone();
                at = old.covered.unwrap();
            }
            if Some(at) != m.covered {
                restore.push((self.3.owner(i).unwrap(), base(i) + m.first, at, pin));
            }
        }
        for (i, &drop) in removed.iter().enumerate() {
            if !drop {
                continue;
            }
            if let Some(space) = self.3.owner(i) {
                self.3.views.get_mut(&space).unwrap().attached -= 1;
                self.3.notify_peer(space);
            }
        }
        for (i, item) in self.3.slots.iter_mut().enumerate() {
            if !removed[i] {
                continue;
            }
            let m = item.as_mut().unwrap();
            m.state = State::default();
            m.movable = false;
            if !m.covered.and_then(slot).is_some_and(|j| removed[j]) {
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
