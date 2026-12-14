// SPDX-License-Identifier: GPL-3.0-or-later
//! A process owns one bank, even when its leader has already left.
//! Task slots can be recycled independently of that bank and zombie PIDs.
use super::*;

#[derive(Clone, Copy)]
struct Group {
    pid: u32,
    members: u32,
    held: u32,
    stopped: bool,
    exit: Option<(u64, bool)>,
}

impl Group {
    const fn new(pid: u32, members: u32) -> Self {
        Self {
            pid,
            members,
            held: 0,
            stopped: false,
            exit: None,
        }
    }
}

struct Local(Cell<Group>);
// SAFETY: only the dynamic single-vCPU profile mutates these cells.
// Static CPUs use the constant initial PID without reading the cells.
unsafe impl Sync for Local {}
const _: () = assert!(TASKS <= u32::BITS as usize);
static GROUPS: [Local; memory::BANKS] = [
    Local(Cell::new(Group::new(1, 1))),
    Local(Cell::new(Group::new(0, 0))),
    Local(Cell::new(Group::new(0, 0))),
    Local(Cell::new(Group::new(0, 0))),
];

fn here() -> &'static Cell<Group> {
    &GROUPS[memory::bank()].0
}

pub(crate) fn pid(bank: usize) -> u32 {
    if bank == 0 {
        1
    } else {
        GROUPS[bank].0.get().pid
    }
}

pub(crate) fn task_pid(slot: usize) -> u32 {
    pid(SLOTS[slot].0.borrow().bank)
}

pub fn members() -> u32 {
    here().get().members
}

pub(super) fn vacant() -> Result<usize, u32> {
    (1..memory::BANKS)
        .find(|&id| GROUPS[id].0.get().members == 0)
        .ok_or(11)
}

pub(super) fn begin(bank: usize, task: Key) {
    GROUPS[bank].0.set(Group::new(task.tid, 1 << task.slot));
}

pub(in crate::schedule) fn join(task: Key) {
    let mut g = here().get();
    g.members |= 1 << task.slot;
    here().set(g);
}

fn keys(mut mask: u32) -> impl Iterator<Item = Key> {
    let live = smp::lock(&QUEUE).as_ref().map(|r| r.queue.state);
    core::iter::from_fn(move || {
        if mask == 0 {
            return None;
        }
        let slot = mask.trailing_zeros() as usize;
        mask &= mask - 1;
        Some(Key {
            slot,
            tid: live.as_ref().map_or(1, |state| state[slot].0),
        })
    })
}

pub(super) fn recipient(pid: u32, sig: u32) -> Option<Key> {
    let group = GROUPS.iter().map(|g| g.0.get()).find(|g| g.pid == pid)?;
    // Prefer an unmasked member, retaining one pending signal if all
    // block it. A slot formerly owned by the leader may now be unrelated.
    keys(group.members).min_by_key(|key| {
        let blocked = sig != 0
            && SLOTS[key.slot]
                .0
                .borrow()
                .state
                .as_ref()
                .is_some_and(|s| s.blocked(sig));
        (blocked, key.tid != pid)
    })
}

pub(in crate::schedule) fn exit_status() -> Option<(u64, bool)> {
    here().get().exit
}

pub fn terminate(status: u64, failure: bool) {
    let mut g = here().get();
    if g.exit.is_some() {
        return;
    }
    g.exit = Some((status, failure));
    g.stopped = false;
    let held = core::mem::take(&mut g.held);
    here().set(g);
    // Let each owner unwind its own continuation, including storage
    // submissions which cannot be cancelled until their completion IRQ.
    for key in keys(g.members & !(1 << active().slot)) {
        if held & (1 << key.slot) != 0 {
            wake_parent(key);
        } else {
            send::interrupt(key);
        }
    }
}

pub(in crate::schedule) fn hold() -> bool {
    let mut g = here().get();
    if !g.stopped {
        return false;
    }
    g.held |= 1 << active().slot;
    here().set(g);
    true
}

pub(super) fn stop() {
    let mut g = here().get();
    g.stopped = true;
    here().set(g);
}

pub(super) fn resume(bank: usize) {
    let cell = &GROUPS[bank].0;
    let mut g = cell.get();
    if !g.stopped {
        return;
    }
    g.stopped = false;
    let held = core::mem::take(&mut g.held);
    cell.set(g);
    for key in keys(held) {
        wake_parent(key);
    }
    irq::competing();
}

pub(in crate::schedule) fn leave(task: Key, status: u64) -> Option<(u64, bool)> {
    let mut g = here().get();
    g.members &= !(1 << task.slot);
    here().set(g);
    if let Some(next) = keys(g.members).next() {
        for child in FAMILY.0.borrow().children.iter().flatten() {
            if child.parent == g.pid {
                child.record.transfer_owner(task.tid, next.tid);
            }
        }
        None
    } else {
        // With individual SYS_exit calls, the last live thread supplies
        // the wait status. A group exit or fatal signal takes precedence.
        Some(g.exit.unwrap_or((status, false)))
    }
}
