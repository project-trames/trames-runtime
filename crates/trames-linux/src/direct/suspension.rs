// SPDX-License-Identifier: GPL-3.0-or-later
//! One allocation travels with an actual suspended operation. Disarming a
//! wait for migration releases its subscriptions in place. The new source
//! may reuse the same storage if it has to re-arm the accepted operation.
use super::*;
use alloc::boxed::Box;
use core::{
    cell::Cell,
    ops::{Deref, DerefMut},
};

enum State {
    Empty,
    Armed(Parked),
    Detached(IoCall),
}

/// A live subscription set. Independent asynchronous requests can be armed
/// at the same time, even when created through the same task's source.
pub struct PendingIo(Box<State>);

/// The same operation without the old executor's registrations. Cross-mm
/// copies remain armed and never acquire this representation.
pub struct DetachedIo(Box<State>);

impl PendingIo {
    /// Cancelling takes the only live call. No stale task can resume the
    /// operand. Independent submissions still need explicit cancellation.
    pub fn cancel_copies(self) {
        let wait = self.detach();
        if let Some(call) = wait.uring_enter() {
            call.cancel();
        }
        wait.call.held.cancel();
    }
    /// Only synchronous operands are private to this sleeping frame. The
    /// queue can still inspect accepted transfers, deadlines and completions.
    pub fn suspend_task(&mut self) -> impl FnOnce(Option<&mut Self>) + Send + 'static + use<> {
        let request = &mut self.held.request;
        let local = match request {
            IoRequest::Copy(_)
            | IoRequest::Byte(_)
            | IoRequest::Message(_)
            | IoRequest::Flock(_)
            | IoRequest::Record(_) => Some(core::mem::take(request)),
            _ => None,
        };
        let output = self
            .held
            .file_mut()
            .map(|file| core::mem::replace(&mut file.output, super::FileOutput::None));
        move |next| {
            if let Some(wait) = next {
                if let Some(op) = local {
                    wait.held.request = op;
                }
                if let Some(output) = output {
                    wait.held.file_mut().expect("original file wait").output = output;
                }
            } else if let Some(IoRequest::Byte(file)) = local {
                file.cancel_read_copy();
            }
        }
    }
    pub(super) fn detach(self) -> Parked {
        let State::Armed(state) = *self.0 else {
            unreachable!()
        };
        state
    }
    fn take(&mut self) -> Parked {
        let State::Armed(state) = core::mem::replace(&mut *self.0, State::Empty) else {
            unreachable!()
        };
        state
    }
}
impl Deref for PendingIo {
    type Target = Parked;
    fn deref(&self) -> &Parked {
        let State::Armed(state) = &*self.0 else {
            unreachable!()
        };
        state
    }
}
impl DerefMut for PendingIo {
    fn deref_mut(&mut self) -> &mut Parked {
        let State::Armed(state) = &mut *self.0 else {
            unreachable!()
        };
        state
    }
}

impl From<PendingIo> for DetachedIo {
    fn from(mut wait: PendingIo) -> Self {
        let call = IoCall::from(wait.take());
        *wait.0 = State::Detached(call);
        Self(wait.0)
    }
}
impl From<IoCall> for DetachedIo {
    fn from(call: IoCall) -> Self {
        Self(Box::new(State::Detached(call)))
    }
}
impl Deref for DetachedIo {
    type Target = IoCall;
    fn deref(&self) -> &IoCall {
        let State::Detached(call) = &*self.0 else {
            unreachable!()
        };
        call
    }
}
impl DetachedIo {
    pub fn into_call(self) -> IoCall {
        let State::Detached(call) = *self.0 else {
            unreachable!()
        };
        call
    }
    pub fn into_source(mut self, source: &DirectSyscalls) -> IoCall {
        let State::Detached(call) = core::mem::replace(&mut *self.0, State::Empty) else {
            unreachable!()
        };
        source.suspension.0.set(Some(self.0));
        call
    }
}

/// Empty space only. No descriptor, wait, or signal may survive here.
#[derive(Default)]
pub(super) struct WaitSlot(Cell<Option<Box<State>>>);
impl WaitSlot {
    fn store(&self, state: State) -> Box<State> {
        if let Some(mut slot) = self.0.take() {
            *slot = state;
            slot
        } else {
            Box::new(state)
        }
    }
    #[cold]
    pub(super) fn park(&self, state: Parked) -> IoAttempt {
        IoAttempt::Blocked(PendingIo(self.store(State::Armed(state))))
    }
    pub(super) fn resume(&self, mut wait: PendingIo) -> Parked {
        let state = wait.take();
        self.0.set(Some(wait.0));
        state
    }
}
impl DirectSyscalls {
    pub fn retain_call(&self, call: IoCall) -> DetachedIo {
        DetachedIo(self.suspension.store(State::Detached(call)))
    }
}

const _: () = assert!(core::mem::size_of::<IoAttempt>() <= 4 * core::mem::size_of::<u64>());

impl DirectSyscalls {
    /// A failed data loan must not be exposed as EAGAIN, including on an
    /// O_NONBLOCK file. Subscribe to that owner, then recheck availability.
    /// On wake re-arm the accepted operation on its own OFD. Only that retry
    /// can decide whether there is a genuine pipe/socket wait.
    pub(super) fn park_original(
        &self,
        mut call: IoCall,
        wait: &trames_memory::PageWait,
        reason: accepted::Interlock,
        pid: u32,
        target: &Weak<dyn IoWake>,
    ) -> IoAttempt {
        let signal = IoSignal::new(pid, target.clone());
        let subscriptions = wait.subscribe(&signal);
        if wait.ready() {
            signal.notify();
        }
        call.held.interlock = reason;
        self.park(Parked::new(call, signal, subscriptions))
    }
    pub(super) fn park_byte_page(
        &self,
        file: RetainedByte,
        fault: trames_memory::PageFault,
        number: u32,
        args: [u64; 6],
        pid: u32,
        target: &Weak<dyn IoWake>,
    ) -> IoAttempt {
        self.park_original(
            IoCall::new(number, args, None, IoRequest::Byte(file)),
            &fault.wait,
            accepted::Interlock::Copy,
            pid,
            target,
        )
    }
    pub(super) fn park_socket_page(
        &self,
        call: RetainedSocket,
        fault: trames_memory::PageFault,
        pid: u32,
        target: &Weak<dyn IoWake>,
    ) -> IoAttempt {
        self.park_original(
            IoCall::from_socket(call),
            &fault.wait,
            accepted::Interlock::Copy,
            pid,
            target,
        )
    }
    pub(super) fn park_event_page(
        &self,
        call: Arc<crate::RetainedWait>,
        fault: trames_memory::PageFault,
        pid: u32,
        target: &Weak<dyn IoWake>,
    ) -> IoAttempt {
        self.park_original(
            IoCall::from_wait(call),
            &fault.wait,
            accepted::Interlock::Copy,
            pid,
            target,
        )
    }
    pub(super) fn park_event_resource(
        &self,
        call: Arc<crate::RetainedWait>,
        blocked: trames_vfs::EpollBlocked,
        pid: u32,
        target: &Weak<dyn IoWake>,
    ) -> IoAttempt {
        let signal = IoSignal::new(pid, target.clone());
        let subscriptions = vec![blocked.subscribe(&signal)];
        let mut call = IoCall::from_wait(call);
        call.held.interlock = accepted::Interlock::Admission;
        self.park(Parked::new(call, signal, subscriptions))
    }
}
