// SPDX-License-Identifier: GPL-3.0-or-later
//! A namespace owns its archive edges, propagation state and change
//! cursor. A mounted subtree has globally distinct slots, so crossing a
//! pinned directory FD follows that mount even after the task switches views.
use super::*;
use crate::files::MountEvents;

#[derive(Default)]
pub(super) struct View {
    pub(super) launch: [State; 3],
    pub(super) launch_pins: [Rc<()>; 3],
    pub(super) attached: usize,
    users: usize,
    pub(super) events: Rc<MountEvents>,
}

impl View {
    pub(super) fn initial() -> Self {
        Self {
            users: 1,
            ..Default::default()
        }
    }
}
impl Mounts {
    pub(super) fn key(space: u64, target: usize) -> (u64, usize) {
        (if slot(target).is_some() { 0 } else { space }, target)
    }

    // Collapse each ancestry chain once. A deep mount stack must not
    // require recursive walks or a fixed-size per-vCPU scratch buffer.
    pub(super) fn roots(&self) -> Vec<usize> {
        let mut roots = alloc::vec![usize::MAX; self.slots.len()];
        let mut chain = Vec::new();
        for (i, m) in self.slots.iter().enumerate() {
            if m.is_none() {
                continue;
            }
            let mut j = i;
            while roots[j] == usize::MAX {
                chain.push(j);
                let Some(parent) = self.slots[j].as_ref().unwrap().covered.and_then(slot) else {
                    roots[j] = j;
                    break;
                };
                j = parent;
            }
            for k in chain.drain(..) {
                roots[k] = roots[j];
            }
        }
        roots
    }
    pub(super) fn owner(&self, mut i: usize) -> Option<u64> {
        loop {
            let m = self.slots.get(i)?.as_ref()?;
            match slot(m.covered?) {
                Some(parent) => i = parent,
                None => return Some(m.space),
            }
        }
    }
    pub(super) fn local(&self, i: usize) -> bool {
        self.owner(i) == Some(self.current)
    }
    pub(super) fn notify_peer(&self, space: u64) {
        if space != self.current {
            self.views[&space].events.wake();
        }
    }

    // Reserve all slots before copying. No queue, allocator or provider
    // handoff occurs between admission and publishing the last copied edge.
    fn duplicate(&mut self, cwd: usize) -> Result<(u64, usize, Option<usize>), u32> {
        self.collect();
        let roots = self.roots();
        let mut copies = alloc::vec![None;self.slots.len()];
        let mut free = self
            .slots
            .iter()
            .enumerate()
            .skip(1)
            .filter_map(|(i, m)| m.is_none().then_some(i))
            .chain(self.slots.len()..);
        let mut count = 0;
        let mut len = self.slots.len();
        for (i, m) in self.slots.iter().enumerate() {
            if m.is_some() && self.owner(roots[i]) == Some(self.current) {
                let j = free.next().unwrap();
                copies[i] = Some(j);
                len = len.max(j + 1);
                count += 1;
            }
        }
        if crate::arena::metadata_room() < 65536 + count * 2048 {
            return Err(12);
        }
        self.slots
            .try_reserve(len - self.slots.len())
            .map_err(|_| 12u32)?;
        self.serial += 1;
        let space = self.serial;
        let view = View {
            launch: self.views[&self.current].launch.clone(),
            attached: count,
            users: 1,
            ..Default::default()
        };
        self.views.insert(space, view);
        let rebase = |id| {
            slot(id)
                .and_then(|i| copies.get(i).copied().flatten())
                .map_or(id, |j| base(j) + index(id))
        };
        for (i, dst) in copies.iter().enumerate() {
            let Some(j) = *dst else { continue };
            let original = self.slots[i].as_ref().unwrap();
            let at = rebase(original.covered.unwrap());
            self.serial += 1;
            let copy = Mount {
                tree: original.tree,
                pts: original.pts,
                ram: original.ram,
                _source: original._source.clone(),
                flags: original.flags,
                serial: self.serial + 16,
                first: original.first,
                covered: Some(at),
                _target: original._target.clone(),
                pin: Rc::new(()),
                context: Rc::new(()),
                writers: Rc::new(()),
                movable: original.movable,
                state: original.state.clone(),
                space,
            };
            if j >= self.slots.len() {
                self.slots.resize_with(j + 1, || None);
            }
            self.edges
                .insert(Self::key(space, at), base(j) + copy.first);
            self.slots[j] = Some(Box::new(copy));
        }
        Ok((
            space,
            rebase(cwd),
            self.boundary.as_ref().map(|b| rebase(b.id)),
        ))
    }
}

