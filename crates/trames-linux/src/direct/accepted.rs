// SPDX-License-Identifier: GPL-3.0-or-later
//! An accepted Linux operation outlives the executor's wake subscriptions.
//! The same call is moved through sleep, interruption and executor withdrawal.
use super::*;

#[derive(Default)]
pub struct IoCall {
    pub number: u32,
    pub args: [u64; 6],
    pub deadline: Option<Instant>,
    pub held: IoResources,
}

/// Operation and externally observable completion policy. An interlock
/// describes an accepted user copy or admission, never a synthetic file job.
#[derive(Default, Clone, Copy, Eq, PartialEq)]
pub(super) enum Interlock {
    #[default]
    None,
    Copy,
    Admission,
    Terminal,
}
#[derive(Default)]
pub struct IoResources {
    pub request: IoRequest,
    pub(super) interlock: Interlock,
}

#[derive(Default)]
#[expect(
    clippy::large_enum_variant,
    reason = "Keep the accepted socket state inline across waits without an allocation per call."
)]
pub enum IoRequest {
    #[default]
    None,
    Poll(Arc<crate::RetainedWait>),
    Byte(RetainedByte),
    Message(RetainedMessage),
    Flock(trames_vfs::FlockRequest),
    Record(trames_vfs::RecordWait),
    Socket(RetainedSocket),
    NativeTcp(trames_vfs::DirectTcpFd),
    FifoOpen(trames_vfs::FifoOpen),
    Binder(RetainedBinder),
    Aio(RetainedAio),
    Uring(UringEnter),
    Copy(Box<file::TaskCopy>),
    File(FilePending),
    FileCheckpoint(FileCheckpoint),
}

macro_rules! access {
    ($kind:ident, $ty:ty, $borrow:ident, $take:ident) => {
        pub fn $borrow(&self) -> Option<&$ty> {
            match &self.request {
                IoRequest::$kind(value) => Some(value),
                _ => None,
            }
        }
        pub fn $take(&mut self) -> Option<$ty> {
            if !matches!(self.request, IoRequest::$kind(_)) {
                return None;
            }
            let IoRequest::$kind(value) = core::mem::take(&mut self.request) else {
                unreachable!()
            };
            Some(value)
        }
    };
}
impl IoResources {
    pub const EMPTY: Self = Self {
        request: IoRequest::None,
        interlock: Interlock::None,
    };
    access!(Poll, Arc<crate::RetainedWait>, poll, take_poll);
    access!(Byte, RetainedByte, byte, take_byte);
    access!(Message, RetainedMessage, message, take_message);
    access!(Flock, trames_vfs::FlockRequest, flock, take_flock);
    access!(Record, trames_vfs::RecordWait, record, take_record);
    access!(Socket, RetainedSocket, socket, take_socket);
    access!(
        NativeTcp,
        trames_vfs::DirectTcpFd,
        native_tcp,
        take_native_tcp
    );
    access!(FifoOpen, trames_vfs::FifoOpen, fifo_open, take_fifo_open);
    access!(Binder, RetainedBinder, binder, take_binder);
    access!(Aio, RetainedAio, aio, take_aio);
    access!(Uring, UringEnter, uring, take_uring);
    access!(File, FilePending, file, take_file);
    access!(
        FileCheckpoint,
        FileCheckpoint,
        file_checkpoint,
        take_file_checkpoint
    );

    pub fn poll_mut(&mut self) -> Option<&mut Arc<crate::RetainedWait>> {
        if let IoRequest::Poll(wait) = &mut self.request {
            Some(wait)
        } else {
            None
        }
    }
    pub fn file_mut(&mut self) -> Option<&mut FilePending> {
        match &mut self.request {
            IoRequest::File(file) => Some(file),
            _ => None,
        }
    }

