// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::process_memory::{copy_local, import};
use trames_kernel::{
    process_vm::{Buffer, Span, Transfer},
    user_access::Failure,
};
use trames_memory::{TransferError, TransferRequest, TransferTarget, TRANSFER_WINDOW};

pub(super) struct Copy {
    target: TransferTarget,
    transfer: Transfer,
    stage: Stage,
    page: Option<Arc<trames_memory::PageWait>>,
}

enum Stage {
    Ready,
    Remote(Arc<TransferRequest>, Span),
    Input(Buffer),
    Output(Buffer),
}

impl Copy {
    pub(super) fn waiting_for_page(&self) -> bool {
        self.page.is_some()
    }

    fn step(
        &mut self,
        memory: &mut impl CpuMemory,
        signal: &Arc<IoSignal>,
    ) -> Result<Option<u64>, Errno> {
        let write = self.transfer.write();
        let word = self.transfer.word();
        loop {
            match &mut self.stage {
                Stage::Remote(request, part) => {
                    let Some(result) = request.take() else {
                        return Ok(None);
                    };
                    let bytes = result.map_err(|e| match e {
                        TransferError::Fault if word => Errno(5),
                        other => errno(other),
                    })?;
                    if word && bytes.len() != 8 {
                        return Err(Errno(5));
                    }
                    if !write {
                        self.stage = Stage::Output(Buffer::new(*part, bytes));
                        continue;
                    }
                    if let Some(result) = self.transfer.accept(*part, bytes.len())? {
                        return Ok(Some(result));
                    }
                    self.stage = Stage::Ready;
                }
                Stage::Input(buffer) | Stage::Output(buffer) => {
                    let result = buffer.progress(|at, bytes| {
                        let result = if write {
                            memory.read(at, bytes)
                        } else {
                            memory.write(at, bytes)
                        };
                        result.map_err(|error| match error {
                            trames_memory::MemoryError::Pending(fault) => Failure::Page(fault.wait),
                            _ => Failure::Error(14),
                        })
                    });
                    let count = match result {
                        Ok(count) => count,
                        Err(wait) => {
                            self.page = Some(wait);
                            return Ok(None);
                        }
                    };
                    let part = buffer.part();
                    if !write {
                        if word && count != 8 {
                            return Err(Errno(14));
                        }
                        if let Some(result) = self.transfer.accept(part, count)? {
                            return Ok(Some(result));
                        }
                        self.stage = Stage::Ready;
                        continue;
                    }
                    if count == 0 {
                        return Err(Errno(14));
                    }
                    let Stage::Input(input) = core::mem::replace(&mut self.stage, Stage::Ready)
                    else {
                        unreachable!()
                    };
                    let request = self
                        .target
                        .submit(part.remote, true, input.into_prefix(), signal.clone())
                        .map_err(errno)?;
                    self.stage = Stage::Remote(request, part);
                    return Ok(None);
                }
                Stage::Ready => {
                    let Some(part) = self.transfer.span(TRANSFER_WINDOW, false)? else {
                        return Ok(Some(self.transfer.copied()));
                    };
                    let request = if word {
                        let data = if write {
                            part.local.to_le_bytes()
                        } else {
                            [0; 8]
                        };
                        self.target
                            .submit_ptrace(part.remote, write, data, signal.clone())
                    } else if write {
                        self.stage = Stage::Input(Buffer::new(part, vec![0; part.len]));
                        continue;
                    } else {
                        self.target
                            .submit(part.remote, false, vec![0; part.len], signal.clone())
                    }
                    .map_err(errno)?;
                    self.stage = Stage::Remote(request, part);
                    return Ok(None);
                }
            }
        }
    }
}
fn errno(error: TransferError) -> Errno {
    Errno(match error {
        TransferError::Retired => 3,
        TransferError::Fault => 14,
        TransferError::Unavailable => 38,
    })
}