impl Root {
    pub(crate) fn mount_events(&self) -> &Rc<MountEvents> {
        &self.3.views[&self.3.current].events
    }
    pub(crate) fn inherit_mounts(
        &mut self,
        private: bool,
        cwd: usize,
    ) -> Result<(u64, usize, Option<usize>), u32> {
        if private {
            if self.volume_changing() {
                return Err(16);
            }
            return self.3.duplicate(cwd);
        }
        let current = self.3.current;
        self.3.views.get_mut(&current).unwrap().users += 1;
        Ok((current, cwd, self.3.boundary.as_ref().map(|b| b.id)))
    }
    pub(crate) fn switch_mounts(&mut self, space: u64) -> u64 {
        core::mem::replace(&mut self.3.current, space)
    }
    pub(crate) fn leave_mounts(&mut self) {
        let mounts = &mut self.3;
        let space = mounts.current;
        let v = mounts.views.get_mut(&space).unwrap();
        v.users -= 1;
        if v.users == 0 {
            mounts.current = mounts
                .views
                .iter()
                .find(|(_, v)| v.users != 0)
                .map_or(space, |(&id, _)| id);
            mounts.collect();
        }
    }
    pub(crate) fn multiple_mount_spaces(&mut self) -> bool {
        self.3.collect();
        self.3.views.len() > 1
    }
    pub(crate) fn mount_source(&self, space: u64) -> Option<Rc<MountEvents>> {
        self.3.views.get(&space).map(|v| v.events.clone())
    }
    pub(crate) fn read_mount_table(
        &mut self,
        info: bool,
        source: &Rc<MountEvents>,
        boundary: Option<&TaskRoot>,
    ) -> Result<Vec<u8>, u32> {
        let space = self
            .3
            .views
            .iter()
            .find(|(_, v)| Rc::ptr_eq(source, &v.events))
            .map(|(&space, _)| space)
            .ok_or(3u32)?;
        let previous = self.switch_mounts(space);
        let result = self.mount_list(
            info,
            boundary.map_or_else(|| self.namespace_root(), |b| self.root_id(b)),
        );
        self.switch_mounts(previous);
        result
    }
}
impl Mounts {
    // An open proc mount table keeps the namespace alive even if no
    // task is left in it. Reclaim on the next tree mutation or exit.
    pub(super) fn collect_views(&mut self) {
        while let Some(space) = self
            .views
            .iter()
            .find(|(_, v)| v.users == 0 && Rc::strong_count(&v.events) == 1)
            .map(|(&id, _)| id)
        {
            self.discard(space);
        }
    }
    fn discard(&mut self, space: u64) {
        let roots = self.roots();
        let owned: Vec<_> = self
            .slots
            .iter()
            .enumerate()
            .filter_map(|(i, m)| (m.is_some() && self.owner(roots[i]) == Some(space)).then_some(i))
            .collect();
        // Disposal is local, never a propagated umount. Preserve internal
        // edges under a pinned detached root until the last path is gone.
        for i in owned {
            let m = self.slots[i].as_mut().unwrap();
            m.state = State::default();
            m.movable = false;
            let target = m.covered.unwrap();
            if slot(target).is_none() {
                self.edges.remove(&Mounts::key(space, target));
                m.covered = None;
                m._target = None;
            }
        }
        self.views.remove(&space);
        self.normalize_groups();
    }
}
