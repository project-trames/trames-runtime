// SPDX-License-Identifier: GPL-3.0-or-later
//! A namespace owns its archive edges, propagation state and change
//! cursor. A mounted subtree has globally distinct slots, so crossing a
//! pinned directory FD follows that mount even after the task switches views.
use super::*;
use crate::files::MountEvents;

#[derive(Default)]
pub(super) struct View {
    pub(super) archive: State,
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
    fn duplicate(&mut self, cwd: usize) -> Result<(u64, usize), u32> {
        self.collect();
        let mut sources = 0u64;
        let mut free = (1u64 << SLOTS) - 1;
        for (i, m) in self.slots.iter().enumerate().take(SLOTS) {
            if m.is_some() {
                free &= !(1 << i);
                if self.local(i) {
                    sources |= 1 << i;
                }
            }
        }
        let count = sources.count_ones() as usize;
        if count > free.count_ones() as usize {
            return Err(28);
        }
        if crate::arena::metadata_room() < 65536 + count * 2048 {
            return Err(12);
        }
        let mut copies = [None; SLOTS];
        while sources != 0 {
            let i = sources.trailing_zeros() as usize;
            sources &= sources - 1;
            copies[i] = Some(free.trailing_zeros() as usize);
            free &= free - 1;
        }
        self.serial += 1;
        let space = self.serial;
        let view = View {
            archive: self.views[&self.current].archive.clone(),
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
            self.slots[j] = Some(copy);
        }
        Ok((space, rebase(cwd)))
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
    ) -> Result<(u64, usize), u32> {
        if private {
            if self.volume_changing() {
                return Err(16);
            }
            return self.3.duplicate(cwd);
        }
        let current = self.3.current;
        self.3.views.get_mut(&current).unwrap().users += 1;
        Ok((current, cwd))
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
    ) -> Result<Vec<u8>, u32> {
        let space = self
            .3
            .views
            .iter()
            .find(|(_, v)| Rc::ptr_eq(source, &v.events))
            .map(|(&space, _)| space)
            .ok_or(3u32)?;
        let previous = self.switch_mounts(space);
        let result = self.mount_list(info);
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
        let mut owned = 0u64;
        for i in 0..self.slots.len() {
            if self.owner(i) == Some(space) {
                owned |= 1 << i;
            }
        }
        // Disposal is local, never a propagated umount. Preserve internal
        // edges under a pinned detached root until the last path is gone.
        while owned != 0 {
            let i = owned.trailing_zeros() as usize;
            owned &= owned - 1;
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
