// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use trames_memory::{
    Memory, MemoryError, PageBacking, PageSource, PageWait, Permissions, SharedPage, PAGE_SIZE,
};

#[test]
fn completion_detaches_callbacks_and_abandoned_credit_before_reentry() {
    use core::sync::atomic::{AtomicUsize, Ordering};
    let result = Arc::new(FileResult::default());
    let calls = Arc::new(AtomicUsize::new(0));
    struct Release(Arc<FileResult>, Arc<AtomicUsize>);
    impl Drop for Release {
        fn drop(&mut self) {
            assert!(self.0.cancelled() && self.0.finished());
            assert_eq!(self.1.fetch_add(1, Ordering::Relaxed), 0);
        }
    }
    for i in 1..=8 {
        let owner = result.clone();
        let count = calls.clone();
        result.on_finished(Box::new(move || {
            assert!(owner.ready() && owner.finished());
            assert_eq!(count.fetch_add(1, Ordering::Relaxed), i);
            owner.on_finished(Box::new(move || {
                assert_eq!(count.load(Ordering::Relaxed), i + 1)
            }));
        }));
    }
    result.abandon(Some(Box::new(Release(result.clone(), calls.clone()))), true);
    result.abandon(None, false);
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    result.fail(5);
    assert!(result.take().is_none());
    assert_eq!(calls.load(Ordering::Relaxed), 9);
}
pub(crate) struct Deferred {
    wait: Arc<PageWait>,
    bytes: Mutex<Option<Arc<SharedPage>>>,
    identity: u64,
}
impl Deferred {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            wait: Arc::default(),
            bytes: Mutex::default(),
            identity: trames_memory::new_backing_identity(),
        })
    }
    pub(crate) fn finish(&self) {
        *self.bytes.lock().unwrap() = Some(Arc::new(SharedPage::new([0; PAGE_SIZE as usize])));
        self.wait.finish();
    }
}
impl PageSource for Deferred {
    fn load(&self) -> Result<Arc<SharedPage>, MemoryError> {
        self.bytes
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| self.wait.fault(0))
    }
}
struct Backing(Arc<Deferred>);
impl PageBacking for Backing {
    fn check(&self, _: u64) -> Result<(), MemoryError> {
        Ok(())
    }
    fn page_source(&self) -> Option<Arc<dyn PageSource>> {
        Some(self.0.clone())
    }
    fn cpu_borrow_safe(&self) -> bool {
        true
    }
    fn parallel_key(&self) -> Option<(u64, u64)> {
        Some((self.0.identity, 0))
    }
    fn read(&self, at: usize, bytes: &mut [u8]) -> Result<(), MemoryError> {
        self.0.load()?.copy_read(at, bytes);
        Ok(())
    }
    fn write(&self, at: usize, bytes: &[u8]) -> Result<(), MemoryError> {
        self.0.load()?.copy_write(at, bytes);
        Ok(())
    }
    fn sync(&self) -> Result<(), MemoryError> {
        Ok(())
    }
    fn publish_write(&self, _: usize, _: usize) -> Result<(), MemoryError> {
        Ok(())
    }
    fn sync_required(&self) -> bool {
        false
    }
    fn version(&self) -> u64 {
        0
    }
    fn writable(&self) -> bool {
        true
    }
    fn next_page(&self, _: u64) -> Result<Arc<dyn PageBacking>, MemoryError> {
        Err(MemoryError::InvalidRange)
    }
}
fn destination() -> (Memory, Arc<Deferred>, u64) {
    let mut memory = Memory::default();
    memory.map(0x10000, PAGE_SIZE, Permissions::RW).unwrap();
    let page = install(&mut memory, 0x10000 + PAGE_SIZE);
    (memory, page, 0x10000 + PAGE_SIZE - 2)
}
pub(crate) fn install(memory: &mut Memory, address: u64) -> Arc<Deferred> {
    let page = Deferred::new();
    memory
        .map_backed(
            address,
            vec![Arc::new(Backing(page.clone()))],
            true,
            Permissions::RW,
            false,
        )
        .unwrap();
    page
}
#[test]
fn zero_reads_keep_the_imported_vector_and_copy_prefix_through_faults_and_fd_reuse() {
    struct Wake;
    impl IoWake for Wake {
        fn wake_io(&self, _: &Arc<IoSignal>) {}
    }
    let wake: Arc<dyn IoWake> = Arc::new(Wake);
    let target = Arc::downgrade(&wake);
    for path in [b"/dev/zero", b"/dev/full"] {
        for (number, offset) in [
            (63, 0),
            (65, 0),
            (67, 12),
            (69, 12),
            (286, 12),
            (286, u64::MAX),
        ] {
            let mut vfs = trames_vfs::Vfs::default();
            vfs.set_runtime_info(1, trames_vfs::RuntimeInfo::default());
            let fd = vfs.open_at(-100, path, 0, 0).unwrap();
            let (mut memory, page, address) = destination();
            memory.write(address, b"!!").unwrap();
            let direct =
                DirectSyscalls::new(vfs.direct_descriptors()).with_paths(vfs.path_queries());
            let vector = matches!(number, 65 | 69 | 286);
            let wait = if vector {
                // The first half of the iovec is on another page. Change
                // both halves after import to detect a repeated read.
                memory.map(0x20000, PAGE_SIZE, Permissions::RW).unwrap();
                let second = install(&mut memory, 0x21000);
                memory.write_array(0x20ff8, address.to_le_bytes()).unwrap();
                let args = [fd as u64, 0x20ff8, 1, offset, 0, 0];
                let attempt = if offset == 12 && number == 286 {
                    direct.start_file_call(number, args, &mut memory, 1, &target)
                } else {
                    direct.start(number, args, &mut memory, 1, &target, None)
                };
                let Some(IoAttempt::Blocked(pending)) = attempt else {
                    panic!("iovec metadata {number}")
                };
                memory
                    .write_array(0x20ff8, 0x10000_u64.to_le_bytes())
                    .unwrap();
                second.finish();
                memory.write_array(0x21000, 4u64.to_le_bytes()).unwrap();
                let IoAttempt::Blocked(wait) = direct.resume(pending, &mut memory) else {
                    panic!("iovec destination {number}")
                };
                memory.write_array(0x21000, 1u64.to_le_bytes()).unwrap();
                wait
            } else {
                let args = [fd as u64, address, 4, offset, 0, 0];
                let Some(IoAttempt::Blocked(wait)) =
                    direct.start(number, args, &mut memory, 1, &target, None)
                else {
                    panic!("scalar destination {number}")
                };
                wait
            };
            assert_eq!(memory.read_array::<2>(address).unwrap(), [0; 2]);
            vfs.close(fd).unwrap();
            assert_eq!(vfs.open_at(-100, b"/dev/null", 0, 0).unwrap(), fd);
            memory.write(address, b"OK").unwrap();
            page.finish();
            memory.write(address + 2, b"!!").unwrap();
            assert!(matches!(
                direct.resume(wait, &mut memory),
                IoAttempt::Complete(Ok(4))
            ));
            assert_eq!(memory.read_array::<4>(address).unwrap(), *b"OK\0\0");
        }
    }
}

