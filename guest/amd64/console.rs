// SPDX-License-Identifier: GPL-3.0-or-later
//! A bounded boot console. The VM owner reads it after the final OUT.
//! All descriptor operations, access checks and writes run on the guest CPU.
use super::{
    schedule::{current, Action},
    Cpu, Frame, PREEMPT,
};
use alloc::{rc::Rc, sync::Arc};
use core::{
    cell::{Cell, RefCell},
    ptr,
};
use trames_kernel::files::{CloseOnExec, FileSlot, Table};
use trames_kernel::sync::{
    guest::Local,
    mutex::{Mutex, Park, Waiting, Wake},
};

struct Slot {
    flag: CloseOnExec,
    writable: bool,
}
impl FileSlot for Slot {
    fn flag(&self) -> &CloseOnExec {
        &self.flag
    }
    fn copy_with(&self, flag: CloseOnExec) -> Self {
        Self {
            flag,
            writable: self.writable,
        }
    }
}
// A new target per acquisition prevents late wakes from being delivered
// to a different operation on a reused thread. Only this CPU can wake it.
struct Signal(Rc<Cell<bool>>);
impl Wake for Signal {
    fn wake(&self) {
        assert!(!PREEMPT.disabled() && !self.0.replace(true));
    }
}

struct Pending {
    tid: u32,
    number: u32,
    ticket: Waiting<Local<Cpu>, Signal>,
    signal: Rc<Cell<bool>>,
    park: Option<Park>,
}
impl Pending {
    fn ready(&self) -> bool {
        self.park == Some(Park::Ready) || self.signal.get()
    }
}

struct Files {
    gate: Arc<Mutex<Local<Cpu>, Signal>>,
    table: Table<Slot>,
    // At most two threads. Both can have a pending operation when one
    // has a reservation and the other queues before the first runs.
    pending: [Option<Pending>; 2],
    early: usize,
    slept: usize,
}
impl Default for Files {
    fn default() -> Self {
        let mut table = Table::default();
        for fd in 0..3 {
            table.insert(
                fd,
                Slot {
                    flag: false.into(),
                    writable: fd != 0,
                },
            );
        }
        Self {
            gate: Arc::default(),
            table,
            pending: [None, None],
            early: 0,
            slept: 0,
        }
    }
}
struct Single(RefCell<Option<Files>>);
// SAFETY: one vCPU, no reentry into this cell during dispatch or switching.
// No borrow or lock guard survives a return to assembly.
unsafe impl Sync for Single {}
static FILES: Single = Single(RefCell::new(None));

type ResultCode = Result<u64, u32>;
fn apply(files: &mut Table<Slot>, number: u32, fd: u32) -> ResultCode {
    assert!(!PREEMPT.disabled());
    match number {
        3 => files.remove(&fd).map(|_| 0).ok_or(9),
        32 => files.duplicate(fd, 0, 64, false).map(u64::from),
        1 if files.get(&fd).is_some_and(|slot| slot.writable) => Ok(0),
        1 => Err(9),
        _ => Err(38),
    }
}

// The only writable object is the fixed console. After admission it stays
// alive independently of the descriptor. Copy user data outside the mutex.
fn complete(frame: &mut Frame, number: u32, result: ResultCode) {
    let result = if number == 1 && result.is_ok() {
        write(frame.rsi, frame.rdx as usize)
    } else {
        result
    };
    frame.rax = result.unwrap_or_else(|n| 0u64.wrapping_sub(u64::from(n)));
}

pub fn run(number: u32, frame: &mut Frame, inject: bool) -> Action {
    let mut owner = FILES.0.borrow_mut();
    let files = owner.get_or_insert_with(Files::default);
    let mut signal: Option<Rc<Cell<bool>>> = None;
    let gate = &files.gate;
    let mut enter = || {
        gate.enter(
            || Signal(signal.insert(Rc::default()).clone()),
            || apply(&mut files.table, number, frame.rdi as u32),
        )
    };
    let result = if inject {
        // Probe only. Force release between registration and commit_park.
        gate.enter(|| unreachable!(), enter).ok().unwrap()
    } else {
        enter()
    };
    match result {
        Ok(value) => {
            drop(owner);
            complete(frame, number, value);
            Action::Return
        }
        Err(ticket) => {
            let slot = files.pending.iter_mut().find(|p| p.is_none()).unwrap();
            *slot = Some(Pending {
                tid: current().tid,
                number,
                ticket,
                signal: signal.unwrap(),
                park: None,
            });
            Action::Park
        }
    }
}

// Called only after unwinding dispatch. Return true when the original task
// stays runnable. A futex waiter has no descriptor ticket.
pub fn commit(tid: u32) -> bool {
    let mut owner = FILES.0.borrow_mut();
    let Some(files) = owner.as_mut() else {
        return false;
    };
    let Some(p) = files.pending.iter_mut().flatten().find(|p| p.tid == tid) else {
        return false;
    };
    assert!(p.park.is_none());
    let park = p.ticket.commit_park();
    p.park = Some(park);
    match park {
        Park::Ready => {
            files.early += 1;
            true
        }
        Park::Sleep => {
            files.slept += 1;
            false
        }
    }
}

pub fn peer_blocked() -> bool {
    FILES.0.borrow().as_ref().is_some_and(|f| {
        f.pending
            .iter()
            .flatten()
            .any(|p| p.tid != current().tid && !p.ready())
    })
}

pub fn resume(tid: u32, frame: &mut Frame) {
    let mut owner = FILES.0.borrow_mut();
    let Some(files) = owner.as_mut() else { return };
    let Some(slot) = files
        .pending
        .iter_mut()
        .find(|p| p.as_ref().is_some_and(|p| p.tid == tid))
    else {
        return;
    };
    let p = slot.take().unwrap();
    assert!(p.ready() && (p.park == Some(Park::Sleep)) == p.signal.get());
    let result = p
        .ticket
        .resume(|| apply(&mut files.table, p.number, frame.rdi as u32))
        .ok()
        .unwrap();
    drop(owner);
    complete(frame, p.number, result);
}

pub fn probe_complete() -> bool {
    FILES
        .0
        .borrow()
        .as_ref()
        .is_some_and(|f| f.early == 1 && f.slept == 1 && f.pending.iter().all(Option::is_none))
}

fn write(mut address: u64, count: usize) -> Result<u64, u32> {
    if count == 0 {
        return Ok(0);
    }
    const PAGE: usize = 4096;
    const BASE: usize = 0x6000;
    // SAFETY: a supervisor-only, resident page reserved for this channel.
    // The boot CPU is the sole writer and the host reads after it stops.
    let length = BASE as *mut u32;
    let used = unsafe { length.read() } as usize;
    let capacity = (PAGE - 4).saturating_sub(used);
    if capacity == 0 {
        return Err(28);
    }
    let limit = count.min(capacity);
    let mut copied = 0;
    while copied < limit {
        let n = super::user::span(address, false).min(limit - copied);
        if n == 0 {
            break;
        }
        // SAFETY: only validated user pages, no alias with the kernel
        // output page. The current user thread is stopped in this syscall.
        unsafe {
            ptr::copy_nonoverlapping(
                address as *const u8,
                (BASE + 4 + used + copied) as *mut u8,
                n,
            );
        }
        address += n as u64;
        copied += n;
    }
    if copied == 0 {
        return Err(14);
    }
    unsafe { length.write((used + copied) as u32) }
    Ok(copied as u64)
}

pub fn shutdown() {
    let owner = FILES.0.borrow_mut().take();
    drop(owner);
}
