// SPDX-License-Identifier: GPL-3.0-or-later
//! Borrow the current request without cloning its authority or subscribing.
use super::{IoCall, WaitState};
use trames_kernel::signal::{Boundary, DeviceWait};
use trames_linux::{FilePending, PendingIo};

/// Only one accepted request can occupy a task. Suspending or closing an
/// epoch moves the original registration, including a live cross-mm transfer.
#[derive(Default)]
pub(crate) enum Io {
    #[default]
    Idle,
    Armed(PendingIo),
    Retry(trames_linux::DetachedIo),
}
const _: () = assert!(core::mem::size_of::<Io>() <= 2 * core::mem::size_of::<usize>());
impl Io {
    pub fn detached(call: impl Into<trames_linux::DetachedIo>) -> Self {
        Self::Retry(call.into())
    }
    pub fn active(&self) -> bool {
        !matches!(self, Self::Idle)
    }
    pub fn waiting(&self) -> Option<&PendingIo> {
        if let Self::Armed(wait) = self {
            Some(wait)
        } else {
            None
        }
    }
    pub fn retry(&self) -> Option<&IoCall> {
        if let Self::Retry(call) = self {
            Some(call)
        } else {
            None
        }
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    pub fn into_retry(self) -> Option<IoCall> {
        match self {
            Self::Retry(call) => Some(call.into_call()),
            _ => None,
        }
    }
    pub fn take_retry(&mut self) -> Option<IoCall> {
        if !matches!(self, Self::Retry(_)) {
            return None;
        }
        self.interrupt()
    }
    pub fn waiting_mut(&mut self) -> Option<&mut PendingIo> {
        if let Self::Armed(wait) = self {
            Some(wait)
        } else {
            None
        }
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    pub fn take_wait(&mut self) -> Option<PendingIo> {
        match core::mem::take(self) {
            Self::Armed(wait) => Some(wait),
            Self::Idle => None,
            Self::Retry(_) => panic!("expected an armed operation"),
        }
    }
    /// A normal wake consumes the live request in place. Only a change of
    /// executor needs to rebuild subscriptions from a detached call.
    pub fn resume(
        &mut self,
        source: &trames_linux::DirectSyscalls,
        memory: &mut impl trames_memory::CpuMemory,
        pid: u32,
        target: Option<&alloc::sync::Weak<dyn trames_vfs::IoWake>>,
    ) -> (u32, [u64; 6], trames_linux::IoAttempt) {
        match core::mem::take(self) {
            Self::Idle => unreachable!("idle job has no I/O"),
            Self::Armed(wait) => (wait.number, wait.args, source.resume(wait, memory)),
            Self::Retry(saved) => {
                let mut call = saved.into_source(source);
                let (number, args) = (call.number, call.args);
                let result = source
                    .rearm(&mut call, memory, pid, target.expect("new I/O binding"))
                    .expect("admitted I/O retry");
                if matches!(result, trames_linux::IoAttempt::Checkpoint)
                    && call.held.native_tcp.is_some()
                {
                    *self = Self::Retry(source.retain_call(call));
                }
                (number, args, result)
            }
        }
    }
    pub fn close(self) -> Io {
        match self {
            Self::Idle => Io::Idle,
            Self::Armed(wait) if wait.process_transfer() => Io::Armed(wait),
            Self::Armed(wait) => Io::Retry(wait.into()),
            Self::Retry(call) => Io::Retry(call),
        }
    }
    pub fn interrupt(&mut self) -> Option<IoCall> {
        match core::mem::take(self) {
            Self::Idle => None,
            Self::Armed(wait) => Some(wait.into()),
            Self::Retry(call) => Some(call.into_call()),
        }
    }
    pub fn file(&self) -> Option<&FilePending> {
        match self {
            Self::Idle => None,
            Self::Armed(io) => io.file_pending_ref(),
            Self::Retry(call) => call.held.file.as_ref(),
        }
    }

    pub fn copying(&self) -> bool {
        match self {
            Self::Idle => false,
            Self::Armed(io) => io.interruptible_file_wait() == Some(false),
            Self::Retry(call) => call.copying(),
        }
    }

    pub fn io_committed(io: &PendingIo) -> bool {
        Boundary::io_committed(io.number, || io.interruptible_file_wait() == Some(false))
    }

    pub fn committed(&self) -> bool {
        match self {
            Self::Idle => false,
            Self::Armed(io) => Self::io_committed(io),
            Self::Retry(call) => Boundary::io_committed(call.number, || call.copying()),
        }
    }

    pub fn boundary(
        &self,
        waiting: Option<&WaitState>,
        frame: bool,
        cpu: bool,
        hardware: Option<&trames_memory::HardwareWait>,
        gpu: Option<&crate::gpu::Pending>,
    ) -> Boundary {
        let committed = frame
            || cpu
            || waiting.is_some_and(|wait| match wait {
                WaitState::Namespace(_)
                | WaitState::Policy(_)
                | WaitState::Barrier(_)
                | WaitState::Page(..) => true,
                WaitState::Completion(wait) => !wait.release.finished(),
                _ => wait.copy_pending(),
            })
            || self.committed();
        Boundary {
            committed,
            hardware_wait: hardware.is_some_and(|wait| !wait.ready()),
            device: match gpu {
                None => DeviceWait::None,
                Some(pending) if pending.compile.is_some() => DeviceWait::Submitted,
                Some(_) => DeviceWait::BeforeSubmission,
            },
        }
    }
}