#[test]
fn cancellation_releases_original_read_position_before_late_wakeup() {
    struct Target;
    impl IoWake for Target {
        fn wake_io(&self, _: &Arc<IoSignal>) {}
    }
    let target: Arc<dyn IoWake> = Arc::new(Target);
    let mut vfs = trames_vfs::Vfs::default();
    vfs.import_file(b"/original", b"abcdefgh".to_vec()).unwrap();
    let fd = vfs.open_at(-100, b"/original", 0, 0).unwrap();
    let duplicate = vfs.dup(fd, 0, false).unwrap();
    let original = vfs
        .shared_files()
        .lookup(fd)
        .unwrap()
        .unwrap()
        .file_target()
        .unwrap();
    let trames_vfs::FileOutcome::Complete(reply) = trames_vfs::FileWork::new(
        &vfs.path_queries(),
        original,
        trames_vfs::FileCommand::Read {
            count: 8,
            offset: None,
        },
    )
    .run() else {
        panic!("resident original read");
    };
    let (mut memory, page, address) = destination();
    let mut copy =
        FileCopyout::new(&FileOutput::Scalar(address), reply.result).retain(reply.resources);
    assert_eq!(copy.progress(&mut memory).unwrap_err().address, address + 2);
    let direct = DirectSyscalls::default();
    let args = [fd as u64, address, 8, 0, 0, 0];
    let IoAttempt::Blocked(wait) =
        direct.deliver_copyout(copy, 63, args, &mut memory, 1, &Arc::downgrade(&target))
    else {
        panic!("original output must wait");
    };
    assert!(wait.held.task_operand() && wait.file_pending_ref().is_none());
    let retired = Arc::downgrade(&wait.signal);
    assert_eq!(vfs.seek(duplicate, 0, 1), Err(Errno(11)));
    wait.cancel_copies();
    assert_eq!(vfs.seek(duplicate, 0, 1), Ok(2));
    memory.write(address, b"zz").unwrap();
    page.finish();
    assert!(retired.upgrade().is_none());
    assert_eq!(memory.read_array::<2>(address).unwrap(), *b"zz");
    assert_eq!(memory.read_array::<6>(address + 2).unwrap(), [0; 6]);
    assert_eq!(vfs.seek(duplicate, 0, 1), Ok(2));
}

#[test]
fn cancelled_completion_discards_a_late_read_reply_and_its_original_position() {
    struct Target;
    impl IoWake for Target {
        fn wake_io(&self, _: &Arc<IoSignal>) {}
    }
    let mut vfs = trames_vfs::Vfs::default();
    vfs.import_file(b"/original", b"abcdefgh".to_vec()).unwrap();
    let fd = vfs.open_at(-100, b"/original", 0, 0).unwrap();
    let duplicate = vfs.dup(fd, 0, false).unwrap();
    let original = vfs
        .shared_files()
        .lookup(fd)
        .unwrap()
        .unwrap()
        .file_target()
        .unwrap();
    let work = trames_vfs::FileWork::new(
        &vfs.path_queries(),
        original.clone(),
        trames_vfs::FileCommand::Read {
            count: 8,
            offset: None,
        },
    );
    let result = Arc::new(FileResult::default());
    let pending = FilePending::new(result.clone(), FileOutput::Scalar(0x10000), original);
    let retired = pending.clone();
    result.begin();
    pending.cancel_import();
    result.complete(work.run());
    assert!(result.finished());
    assert!(
        result.take().is_none(),
        "late bytes cannot retain the old position"
    );
    assert_eq!(vfs.seek(duplicate, 0, 1), Ok(0));
    let mut memory = Memory::default();
    memory.map(0x10000, PAGE_SIZE, Permissions::RW).unwrap();
    let wake: Arc<dyn IoWake> = Arc::new(Target);
    let direct = DirectSyscalls::default();
    assert!(matches!(
        direct.start_retained_file(
            retired,
            63,
            [fd as u64, 0x10000, 8, 0, 0, 0],
            &mut memory,
            1,
            &Arc::downgrade(&wake)
        ),
        IoAttempt::Complete(Err(Errno(4)))
    ));
    assert_eq!(memory.read_array::<8>(0x10000).unwrap(), [0; 8]);
}

