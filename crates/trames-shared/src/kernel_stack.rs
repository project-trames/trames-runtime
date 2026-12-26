// SPDX-License-Identifier: GPL-3.0-or-later
//! A task has exclusive ownership of its kernel stack. The caller controls
//! scheduling and CPU admission. A parked operation owns its stack and can
//! only return it after resuming to completion, including cancellation.
//!
//! Two entry contracts use the same context. A borrowed CPU turn must return
//! in full. A movable operation consumes owned inputs and can give the caller
//! an owned wait, never a reference into the suspended kernel stack.
use alloc::boxed::Box;
use core::{cell::Cell, ffi::c_void, marker::PhantomData, mem::MaybeUninit, ptr};
mod task;
pub use task::TaskStack;
#[cfg(not(windows))]
mod native;
#[cfg(all(feature = "stack-bounds", not(windows)))]
pub use native::current_bounds;
#[cfg(not(windows))]
use native::Context;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows::Context;

// Both reserve stable virtual space with a guard at each end. Hosted
// debug frames need the existing worker budget. Guest takes supervisor
// translation faults on an independent exception stack.
#[cfg(feature = "hosted")]
const RESERVE: usize = 8 << 20;
#[cfg(not(feature = "hosted"))]
pub const RESERVE: usize = 256 << 10;

type Start = unsafe fn(&Machine, *mut ());
struct Machine {
    context: Context,
    command: Cell<Option<(Start, *mut ())>>,
    turn: Cell<Option<task::Request>>,
    reply: Cell<*mut ()>,
    cancel: Cell<bool>,
}

/// Empty at public entry and exit. The context itself has a stable address.
pub struct Stack(ptr::NonNull<Machine>);
// SAFETY: moving the box changes no stack address. There is no transfer
// while running. A suspended stack is confined to Parked and its extra
// safety contract. No machine is shared or accessed from two CPUs at once.
unsafe impl Send for Stack {}
impl Stack {
    fn machine(&self) -> &Machine {
        // SAFETY: all stack switches keep shared access to the same stable
        // allocation. Moving the owner never retags a live Box or &mut Machine.
        unsafe { self.0.as_ref() }
    }
}
impl Drop for Stack {
    fn drop(&mut self) {
        // SAFETY: the root has returned to the calling stack. No invocation
        // is pending and the empty trampoline cannot access this box again.
        unsafe { drop(Box::from_raw(self.0.as_ptr())) }
    }
}

#[must_use]
pub enum Run<W: Send + 'static, R: Send + 'static> {
    Done(Stack, R),
    Waiting(Parked<W, R>, W),
}

/// Sole resumption right. Losing the registration resumes cancellation on
/// the original stack before its storage can be reclaimed.
pub struct Parked<W: Send + 'static, R: Send + 'static> {
    stack: Option<Stack>,
    signature: PhantomData<(W, R)>,
}
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Resume {
    Wake,
    Cancel,
}
/// This capability cannot be sent to another executor or outlive its call.
pub struct Park<'a, W, R> {
    machine: &'a Machine,
    signature: PhantomData<fn(W) -> R>,
}
enum Response<W, R> {
    Done(R),
    Waiting(W),
    #[cfg(feature = "hosted")]
    Panic(Box<dyn core::any::Any + Send>),
}

impl Stack {
    /// Fails before any user-visible action if backing cannot be supplied.
    pub fn allocate() -> Option<Self> {
        let state = Machine {
            context: Context::allocate()?,
            command: Cell::new(None),
            turn: Cell::new(None),
            reply: Cell::new(ptr::null_mut()),
            cancel: Cell::new(false),
        };
        // The mapping may have consumed the last available frames. A failed
        // control allocation must drop it and let task creation report ENOMEM.
        // SAFETY: Machine is nonempty. Allocate from the global allocator
        // with the exact layout consumed by Box::from_raw in Drop. The new
        // machine has no aliases until fully initialized at its final address.
        let machine = unsafe {
            let raw = alloc::alloc::alloc(core::alloc::Layout::new::<Machine>());
            let address = ptr::NonNull::new(raw.cast::<Machine>())?;
            address.as_ptr().write(state);
            Self(address)
        };
        #[cfg(windows)]
        machine
            .machine()
            .context
            .initialize(machine.0.as_ptr().cast())?;
        Some(machine)
    }

    /// This entry can borrow the caller's registers or memory, but cannot
    /// suspend. A Hosted panic unwinds the complete inner stack first.
    #[inline]
    pub fn call<R>(&mut self, call: impl FnOnce() -> R) -> R {
        // SAFETY: no park capability escapes the wrapper, so call and R
        // need only live until switch returns to this exact caller.
        match unsafe { self.initial::<(), R, _>(|_| call()) } {
            Response::Done(value) => value,
            Response::Waiting(()) => unreachable!(),
            #[cfg(feature = "hosted")]
            Response::Panic(payload) => std::panic::resume_unwind(payload),
        }
    }

