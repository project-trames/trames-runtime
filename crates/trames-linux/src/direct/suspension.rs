// SPDX-License-Identifier: GPL-3.0-or-later
//! One allocation travels with an actual suspended operation. Disarming a
//! wait for migration releases its subscriptions in place. The new source
//! may reuse the same storage if it has to re-arm the accepted operation.
use super::{DirectSyscalls, IoAttempt, IoCall, Parked};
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

/// A synchronous Linux call retains its original operands on the task stack.
/// The queue sees its wake sources and the independently observable parts
/// (signal policy, FUSE interrupt, deadlines and submitted requests). It never
/// needs to borrow this frame. The direct embedding and async interfaces keep
/// using the same accepted operation, without requiring a scheduler.
pub(super) enum Operand {
    Byte(super::RetainedByte),
    Message(super::RetainedMessage),
    Flock(trames_vfs::FlockRequest),
    Record(trames_vfs::RecordWait),
}

impl Parked {
    pub fn retained_byte(&self) -> Option<&super::RetainedByte> {
        match &self.operand {
            Some(Operand::Byte(file)) => Some(file),
            _ => None,
        }
    }
    pub fn take_retained_byte(&mut self) -> super::RetainedByte {
        let Some(Operand::Byte(file)) = self.operand.take() else {
            unreachable!()
        };
        file
    }
    pub fn retained_message(&self) -> Option<&super::RetainedMessage> {
        match &self.operand {
            Some(Operand::Message(message)) => Some(message),
            _ => None,
        }
    }
    pub fn flock_request(&self) -> Option<&trames_vfs::FlockRequest> {
        match &self.operand {
            Some(Operand::Flock(request)) => Some(request),
            _ => None,
        }
    }
    pub(crate) fn record_request(&self) -> Option<&trames_vfs::RecordWait> {
        match &self.operand {
            Some(Operand::Record(request)) => Some(request),
            _ => None,
        }
    }
}
impl PendingIo {
    pub fn suspend_task(&mut self) -> impl FnOnce(Option<&mut Self>) + Send + 'static + use<> {
        // Independent file completion can outlive us. Keep only the original
        // output destination on the stack while its request remains visible.
        let operand = self.operand.take();
        let output = self
            .file
            .as_mut()
            .map(|file| core::mem::replace(&mut file.output, super::FileOutput::None));
        move |next| {
            if let Some(wait) = next {
                wait.operand = operand;
                if let Some(output) = output {
                    wait.file.as_mut().expect("original file wait").output = output;
                }
            } else if let Some(Operand::Byte(file)) = operand {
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