#[test]
fn pipe_copy_cancellation_commits_only_the_prefix_and_releases_the_original_reservation() {
    struct Target;
    impl IoWake for Target {
        fn wake_io(&self, _: &Arc<IoSignal>) {}
    }
    let target: Arc<dyn IoWake> = Arc::new(Target);
    let mut vfs = trames_vfs::Vfs::default();
    let [reader, writer] = vfs.pipe(0).unwrap();
    let alias = vfs.dup(reader, 0, false).unwrap();
    vfs.write(writer, b"abcdefgh").unwrap();
    let direct = DirectSyscalls::new(vfs.direct_descriptors());
    let (mut memory, page, address) = destination();
    let args = [reader as u64, address, 8, 0, 0, 0];
    let Some(IoAttempt::Blocked(wait)) =
        direct.start(63, args, &mut memory, 1, &Arc::downgrade(&target), None)
    else {
        panic!("the original pipe copy must wait for its output page")
    };
    assert!(wait.held.byte().is_some() && wait.file_pending_ref().is_none());
    let stale = Arc::downgrade(&wait.signal);
    assert_eq!(memory.read_array::<2>(address).unwrap(), *b"ab");
    assert_eq!(vfs.read(alias, 8), Err(Errno(11)));
    vfs.close(reader).unwrap();
    assert_eq!(vfs.eventfd(99, 0).unwrap(), reader);
    wait.cancel_copies();
    assert_eq!(vfs.read(alias, 8).unwrap(), b"cdefgh");
    memory.write(address, b"ZZ").unwrap();
    page.finish();
    assert!(stale.upgrade().is_none());
    assert_eq!(memory.read_array::<2>(address).unwrap(), *b"ZZ");
    assert_eq!(memory.read_array::<6>(address + 2).unwrap(), [0; 6]);
    assert_eq!(vfs.read(reader, 8).unwrap(), 99u64.to_le_bytes());
}

#[test]
fn output_wait_keeps_its_cursor_instead_of_overwriting_an_already_copied_prefix() {
    for worker in [false, true] {
        let (mut memory, page, address) = destination();
        let mut copy = FileCopyout::new(
            &FileOutput::Scalar(address),
            Ok(trames_vfs::FileValue::Bytes(b"abcdefgh".to_vec())),
        );
        if worker {
            let mut view = memory.parallel_view(&mut Default::default()).unwrap();
            let fault = copy.progress(&mut view).unwrap_err();
            assert_eq!(fault.address, address + 2);
            view.write(address, b"XY").unwrap();
            page.finish();
            assert_eq!(copy.progress(&mut view), Ok(Ok(8)));
            assert_eq!(view.read_array::<8>(address).unwrap(), *b"XYcdefgh");
        } else {
            let fault = copy.progress(&mut memory).unwrap_err();
            assert_eq!(fault.address, address + 2);
            memory.write(address, b"XY").unwrap();
            page.finish();
            assert_eq!(copy.progress(&mut memory), Ok(Ok(8)));
            assert_eq!(memory.read_array::<8>(address).unwrap(), *b"XYcdefgh");
        }
    }
}
#[test]
fn a_read_reports_only_the_copied_prefix_when_the_remaining_destination_disappears() {
    let (mut memory, _page, address) = destination();
    let mut copy = FileCopyout::new(
        &FileOutput::Scalar(address),
        Ok(trames_vfs::FileValue::Bytes(b"abcdefgh".to_vec())),
    );
    assert_eq!(copy.progress(&mut memory).unwrap_err().address, address + 2);
    memory.unmap(address + 2, PAGE_SIZE).unwrap();
    assert_eq!(copy.progress(&mut memory), Ok(Ok(2)));
    assert_eq!(memory.read_array::<2>(address).unwrap(), *b"ab");
    assert_eq!(
        copy.progress(&mut memory),
        Ok(Ok(2)),
        "a completed short read cannot replay its copy"
    );
}
#[test]
fn a_fault_before_any_read_bytes_still_returns_efault() {
    let mut memory = Memory::default();
    let mut copy = FileCopyout::new(
        &FileOutput::Scalar(0x1000),
        Ok(trames_vfs::FileValue::Bytes(b"data".to_vec())),
    );
    assert_eq!(copy.progress(&mut memory), Ok(Err(Errno(14))));
}
#[test]
fn stat_output_keeps_its_inline_body_and_copied_prefix_across_a_page_wait() {
    let (mut memory, page, address) = destination();
    let expected = crate::stat_abi::encode([42; 128]);
    let mut copy = FileCopyout::new(
        &FileOutput::Stat(address),
        Ok(trames_vfs::FileValue::Stat([42; 128])),
    );
    assert_eq!(copy.progress(&mut memory).unwrap_err().address, address + 2);
    memory.write(address, b"XY").unwrap();
    page.finish();
    assert_eq!(copy.progress(&mut memory), Ok(Ok(0)));
    let bytes = memory
        .read_array::<{ core::mem::size_of::<crate::stat_abi::Bytes>() }>(address)
        .unwrap();
    assert_eq!(&bytes[..2], b"XY");
    assert_eq!(bytes[2..], expected[2..]);
}

