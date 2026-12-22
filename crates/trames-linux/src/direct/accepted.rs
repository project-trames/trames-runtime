// SPDX-License-Identifier: GPL-3.0-or-later
//! The accepted Linux operation outlives an executor's wake subscriptions.
//! Moving its authority must neither reopen an fd nor restart guest import.
use super::*;

/// Unbound request for delivery or notification rearm. Cross-mm copies keep
/// their live PendingIo, including any outstanding remote transaction.
#[derive(Default)]
pub struct IoCall {
    pub number: u32,
    pub args: [u64; 6],
    pub deadline: Option<Instant>,
    pub flock: Option<trames_vfs::FlockRequest>,
    pub held: IoResources,
}

/// Moves between the task and the active call. Descriptors are pinned by
/// these original objects; the numeric ABI belongs to the current caller.
#[derive(Default)]
pub struct IoResources {
    pub binder: Option<crate::RetainedBinder>,
    pub aio: Option<crate::RetainedAio>,
    pub message: Option<crate::RetainedMessage>,
    pub record: Option<trames_vfs::RecordWait>,
    pub byte: Option<crate::RetainedByte>,
    pub socket: Option<crate::RetainedSocket>,
    pub native_tcp: Option<trames_vfs::DirectTcpFd>,
    pub fifo_open: Option<trames_vfs::FifoOpen>,
    pub poll: Option<Arc<crate::RetainedWait>>,
    pub uring: Option<crate::UringEnter>,
    pub file: Option<crate::FilePending>,
    pub file_checkpoint: Option<crate::FileCheckpoint>,
}
impl IoCall {
    pub fn from_wait(wait: Arc<crate::RetainedWait>) -> Self {
        Self {
            number: wait.number,
            args: wait.args,
            deadline: wait.deadline,
            held: IoResources {
                poll: Some(wait),
                ..Default::default()
            },
            ..Default::default()
        }
    }
    pub fn from_file_checkpoint(file: crate::FileCheckpoint, number: u32, args: [u64; 6]) -> Self {
        Self {
            number,
            args,
            held: IoResources {
                file_checkpoint: Some(file),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    pub fn from_byte(file: crate::RetainedByte, number: u32, args: [u64; 6]) -> Self {
        let (number, args) = file.local_message_entry().unwrap_or((number, args));
        Self {
            number,
            args,
            held: IoResources {
                byte: Some(file),
                ..Default::default()
            },
            ..Default::default()
        }
    }
    pub fn from_socket(call: crate::RetainedSocket) -> Self {
        Self {
            number: call.number,
            args: call.args,
            deadline: call.deadline,
            held: IoResources {
                socket: Some(call),
                ..Default::default()
            },
            ..Default::default()
        }
    }
}
impl From<PendingIo> for IoCall {
    fn from(io: PendingIo) -> Self {
        Self::from(io.detach())
    }
}
impl From<Parked> for IoCall {
    fn from(io: Parked) -> Self {
        assert!(
            !io.process_transfer(),
            "process copy requires its original request"
        );
        let mut call = Self {
            number: io.number,
            args: io.args,
            deadline: io.deadline,
            held: IoResources {
                uring: io.uring_enter(),
                native_tcp: io.native_tcp,
                fifo_open: io.fifo_open,
                binder: io.binder,
                socket: io.retained_socket,
                poll: io.retained_poll,
                file: io.file,
                aio: io.aio,
                ..Default::default()
            },
            flock: None,
        };
        match io.operand {
            Some(Operand::Record(request)) => call.held.record = Some(request),
            Some(Operand::Byte(file)) => call.held.byte = Some(file),
            Some(Operand::Message(message)) => call.held.message = Some(message),
            Some(Operand::Flock(request)) => call.flock = Some(request),
            None => (),
        }
        call
    }
}
impl IoCall {
    pub fn copying(&self) -> bool {
        self.held.file_checkpoint.is_some()
            || self
                .held
                .file
                .as_ref()
                .is_some_and(|file| !file.interruptible())
            || self
                .held
                .binder
                .as_ref()
                .is_some_and(|call| !call.interruptible())
            || self
                .held
                .aio
                .as_ref()
                .is_some_and(|call| !call.interruptible())
    }
}

impl DirectSyscalls {
    /// Rearm an accepted call against this executor. An accepted file or
    /// socket must travel with any further original-resource checkpoint.
    pub fn rearm(
        &self,
        call: &mut IoCall,
        memory: &mut impl CpuMemory,
        pid: u32,
        target: &Weak<dyn IoWake>,
    ) -> Option<IoAttempt> {
        let (number, args, deadline) = (call.number, call.args, call.deadline);
        Some(if let Some(message) = call.held.message.take() {
            self.start_retained_message(message, memory, pid, target)
        } else if let Some(binder) = call.held.binder.take() {
            self.start_retained_binder(binder, memory, pid, target)
        } else if let Some(open) = call.held.fifo_open.take() {
            self.start_fifo_open(open, number, args, pid, target)
        } else if let Some(aio) = call.held.aio.take() {
            self.start_retained_aio(aio, memory, pid, target)
        } else if let Some(file) = call.held.file.take() {
            self.start_retained_file(file, number, args, memory, pid, target)
        } else if let Some(file) = call.held.file_checkpoint.take() {
            IoAttempt::FileCheckpoint(file)
        } else if let Some(uring) = call.held.uring.take() {
            self.start_retained_uring(uring, args, memory, pid, target)
        } else if let Some(socket) = call.held.socket.take() {
            self.start_retained_socket(socket, memory, pid, target)
        } else if let Some(request) = call.flock.take() {
            self.start_flock(request, args, memory, pid, target)
        } else if let Some(request) = call.held.record.take() {
            self.start_record_wait(request, args, memory, pid, target)
        } else if let Some(file) = call.held.byte.take() {
            self.start_retained_byte(file, number, args, memory, pid, target)
        } else if let Some(wait) = call.held.poll.take() {
            self.start_retained_poll(wait, args, memory, pid, target, deadline)
        } else if call.held.native_tcp.is_some() {
            // This file already carries the accepted transport lease and
            // live status flags. The numeric fd can refer to a different OFD.
            self.start_tcp(
                &mut call.held.native_tcp,
                number,
                args,
                memory,
                pid,
                target,
                deadline,
            )
        } else {
            return self.start(number, args, memory, pid, target, deadline);
        })
    }
}