    pub fn cancel(self) {
        match &self.request {
            IoRequest::Byte(file) => file.cancel_read_copy(),
            IoRequest::Binder(call) => call.cancel(),
            IoRequest::Aio(call) => call.cancel(),
            IoRequest::Uring(call) => call.cancel(),
            IoRequest::File(file) => file.cancel_import(),
            IoRequest::FileCheckpoint(call) => call.cancel(),
            _ => {}
        }
    }
}
impl From<IoRequest> for IoResources {
    fn from(request: IoRequest) -> Self {
        Self {
            request,
            ..Self::default()
        }
    }
}
impl IoCall {
    pub fn new(number: u32, args: [u64; 6], deadline: Option<Instant>, request: IoRequest) -> Self {
        Self {
            number,
            args,
            deadline,
            held: IoResources::from(request),
        }
    }
    pub fn from_wait(wait: Arc<crate::RetainedWait>) -> Self {
        Self::new(wait.number, wait.args, wait.deadline, IoRequest::Poll(wait))
    }
    pub fn from_file_checkpoint(file: FileCheckpoint, number: u32, args: [u64; 6]) -> Self {
        Self::new(number, args, None, IoRequest::FileCheckpoint(file))
    }
    pub fn from_byte(file: RetainedByte, number: u32, args: [u64; 6]) -> Self {
        let (number, args) = file.local_message_entry().unwrap_or((number, args));
        Self::new(number, args, None, IoRequest::Byte(file))
    }
    pub fn from_socket(call: RetainedSocket) -> Self {
        Self::new(
            call.number,
            call.args,
            call.deadline,
            IoRequest::Socket(call),
        )
    }
    pub fn copying(&self) -> bool {
        self.held.copying()
    }
}
impl IoResources {
    pub(super) fn copy_wait(&self) -> bool {
        matches!(self.interlock, Interlock::Copy | Interlock::Admission)
    }
    pub fn task_operand(&self) -> bool {
        self.interlock != Interlock::None || matches!(self.request, IoRequest::Copy(_))
    }
    pub fn copying(&self) -> bool {
        self.copy_wait()
            || match &self.request {
                IoRequest::FileCheckpoint(_) => true,
                IoRequest::File(file) => !file.interruptible(),
                IoRequest::Binder(call) => !call.interruptible(),
                IoRequest::Aio(call) => !call.interruptible(),
                _ => false,
            }
    }
}
impl From<PendingIo> for IoCall {
    fn from(io: PendingIo) -> Self {
        Self::from(io.detach())
    }
}
impl From<Parked> for IoCall {
    fn from(mut io: Parked) -> Self {
        assert!(
            !io.process_transfer(),
            "process copy requires its original request"
        );
        // An active ring keeps its execution cursor in the original wait map.
        // Detach it only when that executor actually goes away.
        if let Some(enter) = io.uring_enter() {
            io.call.held.request = IoRequest::Uring(enter);
        }
        io.call
    }
}

impl DirectSyscalls {
    /// Consume the only accepted call. A source transition can return an
    /// original TCP lease to its caller when native event binding is absent.
    pub fn resume_detached(
        &self,
        saved: DetachedIo,
        memory: &mut impl CpuMemory,
        pid: u32,
        target: &Weak<dyn IoWake>,
    ) -> (IoAttempt, Option<DetachedIo>) {
        let mut call = saved.into_source(self);
        let result = self
            .rearm_inner(&mut call, memory, pid, target)
            .expect("admitted I/O retry");
        let keep = matches!(result, IoAttempt::Checkpoint) && call.held.native_tcp().is_some();
        (result, keep.then(|| self.retain_call(call)))
    }
    pub fn rearm(
        &self,
        mut call: IoCall,
        memory: &mut impl CpuMemory,
        pid: u32,
        target: &Weak<dyn IoWake>,
    ) -> Option<IoAttempt> {
        self.rearm_inner(&mut call, memory, pid, target)
    }
    fn rearm_inner(
        &self,
        call: &mut IoCall,
        memory: &mut impl CpuMemory,
        pid: u32,
        target: &Weak<dyn IoWake>,
    ) -> Option<IoAttempt> {
        let (number, args, deadline) = (call.number, call.args, call.deadline);
        call.held.interlock = Interlock::None;
        Some(match core::mem::take(&mut call.held.request) {
            IoRequest::Message(m) => self.start_retained_message(m, memory, pid, target),
            IoRequest::Binder(b) => self.start_retained_binder(b, memory, pid, target),
            IoRequest::FifoOpen(open) => self.start_fifo_open(open, number, args, pid, target),
            IoRequest::Aio(aio) => self.start_retained_aio(aio, memory, pid, target),
            IoRequest::Copy(copy) => self.resume_copy(*copy, number, args, memory, pid, target),
            IoRequest::File(file) => {
                self.start_retained_file(file, number, args, memory, pid, target)
            }
            IoRequest::FileCheckpoint(file) => IoAttempt::FileCheckpoint(file),
            IoRequest::Uring(uring) => self.start_retained_uring(uring, args, memory, pid, target),
            IoRequest::Socket(socket) => self.start_retained_socket(socket, memory, pid, target),
            IoRequest::Flock(request) => self.start_flock(request, args, memory, pid, target),
            IoRequest::Record(request) => {
                self.start_record_wait(request, args, memory, pid, target)
            }
            IoRequest::Byte(file) => {
                self.start_retained_byte(file, number, args, memory, pid, target)
            }
            IoRequest::NativeTcp(fd) => {
                // A checkpoint may still need the original lease after fd reuse.
                let mut original = Some(fd);
                let result =
                    self.start_tcp(&mut original, number, args, memory, pid, target, deadline);
                if let Some(fd) = original {
                    call.held.request = IoRequest::NativeTcp(fd);
                }
                result
            }
            IoRequest::Poll(wait) => {
                self.start_retained_poll(wait, args, memory, pid, target, deadline)
            }
            IoRequest::None => return self.start(number, args, memory, pid, target, deadline),
        })
    }
}
