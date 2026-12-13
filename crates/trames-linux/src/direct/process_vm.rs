// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::process_memory::{copy_local, Caller};
use trames_kernel::{
    process_vm::{Import, Local, Remote, RemotePayload, Target, Transfer},
    user_access::Failure,
};
use trames_memory::{
    TransferError, TransferProgress, TransferRequest, TransferTarget, TRANSFER_WINDOW,
};

type Admission = Box<dyn FnOnce() -> Result<Option<TransferTarget>, Errno> + Send + Sync>;

pub(super) struct Copy {
    operation: Operation,
    page: Option<Arc<trames_memory::PageWait>>,
}

enum Operation {
    Import(Import, Option<Admission>),
    Local(Local),
    Remote(Remote<Peer>),
}

impl Operation {
    fn admitted(transfer: Transfer, target: Option<TransferTarget>) -> Self {
        match target {
            Some(target) => Self::Remote(Remote::new(transfer, Peer(target))),
            None => Self::Local(Local::new(transfer)),
        }
    }
}

fn import(
    input: &mut Import,
    memory: &mut impl CpuMemory,
) -> Result<Option<Transfer>, Failure<Arc<trames_memory::PageWait>>> {
    use trames_kernel::user_access::UserMemory;
    input.progress(|at, bytes| Caller(memory).load(at, bytes))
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
        if let Operation::Import(input, admit) = &mut self.operation {
            let transfer = match import(input, memory) {
                Ok(Some(transfer)) => transfer,
                Ok(None) => return Ok(Some(0)),
                Err(Failure::Error(code)) => return Err(Errno(code)),
                Err(Failure::Page(wait)) => {
                    self.page = Some(wait);
                    return Ok(None);
                }
            };
            let target = admit.take().unwrap()()?;
            self.operation = Operation::admitted(transfer, target);
        }
        match &mut self.operation {
            Operation::Local(local) => match copy_local(local, memory) {
                Ok(result) => result.map(Some),
                Err(wait) => {
                    self.page = Some(wait);
                    Ok(None)
                }
            },
            Operation::Remote(remote) => match remote.progress(&mut Caller(memory), signal) {
                Ok(result) => Ok(result),
                Err(Failure::Error(code)) => Err(Errno(code)),
                Err(Failure::Page(wait)) => {
                    self.page = Some(wait);
                    Ok(None)
                }
            },
            Operation::Import(..) => unreachable!(),
        }
    }
}

struct Peer(TransferTarget);
impl Target for Peer {
    const WINDOW: usize = TRANSFER_WINDOW;
    type Request = Arc<TransferRequest>;
    type Page = Arc<trames_memory::PageWait>;
    type Signal = Arc<IoSignal>;

    fn submit(
        &self,
        address: u64,
        write: bool,
        payload: RemotePayload,
        signal: &Self::Signal,
    ) -> Result<Self::Request, Errno> {
        match payload {
            RemotePayload::Word(data) => self.0.submit_ptrace(address, write, data, signal.clone()),
            RemotePayload::Bytes(data) => self.0.submit(address, write, data, signal.clone()),
        }
        .map_err(errno)
    }

