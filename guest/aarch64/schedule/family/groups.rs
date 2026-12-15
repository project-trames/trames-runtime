// SPDX-License-Identifier: GPL-3.0-or-later
//! A process owns one bank, even when its leader has already left.
//! Task slots can be recycled independently of that bank and zombie PIDs.
use super::*;

struct Group {
    pid: u32,
    members: TaskSet,
    held: TaskSet,
    stopped: bool,
    exit: Option<(u64, bool)>,
}

impl Group {
    const fn new(pid: u32, members: u64) -> Self {
        Self {
            pid,
            members: TaskSet::new(members),
            held: TaskSet::new(0),
            stopped: false,
            exit: None,
        }
    }
}

struct Local(RefCell<Group>);
// SAFETY: only the dynamic single-vCPU profile mutates these cells.
// Static CPUs use the constant initial PID without reading the cells.
unsafe impl Sync for Local {}
static GROUPS: [Local; memory::BANKS] = {
    let mut groups = [const { Local(RefCell::new(Group::new(0, 0))) }; memory::BANKS];
    core::mem::forget(core::mem::replace(
        &mut groups[0],
        Local(RefCell::new(Group::new(1, 1))),
    ));
    groups
};

fn here() -> &'static RefCell<Group> {
    &GROUPS[memory::bank()].0
}

pub(crate) fn pid(bank: usize) -> u32 {
    if bank == 0 {
        1
    } else {
        GROUPS[bank].0.borrow().pid
    }
}

pub(crate) fn task_pid(slot: usize) -> u32 {
    pid(owned(slot).0.borrow().bank)
}

pub(super) fn inspect(pid: u32) -> Option<(TaskSet, bool)> {
    GROUPS
        .iter()
        .map(|g| g.0.borrow())
        .find(|g| g.pid == pid && !g.members.is_empty())
        .map(|g| (g.members.clone(), g.stopped))
}
pub(super) fn release() {
    for group in &GROUPS {
        *group.0.borrow_mut() = Group::new(0, 0);
    }
}
pub fn member(slot: usize) -> bool {
    here().borrow().members.contains(slot)
}
pub(super) fn isolated() -> bool {
    here().borrow().members.len() == 1
}
pub(super) fn vacant() -> Result<usize, u32> {
    (1..memory::BANKS)
        .find(|&id| GROUPS[id].0.borrow().members.is_empty())
        .ok_or(11)
}
pub(super) fn begin(bank: usize, task: Key) {
    let mut group = Group::new(task.tid, 0);
    group.members.insert(task.slot);
    *GROUPS[bank].0.borrow_mut() = group;
}
pub(in crate::schedule) fn join(task: Key) {
    here().borrow_mut().members.insert(task.slot);
}
fn keys(mask: &TaskSet) -> impl Iterator<Item = Key> + '_ {
    mask.iter().map(|slot| {
        let tid = smp::lock(&QUEUE)
            .as_ref()
            .map_or(1, |r| r.queue.state[slot].0);
        Key { slot, tid }
    })
}

// EL1 owns the dynamic profile until the next scheduling point. keys()
// releases the queue lock before invoking any per-task visitors.
pub fn visit_siblings(mut visit: impl FnMut(u32, &mut process::State)) {
    for key in keys(&here().borrow().members).filter(|k| k.slot != active().slot) {
        let handle = owned(key.slot);
        let mut slot = handle.0.borrow_mut();
        visit(key.tid, slot.state.as_mut().unwrap());
    }
}

pub(super) fn recipient(pid: u32, sig: u32) -> Option<Key> {
    let group = GROUPS.iter().map(|g| g.0.borrow()).find(|g| g.pid == pid)?;
    // Prefer an unmasked member, retaining one pending signal if all
    // block it. A slot formerly owned by the leader may now be unrelated.
    let result = keys(&group.members).min_by_key(|key| {
        let blocked = sig != 0
            && owned(key.slot)
                .0
                .borrow()
                .state
                .as_ref()
                .is_some_and(|s| s.blocked(sig) && !s.waiting_for(sig));
        (blocked, key.tid != pid)
    });
    result
}

pub(in crate::schedule) fn exit_status() -> Option<(u64, bool)> {
    here().borrow().exit
}

pub fn terminate(status: u64, failure: bool) {
    let mut g = here().borrow_mut();
    if g.exit.is_some() {
        return;
    }
    g.exit = Some((status, failure));
    g.stopped = false;
    let held = core::mem::take(&mut g.held);
    drop(g);
    // Let each owner unwind its own continuation, including storage
    // submissions which cannot be cancelled until their completion IRQ.
    for key in keys(&here().borrow().members).filter(|k| k.slot != active().slot) {
        if held.contains(key.slot) {
            wake_parent(key);
        } else {
            send::interrupt(key);
        }
    }
}

pub(in crate::schedule) fn hold() -> bool {
    let mut g = here().borrow_mut();
    if !g.stopped {
        return false;
    }
    g.held.insert(active().slot);
    true
}

pub(super) fn stop() {
    let mut g = here().borrow_mut();
    g.stopped = true;
}

pub(super) fn resume(bank: usize) {
    let cell = &GROUPS[bank].0;
    let mut g = cell.borrow_mut();
    if !g.stopped {
        return;
    }
    g.stopped = false;
    let held = core::mem::take(&mut g.held);
    drop(g);
    for key in keys(&held) {
        wake_parent(key);
    }
    irq::competing();
}

pub(in crate::schedule) fn leave(task: Key, status: u64) -> Option<(u64, bool)> {
    let pid_here = here().borrow().pid;
    // The creator thread can leave while siblings remain. Deliver before
    // transferring ownership, while SIGCONT can still notify the old group.
    let mut family = FAMILY.0.borrow_mut();
    for i in 0..family.children.len() {
        let Some(child) = &family.children[i] else {
            continue;
        };
        if child.parent != pid_here
            || child.record.exited
            || child
                .record
                .owner
                .as_ref()
                .is_none_or(|o| o.parent_thread() != task.tid)
        {
            continue;
        }
        let pid = child.record.id;
        let Some((members, _)) = inspect(pid) else {
            continue;
        };
        for member in keys(&members) {
            let sig = owned(member.slot)
                .0
                .borrow()
                .state
                .as_ref()
                .map_or(0, |s| s.parent_signal);
            if sig != 0 {
                send::parent_died(&mut family, pid, sig, pid_here);
            }
        }
    }
    drop(family);
    let mut g = here().borrow_mut();
    g.members.remove(task.slot);
    let next = keys(&g.members).next();
    if let Some(next) = next {
        for child in FAMILY.0.borrow().children.iter().flatten() {
            if child.parent == pid_here {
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
