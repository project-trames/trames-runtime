// SPDX-License-Identifier: GPL-3.0-or-later
//! Single-vCPU signal routing. Resolve live TIDs separately from wait
//! records: a retired child can retain its PID well past slot reuse.
use super::*;
use trames_kernel::signal::{
    send::{queued, PidScope, SendInput},
    Info,
};

// Never enqueue an I/O owner before the submitted write completes.
// For all interruptible waits, remove the original registration first.
pub(super) fn interrupt(key: Key) {
    let slot = key.slot;
    let Some(number) = SLOTS[slot]
        .0
        .borrow()
        .saved
        .as_ref()
        .map(|(_, f, _)| f.x[8] as u32)
    else {
        return;
    };
    let mut owner = smp::lock(&QUEUE);
    let run = owner.as_mut().unwrap();
    if run.queue.state[slot] != (key.tid, State::Sleeping) {
        return;
    }
    if run.file_waiters & (1 << slot) != 0 {
        drop(owner);
        wake_files(1 << slot);
        return;
    }
    let mut remaining = None;
    match number {
        95 | 133 | 260 => {}
        137 => {
            run.alarms[slot] = None;
        }
        101 | 115 => {
            let Some(alarm) = run.alarms[slot].take() else {
                return;
            };
            remaining = Some(alarm.at.saturating_sub(irq::ticks()));
            run.queue.results[slot] = Some((-4i64) as u64);
        }
        98 => {
            // No other CPU can own these buckets in the launch profile.
            drop(owner);
            if !WAITERS.iter().any(|bucket| smp::lock(bucket).cancel(key)) {
                return;
            }
            owner = smp::lock(&QUEUE);
            let run = owner.as_mut().unwrap();
            run.alarms[slot] = None;
            run.queue.results[slot] = Some((-4i64) as u64);
        }
        _ => return,
    }
    let run = owner.as_mut().unwrap();
    run.queue.enqueue(key, State::Sleeping);
    run.kick();
    let due = run.next_alarm(0).map_or(0, |a| a.at);
    drop(owner);
    SLOTS[slot].0.borrow_mut().remaining = remaining;
    irq::task_deadline(due);
    irq::competing();
}

fn publish(f: &mut Family, key: Key, signal: Option<u8>) {
    let pid = task_pid(key.slot);
    let Some(child) = f.children.iter_mut().flatten().find(|c| c.record.id == pid) else {
        return;
    };
    let parent = recipient(child.parent, 17).unwrap();
    let status = signal.map_or(0xffff, |s| (s as i32) << 8 | 0x7f);
    if !child.record.publish(Some(status), false) {
        return;
    }
    let uid = SLOTS[key.slot]
        .0
        .borrow_mut()
        .state
        .as_mut()
        .unwrap()
        .sender()
        .0;
    child.uid = uid;
    let (_, ready) = SLOTS[parent.slot]
        .0
        .borrow_mut()
        .state
        .as_mut()
        .unwrap()
        .notice(
            pid,
            uid,
            signal.unwrap_or(18),
            if signal.is_some() { 5 } else { 6 },
        );
    f.wake_waiters();
    if ready {
        interrupt(parent);
    }
}

pub(in crate::schedule) fn stop(signal: u8) {
    groups::stop();
    publish(&mut FAMILY.0.borrow_mut(), active(), Some(signal));
}

fn deliver(f: &mut Family, key: Key, sig: u32, info: Info) -> Result<(), u32> {
    let pid = task_pid(key.slot);
    let stopped = f
        .children
        .iter()
        .flatten()
        .any(|c| c.record.id == pid && c.record.stopped);
    if stopped && matches!(sig, 9 | 18) {
        if sig == 18 {
            publish(f, key, None);
        }
        groups::resume(SLOTS[key.slot].0.borrow().bank);
    }
    let ready = SLOTS[key.slot]
        .0
        .borrow_mut()
        .state
        .get_or_insert_with(Default::default)
        .enqueue(sig, info)?;
    if ready && (!stopped || matches!(sig, 9 | 18)) {
        interrupt(key);
    }
    Ok(())
}

pub(super) fn parent_died(f: &mut Family, pid: u32, sig: u32, sender: u32) {
    if let Some(key) = recipient(pid, sig) {
        let info = Info {
            sender,
            uid: process::ids()[0],
            ..Default::default()
        };
        let _ = deliver(f, key, sig, info);
    }
}

pub(crate) fn timer_signal(bank: usize, sig: u32) {
    if let Some(key) = recipient(pid(bank), sig) {
        let _ = deliver(
            &mut FAMILY.0.borrow_mut(),
            key,
            sig,
            Info {
                code: 128,
                ..Default::default()
            },
        );
    }
}

pub fn shutdown_init() {
    if let Some(key) = recipient(1, 15) {
        let _ = deliver(
            &mut FAMILY.0.borrow_mut(),
            key,
            15,
            Info {
                code: 128,
                ..Default::default()
            },
        );
    }
}

pub fn terminal_signal(session: u32, group: u32, number: u32) {
    if session == 0 || group == 0 {
        return;
    }
    let mut f = FAMILY.0.borrow_mut();
    let info = Info {
        code: 128,
        ..Default::default()
    };
    if session == 1 && group == 1 {
        deliver(&mut f, recipient(1, number).unwrap(), number, info).unwrap();
    }
    for i in 0..TASKS {
        let Some(c) = &f.children[i] else { continue };
        if c.session == session && c.record.group == group && !c.record.exited {
            if let Some(key) = recipient(c.record.id, number) {
                deliver(&mut f, key, number, info).unwrap();
            }
        }
    }
}