    fn progress(&self, request: &Self::Request) -> Result<Option<Vec<u8>>, Failure<Self::Page>> {
        match request.progress() {
            TransferProgress::Pending => Ok(None),
            TransferProgress::Page(wait) => Err(Failure::Page(wait)),
            TransferProgress::Complete(result) => {
                result.map(Some).map_err(|e| Failure::Error(errno(e).0))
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

fn subscribe_page(pending: &mut PendingIo) -> bool {
    let Some(wait) = pending
        .process_vm
        .as_ref()
        .and_then(|copy| copy.page.as_ref())
    else {
        return false;
    };
    pending._subscriptions = wait.subscribe(&pending.signal);
    if wait.ready() {
        pending.signal.notify();
    }
    true
}
impl PendingIo {
    pub fn process_transfer(&self) -> bool {
        self.process_vm.is_some()
    }

    /// Move only the wake binding. The imported vectors, original target,
    /// caller buffer, page and any outstanding remote request stay intact.
    pub fn rebind_transfer(&mut self, tid: u32, wake: &Weak<dyn IoWake>) {
        let Some(copy) = &self.process_vm else { return };
        self._subscriptions.clear();
        self.target = wake.clone();
        self.signal = IoSignal::new(tid, wake.clone());
        let ready = matches!(&copy.operation,
            Operation::Remote(remote) if remote.request().is_some_and(|request| request.rebind(&self.signal)));
        // A reported target fault already inspected by this task waits on
        // the page itself. A newly reported fault needs a first inspection.
        if !subscribe_page(self) && ready {
            self.signal.notify();
        }
    }
}

impl DirectSyscalls {
    pub fn start_process_vm(
        &self,
        number: u32,
        args: [u64; 6],
        memory: &mut impl CpuMemory,
        tid: u32,
        wake: &Weak<dyn IoWake>,
        admit: impl FnOnce() -> Result<Option<TransferTarget>, Errno> + Send + Sync + 'static,
    ) -> IoAttempt {
        // Only an actual wait needs a retained admission or I/O signal.
        let mut input = Import::new(number, args);
        let copy = match import(&mut input, memory) {
            Ok(Some(transfer)) => {
                let mut operation = match admit() {
                    Ok(target) => Operation::admitted(transfer, target),
                    Err(error) => return IoAttempt::Complete(Err(error)),
                };
                let page = if let Operation::Local(local) = &mut operation {
                    match copy_local(local, memory) {
                        Ok(result) => return IoAttempt::Complete(result),
                        Err(wait) => Some(wait),
                    }
                } else {
                    None
                };
                Copy { operation, page }
            }
            Ok(None) => return IoAttempt::Complete(Ok(0)),
            Err(Failure::Error(code)) => return IoAttempt::Complete(Err(Errno(code))),
            Err(Failure::Page(wait)) => Copy {
                operation: Operation::Import(input, Some(Box::new(admit))),
                page: Some(wait),
            },
        };
        let mut pending = PendingIo {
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
        };
        if subscribe_page(&mut pending) {
            return IoAttempt::Blocked(pending);
        }
        self.resume_process_vm(pending, memory)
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
                subscribe_page(&mut pending);
                return IoAttempt::Blocked(pending);
            }
            Ok(Some(n)) => Ok(n),
            Err(error) => Err(error),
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
    fn process_vm_userfault_wakes_the_original_actor_for_the_remaining_remote_bytes() {
        let mut local = Memory::default();
        let mut remote = Memory::default();
        local.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        remote.map(0x10000, PAGE_SIZE * 2, Permissions::RW).unwrap();
        remote.write(0x10ffc, b"abcd").unwrap();
        let report = remote.memory_report();
        report.bind_read_waker(Arc::new(|_| {}));
        let file = remote.userfaultfd(false);
        file.initialize().unwrap();
        let register = file.register(0x11000, PAGE_SIZE).unwrap();
        assert!(remote.activate_proc_reads());
        register.result().unwrap().unwrap();
        for (at, base) in [(0x1000, 0x1200u64), (0x1100, 0x10ffc)] {
            local.write_array(at, base.to_le_bytes()).unwrap();
            local.write_array(at + 8, 8u64.to_le_bytes()).unwrap();
        }
        let direct = DirectSyscalls::new(trames_vfs::Vfs::default().direct_descriptors());
        let wake: Arc<dyn IoWake> = Arc::new(Wake);
        let target = remote.transfer_target();
        let IoAttempt::Blocked(mut wait) = direct.start_process_vm(
            270,
            [2, 0x1000, 1, 0x1100, 1, 0],
            &mut local,
            1,
            &Arc::downgrade(&wake),
            move || Ok(Some(target)),
        ) else {
            panic!("expected remote request")
        };
        assert!(remote.activate_proc_reads());
        assert!(wait.signal.ready());
        // The original executor was notified, but has not yet inspected
        // the target fault. The new executor must observe it as well.
        wait.rebind_transfer(1, &Arc::downgrade(&wake));
        assert!(wait.signal.ready());
        let IoAttempt::Blocked(mut wait) = direct.resume(wait, &mut local) else {
            panic!("missing remote page wait")
        };
        assert!(!wait.signal.ready());
        let old = wait.signal.clone();
        wait.rebind_transfer(1, &Arc::downgrade(&wake));
        assert!(!wait.signal.ready());
        assert!(wait.notification_external());
        assert!(!report.has_requested_reads());
        let message = file.read(32).unwrap();
        assert_eq!(
            u64::from_le_bytes(message[16..24].try_into().unwrap()),
            0x11000
        );
        remote.write(0x10ffc, b"1234").unwrap();
        let fill = file
            .fill(0x11000, Some(vec![9; PAGE_SIZE as usize]), true)
            .unwrap();
        assert!(remote.activate_proc_reads());
        fill.result().unwrap().unwrap();
        assert!(wait.signal.ready());
        let IoAttempt::Blocked(wait) = direct.resume(wait, &mut local) else {
            panic!("missing remote suffix request")
        };
        assert!(report.has_requested_reads());
        assert!(remote.activate_proc_reads());
        assert!(wait.signal.ready());
        assert!(!old.ready());
        assert!(matches!(
            direct.resume(wait, &mut local),
            IoAttempt::Complete(Ok(8))
        ));
        assert_eq!(
            local.read_array::<8>(0x1200).unwrap(),
            [97, 98, 99, 100, 9, 9, 9, 9]
        );
    }

    #[test]
    fn process_vm_finishes_vector_import_before_one_admission() {
        use crate::direct::test_memory::Gate;
        use std::sync::atomic::{AtomicUsize, Ordering};
        for remote in [false, true] {
            let mut memory = Gate::new(true, false);
            let (local_iov, remote_iov) = if remote {
                (0x1000, 0x2ff8)
            } else {
                (0x2ff8, 0x1000)
            };
            for (at, base) in [(local_iov, 0x4100u64), (remote_iov, 0x4200)] {
                memory.memory.write_array(at, base.to_le_bytes()).unwrap();
                memory
                    .memory
                    .write_array(at + 8, 8u64.to_le_bytes())
                    .unwrap();
            }
            memory.memory.write(0x4200, b"abcdefgh").unwrap();
            let direct = DirectSyscalls::new(trames_vfs::Vfs::default().direct_descriptors());
            let wake: Arc<dyn IoWake> = Arc::new(Wake);
            let calls = Arc::new(AtomicUsize::new(0));
            let counter = calls.clone();
            let IoAttempt::Blocked(wait) = direct.start_process_vm(
                270,
                [2, local_iov, 1, remote_iov, 1, 0],
                &mut memory,
                1,
                &Arc::downgrade(&wake),
                move || {
                    counter.fetch_add(1, Ordering::Relaxed);
                    Ok(None)
                },
            ) else {
                panic!("expected vector import page wait")
            };
            assert_eq!(calls.load(Ordering::Relaxed), 0);
            assert!(!wait.signal.ready());
            memory
                .memory
                .write_array(0x2ff8, 0u64.to_le_bytes())
                .unwrap();
            if remote {
                memory
                    .memory
                    .write_array(local_iov, 0u64.to_le_bytes())
                    .unwrap();
            }
            memory.read_wait.finish();
            assert!(wait.signal.ready());
            assert!(matches!(
                direct.resume(wait, &mut memory),
                IoAttempt::Complete(Ok(8))
            ));
            assert_eq!(calls.load(Ordering::Relaxed), 1);
            assert_eq!(memory.memory.read_array::<8>(0x4100).unwrap(), *b"abcdefgh");
        }
    }

    #[test]
    fn process_vm_local_alias_keeps_input_and_completed_output_across_page_waits() {
        use crate::direct::test_memory::Gate;
        for write in [false, true] {
            let mut memory = Gate::new(false, true);
            for (at, base) in [(0x1000, 0x2ffcu64), (0x1100, 0x4100)] {
                memory.memory.write_array(at, base.to_le_bytes()).unwrap();
                memory
                    .memory
                    .write_array(at + 8, 8u64.to_le_bytes())
                    .unwrap();
            }
            memory.memory.write(0x4100, b"abcdefgh").unwrap();
            let direct = DirectSyscalls::new(trames_vfs::Vfs::default().direct_descriptors());
            let wake: Arc<dyn IoWake> = Arc::new(Wake);
            let args = if write {
                [2, 0x1100, 1, 0x1000, 1, 0]
            } else {
                [2, 0x1000, 1, 0x1100, 1, 0]
            };
            let IoAttempt::Blocked(wait) = direct.start_process_vm(
                if write { 271 } else { 270 },
                args,
                &mut memory,
                1,
                &Arc::downgrade(&wake),
                || Ok(None),
            ) else {
                panic!("expected local output page wait")
            };
            assert_eq!(memory.memory.read_array::<4>(0x2ffc).unwrap(), *b"abcd");
            memory.memory.write(0x2ffc, b"WXYZ").unwrap();
            memory.memory.write(0x4100, b"12345678").unwrap();
            memory.write_wait.finish();
            assert!(wait.signal.ready());
            assert!(matches!(
                direct.resume(wait, &mut memory),
                IoAttempt::Complete(Ok(8))
            ));
            assert_eq!(memory.memory.read_array::<8>(0x2ffc).unwrap(), *b"WXYZefgh");
        }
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
                {
                    let target = remote.transfer_target();
                    move || Ok(Some(target))
                },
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
            {
                let target = remote.transfer_target();
                move || Ok(Some(target))
            },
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
                    {
                        let target = remote.transfer_target();
                        move || Ok(Some(target))
                    },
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
