// SPDX-License-Identifier: GPL-3.0-or-later
//! One stack per Linux task, independent of its current dispatch or CPU.
//! The run queue transfers execution rights. The slot only moves pointers:
//! mapping, cancellation, user execution and destruction are all outside it.
use super::{Park, Parked, Resume, Run, Stack};
use crate::state::Slot;
use core::{any::Any, mem::MaybeUninit, ptr};

#[derive(Default)]
enum State {
    #[default]
    New,
    Ready(Stack),
    Sleeping(Parked<(), ()>),
    Running,
    Retired,
}

#[derive(Default)]
pub struct TaskStack {
    state: Slot<State>,
}

impl TaskStack {
    /// Called before publishing a new task. A fork gets a fresh empty stack.
    /// exec and migration retain the same task even when its PID changes.
    pub fn prepare(&self) -> Option<()> {
        let stack = Stack::allocate()?;
        self.state.with(|state| {
            assert!(matches!(state, State::New));
            *state = State::Ready(stack);
        });
        Some(())
    }

    fn take(&self, sleeping_only: bool) -> Option<Turn<'_>> {
        self.state.with(|state| {
            // A concurrent exit can consume a sleeper. The decision and
            // the transfer of its sole resume right are one operation.
            if sleeping_only && !matches!(state, State::Sleeping(_)) {
                return None;
            }
            assert!(
                matches!(state, State::Ready(_) | State::Sleeping(_)),
                "task stack is not admitted or already running"
            );
            Some(Turn {
                owner: self,
                next: core::mem::replace(state, State::Running),
            })
        })
    }

    /// Checkpoint work borrows the same stack without consuming a suspended
    /// syscall. Exec of another group member can still cancel that syscall.
    pub fn run<R>(&self, body: impl FnOnce() -> R) -> R {
        let mut turn = self.take(false).unwrap();
        match &mut turn.next {
            State::Ready(stack) => stack.call(body),
            State::Sleeping(wait) => wait.stack.as_mut().unwrap().call(body),
            _ => unreachable!(),
        }
    }

    /// Borrow this CPU for exactly one turn. A real wait retains only owned
    /// Send data on the task stack. The next dispatch supplies fresh access to
    /// the current task record. Termination supplies no record to resume into.
    pub fn dispatch<T: Any, R, S, F>(&self, task: &mut T, body: F) -> R
    where
        F: FnOnce(&mut T) -> (R, Option<S>),
        S: FnOnce(Option<&mut T>) + Send + 'static,
    {
        self.take(false).unwrap().dispatch(task, body)
    }

    /// Retained proc/trace handles must not pin a dead task's kernel memory.
    /// The outgoing CPU owns a running stack until it has switched off it.
    pub fn retire(&self) {
        drop(self.state.replace(State::Retired));
    }

    /// A dispatch can be dismantled without ending the task, e.g. when an
    /// embedding pauses its session. Finish only the scheduler registration.
    /// The original wait (including its accepted inputs) survives in the task.
    pub fn withdraw<T: Any>(&self, task: &mut T) {
        if let Some(turn) = self.take(true) {
            turn.dispatch(task, |_| ((), None::<fn(Option<&mut T>)>));
        }
    }
}

struct Turn<'a> {
    owner: &'a TaskStack,
    next: State,
}

impl Turn<'_> {
    fn dispatch<T: Any, R, S, F>(mut self, task: &mut T, body: F) -> R
    where
        F: FnOnce(&mut T) -> (R, Option<S>),
        S: FnOnce(Option<&mut T>) + Send + 'static,
    {
        // Only a successful switch can return a runnable or parked stack.
        let state = core::mem::replace(&mut self.next, State::Retired);
        let mut packet = Packet::<F, R> {
            body: Some(body),
            result: MaybeUninit::uninit(),
        };
        let request = Request {
            task,
            enter: enter::<T, R, S, F>,
            packet: ptr::from_mut(&mut packet).cast(),
        };
        let run = match state {
            State::Sleeping(parked) => {
                parked
                    .stack
                    .as_ref()
                    .unwrap()
                    .machine()
                    .turn
                    .set(Some(request));
                parked.resume()
            }
            State::Ready(stack) => {
                stack.machine().turn.set(Some(request));
                stack.start(task_main)
            }
            _ => unreachable!(),
        };
        self.next = match run {
            Run::Done(stack, ()) => State::Ready(stack),
            Run::Waiting(parked, ()) => State::Sleeping(parked),
        };
        // SAFETY: both returns from task_main consume this packet and write
        // the result before leaving. Panics unwind without reading the slot.
        unsafe { packet.result.assume_init() }
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.owner.state.with(|state| {
            if matches!(state, State::Running) {
                *state = core::mem::take(&mut self.next);
            }
        });
    }
}

struct Packet<F, R> {
    body: Option<F>,
    result: MaybeUninit<R>,
}

#[derive(Clone, Copy)]
pub(super) struct Request {
    enter: unsafe fn(Request, &mut Park<'_, (), ()>) -> bool,
    packet: *mut (),
    task: *mut dyn Any,
}

fn task_main(cx: &mut Park<'_, (), ()>) {
    loop {
        let request = cx.machine.turn.take().unwrap();
        // SAFETY: every initial entry or normal resumption supplies a fresh
        // packet paired with its own monomorphization. No recursion on wake.
        if !unsafe { (request.enter)(request, cx) } {
            return;
        }
    }
}

unsafe fn enter<T: Any, R, S, F>(request: Request, cx: &mut Park<'_, (), ()>) -> bool
where
    F: FnOnce(&mut T) -> (R, Option<S>),
    S: FnOnce(Option<&mut T>) + Send + 'static,
{
    let sleep = {
        // SAFETY: confined to this CPU's active dispatch. R, including any
        // borrow, is already back on its caller's stack before suspension.
        let packet = unsafe { &mut *request.packet.cast::<Packet<F, R>>() };
        let task = unsafe { &mut *request.task.cast::<T>() };
        let (result, sleep) = packet.body.take().unwrap()(task);
        packet.result.write(result);
        sleep
    };
    let Some(finish) = sleep else { return false };
    schedule(cx, finish)
}

#[inline(never)]
fn schedule<T: Any>(
    cx: &mut Park<'_, (), ()>,
    finish: impl FnOnce(Option<&mut T>) + Send + 'static,
) -> bool {
    // SAFETY: only an owned Send continuation and the task-local stack live
    // here. In particular no address in a previous Packet is used on wake.
    if unsafe { cx.suspend(()) } == Resume::Cancel {
        finish(None);
        return false;
    }
    let next = cx.machine.turn.get().unwrap();
    // SAFETY: a fresh dispatch owns this live record until the next suspension.
    // The old completion receives a scoped reborrow, then the next body starts.
    let current = unsafe { &mut *next.task };
    finish(Some(
        current
            .downcast_mut::<T>()
            .expect("changed kernel task type"),
    ));
    true
}