pub fn send(number: u32, args: [u64; 6]) -> Result<u64, u32> {
    let caller = current();
    let (number, a, user) = if matches!(number, 138 | 240) {
        let user = match SendInput::new(number, args).progress(&mut process::User) {
            Ok(Some(data)) => data,
            Ok(None) => return Err(22),
            Err(Failure::Error(e)) => return Err(e),
            Err(Failure::Page(never)) => match never {},
        };
        let (n, a) = queued(number, args, &user, || caller.tid)?;
        (n, a, Some(user))
    } else {
        (number, args, None)
    };
    let offset = usize::from(number == 131);
    let target = a[offset] as i32;
    if number == 131 && a[0] as i32 <= 0 {
        return Err(22);
    }
    let scope = match number {
        129 => Scope::Process,
        130 => Scope::Thread(None),
        131 => Scope::Thread(Some(a[0] as u32)),
        _ => unreachable!(),
    };
    route(scope, target, a[1 + offset] as u32, user)
}

pub fn pid_signal(
    target: &files::pidfd::Target,
    scope: PidScope,
    thread_file: bool,
    sig: u32,
    user: Option<[u8; 48]>,
) -> Result<u64, u32> {
    let id = target.identity.pid;
    if let Some(ref info) = user {
        scope.check(info, sig, current().tid == id)?;
    }
    // A process group can outlive its original leader. Group 1 must
    // never be expressed as kill(-1), which would broadcast instead.
    let (scope, pid) = if scope == PidScope::Group {
        (Scope::Group, id)
    } else if target.identity.reaped() {
        return Err(3);
    } else if scope.thread(thread_file) {
        (Scope::Thread(None), id)
    } else {
        (Scope::Process, target.tgid)
    };
    route(scope, pid as i32, sig, user)
}

#[derive(Clone, Copy)]
enum Scope {
    Thread(Option<u32>),
    Process,
    Group,
}

fn route(scope: Scope, target: i32, sig: u32, user: Option<[u8; 48]>) -> Result<u64, u32> {
    let caller = current();
    let thread = matches!(scope, Scope::Thread(_));
    if sig > 64 || thread && target <= 0 {
        return Err(22);
    }
    let (uid, euid, cap) = with_state(|state| state.sender());
    let info = Info {
        user,
        sender: caller.tgid,
        uid,
        code: if thread { -6 } else { 0 },
        ..Default::default()
    };
    let mut f = FAMILY.0.borrow_mut();
    let (group, session) = f.ids(caller.tgid).unwrap();
    let live = smp::lock(&QUEUE)
        .get_or_insert_with(Run::default)
        .queue
        .state;
    let mut result = Err(3);
    // Zombie records retain numeric identity and credentials, never a
    // live task slot. A successful existence test cannot signal a new owner.
    for child in f.children.iter().flatten().filter(|c| c.record.exited) {
        let id = child.record.id;
        let matched = if matches!(scope, Scope::Group) {
            child.record.group == target as u32
        } else if let Scope::Thread(owner) = scope {
            target as u32 == id && owner.is_none_or(|p| p == id)
        } else {
            match target {
                -1 => id != caller.tgid,
                0 => child.record.group == group,
                n if n < 0 => child.record.group == n.unsigned_abs(),
                n => id == n as u32,
            }
        };
        if matched {
            if cap || sig == 18 && session == child.session || [uid, euid].contains(&child.uid) {
                result = Ok(0);
            } else if result.is_err() {
                result = Err(1);
            }
        }
    }
    // Select one recipient per process even if many workers share it.
    let mut visited = 0u32;
    for (slot, (tid, state)) in live.into_iter().enumerate() {
        if state == State::Empty {
            continue;
        }
        let bank = SLOTS[slot].0.borrow().bank;
        let pid = pid(bank);
        let (pgid, sid) = f.ids(pid).unwrap();
        let key = if let Scope::Thread(owner) = scope {
            if target as u32 != tid || owner.is_some_and(|p| p != pid) {
                continue;
            }
            Key { slot, tid }
        } else {
            if visited & (1 << bank) != 0 {
                continue;
            }
            visited |= 1 << bank;
            let matches = if matches!(scope, Scope::Group) {
                pgid == target as u32
            } else {
                match target {
                    -1 => pid != 1 && pid != caller.tgid,
                    0 => pgid == group,
                    n if n < 0 => pgid == n.unsigned_abs(),
                    n => pid == n as u32,
                }
            };
            if !matches {
                continue;
            }
            let Some(key) = recipient(pid, sig) else {
                continue;
            };
            key
        };
        if !cap
            && !(sig == 18 && session == sid)
            && !SLOTS[key.slot]
                .0
                .borrow_mut()
                .state
                .get_or_insert_with(Default::default)
                .accepts(uid, euid)
        {
            if result.is_err() {
                result = Err(1);
            }
            continue;
        }
        if sig != 0 {
            deliver(&mut f, key, sig, info)?;
        }
        result = Ok(0);
    }
    result
}
