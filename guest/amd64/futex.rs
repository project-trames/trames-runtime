// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest-owned futex registrations. A wait belongs to the specific task
//! occupying a slot, and wake selection carries its original ticket.
use super::{schedule, Cpu, Frame, PREEMPT};
use alloc::sync::Arc;
use core::arch::asm;
use core::{cell::RefCell, convert::Infallible, ops::DerefMut};
use trames_kernel::{
    futex::{
        entry::{
            legacy::{Checked, Modify, Update},
            Access, Call, Ready,
        },
        queue::{Key, Platform, Resume, Selection, Table, Ticket, Wait},
    },
    sync::{guest::Local, Lock, ShortLocks},
    user_access::Failure,
};

// Ticket edits are bounded. Bucket edits may allocate, so exclude reentry
// on this single CPU with a checked borrow instead of a spinlock.
pub(super) struct Bucket<T>(RefCell<T>);
impl<T> From<T> for Bucket<T> {
    fn from(value: T) -> Self {
        Self(RefCell::new(value))
    }
}
impl<T> Lock<T> for Bucket<T> {
    fn guard(&self) -> impl DerefMut<Target = T> {
        self.0.borrow_mut()
    }
}
impl Platform for Cpu {
    type Target = schedule::Key;
    type TicketLock<T> = <Local<Cpu> as ShortLocks>::Gate<T>;
    type Mutex<T> = Bucket<T>;
}

#[derive(Default)]
struct Queue {
    table: Arc<Table<Cpu>>,
    tasks: [Option<Task>; schedule::TASKS],
}
struct Task {
    target: Arc<schedule::Key>,
    blocked: Option<(Arc<Wait<Cpu>>, bool)>,
}
struct Single(RefCell<Option<Queue>>);
// SAFETY: one vCPU, interrupts masked in dispatch. Only syscall and scheduler
// entry access this cell. No borrow survives return to assembly.
unsafe impl Sync for Single {}
static STATE: Single = Single(RefCell::new(None));

struct Words;
type Fault = Failure<Infallible>;
impl Checked for Words {
    fn check(&self, address: u64, write: bool) -> Result<(), Fault> {
        if address & 3 == 0 && super::user::span(address, write) >= 4 {
            Ok(())
        } else {
            Err(Failure::Error(14))
        }
    }
}
impl Access for Words {
    type Fault = Infallible;
    fn word(&self, address: u64) -> Result<u32, Fault> {
        self.check(address, false)?;
        // SAFETY: aligned, pinned user word. An ordinary amd64 load
        // is indivisible here and needs no writable alias (including
        // for read-only futex keys). Only this CPU can issue a wake.
        let word: u32;
        unsafe {
            asm!("mov {:e}, [{}]", out(reg) word, in(reg) address, options(nostack, preserves_flags));
        }
        Ok(word)
    }
    fn read(&self, address: u64, out: &mut [u8]) -> Result<(), Fault> {
        super::user::read(address, out)
    }
    fn shared_key(&self, _: u64) -> Result<Option<Key>, Fault> {
        // This single-VM anonymous mapping has no shared file identity.
        Ok(None)
    }
}
impl Modify for Words {
    fn update(&mut self, _: u64, _: Update) -> Result<u32, Fault> {
        Err(Failure::Error(38))
    }
}