impl DirectSyscalls {
    pub fn start_process_vm(
        &self,
        number: u32,
        args: [u64; 6],
        memory: &mut impl CpuMemory,
        tid: u32,
        wake: &Weak<dyn IoWake>,
        admit: impl FnOnce() -> Result<Option<TransferTarget>, Errno>,
    ) -> IoAttempt {
        let transfer = match import(number, args, memory) {
            Ok(Some(t)) => t,
            Ok(None) => return IoAttempt::Complete(Ok(0)),
            Err(error) => return IoAttempt::Complete(Err(error)),
        };
        let target = match admit() {
            Ok(Some(target)) => target,
            Ok(None) => return IoAttempt::Complete(copy_local(transfer, memory)),
            Err(error) => return IoAttempt::Complete(Err(error)),
        };
        let copy = Copy {
            target,
            transfer,
            stage: Stage::Ready,
            page: None,
        };
        self.resume_process_vm(
            PendingIo {
                process_vm: Some(Box::new(copy)),
                number,
                args,
                signal: IoSignal::new(tid, wake.clone()),
                target: wake.clone(),
                binder: None,
                aio: None,
                message: None,
                deadline: None,
                flock: None,
                record: None,
                retained_byte: None,
                retained_socket: None,
                native_tcp: None,
                resource_deadline: None,
                retained_poll: None,
                epoll_revision: None,
                terminal_job: false,
                _subscriptions: Vec::new(),
                host_subscription: None,
                socket_subscriptions: Vec::new(),
                uring: None,
                poll_uring: None,
                file: None,
                fifo_open: None,
            },
            memory,
        )
    }
    pub(super) fn resume_process_vm(
        &self,
        mut pending: PendingIo,
        memory: &mut impl CpuMemory,
    ) -> IoAttempt {
        pending.signal.reset();
        let copy = pending.process_vm.as_mut().unwrap();
        if let Some(wait) = &copy.page {
            if !wait.ready() {
                return IoAttempt::Blocked(pending);
            }
            pending._subscriptions.clear();
            copy.page = None;
        }
        let result = match copy.step(memory, &pending.signal) {
            Ok(None) => {
                if let Some(wait) = &copy.page {
                    pending._subscriptions = wait.subscribe(&pending.signal);
                    if wait.ready() {
                        pending.signal.notify();
                    }
                }
                return IoAttempt::Blocked(pending);
            }
            Ok(Some(n)) => Ok(n),
            Err(error) => copy.transfer.failure(error),
        };
        IoAttempt::Complete(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use trames_memory::{Memory, Permissions, PAGE_SIZE};

    struct Wake;
    impl IoWake for Wake {
        fn wake_io(&self, _: &Arc<IoSignal>) {}
    }

    #[test]
    fn process_vm_waits_for_local_pages_without_replaying_either_prefix() {
        use crate::direct::test_memory::Gate;
        for write in [false, true] {
            let mut local = Gate::new(write, !write);
            let mut remote = Memory::default();
            remote.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
            remote.memory_report().bind_read_waker(Arc::new(|_| {}));
            for (at, base) in [(0x1000, 0x2ffcu64), (0x1100, 0x2100)] {
                local.memory.write_array(at, base.to_le_bytes()).unwrap();
                local
                    .memory
                    .write_array(at + 8, 8u64.to_le_bytes())
                    .unwrap();
            }
            if write {
                local.memory.write(0x2ffc, b"abcdefgh").unwrap();
            } else {
                remote.write(0x2100, b"abcdefgh").unwrap();
            }
            let direct = DirectSyscalls::new(trames_vfs::Vfs::default().direct_descriptors());
            let wake: Arc<dyn IoWake> = Arc::new(Wake);
            let IoAttempt::Blocked(mut wait) = direct.start_process_vm(
                if write { 271 } else { 270 },
                [2, 0x1000, 1, 0x1100, 1, 0],
                &mut local,
                1,
                &Arc::downgrade(&wake),
                || Ok(Some(remote.transfer_target())),
            ) else {
                panic!("expected pending transfer")
            };
            if !write {
                assert!(remote.activate_proc_reads());
                let IoAttempt::Blocked(next) = direct.resume(wait, &mut local) else {
                    panic!("pending output page returned a short read")
                };
                wait = next;
                assert_eq!(local.memory.read_array::<4>(0x2ffc).unwrap(), *b"abcd");
                remote.write(0x2100, b"12345678").unwrap();
            }
            assert!(!wait.signal.ready());
            assert!(wait.notification_external());
            assert!(wait.external_wait());
            let IoAttempt::Blocked(wait) = direct.resume(wait, &mut local) else {
                panic!("spurious wake completed the copy")
            };
            assert!(!wait.signal.ready());
            local.memory.write(0x2ffc, b"WXYZ").unwrap();
            local
                .memory
                .write_array(0x1000, 0u64.to_le_bytes())
                .unwrap();
            if write {
                local.read_wait.finish()
            } else {
                local.write_wait.finish()
            }
            assert!(wait.signal.ready());
            let result = direct.resume(wait, &mut local);
            let result = if write {
                let IoAttempt::Blocked(wait) = result else {
                    panic!("expected remote write")
                };
                assert!(remote.activate_proc_reads());
                direct.resume(wait, &mut local)
            } else {
                result
            };
            assert!(matches!(result, IoAttempt::Complete(Ok(8))));
            if write {
                assert_eq!(remote.read_array::<8>(0x2100).unwrap(), *b"abcdefgh");
            } else {
                assert_eq!(local.memory.read_array::<8>(0x2ffc).unwrap(), *b"WXYZefgh");
            }
        }
    }

    #[test]
    fn ptrace_word_never_copies_a_prefix_of_an_inaccessible_word() {
        let mut local = Memory::default();
        let mut remote = Memory::default();
        local.map(PAGE_SIZE, PAGE_SIZE, Permissions::RW).unwrap();
        remote.map(PAGE_SIZE, PAGE_SIZE, Permissions::RW).unwrap();
        local.write_array(PAGE_SIZE, *b"sentinel").unwrap();
        remote.write_array(2 * PAGE_SIZE - 4, *b"abcd").unwrap();
        remote.memory_report().bind_read_waker(Arc::new(|_| {}));
        let direct = DirectSyscalls::new(trames_vfs::Vfs::default().direct_descriptors());
        let wake: Arc<dyn IoWake> = Arc::new(Wake);
        let IoAttempt::Blocked(wait) = direct.start_process_vm(
            117,
            [2, 42, 2 * PAGE_SIZE - 4, PAGE_SIZE, 0, 0],
            &mut local,
            1,
            &Arc::downgrade(&wake),
            || Ok(Some(remote.transfer_target())),
        ) else {
            panic!("expected pending word");
        };
        assert!(remote.activate_proc_reads());
        assert!(matches!(
            direct.resume(wait, &mut local),
            IoAttempt::Complete(Err(Errno(5)))
        ));
        assert_eq!(local.read_array::<8>(PAGE_SIZE).unwrap(), *b"sentinel");
    }

    #[test]
    fn inaccessible_second_page_preserves_exact_progress_at_either_end() {
        for write in [false, true] {
            for fault_at_target in [false, true] {
                let mut local = Memory::default();
                let mut remote = Memory::default();
                for mm in [&mut local, &mut remote] {
                    mm.map(0x1000, 3 * PAGE_SIZE, Permissions::RW).unwrap();
                }
                let data = if write { &mut local } else { &mut remote };
                data.write(0x2ffc, b"abcdefgh").unwrap();
                let fault = if fault_at_target {
                    &mut remote
                } else {
                    &mut local
                };
                fault.protect(0x3000, PAGE_SIZE, Permissions::NONE).unwrap();
                local.write_array(0x1000, 0x2ffcu64.to_le_bytes()).unwrap();
                local.write_array(0x1008, 8u64.to_le_bytes()).unwrap();
                remote.memory_report().bind_read_waker(Arc::new(|_| {}));
                let vfs = trames_vfs::Vfs::default();
                let direct = DirectSyscalls::new(vfs.direct_descriptors());
                let wake: Arc<dyn IoWake> = Arc::new(Wake);
                let IoAttempt::Blocked(wait) = direct.start_process_vm(
                    if write { 271 } else { 270 },
                    [2, 0x1000, 1, 0x1000, 1, 0],
                    &mut local,
                    1,
                    &Arc::downgrade(&wake),
                    || Ok(Some(remote.transfer_target())),
                ) else {
                    panic!("expected target work")
                };
                assert!(remote.activate_proc_reads());
                let result = direct.resume(wait, &mut local);
                assert!(matches!(result, IoAttempt::Complete(Ok(4))));
                let output = if write { &mut remote } else { &mut local };
                output.protect(0x3000, PAGE_SIZE, Permissions::RW).unwrap();
                assert_eq!(output.read_array::<8>(0x2ffc).unwrap(), *b"abcd\0\0\0\0");
            }
        }
    }
}
