// SPDX-License-Identifier: GPL-3.0-or-later
//! Borrow the current request without cloning its authority or subscribing.
use super::{IoCall, WaitState};
use trames_kernel::signal::{Boundary, DeviceWait};
use trames_linux::{FilePending, PendingIo};

impl IoCall {
    fn copying(&self) -> bool {
        self.file_checkpoint.is_some()
            || self.file.as_ref().is_some_and(|file| !file.interruptible())
            || self
                .binder
                .as_ref()
                .is_some_and(|call| !call.interruptible())
            || self.aio.as_ref().is_some_and(|call| !call.interruptible())
    }
}

pub(crate) struct Retained<'a> {
    io: Option<&'a PendingIo>,
    retry: Option<&'a IoCall>,
}

impl<'a> Retained<'a> {
    pub fn new(io: Option<&'a PendingIo>, retry: Option<&'a IoCall>) -> Self {
        Self { io, retry }
    }

    pub fn file(&self) -> Option<&'a FilePending> {
        self.io
            .and_then(PendingIo::file_pending_ref)
            .or_else(|| self.retry?.file.as_ref())
    }

    pub fn copying(&self) -> bool {
        self.io
            .is_some_and(|io| io.interruptible_file_wait() == Some(false))
            || self.retry.is_some_and(IoCall::copying)
    }

    pub fn io_committed(io: &PendingIo) -> bool {
        Boundary::io_committed(io.number, || io.interruptible_file_wait() == Some(false))
    }

    pub fn committed(&self) -> bool {
        self.io.is_some_and(Self::io_committed)
            || self
                .retry
                .is_some_and(|call| Boundary::io_committed(call.number, || call.copying()))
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