pub fn dispatch(args: [u64; 6], frame: &mut Frame) -> schedule::Action {
    use schedule::Action;
    let mut state = STATE.0.borrow_mut();
    let q = state.get_or_insert_with(Queue::default);
    let mut call = Call::<u64>::new(98, args);
    let task = schedule::key();
    let result = match args[1] {
        0 | 128 | 9 | 137 | 265 | 393 => {
            let slot = q.tasks[task.slot].get_or_insert_with(|| Task {
                target: Arc::new(task),
                blocked: None,
            });
            assert!(*slot.target == task && slot.blocked.is_none());
            call.legacy_wait(
                &q.table,
                &Words,
                (1, task.tid),
                Some(Arc::downgrade(&slot.target)),
                super::time::deadline,
            )
        }
        1 | 129 | 10 | 138 => call.legacy_queue(&q.table, &mut Words, 1),
        _ => Err(Failure::Error(38)),
    };
    frame.rax = match result {
        Err(Failure::Error(errno)) => 0u64.wrapping_sub(u64::from(errno)),
        Err(Failure::Page(never)) => match never {},
        Ok(Ready::Wait(wait, at)) => {
            q.tasks[task.slot].as_mut().unwrap().blocked = Some((wait, at.is_some()));
            drop(state);
            if let Some(at) = at {
                super::time::register(at, super::time::Kind::Futex);
            }
            return Action::Park;
        }
        Ok(Ready::Queue(selected)) => {
            drop(state);
            deliver(selected)
        }
    };
    Action::Return
}

fn accept(key: &schedule::Key, ticket: &Arc<Ticket<Cpu>>) -> bool {
    assert!(!PREEMPT.disabled());
    let (wait, timed) = {
        let mut state = STATE.0.borrow_mut();
        let slot = state.as_mut().unwrap().tasks[key.slot].as_mut().unwrap();
        assert!(core::ptr::eq(key, &*slot.target) && ticket.pid == key.tid);
        slot.blocked.take().unwrap()
    };
    assert!(Arc::ptr_eq(&wait.ticket, ticket) && wait.woken());
    if timed {
        super::time::cancel(*key);
    }
    let value = wait.complete(Resume::Wake, |_| unreachable!());
    schedule::wake(*key, Some(value))
}

pub fn timeout(key: schedule::Key) -> u64 {
    let wait = {
        let mut state = STATE.0.borrow_mut();
        let slot = state.as_mut().unwrap().tasks[key.slot].as_mut().unwrap();
        assert!(*slot.target == key);
        let (wait, timed) = slot.blocked.take().unwrap();
        assert!(timed && wait.ticket.pid == key.tid);
        wait
    };
    // All queue guards and borrows are gone before the final Drop unlinks.
    wait.complete(Resume::Deadline, drop)
}

fn deliver(selected: Selection<Cpu>) -> u64 {
    // Every target is local. Consume the common winners in FIFO order
    // without building a cross-executor group and a Vec per sleeping task.
    assert_eq!(selected.moved, 0);
    let count = selected.tickets.len();
    selected.tickets.drain(|ticket| {
        let (ticket, target) = ticket.delivery().unwrap();
        // A selected waiter cannot exit until this dispatch has unwound.
        assert!(accept(&target.unwrap(), &ticket));
    });
    count as u64
}

pub fn retire(key: schedule::Key) {
    let slot = STATE
        .0
        .borrow_mut()
        .as_mut()
        .and_then(|q| q.tasks[key.slot].take());
    if let Some(slot) = slot {
        assert!(*slot.target == key && slot.blocked.is_none());
    }
}

pub fn store_tid(address: u64, tid: u32) -> bool {
    if Words.check(address, true).is_err() {
        return false;
    }
    // SAFETY: this CPU owns revocation of the aligned, writable word.
    unsafe {
        asm!("mov [{}], {:e}", in(reg) address, in(reg) tid, options(nostack, preserves_flags));
    }
    true
}

pub fn clear_tid(address: u64) {
    if !store_tid(address, 0) {
        return;
    }
    let mut state = STATE.0.borrow_mut();
    let Some(q) = state.as_mut() else { return };
    let key = trames_kernel::futex::resolve_key(1, address, false, |_| Ok(None), || 14u32).unwrap();
    let selected = q.table.wake_local(key, 1, u32::MAX);
    drop(state);
    deliver(selected);
}

pub fn idle() -> bool {
    STATE
        .0
        .borrow()
        .as_ref()
        .is_none_or(|q| q.table.is_empty() && q.tasks.iter().all(Option::is_none))
}

pub fn shutdown() {
    let owner = STATE.0.borrow_mut().take();
    drop(owner);
}
