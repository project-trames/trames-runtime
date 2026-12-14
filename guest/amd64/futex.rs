// SPDX-License-Identifier: GPL-3.0-or-later
//! Fixed-memory adapter for the common futex table. There is at most one
//! blocked peer in this two-thread fixture, and no host notification driver.
use super::{schedule, Cpu, Frame, PREEMPT};
use alloc::sync::Arc;
use core::{cell::RefCell, convert::Infallible, ops::DerefMut};
use trames_kernel::{
    futex::{
        entry::{
            legacy::{Checked, Modify, Update},
            Access, Call, Ready,
        },
        queue::{Key, Platform, Resume, Selection, Table, Wait},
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
    type Target = ();
    type TicketLock<T> = <Local<Cpu> as ShortLocks>::Gate<T>;
    type Mutex<T> = Bucket<T>;
}

#[derive(Default)]
struct Queue {
    table: Arc<Table<Cpu>>,
    target: Arc<()>,
    blocked: Option<Arc<Wait<Cpu>>>,
    completed: Option<(u32, u64)>,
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
        // SAFETY: an aligned word within a resident user page. User
        // mode cannot run concurrently or revoke it during this comparison.
        Ok(unsafe { (address as *const u32).read_volatile() })
    }
    fn read(&self, _: u64, _: &mut [u8]) -> Result<(), Fault> {
        Err(Failure::Error(38))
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
    let mut call = Call::<()>::new(98, args);
    let pid = schedule::current().tid;
    let result = match args[1] {
        0 | 128 if args[3] == 0 => call.legacy_wait(
            &q.table,
            &Words,
            (1, pid),
            Some(Arc::downgrade(&q.target)),
            |_| Err(38),
        ),
        1 | 129 => call.legacy_queue(&q.table, &mut Words, 1),
        _ => Err(Failure::Error(38)),
    };
    frame.rax = match result {
        Err(Failure::Error(errno)) => 0u64.wrapping_sub(u64::from(errno)),
        Err(Failure::Page(never)) => match never {},
        Ok(Ready::Wait(wait, _)) => {
            // A waker may immediately park on the next turn before the
            // peer consumes its result. Both records must survive the switch.
            assert!(q.blocked.is_none());
            assert!(q.completed.is_none_or(|(owner, _)| owner != pid));
            q.blocked = Some(wait);
            return Action::Park;
        }
        Ok(Ready::Queue(selected)) => deliver(q, selected),
    };
    Action::Return
}

fn deliver(q: &mut Queue, selected: Selection<Cpu>) -> u64 {
    let (effect, rejected) = selected.dispatch(
        |_, ticket| {
            assert!(!PREEMPT.disabled());
            let wait = q.blocked.take().unwrap();
            assert!(Arc::ptr_eq(&wait.ticket, ticket) && wait.woken());
            let value = wait.complete(Resume::Wake, |_| unreachable!());
            assert!(q.completed.is_none());
            q.completed = Some((ticket.pid, value));
            true
        },
        |_, _| unreachable!(),
    );
    assert!(rejected.is_empty());
    effect.woken
}

pub fn store_tid(address: u64, tid: u32) -> bool {
    if Words.check(address, true).is_err() {
        return false;
    }
    // SAFETY: the aligned word is resident and writable. Neither user
    // execution nor revocation can race this single-CPU store.
    unsafe { (address as *mut u32).write_volatile(tid) }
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
    deliver(q, selected);
}

pub fn peer_blocked() -> bool {
    STATE.0.borrow().as_ref().is_some_and(|q| {
        q.blocked
            .as_ref()
            .is_some_and(|wait| wait.ticket.pid != schedule::current().tid)
    })
}

pub fn resume(tid: u32, frame: &mut Frame) {
    if let Some((owner, result)) = STATE
        .0
        .borrow_mut()
        .as_mut()
        .and_then(|q| q.completed.take())
    {
        assert_eq!(owner, tid);
        frame.rax = result;
    }
}

pub fn idle() -> bool {
    STATE
        .0
        .borrow()
        .as_ref()
        .is_none_or(|q| q.table.is_empty() && q.blocked.is_none() && q.completed.is_none())
}

pub fn shutdown() {
    let owner = STATE.0.borrow_mut().take();
    drop(owner);
}