#[cfg(feature = "guest-amd64")]
#[test]
fn native_fstat_retains_144_byte_snapshot_across_page_wait_and_fd_reuse() {
    use trames_execution::X86_64Abi;
    use trames_memory::UserAbi;
    struct Target;
    impl IoWake for Target {
        fn wake_io(&self, _: &Arc<IoSignal>) {}
    }
    let target: Arc<dyn IoWake> = Arc::new(Target);
    let mut vfs = trames_vfs::Vfs::default();
    vfs.import_file(b"/original", b"original".to_vec()).unwrap();
    vfs.import_file(b"/replacement", b"x".to_vec()).unwrap();
    let fd = vfs.open_at(-100, b"/original", 0, 0).unwrap();
    let original = vfs.stat_fd(fd).unwrap();
    let source = DirectSyscalls::new(vfs.direct_descriptors())
        .with_resources(vfs.descriptor_factory())
        .with_paths(vfs.path_queries());
    let (mut memory, page, address) = destination();
    let args = [fd as u64, address, 0, 0, 0, 0];
    X86_64Abi::with_user(&mut memory, |memory| {
        assert_eq!(source.invoke_file(80, args, memory), None);
    });
    let wait = X86_64Abi::with_user(&mut memory, |memory| {
        let Some(IoAttempt::Blocked(wait)) =
            source.start(80, args, memory, 1, &Arc::downgrade(&target), None)
        else {
            panic!("native stat copy must retain its page wait")
        };
        wait
    });
    vfs.close(fd).unwrap();
    assert_eq!(vfs.open_at(-100, b"/replacement", 0, 0).unwrap(), fd);
    memory.write(address, b"XY").unwrap();
    page.finish();
    memory.write(address + 144, &[0xcc; 16]).unwrap();
    X86_64Abi::with_user(&mut memory, |memory| {
        assert!(matches!(
            source.resume(wait, memory),
            IoAttempt::Complete(Ok(0))
        ));
    });
    let bytes = memory.read_array::<144>(address).unwrap();
    assert_eq!(&bytes[..2], b"XY");
    assert_eq!(&bytes[8..16], &original[8..16]);
    assert_eq!(u64::from_le_bytes(bytes[16..24].try_into().unwrap()), 1);
    assert_eq!(&bytes[24..28], &original[16..20]);
    assert_eq!(u64::from_le_bytes(bytes[48..56].try_into().unwrap()), 8);
    assert_eq!(&bytes[120..], &[0; 24]);
    assert_eq!(memory.read_array::<16>(address + 144).unwrap(), [0xcc; 16]);
}
#[test]
fn accepted_file_result_survives_page_wait_fd_reuse_and_source_rebinding_once() {
    struct Target;
    impl IoWake for Target {
        fn wake_io(&self, _: &Arc<IoSignal>) {}
    }
    let target: Arc<dyn IoWake> = Arc::new(Target);
    for remove_destination in [false, true] {
        let mut v = trames_vfs::Vfs::default();
        v.import_file(b"/original", b"abcdefgh".to_vec()).unwrap();
        v.import_file(b"/replacement", b"other".to_vec()).unwrap();
        let fd = v.open_at(-100, b"/original", 0, 0).unwrap();
        let duplicate = v.dup(fd, 0, false).unwrap();
        let original = v
            .shared_files()
            .lookup(fd)
            .unwrap()
            .unwrap()
            .file_target()
            .unwrap();
        let outcome = trames_vfs::FileWork::new(
            &v.path_queries(),
            original,
            trames_vfs::FileCommand::Read {
                count: 8,
                offset: None,
            },
        )
        .run();
        assert!(matches!(&outcome, trames_vfs::FileOutcome::Complete(_)));
        assert_eq!(
            v.seek(duplicate, 0, 1),
            Err(Errno(11)),
            "copyout retains the original position"
        );
        v.shared_files().close_range(fd, fd, 0, 1).unwrap();
        assert_eq!(v.open_at(-100, b"/replacement", 0, 0).unwrap(), fd);
        let result = Arc::new(FileResult::default());
        result.complete(outcome);
        let (mut memory, page, address) = destination();
        let direct = DirectSyscalls::default();
        let args = [fd as u64, address, 8, 0, 0, 0];
        let attempt = direct.start_retained_file(
            FilePending::new(result, FileOutput::Scalar(address), None),
            63,
            args,
            &mut memory,
            1,
            &Arc::downgrade(&target),
        );
        let IoAttempt::Blocked(wait) = attempt else {
            panic!("missing page must retain accepted output")
        };
        assert_eq!(direct.completed.get(), 1);
        assert_eq!(wait.interruptible_file_wait(), Some(false));
        assert!(!wait.signal.ready());
        let registration = Arc::downgrade(&wait.signal);
        let accepted = IoCall::from(wait);
        assert!(accepted.held.task_operand());
        assert!(registration.upgrade().is_none());
        let IoAttempt::Blocked(wait) = direct
            .rearm(accepted, &mut memory, 2, &Arc::downgrade(&target))
            .unwrap()
        else {
            panic!("still waiting")
        };
        assert_eq!(v.seek(duplicate, 0, 1), Err(Errno(11)));
        if remove_destination {
            memory.unmap(address + 2, PAGE_SIZE).unwrap();
        }
        page.finish();
        assert!(wait.signal.ready());
        let expected = if remove_destination { 2 } else { 8 };
        assert!(
            matches!(direct.resume(wait, &mut memory), IoAttempt::Complete(Ok(n)) if n == expected)
        );
        assert_eq!(
            direct.completed.get(),
            1,
            "IO completion must not be accounted twice"
        );
        assert_eq!(memory.read_array::<2>(address).unwrap(), *b"ab");
        if !remove_destination {
            assert_eq!(memory.read_array::<8>(address).unwrap(), *b"abcdefgh");
        }
        assert_eq!(
            v.seek(fd, 0, 1),
            Ok(0),
            "copy retry never resolves the reused FD"
        );
        assert_eq!(
            v.seek(duplicate, 0, 1),
            Ok(expected),
            "only the copied prefix advances the original OFD"
        );
    }
}

