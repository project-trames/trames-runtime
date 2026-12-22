// SPDX-License-Identifier: GPL-3.0-or-later
//! Whole-file and POSIX/OFD range locks retain original resource authority.
use super::*;
impl DirectSyscalls {
    fn record_file(&self, fd: u32) -> Option<Result<trames_vfs::RecordFile, Errno>> {
        let context = self.lock_context.as_ref()?;
        let file = if let Some(factory) = &self.resources {
            match factory.descriptor_control(fd) {
                Ok(control) => control.filesystem_target().shared_file(),
                Err(error) => return Some(Err(error)),
            }
        } else {
            self.files.get(fd)?.shared_file()?
        };
        context.file(fd, file).map(Ok)
    }
    pub(super) fn invoke_record_lock(
        &self,
        args: [u64; 6],
        memory: &mut impl CpuMemory,
    ) -> Option<Result<u64, Errno>> {
        if self.file_prepared(25, args) {
            return None;
        }
        let file = match self.record_file(args[0] as u32)? {
            Ok(file) => file,
            Err(error) => return Some(Err(error)),
        };
        let mut call = crate::record_locks::Call::new(file);
        let result = match call.progress(args[1], args[2], memory) {
            Err(trames_kernel::user_access::Failure::Page(fault)) => {
                self.prepare_input(
                    file_input::Accepted::Record(Box::new(call)),
                    fault,
                    25,
                    args,
                );
                return None;
            }
            Err(trames_kernel::user_access::Failure::Error(e)) => Err(Errno(e)),
            Ok(None) => Ok(0),
            Ok(Some(_)) => unreachable!("blocking lock needs a wait target"),
        };
        self.record_fd_control();
        Some(result)
    }
    pub(super) fn start_record_lock(
        &self,
        args: [u64; 6],
        memory: &mut impl CpuMemory,
        pid: u32,
        target: &Weak<dyn IoWake>,
    ) -> Option<IoAttempt> {
        let file = match self.record_file(args[0] as u32)? {
            Ok(file) => file,
            Err(error) => return Some(self.complete(25, args, Err(error))),
        };
        Some(self.resume_record_lock(
            crate::record_locks::Call::new(file),
            args,
            memory,
            pid,
            target,
        ))
    }
    pub(super) fn resume_record_lock(
        &self,
        mut call: crate::record_locks::Call,
        args: [u64; 6],
        memory: &mut impl CpuMemory,
        pid: u32,
        target: &Weak<dyn IoWake>,
    ) -> IoAttempt {
        let request = match call.progress(args[1], args[2], memory) {
            Err(trames_kernel::user_access::Failure::Page(fault)) => {
                return self.park_input(
                    file_input::Accepted::Record(Box::new(call)),
                    fault,
                    25,
                    args,
                    pid,
                    target,
                );
            }
            Err(trames_kernel::user_access::Failure::Error(e)) => {
                return self.complete(25, args, Err(Errno(e)))
            }
            Ok(None) => return self.complete(25, args, Ok(0)),
            Ok(Some(request)) => request,
        };
        match request.try_lock() {
            Err(Errno(11)) => {}
            result => return self.complete(25, args, result.map(|()| 0)),
        }
        match request.wait() {
            Ok(wait) => self.start_record_wait(wait, args, memory, pid, target),
            Err(error) => self.complete(25, args, Err(error)),
        }
    }
    pub fn start_record_wait(
        &self,
        request: trames_vfs::RecordWait,
        args: [u64; 6],
        memory: &mut impl CpuMemory,
        pid: u32,
        target: &Weak<dyn IoWake>,
    ) -> IoAttempt {
        match request.try_lock() {
            Err(Errno(11)) => {}
            result => return self.complete(25, args, result.map(|()| 0)),
        }
        let signal = IoSignal::new(pid, target.clone());
        let subscriptions = vec![request.subscribe(&signal)];
        self.try_armed(
            Parked {
                process_vm: None,
                binder: None,
                aio: None,
                message: None,
                number: 25,
                args,
                deadline: None,
                signal,
                flock: None,
                record: Some(request),
                retained_byte: None,
                retained_socket: None,
                native_tcp: None,
                resource_deadline: None,
                epoll_revision: None,
                retained_poll: None,
                terminal_job: false,
                _subscriptions: subscriptions,
                tcp_interest: None,
                #[cfg(not(target_os = "none"))]
                socket_subscriptions: Vec::new(),
                uring: None,
                poll_uring: None,
                target: target.clone(),
                file: None,
                fifo_open: None,
            },
            memory,
        )
    }
    pub(super) fn flock_request(
        &self,
        fd: u32,
        operation: u32,
    ) -> Option<Result<trames_vfs::FlockRequest, Errno>> {
        if let Some(factory) = &self.resources {
            Some(factory.flock_request(fd, operation))
        } else {
            Some(self.files.get(fd)?.flock_request(operation))
        }
    }
}

#[cfg(test)]
#[path = "lock_tests.rs"]
mod tests;