    /// The only way to leave this stack before returning is Park::suspend.
    pub fn start<W: Send + 'static, R: Send + 'static>(
        mut self,
        call: impl FnOnce(&mut Park<'_, W, R>) -> R + Send + 'static,
    ) -> Run<W, R> {
        // SAFETY: owned arguments, with transfer audited at each suspend.
        let result = unsafe { self.initial(call) };
        self.finish(result)
    }

    fn finish<W: Send + 'static, R: Send + 'static>(self, out: Response<W, R>) -> Run<W, R> {
        match out {
            Response::Done(value) => Run::Done(self, value),
            Response::Waiting(wait) => Run::Waiting(
                Parked {
                    stack: Some(self),
                    signature: PhantomData,
                },
                wait,
            ),
            #[cfg(feature = "hosted")]
            Response::Panic(payload) => std::panic::resume_unwind(payload),
        }
    }

    unsafe fn initial<W, R, F: FnOnce(&mut Park<'_, W, R>) -> R>(
        &mut self,
        call: F,
    ) -> Response<W, R> {
        let mut input = Some(call);
        self.machine()
            .command
            .set(Some((invoke::<W, R, F>, ptr::from_mut(&mut input).cast())));
        // SAFETY: invoke moves F out of this slot before any suspension.
        unsafe { self.exchange(false) }
    }
    unsafe fn exchange<W, R>(&mut self, cancel: bool) -> Response<W, R> {
        let mut reply = MaybeUninit::<Response<W, R>>::uninit();
        let machine = self.machine();
        machine.cancel.set(cancel);
        machine.reply.set(reply.as_mut_ptr().cast());
        // SAFETY: the receiving frame consumes this new reply slot exactly
        // once before yielding control. The previous caller may no longer exist.
        unsafe {
            machine.context.resume(entry, ptr::from_ref(machine).cast());
            debug_assert!(machine.reply.get().is_null());
            reply.assume_init()
        }
    }
}

impl<W: Send, R: Send> Parked<W, R> {
    pub fn resume(self) -> Run<W, R> {
        self.drive(false)
    }
    pub fn cancel(self) -> (Stack, R) {
        match self.drive(true) {
            Run::Done(stack, value) => (stack, value),
            Run::Waiting(..) => unreachable!("cancelled kernel operation parked again"),
        }
    }
    fn drive(mut self, cancel: bool) -> Run<W, R> {
        let mut stack = self.stack.take().unwrap();
        // SAFETY: the signature and unique machine are private to this ticket.
        let out = unsafe { stack.exchange(cancel) };
        stack.finish(out)
    }
}
impl<W: Send, R: Send> Drop for Parked<W, R> {
    fn drop(&mut self) {
        if let Some(mut stack) = self.stack.take() {
            // SAFETY: identical to explicit cancellation. Destructors run
            // on the original stack, then the caller frees the mapping.
            match unsafe { stack.exchange::<W, R>(true) } {
                Response::Done(_) => {}
                Response::Waiting(_) => unreachable!("repark during cancellation"),
                #[cfg(feature = "hosted")]
                Response::Panic(payload) => {
                    if !std::thread::panicking() {
                        std::panic::resume_unwind(payload);
                    }
                }
            }
        }
    }
}

impl<W: Send + 'static, R: Send + 'static> Park<'_, W, R> {
    /// # Safety
    /// Everything live on this kernel stack at this point must be movable
    /// between executors. No worker borrow, host TLS reference, local guard,
    /// pinned CPU, hardware loan or uncommitted user pointer may survive.
    /// The caller must honor Cancel by returning without another suspension.
    /// Do not call from a destructor during unwinding.
    #[must_use]
    pub unsafe fn suspend(&mut self, wait: W) -> Resume {
        assert!(!self.machine.cancel.get(), "second park after cancellation");
        // SAFETY: the matching dispatcher stays active until leave, after
        // which only a fresh dispatch can continue this frame.
        unsafe {
            deliver(self.machine, Response::<W, R>::Waiting(wait));
            self.machine.context.leave();
            // A scoped checkpoint on this same task must neither consume a
            // pending syscall nor start a second stack. Such calls return
            // completely to their caller before this wait can resume.
            while let Some((run, input)) = self.machine.command.take() {
                run(self.machine, input);
                self.machine.context.leave();
            }
        }
        if self.machine.cancel.get() {
            Resume::Cancel
        } else {
            Resume::Wake
        }
    }
}
unsafe fn deliver<W, R>(machine: &Machine, result: Response<W, R>) {
    let address = machine.reply.replace(ptr::null_mut());
    // SAFETY: a fresh, aligned slot for this exact monomorphization.
    unsafe { address.cast::<Response<W, R>>().write(result) }
}

unsafe fn invoke<W, R, F: FnOnce(&mut Park<'_, W, R>) -> R>(machine: &Machine, input: *mut ()) {
    // SAFETY: initial published a live Option<F> on the current caller.
    let call = unsafe { (*input.cast::<Option<F>>()).take().unwrap() };
    let run = || {
        call(&mut Park {
            machine,
            signature: PhantomData,
        })
    };
    #[cfg(feature = "hosted")]
    let out = match std::panic::catch_unwind(core::panic::AssertUnwindSafe(run)) {
        Ok(value) => Response::Done(value),
        Err(error) => Response::Panic(error),
    };
    #[cfg(not(feature = "hosted"))]
    let out = Response::Done(run());
    // SAFETY: consume only the caller frame active at return.
    unsafe { deliver::<W, R>(machine, out) };
}

unsafe extern "C" fn entry(address: *const c_void) -> ! {
    // SAFETY: the boxed machine outlives the trampoline. Its only outstanding
    // references are shared and all per-switch fields have interior mutability.
    let machine = unsafe { &*address.cast::<Machine>() };
    loop {
        let (run, input) = machine.command.take().unwrap();
        unsafe {
            run(machine, input);
            machine.context.leave();
        }
    }
}

#[cfg(all(test, feature = "hosted"))]
mod tests;