#[test]
fn proc_cgroup_and_mqueue_reads_commit_only_copied_bytes_and_wake_original_position_waiters() {
    struct Target;
    impl IoWake for Target {
        fn wake_io(&self, _: &Arc<IoSignal>) {}
    }
    let target: Arc<dyn IoWake> = Arc::new(Target);
    for kind in 0..4 {
        for cancel in [false, true] {
            let mut v = trames_vfs::Vfs::default();
            v.set_runtime_info(
                1,
                trames_vfs::RuntimeInfo {
                    processes: vec![trames_vfs::ProcessInfo {
                        pid: 1,
                        tgid: 1,
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            );
            let fd = match kind {
                0 => v.open_at(-100, b"/proc/sys/kernel/hostname", 0, 0).unwrap(),
                1 => v.open_at(-100, b"/proc/self/mountinfo", 0, 0).unwrap(),
                2 => {
                    v.mkdir_at(-100, b"/sys/fs/cgroup/copy-position", 0o755)
                        .unwrap();
                    v.open_at(
                        -100,
                        b"/sys/fs/cgroup/copy-position/cgroup.events",
                        trames_vfs::O_NONBLOCK,
                        0,
                    )
                    .unwrap()
                }
                _ => v
                    .mq_open(
                        b"copy-position",
                        0x40 | 2 | trames_vfs::O_NONBLOCK,
                        0o600,
                        Some([2, 128]),
                    )
                    .unwrap(),
            };
            let expected = v.pread(fd, 8, 0).unwrap();
            assert!(expected.len() > 2);
            let duplicate = v.dup(fd, 0, false).unwrap();
            let original = v
                .shared_files()
                .lookup(fd)
                .unwrap()
                .unwrap()
                .file_target()
                .unwrap();
            let paths = v.path_queries();
            let command = || trames_vfs::FileCommand::Read {
                count: 8,
                offset: None,
            };
            let trames_vfs::FileOutcome::Complete(reply) =
                trames_vfs::FileWork::new(&paths, original.clone(), command()).run()
            else {
                panic!("resident original control read");
            };
            assert!(matches!(&reply.result, Ok(trames_vfs::FileValue::Read(_))));
            let mut copy = FileCopyout::new(&FileOutput::Scalar(0x10ffe), reply.result);
            let mut memory = Memory::default();
            memory.map(0x10000, PAGE_SIZE, Permissions::RW).unwrap();
            let page = install(&mut memory, 0x11000);
            assert_eq!(copy.progress(&mut memory).unwrap_err().address, 0x11000);
            assert_eq!(v.seek(duplicate, 0, 1), Err(Errno(11)));
            let trames_vfs::FileOutcome::Waiting(next) =
                trames_vfs::FileWork::new(&paths, original, command()).run()
            else {
                panic!("second read waits even with O_NONBLOCK");
            };
            let signal = IoSignal::new(1, Arc::downgrade(&target));
            let _sources = next.wait_sources(&signal).unwrap();
            signal.reset();
            v.import_file(b"/replacement", b"replacement".to_vec())
                .unwrap();
            v.shared_files().close_range(fd, fd, 0, 1).unwrap();
            assert_eq!(v.open_at(-100, b"/replacement", 0, 0).unwrap(), fd);
            let copied = if cancel {
                drop(copy);
                2
            } else {
                page.finish();
                assert_eq!(copy.progress(&mut memory), Ok(Ok(expected.len() as u64)));
                drop(copy);
                expected.len()
            };
            assert!(
                signal.ready(),
                "the original position gate wakes without polling"
            );
            assert_eq!(v.seek(duplicate, 0, 1), Ok(copied as u64));
            assert_eq!(v.seek(fd, 0, 1), Ok(0), "output cannot advance a reused FD");
            let remaining = v.pread(duplicate, 8, copied as u64).unwrap();
            let trames_vfs::FileOutcome::Complete(reply) = next.run() else {
                panic!("original gate released");
            };
            assert_eq!(reply.result.unwrap().into_bytes().unwrap(), remaining);
            assert_eq!(
                v.seek(duplicate, 0, 1),
                Ok((copied + remaining.len()) as u64)
            );
        }
    }
}

#[test]
fn epoll_output_page_wait_keeps_original_events_across_oneshot_and_epoll_fd_reuse() {
    struct Target;
    impl IoWake for Target {
        fn wake_io(&self, _: &Arc<IoSignal>) {}
    }
    let target: Arc<dyn IoWake> = Arc::new(Target);
    let mut v = trames_vfs::Vfs::default();
    let event = v.eventfd(1, 0).unwrap();
    let epoll = v.epoll_create(0).unwrap();
    v.epoll_ctl(epoll, 1, event, 1 | 0x4000_0000, 55).unwrap();
    let mut memory = Memory::default();
    memory.map(0x10000, 2 * PAGE_SIZE, Permissions::RW).unwrap();
    let args = [epoll as u64, 0x10ffe, 1, 0, 0, 0];
    let accepted = Arc::new(
        crate::RetainedWait::prepare_worker(&v.direct_descriptors(), &memory, 22, args, None)
            .unwrap()
            .unwrap(),
    );
    memory.unmap(0x11000, PAGE_SIZE).unwrap();
    let page = install(&mut memory, 0x11000);
    let direct = DirectSyscalls::new(v.direct_descriptors());
    let IoAttempt::Blocked(wait) = direct.start_retained_poll(
        accepted,
        args,
        &mut memory,
        1,
        &Arc::downgrade(&target),
        None,
    ) else {
        panic!("accepted epoll output releases its CPU slot");
    };
    assert_eq!(wait.interruptible_file_wait(), Some(false));
    assert!(wait.notification_external());
    assert_eq!(
        wait.wake_deadline(),
        None,
        "expired epoll deadline cannot poll its missing output page"
    );
    assert_eq!(
        v.epoll_wait(epoll, 1, |_, _| Ok(None)),
        Err(Errno(11)),
        "another consumer waits on the original copy admission"
    );
    memory.write(0x10ffe, b"XY").unwrap();
    v.shared_files().close_range(epoll, epoll, 0, 1).unwrap();
    assert_eq!(v.epoll_create(0).unwrap(), epoll);
    v.epoll_ctl(epoll, 1, event, 1, 99).unwrap();
    page.finish();
    assert!(matches!(
        direct.resume(wait, &mut memory),
        IoAttempt::Complete(Ok(1))
    ));
    assert_eq!(memory.read_array::<2>(0x10ffe).unwrap(), *b"XY");
    assert_eq!(
        memory
            .read_array::<8>(0x10ffe + crate::epoll_abi::DATA)
            .unwrap(),
        55u64.to_le_bytes()
    );
    assert_eq!(
        v.epoll_wait(epoll, 1, |_, _| Ok(None)).unwrap(),
        vec![(1, 99)],
        "new epoll was never sampled by the old copy"
    );
    assert_eq!(direct.completed.get(), 1);
}

#[test]
fn poll_timeout_output_page_wait_preserves_prefix_and_the_original_ready_result() {
    struct Target;
    impl IoWake for Target {
        fn wake_io(&self, _: &Arc<IoSignal>) {}
    }
    let target: Arc<dyn IoWake> = Arc::new(Target);
    let mut v = trames_vfs::Vfs::default();
    let event = v.eventfd(1, 0).unwrap();
    let mut memory = Memory::default();
    memory.map(0x10000, 4 * PAGE_SIZE, Permissions::RW).unwrap();
    memory
        .write_array(0x13000, (event as u64 | (1u64 << 32)).to_le_bytes())
        .unwrap();
    memory.write_array(0x10ffc, 1u64.to_le_bytes()).unwrap();
    memory.write_array(0x11004, 0u64.to_le_bytes()).unwrap();
    let args = [0x13000, 1, 0x10ffc, 0, 0, 0];
    let accepted = Arc::new(
        crate::RetainedWait::prepare_worker(&v.direct_descriptors(), &memory, 73, args, None)
            .unwrap()
            .unwrap(),
    );
    memory.unmap(0x11000, PAGE_SIZE).unwrap();
    let page = install(&mut memory, 0x11000);
    let direct = DirectSyscalls::new(v.direct_descriptors());
    let IoAttempt::Blocked(wait) = direct.start_retained_poll(
        accepted,
        args,
        &mut memory,
        1,
        &Arc::downgrade(&target),
        None,
    ) else {
        panic!("final timeout copy retains the already accepted poll result");
    };
    assert_eq!(wait.wake_deadline(), None);
    assert_eq!(memory.read_array::<2>(0x13006).unwrap(), 1u16.to_le_bytes());
    memory.write(0x10ffc, b"KEEP").unwrap();
    v.read(event, 8).unwrap();
    page.finish();
    assert!(matches!(
        direct.resume(wait, &mut memory),
        IoAttempt::Complete(Ok(1))
    ));
    assert_eq!(memory.read_array::<4>(0x10ffc).unwrap(), *b"KEEP");
    assert_eq!(direct.completed.get(), 1);
}

#[test]
fn epoll_control_import_retains_read_fragments_and_resolves_fds_after_the_input_copy() {
    struct Target;
    impl IoWake for Target {
        fn wake_io(&self, _: &Arc<IoSignal>) {}
    }
    let target: Arc<dyn IoWake> = Arc::new(Target);
    for invalid_epoll in [false, true] {
        let mut v = trames_vfs::Vfs::default();
        let event = v.eventfd(1, 0).unwrap();
        let epoll = v.epoll_create(0).unwrap();
        let duplicate = v.dup(epoll, 0, false).unwrap();
        let mut memory = Memory::default();
        memory.map(0x10000, PAGE_SIZE, Permissions::RW).unwrap();
        memory
            .write_array(0x11000 - crate::epoll_abi::DATA, 1u32.to_le_bytes())
            .unwrap();
        let page = install(&mut memory, 0x11000);
        let direct = DirectSyscalls::new(v.direct_descriptors()).with_membership(v.shared_files());
        let args = [
            if invalid_epoll {
                u32::MAX as u64
            } else {
                epoll as u64
            },
            1,
            event as u64,
            0x11000 - crate::epoll_abi::DATA,
            0,
            0,
        ];
        assert_eq!(
            direct.invoke_epoll_control(21, args, &memory),
            None,
            "read input before reporting an invalid epoll descriptor"
        );
        let IoAttempt::Blocked(wait) = direct
            .start_file_call(21, args, &mut memory, 1, &Arc::downgrade(&target))
            .unwrap()
        else {
            panic!("original epoll_ctl import waits for its reached input page");
        };
        memory
            .write_array(0x11000 - crate::epoll_abi::DATA, 4u32.to_le_bytes())
            .unwrap();
        v.shared_files().close_range(epoll, epoll, 0, 1).unwrap();
        assert_eq!(v.epoll_create(0).unwrap(), epoll);
        page.finish();
        memory.write_array(0x11000, 77u64.to_le_bytes()).unwrap();
        let result = direct.resume(wait, &mut memory);
        if invalid_epoll {
            assert!(matches!(result, IoAttempt::Complete(Err(Errno(9)))));
        } else {
            assert!(matches!(result, IoAttempt::Complete(Ok(0))));
            assert_eq!(
                v.epoll_wait(epoll, 1, |_, _| Ok(None)).unwrap(),
                vec![(1, 77)],
                "accepted event mask survives, while later fget reaches the current epoll"
            );
        }
        assert!(v
            .epoll_wait(duplicate, 1, |_, _| Ok(None))
            .unwrap()
            .is_empty());
    }
}

#[test]
fn pread_holds_its_original_ofd_through_copyout_but_fstat_releases_after_snapshot() {
    struct Target;
    impl IoWake for Target {
        fn wake_io(&self, _: &Arc<IoSignal>) {}
    }
    let target: Arc<dyn IoWake> = Arc::new(Target);
    for stat in [false, true] {
        for cancel in [false, true] {
            let mut v = trames_vfs::Vfs::default();
            v.import_file(b"/original", b"abcdefgh".to_vec()).unwrap();
            v.import_file(b"/replacement", b"other".to_vec()).unwrap();
            let fd = v.open_at(-100, b"/original", 2, 0).unwrap();
            let lock = v.normalize_ofd_lock(fd, 1, 0, 0, 0).unwrap();
            v.retain_record_lock(fd, lock).unwrap().try_lock().unwrap();
            let peer = v.open_at(-100, b"/original", 2, 0).unwrap();
            let lock = v.normalize_ofd_lock(peer, 1, 0, 0, 0).unwrap();
            let competitor = v.retain_record_lock(peer, lock).unwrap();
            assert_eq!(competitor.try_lock(), Err(Errno(11)));
            let original = v
                .shared_files()
                .lookup(fd)
                .unwrap()
                .unwrap()
                .file_target()
                .unwrap();
            let command = if stat {
                trames_vfs::FileCommand::Stat
            } else {
                trames_vfs::FileCommand::Read {
                    count: 8,
                    offset: Some(0),
                }
            };
            let outcome = trames_vfs::FileWork::new(&v.path_queries(), original, command).run();
            assert!(matches!(&outcome, trames_vfs::FileOutcome::Complete(_)));
            v.close(fd).unwrap();
            assert_eq!(v.open_at(-100, b"/replacement", 0, 0).unwrap(), fd);
            let result = Arc::new(FileResult::default());
            result.complete(outcome);
            let (mut memory, page, address) = destination();
            let direct = DirectSyscalls::default();
            let (number, args, output) = if stat {
                (
                    80,
                    [fd as u64, address, 0, 0, 0, 0],
                    FileOutput::Stat(address),
                )
            } else {
                (
                    67,
                    [fd as u64, address, 8, 0, 0, 0],
                    FileOutput::Scalar(address),
                )
            };
            let attempt = direct.start_retained_file(
                FilePending::new(result, output, None),
                number,
                args,
                &mut memory,
                1,
                &Arc::downgrade(&target),
            );
            let IoAttempt::Blocked(wait) = attempt else {
                panic!("accepted output must wait for its second page")
            };
            assert_eq!(
                competitor.try_lock(),
                if stat { Ok(()) } else { Err(Errno(11)) },
                "Linux drops fstat's FD before user copy, and pread's FD afterward"
            );
            if cancel {
                drop(wait);
            } else {
                page.finish();
                assert!(
                    matches!(direct.resume(wait, &mut memory), IoAttempt::Complete(Ok(n)) if n == if stat { 0 } else { 8 })
                );
                if stat {
                    assert_eq!(
                        memory.read_array::<8>(address + 48).unwrap(),
                        8u64.to_le_bytes()
                    );
                } else {
                    assert_eq!(memory.read_array::<8>(address).unwrap(), *b"abcdefgh");
                }
            }
            assert_eq!(
                competitor.try_lock(),
                Ok(()),
                "completion and cancellation release only the original OFD lease"
            );
        }
    }
}

#[test]
fn ordinary_path_outputs_keep_the_accepted_result_across_unlink_and_fd_reuse() {
    struct Target;
    impl IoWake for Target {
        fn wake_io(&self, _: &Arc<IoSignal>) {}
    }
    let target: Arc<dyn IoWake> = Arc::new(Target);
    for number in [78, 79, 80, 291] {
        let mut v = trames_vfs::Vfs::default();
        v.import_file(b"/original", b"abcdefgh".to_vec()).unwrap();
        v.symlink_at(b"accepted-target", -100, b"/link").unwrap();
        let fd = v.open_at(-100, b"/original", 0, 0).unwrap();
        let direct = DirectSyscalls::default().with_paths(v.path_queries());
        let (mut memory, page, address) = destination();
        memory.write(0x10100, b"/link\0").unwrap();
        memory.write(0x10120, b"/original\0").unwrap();
        let args = match number {
            78 => [(-100i64) as u64, 0x10100, address, (1u64 << 32) + 8, 0, 0],
            79 => [(-100i64) as u64, 0x10120, address, 0, 0, 0],
            80 => [fd as u64, address, 0, 0, 0, 0],
            291 => [fd as u64, 0, 0x1000, 0x7ff, address, 0],
            _ => unreachable!(),
        };
        assert_eq!(
            direct.invoke_path(number, args, &mut memory),
            None,
            "syscall {number}"
        );
        assert_eq!(direct.completed.get(), 1);
        if number == 78 {
            v.unlink_at(-100, b"/link", false).unwrap();
            v.symlink_at(b"replacement", -100, b"/link").unwrap();
        } else {
            v.close(fd).unwrap();
            v.unlink_at(-100, b"/original", false).unwrap();
            v.import_file(b"/original", b"other".to_vec()).unwrap();
            assert_eq!(v.open_at(-100, b"/original", 0, 0).unwrap(), fd);
        }
        let attempt = direct
            .start_prepared_file(number, args, &mut memory, 1, &Arc::downgrade(&target))
            .unwrap();
        let IoAttempt::Blocked(wait) = attempt else {
            panic!("original output must still be waiting")
        };
        page.finish();
        assert!(
            matches!(direct.resume(wait, &mut memory), IoAttempt::Complete(Ok(n)) if n == if number == 78 { 8 } else { 0 })
        );
        assert_eq!(direct.completed.get(), 1);
        if number == 78 {
            assert_eq!(memory.read_array::<8>(address).unwrap(), *b"accepted");
        } else {
            let offset = if number == 291 { 40 } else { 48 };
            assert_eq!(
                memory.read_array::<8>(address + offset).unwrap(),
                8u64.to_le_bytes()
            );
        }
    }
}

#[test]
fn readlink_rejects_nonpositive_int_lengths_before_importing_the_path() {
    let v = trames_vfs::Vfs::default();
    let direct = DirectSyscalls::default().with_paths(v.path_queries());
    let mut memory = Memory::default();
    for raw in [0, 1u64 << 32, u32::MAX as u64, 0x80000000] {
        assert_eq!(
            direct.invoke_path(78, [(-100i64) as u64, 0, 0, raw, 0, 0], &mut memory),
            Some(Err(Errno(22)))
        );
    }
}

#[test]
fn ready_local_work_keeps_its_original_output_through_copyout_wait_and_fd_reuse() {
    struct Wake;
    impl IoWake for Wake {
        fn wake_io(&self, _: &Arc<IoSignal>) {}
    }
    let mut vfs = trames_vfs::Vfs::default();
    vfs.import_file(b"/data", b"abcd".to_vec()).unwrap();
    let fd = vfs.open_at(-100, b"/data", 0, 0).unwrap();
    let duplicate = vfs.dup(fd, 0, false).unwrap();
    let original = vfs
        .shared_files()
        .lookup(fd)
        .unwrap()
        .unwrap()
        .file_target()
        .unwrap();
    let work = trames_vfs::FileWork::new(
        &vfs.path_queries(),
        original,
        trames_vfs::FileCommand::Read {
            count: 4,
            offset: None,
        },
    );
    assert!(!work.waiting() && !work.host_work());
    let direct = DirectSyscalls::new(vfs.direct_descriptors());
    let (mut memory, page, address) = destination();
    let target: Arc<dyn IoWake> = Arc::new(Wake);
    let args = [fd as u64, address, 4, 0, 0, 0];
    let IoAttempt::Blocked(pending) = direct.submit_file_work(
        work,
        FileOutput::Scalar(address),
        63,
        args,
        &mut memory,
        1,
        &Arc::downgrade(&target),
    ) else {
        panic!("original output must wait");
    };
    assert_eq!(direct.file_completed(), 1);
    assert_eq!(memory.read_array::<2>(address).unwrap(), *b"ab");
    vfs.close(fd).unwrap();
    let replacement = vfs.open_at(-100, b"/data", 2, 0).unwrap();
    assert_eq!(replacement, fd);
    assert_eq!(vfs.write(replacement, b"WXYZ"), Ok(4));
    memory.write(address, b"!!").unwrap();
    page.finish();
    assert!(matches!(
        direct.resume(pending, &mut memory),
        IoAttempt::Complete(Ok(4))
    ));
    assert_eq!(memory.read_array::<4>(address).unwrap(), *b"!!cd");
    assert_eq!(vfs.seek(duplicate, 0, 1), Ok(4));
    assert_eq!(
        direct.file_completed(),
        1,
        "the accepted operation never replays"
    );
}
