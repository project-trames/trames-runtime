// SPDX-License-Identifier: GPL-3.0-or-later
//! Descriptor ownership is independent of the address space. Each live
//! task names one table. During a switch only the selected index changes.
use super::{process, Files, Slot, Table};
use crate::schedule::slot;
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::ops::{Deref, DerefMut};

const NONE: usize = usize::MAX;
const UNSHARE: u32 = 2;
const CLOEXEC: u32 = 4;

pub(super) struct Tables {
    active: usize,
    owner: Vec<usize>,
    members: Vec<usize>,
    entries: Vec<Option<Box<Table<Slot>>>>,
}
impl Tables {
    pub(super) fn new(table: Table<Slot>) -> Self {
        let mut this = Self {
            active: 0,
            owner: alloc::vec![NONE],
            members: alloc::vec![0],
            entries: alloc::vec![None],
        };
        this.entries[0] = Some(Box::new(table));
        this.join(0, 0);
        this
    }
    pub(super) fn prepare(&mut self, index: usize) -> Result<(), u32> {
        if index >= self.owner.len() {
            let n = index + 1 - self.owner.len();
            self.owner.try_reserve(n).map_err(|_| 12u32)?;
            self.members.try_reserve(n).map_err(|_| 12u32)?;
            self.entries.try_reserve(n).map_err(|_| 12u32)?;
            self.owner.resize(index + 1, NONE);
            self.members.resize(index + 1, 0);
            self.entries.resize_with(index + 1, || None);
        }
        Ok(())
    }
    fn join(&mut self, task: usize, id: usize) {
        assert_eq!(self.owner[task], NONE);
        self.owner[task] = id;
        self.members[id] += 1;
    }
    pub(super) fn check_copy(&self) -> Result<(), u32> {
        // Per-slot close flags, B-tree nodes and free ranges. Descriptions
        // themselves stay shared, even for private descriptor tables.
        if self.len() * 128 + 8192 > crate::arena::metadata_room() {
            return Err(12);
        }
        Ok(())
    }
    pub(super) fn shared(&self, task: usize) -> bool {
        assert_eq!(self.owner[task], self.active);
        self.members[self.active] > 1
    }
    pub(super) fn detach(&mut self, task: usize) {
        let id = self.copy();
        self.leave(task);
        self.join(task, id);
        self.active = id;
    }
    fn copy(&mut self) -> usize {
        // Fork has a free task slot. Unsharing is needed only if two
        // slots name one table. Both guarantee a free table index.
        let id = self.entries.iter().position(Option::is_none).unwrap();
        self.entries[id] = Some(Box::new(self.fork_incremental()));
        id
    }
    pub(super) fn inherit(&mut self, task: usize, shared: bool) {
        let id = if shared { self.active } else { self.copy() };
        self.join(task, id);
    }
    pub(super) fn select(&mut self, task: usize) {
        self.active = self.owner[task];
    }
    pub(super) fn leave(&mut self, task: usize) {
        let id = core::mem::replace(&mut self.owner[task], NONE);
        self.members[id] -= 1;
        if self.members[id] == 0 {
            self.entries[id] = None;
        }
    }
    pub(super) fn member(&self, task: usize) -> &Table<Slot> {
        self.entries[self.owner[task]].as_deref().unwrap()
    }
    pub(super) fn issuing(&mut self, task: usize) -> &mut Table<Slot> {
        // An open reservation belongs to the parked issuer even when a
        // peer sharing its address space has since detached its files.
        self.entries[self.owner[task]].as_deref_mut().unwrap()
    }
    pub(super) fn owner_id(&self) -> u32 {
        self.active as u32
    }
}

impl Files {
    pub(super) fn install_slot(&mut self, slot: Slot) -> Result<u64, u32> {
        let fd = self.table.available(0, process::nofile()).ok_or(24u32)?;
        self.table.insert(fd, slot);
        Ok(fd.into())
    }
    pub(super) fn close(&mut self, fd: u32) -> Result<u64, u32> {
        let old = self.table.remove(&fd).ok_or(9u32)?;
        self.closed(old);
        Ok(0)
    }

    // The boot CPU owns the table exclusively. No membership lock needs
    // deferred teardown. Advance past survivors once, without allocating
    // temporary fd and slot arrays while trying to recover memory.
    fn close_matching(&mut self, mut first: u32, last: u32, exec: bool) {
        while first <= last {
            let Some((&fd, _)) = self
                .table
                .range(first..=last)
                .find(|(_, slot)| !exec || slot.flag.get())
            else {
                break;
            };
            self.close(fd).unwrap();
            if fd == last {
                break;
            }
            first = fd + 1;
        }
    }
    pub(super) fn close_exec(&mut self) {
        self.forget_rings(slot());
        self.close_matching(0, u32::MAX, true);
    }
    pub(super) fn close_range(&mut self, first: u32, last: u32, flags: u32) -> Result<u64, u32> {
        if first > last || flags & !(UNSHARE | CLOEXEC) != 0 {
            return Err(22);
        }
        let task = slot();
        if flags & UNSHARE != 0 && self.table.shared(task) {
            // The child table copies descriptor flags, shares descriptions
            // and excludes unpublished reservations. No wait in between.
            self.table.check_copy()?;
            self.table.detach(task);
        }
        if flags & CLOEXEC != 0 {
            self.table.mark_exec(first, last)?;
        } else {
            self.close_matching(first, last, false);
        }
        Ok(0)
    }
}
impl Deref for Tables {
    type Target = Table<Slot>;
    fn deref(&self) -> &Self::Target {
        self.entries[self.active].as_deref().unwrap()
    }
}
impl DerefMut for Tables {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.entries[self.active].as_deref_mut().unwrap()
    }
}
pub fn inherit(task: usize, tid: u32, group: usize) {
    let mut owner = super::FILES.0.borrow_mut();
    let files = owner.as_mut().unwrap();
    files
        .root
        .group_birth(group, task, tid, crate::schedule::current().tgid);
    files.fs.share(task);
    files.table.inherit(task, true);
}
pub fn leave(task: usize) {
    let mut owner = super::FILES.0.borrow_mut();
    let files = owner.as_mut().unwrap();
    files.forget_rings(task);
    files.root.group_leave(task);
    let table = files.table.owner[task];
    if files.table.members[table] == 1 {
        files.locks.leave(table as u32);
    }
    files.table.leave(task);
    files.leave_context(task);
}
