// SPDX-License-Identifier: GPL-3.0-or-later
//! Actual private-volume objects and WAL, with explicit scheduling of the
//! same packet boundary used by the board. No mock VFS or syscall path.
use super::*;
use crate::{
    resource_io,
    storage::{
        resource_tests::{physical::Local, Store as Volume},
        LogFile,
    },
    FileCommand, FileOutcome, FileTarget, FileValue, FileWork, Vfs, AT_FDCWD,
};
use alloc::{collections::VecDeque, vec};
use core::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Mutex;
use trames_shared::ResourceWait;

struct PacketWork {
    header: Packet,
    bytes: Vec<u8>,
    owner: Arc<Submission>,
}
struct Board {
    local: Local,
    active: AtomicBool,
    saturated: AtomicBool,
    work: Mutex<VecDeque<PacketWork>>,
}
impl Channel for Board {
    fn async_pages(&self) -> bool {
        self.active.load(Relaxed)
    }
    fn async_writes(&self) -> bool {
        self.async_pages()
    }
    fn max_write_payload(&self) -> usize {
        MAX_WRITE
    }
    fn max_payload(&self) -> usize {
        PAYLOAD
    }
    fn exchange(&self, request: Request, payload: Payload<'_>) -> Result<[u64; 3]> {
        let mut tmp;
        let data = match payload {
            Payload::None => &mut [][..],
            Payload::Read(out) | Payload::Exchange(out) => out,
            Payload::Write(input) => {
                tmp = input.to_vec();
                &mut tmp
            }
        };
        let mut packet = Packet {
            request,
            length: data.len() as u64,
            ..Default::default()
        };
        self.local.0.submit(&mut packet, data);
        if packet.error == 0 {
            Ok(packet.reply)
        } else {
            Err(Errno(packet.error as u32))
        }
    }
    fn submit(
        &self,
        request: Request,
        input: &[u8],
        owner: Arc<Submission>,
    ) -> core::result::Result<(), Arc<Submission>> {
        assert!(self.active.load(Relaxed), "request after device quiescence");
        if self.saturated.load(Relaxed) {
            return Err(self.work.lock().unwrap().front().unwrap().owner.clone());
        }
        let mut bytes = input.to_vec();
        bytes.resize(owner.length(), 0);
        self.work.lock().unwrap().push_back(PacketWork {
            header: Packet {
                request,
                length: owner.length() as u64,
                ..Default::default()
            },
            bytes,
            owner,
        });
        Ok(())
    }
}
impl Board {
    fn first(&self) -> Option<u64> {
        self.work
            .lock()
            .unwrap()
            .front()
            .map(|w| w.header.request.op)
    }
    fn complete(&self, op: u64, transfer: Result<usize>) -> Request {
        let PacketWork {
            mut header,
            mut bytes,
            owner,
        } = self.work.lock().unwrap().pop_front().unwrap();
        assert_eq!(header.request.op, op);
        assert!(!owner.ready());
        match transfer {
            Ok(n) => {
                let original = header.length;
                header.length = original.min(n as u64);
                self.local.0.submit(&mut header, &mut bytes);
                if op != REMOVE || header.error != 2 {
                    assert_eq!(header.error, 0);
                }
                header.length = original;
            }
            Err(error) => header.error = error.0 as u64,
        }
        if matches!(op, WRITE | WRITE_ONCE | WRITE_AT) {
            bytes.fill(0xcc)
        }
        assert!(owner.complete(header, &bytes));
        assert!(!owner.ready());
        assert!(!owner.complete(header, &bytes));
        owner.wake();
        owner.wake();
        assert!(owner.ready());
        header.request
    }
}
fn fixture() -> (Volume, Arc<Board>, Vfs, u32, FileTarget) {
    let dir = Volume::new();
    {
        let mut native = Vfs::open_disk(&dir.0, Default::default()).unwrap();
        native.import_file(b"/file", b"base".to_vec()).unwrap();
        native.sync().unwrap();
    }
    let board = Arc::new(Board {
        local: Local(Device::open(&dir.0, None, false).unwrap()),
        active: AtomicBool::new(false),
        saturated: AtomicBool::new(false),
        work: Default::default(),
    });
    let provider = Remote::attach(board.clone(), false).unwrap();
    let mut v = Vfs::open_store(Box::new(provider), Default::default()).unwrap();
    let fd = v.open_at(AT_FDCWD, b"/file", 2 | 0x400, 0).unwrap();
    let target = v
        .shared_files()
        .lookup(fd)
        .unwrap()
        .unwrap()
        .file_target()
        .unwrap();
    board.active.store(true, Relaxed);
    (dir, board, v, fd, target)
}
fn waiting(outcome: FileOutcome) -> FileWork {
    let FileOutcome::Waiting(work) = outcome else {
        panic!("expected a parked file operation")
    };
    assert!(work.waiting());
    work
}
fn count(outcome: FileOutcome) -> u64 {
    let FileOutcome::Complete(reply) = outcome else {
        panic!("expected completion")
    };
    let FileValue::Count(n) = reply.result.unwrap() else {
        panic!("expected a byte count")
    };
    n
}
fn write(bytes: Vec<u8>) -> FileCommand {
    FileCommand::Write {
        bytes,
        offset: None,
    }
}
fn drain(board: &Board, mut result: FileOutcome) -> (u64, Vec<u64>) {
    let mut ops = Vec::new();
    let mut interruptible = Vec::new();
    while let FileOutcome::Waiting(work) = result {
        let op = board.first().expect("a typed device wait");
        assert!(ops.len() < 64, "re-issued operation {ops:?}");
        let submitted = work.interruptible_wait();
        board.complete(op, Ok(usize::MAX));
        ops.push(op);
        assert!(work.ready());
        let completed = work.interruptible_wait();
        if submitted || completed {
            interruptible.push((op, submitted, completed));
        }
        result = work.run();
    }
    // Drain all replies before failing so teardown never waits on this mock.
    if !interruptible.is_empty() {
        board.active.store(false, Relaxed);
        panic!("interruptible device ops (op, submitted, completed): {interruptible:?}");
    }
    (count(result), ops)
}

#[test]
fn append_survives_close_reuse_and_abandonment_on_either_side_of_a_short_reply() {
    for mode in 0..3 {
        let (_volume, board, mut v, fd, target) = fixture();
        let other = v.open_at(AT_FDCWD, b"/file", 2 | 0x400, 0).unwrap();
        let first = waiting(FileWork::run_owned(
            &mut v,
            target.clone(),
            write(b"abcd".to_vec()),
        ));
        assert!(!first.interruptible_wait());
        let next = v
            .shared_files()
            .lookup(other)
            .unwrap()
            .unwrap()
            .file_target()
            .unwrap();
        let second = waiting(FileWork::run_owned(&mut v, next, write(b"next".to_vec())));
        assert!(!second.ready());
        v.close(fd).unwrap();
        assert_eq!(v.eventfd(9, 0).unwrap(), fd);
        let mut first = Some(first);
        if mode == 1 {
            drop(first.take())
        }
        assert!(target.0.open.file_position.busy());
        assert_eq!(board.complete(WRITE_ONCE, Ok(2)).args[0], 4);
        if let Some(work) = first {
            assert!(!work.interruptible_wait());
            if mode == 0 {
                assert_eq!(count(work.run()), 2)
            } else {
                drop(work)
            }
        }
        assert_eq!(target.0.open.file_position.snapshot(), 6);
        assert!(!target.0.open.file_position.busy());
        assert!(second.ready());
        let second = waiting(second.run());
        assert_eq!(board.complete(WRITE_AT, Ok(4)).args[0], 6);
        assert_eq!(count(second.run()), 4);
        board.active.store(false, Relaxed);
        assert_eq!(v.pread(other, 32, 0).unwrap(), b"baseabnext");
        assert_eq!(v.read(fd, 8).unwrap(), 9u64.to_le_bytes());
        assert!(board.first().is_none());
    }
}

#[test]
fn a_large_write_keeps_one_handle_and_returns_only_the_last_confirmed_byte() {
    let (_dir, board, mut v, fd, target) = fixture();
    let start = board.local.0.open_handles();
    let input: Vec<_> = (0..(MAX_WRITE * 2 + 37)).map(|i| (i % 251) as u8).collect();
    let work = waiting(FileWork::run_owned(
        &mut v,
        target.clone(),
        write(input.clone()),
    ));
    assert_eq!(board.work.lock().unwrap()[0].bytes.len(), MAX_WRITE);
    assert_eq!(
        board.complete(WRITE_ONCE, Ok(MAX_WRITE)).args,
        [4, RETAIN_WRITER, 0]
    );
    assert_eq!(board.local.0.open_handles(), start + 1);
    let work = waiting(work.run());
    let full = board.complete(WRITE_AT, Ok(MAX_WRITE));
    assert_ne!(full.handle, 0);
    assert_eq!(full.args[0], (4 + MAX_WRITE) as u64);
    let work = waiting(work.run());
    let tail = board.complete(WRITE_AT, Ok(11));
    assert_eq!(tail.handle, full.handle);
    assert_eq!(tail.args[0], (4 + MAX_WRITE * 2) as u64);
    let written = MAX_WRITE * 2 + 11;
    assert_eq!(count(work.run()), written as u64);
    assert!(board.first().is_none());
    assert_eq!(target.0.open.file_position.snapshot(), (written + 4) as u64);
    board.active.store(false, Relaxed);
    assert_eq!(v.pread(fd, input.len(), 4).unwrap(), input[..written]);
    v.close(fd).unwrap();
    assert_eq!(board.local.0.open_handles(), start + 1);
    drop(target);
    assert_eq!(board.local.0.open_handles(), start);
}

#[test]
fn private_volume_quota_returns_the_same_prefix_with_and_without_the_queue() {
    for queued in [false, true] {
        let (_dir, board, mut v, fd, target) = fixture();
        board.active.store(false, Relaxed);
        v.set_storage_limits(crate::StorageLimits {
            file_bytes: 6001,
            nodes: 100,
        })
        .unwrap();
        let bytes = vec![0x5a; 16384];
        if queued {
            board.active.store(true, Relaxed);
            let (n, ops) = drain(
                &board,
                FileWork::run_owned(&mut v, target, write(bytes.clone())),
            );
            assert_eq!(ops, [WRITE_ONCE]);
            assert_eq!(n, 5997);
            board.active.store(false, Relaxed);
        } else {
            assert_eq!(v.write(fd, &bytes), Ok(5997));
        }
        assert_eq!(v.allocated_bytes(), 6001);
        assert_eq!(v.write(fd, b"x"), Err(Errno(28)));
        assert_eq!(v.pread(fd, bytes.len(), 4).unwrap(), bytes[..5997]);
    }
}

#[test]
fn a_short_range_updates_only_confirmed_bytes_of_resident_shared_pages() {
    let (_dir, board, mut v, fd, _) = fixture();
    board.active.store(false, Relaxed);
    let input = vec![0x42; PAYLOAD * 4];
    let mut expected = vec![0xa9; PAYLOAD * 4];
    let writer = v.open_at(AT_FDCWD, b"/file", 2, 0).unwrap();
    v.pwrite(writer, &expected, 0).unwrap();
    let pages = v
        .mapping_pages(fd, 0, expected.len() as u64, true, true)
        .unwrap();
    for page in &pages {
        let mut byte = [0];
        page.read(0, &mut byte).unwrap();
        assert_eq!(byte, [0xa9]);
    }
    let target = v
        .shared_files()
        .lookup(writer)
        .unwrap()
        .unwrap()
        .file_target()
        .unwrap();
    board.active.store(true, Relaxed);
    let work = waiting(FileWork::run_owned(
        &mut v,
        target,
        FileCommand::Write {
            bytes: input.clone(),
            offset: Some(7),
        },
    ));
    let written = PAYLOAD * 2 + 35;
    board.complete(WRITE_ONCE, Ok(written));
    assert_eq!(count(work.run()), written as u64);
    board.active.store(false, Relaxed);
    expected[7..7 + written].copy_from_slice(&input[..written]);
    let mut actual = vec![0; expected.len()];
    for (page, chunk) in pages.iter().zip(actual.chunks_mut(PAYLOAD)) {
        page.read(0, chunk).unwrap();
    }
    assert_eq!(actual, expected);
    assert_eq!(v.pread(fd, expected.len(), 0).unwrap(), expected);
}

#[test]
fn last_close_during_first_write_releases_the_returned_handle_even_when_abandoned() {
    for fail in [false, true] {
        let (_dir, board, mut v, fd, target) = fixture();
        let start = board.local.0.open_handles();
        let work = waiting(FileWork::run_owned(
            &mut v,
            target,
            write(vec![0xa1; 10000]),
        ));
        v.close(fd).unwrap();
        drop(work);
        assert_eq!(v.eventfd(3, 0).unwrap(), fd);
        board.complete(WRITE_ONCE, if fail { Err(Errno(28)) } else { Ok(5317) });
        assert_eq!(board.local.0.open_handles(), start);
        assert!(board.first().is_none());
        board.active.store(false, Relaxed);
        let next = v.open_at(AT_FDCWD, b"/file", 0, 0).unwrap();
        let bytes = v.read(next, 11000).unwrap();
        assert_eq!(&bytes[..4], b"base");
        assert_eq!(bytes[4..], vec![0xa1; if fail { 0 } else { 5317 }]);
        assert_eq!(v.read(fd, 8).unwrap(), 3u64.to_le_bytes());
    }
}

#[test]
fn failure_after_one_packet_exposes_only_the_confirmed_prefix_and_fsync_is_ordered() {
    let (volume, board, mut v, fd, target) = fixture();
    let work = waiting(FileWork::run_owned(
        &mut v,
        target.clone(),
        write(vec![42; MAX_WRITE + 19]),
    ));
    assert_eq!(board.complete(WRITE_ONCE, Ok(MAX_WRITE)).args[0], 4);
    let work = waiting(work.run());
    assert_eq!(
        board.complete(WRITE_AT, Err(Errno(28))).args[0],
        4 + MAX_WRITE as u64
    );
    assert_eq!(count(work.run()), MAX_WRITE as u64);
    assert_eq!(target.0.open.file_position.snapshot(), 4 + MAX_WRITE as u64);
    let (n, ops) = drain(
        &board,
        FileWork::run_owned(
            &mut v,
            target.clone(),
            FileCommand::Sync { data_only: false },
        ),
    );
    assert_eq!(n, 0);
    assert_eq!(ops[0], SYNC);
    assert!(
        ops.iter().position(|op| *op == WRITE).unwrap()
            < ops.iter().rposition(|op| *op == SYNC).unwrap()
    );
    assert_eq!(ops.iter().filter(|op| **op == SYNC).count(), 2);
    board.active.store(false, Relaxed);
    v.close(fd).unwrap();
    drop((target, v, board));
    let mut v = Vfs::open_disk(&volume.0, Default::default()).unwrap();
    let reopened = v.open_at(AT_FDCWD, b"/file", 0, 0).unwrap();
    let bytes = v.read(reopened, MAX_WRITE + 64).unwrap();
    assert_eq!(&bytes[..4], b"base");
    assert_eq!(bytes[4..], vec![42; MAX_WRITE]);
}

#[test]
fn dirty_mapping_does_not_reinstall_the_snapshot_over_a_new_store() {
    let (_volume, board, mut v, fd, target) = fixture();
    let pages = v.mapping_pages(fd, 0, 4096, true, true).unwrap();
    assert!(matches!(
        pages[0].write(0, b"ABCD"),
        Err(trames_memory::MemoryError::Pending(_))
    ));
    board.complete(READ_ONCE, Ok(4));
    pages[0].write(0, b"ABCD").unwrap();
    let first = waiting(FileWork::run_owned(
        &mut v,
        target.clone(),
        FileCommand::Sync { data_only: true },
    ));
    assert_eq!(board.first(), Some(WRITE_ONCE));
    pages[0].write(0, b"NE").unwrap();
    assert_eq!(board.complete(WRITE_ONCE, Ok(2)).args[0], 0);
    let second = waiting(first.run());
    assert_eq!(board.complete(WRITE_ONCE, Ok(2)).args[0], 2);
    let (_, ops) = drain(&board, second.run());
    assert_eq!(ops[0], SYNC_ONCE);
    let mut bytes = [0; 4];
    pages[0].read(0, &mut bytes).unwrap();
    assert_eq!(&bytes, b"NECD");
    let (_, ops) = drain(
        &board,
        FileWork::run_owned(&mut v, target, FileCommand::Sync { data_only: true }),
    );
    assert_eq!(ops[0], WRITE_ONCE);
    board.active.store(false, Relaxed);
    assert_eq!(v.pread(fd, 4, 0).unwrap(), b"NECD");
}

#[test]
fn journal_orders_short_packets_retries_only_the_missing_suffix_and_keeps_a_newer_barrier_dirty() {
    let (_dir, board, v, _, _) = fixture();
    let provider = Remote::attach(board.clone(), false).unwrap();
    let (file, at) = provider.open_journal(false).unwrap();
    let mut log = LogFile::new(file);
    log.positioned(at, true).unwrap();
    let append = |log: &mut LogFile, bytes: &[u8]| {
        let _scope = resource_io::Scope::enter();
        log.enqueue(&mut bytes.to_vec(), None).unwrap()
    };
    let flush = |log: &mut LogFile| {
        let scope = resource_io::Scope::enter();
        let result = log.flush();
        assert_eq!(matches!(result, Err(Errno(11))), scope.finish().is_some());
        result
    };
    let end = append(&mut log, b"abcde");
    assert_eq!(append(&mut log, b"fg"), end + 2);
    board.complete(WRITE, Ok(2));
    assert_eq!(flush(&mut log), Err(Errno(11)));
    assert_eq!(board.work.lock().unwrap()[0].bytes, b"cde");
    board.complete(WRITE, Err(Errno(28)));
    assert_eq!(flush(&mut log), Err(Errno(28)));
    assert_eq!(flush(&mut log), Err(Errno(11)));
    assert_eq!(board.work.lock().unwrap()[0].bytes, b"cde");
    board.complete(WRITE, Ok(3));
    assert_eq!(flush(&mut log), Err(Errno(11)));
    assert_eq!(board.work.lock().unwrap()[0].bytes, b"fg");
    board.complete(WRITE, Ok(2));
    assert_eq!(flush(&mut log), Err(Errno(11)));
    assert_eq!(board.first(), Some(SYNC));
    append(&mut log, b"hi");
    board.complete(SYNC, Ok(0));
    assert_eq!(flush(&mut log), Err(Errno(11)));
    assert_eq!(board.work.lock().unwrap()[0].bytes, b"hi");
    board.complete(WRITE, Ok(2));
    assert_eq!(flush(&mut log), Err(Errno(11)));
    board.complete(SYNC, Ok(0));
    assert_eq!(flush(&mut log), Ok(true));
    assert_eq!(flush(&mut log), Ok(false));
    board.active.store(false, Relaxed);
    log.clear().unwrap();
    drop((log, v));
}

#[test]
fn direct_write_keeps_the_position_free_until_the_original_task_accepts_the_device_operation() {
    let (_volume, board, v, fd, target) = fixture();
    let mut epoch = crate::FileEpoch::default();
    let files = epoch.capture(&v, true);
    let fast = files.get(fd).unwrap();
    let mut cache = crate::DiskReadCache::default();
    for size in [1, PAYLOAD, 16381, 16384] {
        assert_eq!(fast.write(&vec![1; size], None, &mut cache), None);
        assert_eq!(fast.write(&vec![2; size], Some(0), &mut cache), None);
    }
    assert_eq!(fast.write(&[], None, &mut cache), Some(Ok(0)));
    assert!(!target.0.open.file_position.busy());
    assert_eq!(target.0.open.file_position.snapshot(), 0);
    assert!(board.first().is_none());
    epoch.finish();
    let paths = v.path_queries();
    let (n, ops) = drain(
        &board,
        FileWork::run_inline(&paths, target.clone(), write(vec![9; 16381])),
    );
    assert_eq!(n, 16381);
    assert_eq!(ops, [WRITE_ONCE]);
    assert_eq!(target.0.open.file_position.snapshot(), 4 + n);
    board.active.store(false, Relaxed);
    assert_eq!(v.pread(fd, 16381, 4).unwrap(), vec![9; 16381]);
}

#[test]
fn a_failed_synchronous_write_never_reissues_data_or_commits_a_speculative_position() {
    for fail_write in [true, false] {
        let (_volume, board, mut v, fd, target) = fixture();
        let work = waiting(FileWork::run_owned(
            &mut v,
            target.clone(),
            FileCommand::WriteSync {
                bytes: b"data".to_vec(),
                offset: None,
                data_only: false,
            },
        ));
        let work = if fail_write {
            board.complete(WRITE_ONCE, Err(Errno(28)));
            work
        } else {
            board.complete(WRITE_ONCE, Ok(4));
            let work = waiting(work.run());
            board.complete(SYNC, Err(Errno(28)));
            work
        };
        let FileOutcome::Complete(reply) = work.run() else {
            panic!("write error was replayed")
        };
        assert!(matches!(reply.result, Err(Errno(28))));
        assert!(board.first().is_none());
        assert!(!target.0.open.file_position.busy());
        assert_eq!(target.0.open.file_position.snapshot(), 0);
        board.active.store(false, Relaxed);
        let expected: &[u8] = if fail_write { b"base" } else { b"basedata" };
        assert_eq!(v.pread(fd, 16, 0).unwrap(), expected);
    }
}

fn journal(board: &Arc<Board>) -> LogFile {
    let provider = Remote::attach(board.clone(), false).unwrap();
    let (file, at) = provider.open_journal(false).unwrap();
    let mut log = LogFile::new(file);
    log.positioned(at, true).unwrap();
    log
}

#[test]
fn full_lanes_defer_wal_publication_and_later_namespace_changes_do_not_consume_writeback_errors() {
    let (_dir, board, mut v, _, target) = fixture();
    let mut log = journal(&board);
    let work = waiting(FileWork::run_owned(&mut v, target, write(b"abcd".to_vec())));
    board.saturated.store(true, Relaxed);
    let scope = resource_io::Scope::enter();
    let end = log.enqueue(&mut b"one".to_vec(), None).unwrap();
    assert!(scope.finish().is_none());
    assert_eq!(log.enqueue(&mut b"two".to_vec(), None), Ok(end + 3));
    let scope = resource_io::Scope::enter();
    assert_eq!(log.flush(), Err(Errno(11)));
    let wait = scope.finish().unwrap();
    assert_eq!(board.work.lock().unwrap().len(), 1);
    board.saturated.store(false, Relaxed);
    board.complete(WRITE_ONCE, Ok(4));
    assert!(wait.wait.ready());
    assert_eq!(count(work.run()), 4);
    let scope = resource_io::Scope::enter();
    assert_eq!(log.flush(), Err(Errno(11)));
    assert!(scope.finish().is_some());
    board.complete(WRITE, Err(Errno(28)));
    assert_eq!(log.enqueue(&mut b"three".to_vec(), None), Ok(end + 8));
    assert_eq!(log.flush(), Err(Errno(28)));
    for bytes in [b"one".as_slice(), b"two", b"three"] {
        let scope = resource_io::Scope::enter();
        assert_eq!(log.flush(), Err(Errno(11)));
        assert!(scope.finish().is_some());
        assert_eq!(board.work.lock().unwrap()[0].bytes, bytes);
        board.complete(WRITE, Ok(bytes.len()));
    }
    board.active.store(false, Relaxed);
    assert_eq!(log.flush(), Ok(true));
    log.clear().unwrap();
}

#[test]
fn uncertain_journal_position_prevents_reset_or_later_publication() {
    let (_dir, board, _v, _, _) = fixture();
    let mut log = journal(&board);
    log.enqueue(&mut b"one".to_vec(), None).unwrap();
    let PacketWork {
        owner,
        mut header,
        bytes,
    } = board.work.lock().unwrap().pop_front().unwrap();
    header.reply[0] = header.length + 1;
    assert!(owner.complete(header, &bytes));
    owner.wake();
    assert_eq!(log.enqueue(&mut b"two".to_vec(), None), Err(Errno(5)));
    assert!(log.failed());
    assert_eq!(log.flush(), Err(Errno(5)));
    assert_eq!(log.clear(), Err(Errno(5)));
    assert_eq!(log.enqueue(&mut b"three".to_vec(), None), Err(Errno(5)));
    assert!(board.first().is_none());
    board.active.store(false, Relaxed);
}

#[test]
fn a_late_sequential_packet_still_has_its_original_handle_after_teardown() {
    let (_dir, board, _v, _, _) = fixture();
    for sync in [true, false] {
        let mut log = journal(&board);
        log.enqueue(&mut b"one".to_vec(), None).unwrap();
        if sync {
            board.complete(WRITE, Ok(3));
            let scope = resource_io::Scope::enter();
            assert_eq!(log.flush(), Err(Errno(11)));
            assert!(scope.finish().is_some());
        }
        drop(log);
        let request = board.complete(if sync { SYNC } else { WRITE }, Ok(usize::MAX));
        let closed = Request {
            handle: request.handle,
            ..Request::new(SYNC)
        };
        assert!(board.exchange(closed, Payload::None).is_err());
    }
    board.active.store(false, Relaxed);
    journal(&board).clear().unwrap();
}

#[test]
fn cancelling_a_first_window_still_releases_its_late_manifest_or_journal_handle() {
    let (dir, board, v, _, _) = fixture();
    let provider = Remote::attach(board.clone(), false).unwrap();
    let original = std::fs::read(dir.0.join("manifest")).unwrap();
    let handles = board.local.0.open_handles();
    for after in [false, true] {
        let mut upload = provider.upload(false).unwrap();
        let scope = resource_io::Scope::enter();
        assert_eq!(
            upload.progress(&vec![1; PAYLOAD + 128], true),
            Err(Errno(11))
        );
        assert!(scope.finish().is_some());
        if after {
            board.complete(REPLACE_MANIFEST, Ok(PAYLOAD));
            assert_eq!(board.local.0.open_handles(), handles + 1);
        }
        drop(upload);
        if !after {
            board.complete(REPLACE_MANIFEST, Ok(PAYLOAD));
        }
        assert_eq!(board.local.0.open_handles(), handles);
        assert!(!dir.0.join("manifest.new").exists());
        assert_eq!(std::fs::read(dir.0.join("manifest")).unwrap(), original);
        let opening = provider.begin_journal(false).unwrap().unwrap();
        if after {
            board.complete(RECORD, Ok(0));
        }
        drop(opening);
        if !after {
            board.complete(RECORD, Ok(0));
        }
        assert_eq!(board.local.0.open_handles(), handles);
    }
    board.active.store(false, Relaxed);
    drop(v);
}

#[test]
fn a_second_filesystem_sync_joins_an_abandoned_multichunk_replacement_before_reset() {
    let (volume, board, mut v, fd, target) = fixture();
    board.active.store(false, Relaxed);
    v.set_xattr(
        fd as i32,
        None,
        true,
        b"user.test",
        Some(&vec![7; 2 * PAYLOAD]),
        0,
    )
    .unwrap();
    board.active.store(true, Relaxed);
    let (written, _) = drain(
        &board,
        FileWork::run_owned(&mut v, target.clone(), write(vec![0x86; 23])),
    );
    assert_eq!(written, 23);
    let first = waiting(FileWork::sync_all(v.path_queries()).queued().run());
    board.complete(SYNC, Ok(0));
    let first = waiting(first.run());
    assert_eq!(board.first(), Some(REPLACE_MANIFEST));
    drop(first);
    let mut result = FileWork::sync_all(v.path_queries()).queued().run();
    let mut cursor = 0;
    let mut resets = 0;
    let mut total = 0;
    let mut windows = 0;
    while let FileOutcome::Waiting(work) = result {
        let op = board.first().expect("one active physical request");
        let request = board.complete(op, Ok(usize::MAX));
        match op {
            REPLACE_MANIFEST => {
                assert_eq!(resets, 0);
                assert_eq!(request.args[1], cursor);
                if windows == 0 {
                    total = request.args[0];
                }
                assert_eq!(total, request.args[0]);
                cursor = (cursor + PAYLOAD as u64).min(total);
                windows += 1;
            }
            SET_LEN => {
                assert_eq!(cursor, total);
                assert_eq!(request.args, [0, JOURNAL_IO, 1]);
                resets += 1;
                assert_eq!(resets, 1);
            }
            SYNC_DIR => {}
            _ => panic!("unexpected repeated sync operation {op}"),
        }
        assert!(work.ready());
        result = work.run();
    }
    assert_eq!(count(result), 0);
    assert!(windows >= 3);
    assert_eq!(cursor, total);
    assert_eq!(resets, 1);
    assert_eq!(
        std::fs::metadata(volume.0.join("manifest.wal"))
            .unwrap()
            .len(),
        0
    );
    assert!(!volume.0.join("manifest.new").exists());
    board.active.store(false, Relaxed);
    v.close(fd).unwrap();
    drop((target, v, board));
    let mut reopened = Vfs::open_disk(&volume.0, Default::default()).unwrap();
    let fd = reopened.open_at(AT_FDCWD, b"/file", 0, 0).unwrap();
    assert_eq!(&reopened.read(fd, 128).unwrap()[4..], &[0x86; 23]);
}

#[test]
fn lost_manifest_acknowledgement_cannot_truncate_or_publish_over_the_previous_journal() {
    let (volume, board, mut v, fd, target) = fixture();
    board.active.store(false, Relaxed);
    v.chmod_fd(fd, 0o647).unwrap();
    board.active.store(true, Relaxed);
    let wal = std::fs::read(volume.0.join("manifest.wal")).unwrap();
    assert!(!wal.is_empty());
    let mut result = FileWork::sync_all(v.path_queries()).queued().run();
    while let FileOutcome::Waiting(work) = result {
        match board.first().unwrap() {
            REPLACE_MANIFEST => {
                board.complete(REPLACE_MANIFEST, Err(Errno(5)));
            }
            SYNC_ONCE => {
                board.complete(SYNC_ONCE, Ok(0));
            }
            op => panic!("operation after uncertain publication: {op}"),
        }
        result = work.run();
    }
    let FileOutcome::Complete(reply) = result else {
        panic!("expected terminal error")
    };
    assert_eq!(reply.result.err(), Some(Errno(5)));
    assert!(board.first().is_none());
    let FileOutcome::Complete(retry) = FileWork::sync_all(v.path_queries()).queued().run() else {
        panic!("uncertain store must not issue another replacement");
    };
    assert_eq!(retry.result.err(), Some(Errno(5)));
    assert_eq!(std::fs::read(volume.0.join("manifest.wal")).unwrap(), wal);
    board.active.store(false, Relaxed);
    drop((target, v, board));
}

#[test]
fn teardown_collects_the_last_issued_packet_before_finishing_the_unissued_manifest_suffix() {
    let (volume, board, mut v, fd, target) = fixture();
    board.active.store(false, Relaxed);
    v.set_xattr(
        fd as i32,
        None,
        true,
        b"user.large",
        Some(&vec![9; 2 * PAYLOAD]),
        0,
    )
    .unwrap();
    board.active.store(true, Relaxed);
    let mut result = FileWork::sync_all(v.path_queries()).queued().run();
    let work = loop {
        let work = waiting(result);
        if board.first() == Some(REPLACE_MANIFEST) {
            break work;
        }
        board.complete(SYNC_ONCE, Ok(0));
        result = work.run();
    };
    drop(work);
    board.active.store(false, Relaxed);
    board.complete(REPLACE_MANIFEST, Ok(PAYLOAD));
    assert!(volume.0.join("manifest.new").exists());
    v.close(fd).unwrap();
    drop((target, v));
    assert!(board.first().is_none());
    assert_eq!(board.local.0.open_handles(), 0);
    assert!(!volume.0.join("manifest.new").exists());
    drop(board);
    Vfs::open_disk(&volume.0, Default::default()).unwrap();
}

#[test]
fn lost_log_reset_does_not_reuse_either_cursor() {
    let (_dir, board, _v, _, _) = fixture();
    let mut log = journal(&board);
    log.enqueue(&mut b"frame".to_vec(), None).unwrap();
    board.complete(WRITE, Ok(5));
    let scope = resource_io::Scope::enter();
    assert_eq!(log.clear(), Err(Errno(11)));
    let wait = scope.finish().unwrap().wait;
    assert!(!wait.ready());
    board.complete(SET_LEN, Err(Errno(5)));
    assert!(wait.ready());
    assert_eq!(log.clear(), Err(Errno(5)));
    assert!(log.failed());
    assert_eq!(log.enqueue(&mut b"later".to_vec(), None), Err(Errno(5)));
    assert!(board.first().is_none());
    board.active.store(false, Relaxed);
}

#[test]
fn async_orphan_batch_syncs_the_objects_directory_once_and_retries_only_failed_work() {
    for failure in [None, Some(REMOVE), Some(SYNC_DIR)] {
        let (volume, board, v, _, target) = fixture();
        let disk = v.fs.borrow().disk.as_ref().unwrap().clone();
        let inodes = 77..93;
        for inode in inodes.clone() {
            drop(disk.create(inode).unwrap());
        }
        let mut inject = failure;
        let mut deleted = Vec::new();
        let mut synced = Vec::new();
        let mut retries = 0;
        loop {
            let scope = resource_io::Scope::enter();
            let result = disk.flush_namespace();
            let Some(wait) = scope.finish() else {
                if result == Err(Errno(5)) {
                    retries += 1;
                    assert_eq!(retries, 1);
                    continue;
                }
                result.unwrap();
                break;
            };
            assert_eq!(result, Err(Errno(11)));
            let op = board.first().unwrap();
            let fail = inject == Some(op)
                && match op {
                    REMOVE => {
                        deleted.len() == 5
                            && matches!(
                                decode(board.work.lock().unwrap()[0].header.request.key),
                                Ok(Key::Data(_))
                            )
                    }
                    SYNC_DIR => deleted.len() == inodes.clone().count(),
                    _ => false,
                };
            if fail {
                inject = None;
                board.complete(op, Err(Errno(5)));
            } else {
                let request = board.complete(op, Ok(usize::MAX));
                match op {
                    REMOVE => {
                        if let Key::Data(ino) = decode(request.key).unwrap() {
                            deleted.push(ino);
                        }
                    }
                    SYNC_DIR if request.args[0] == 1 => synced.push(deleted.len()),
                    _ => (),
                }
            }
            assert!(wait.wait.ready());
        }
        assert!(inject.is_none());
        assert_eq!(retries, usize::from(failure.is_some()));
        deleted.sort_unstable();
        assert_eq!(deleted, inodes.clone().collect::<Vec<_>>());
        if failure == Some(REMOVE) {
            assert_eq!(synced, [0, 5, inodes.clone().count()]);
        } else {
            assert_eq!(synced, [0, inodes.clone().count()]);
        }
        assert!(inodes.clone().all(|ino| !disk.objects.contains(ino)));
        board.active.store(false, Relaxed);
        drop((target, disk, v, board));
        Vfs::open_disk(&volume.0, Default::default()).unwrap();
    }
}

#[test]
fn inode_reuse_joins_removal_and_retries_only_the_failed_physical_key() {
    let (_dir, board, v, _, _) = fixture();
    let disk = v.fs.borrow().disk.as_ref().unwrap().clone();
    let inode = 77;
    drop(disk.create(inode).unwrap());
    assert!(disk.objects.contains(inode));
    let mut creation = crate::storage::Creation::default();
    let mut attempt = || {
        let scope = resource_io::Scope::enter();
        let result = creation.create(&disk, inode, None);
        (result, scope.finish())
    };
    for _ in 0..2 {
        let (result, wait) = attempt();
        assert!(matches!(result, Err(Errno(11))) && wait.is_some());
        assert_eq!(board.work.lock().unwrap().len(), 1);
    }
    assert_eq!(board.complete(REMOVE, Ok(0)).key, encode(Key::Grant(inode)));
    assert!(attempt().1.is_some());
    assert_eq!(
        board.complete(REMOVE, Err(Errno(5))).key,
        encode(Key::Data(inode))
    );
    let (result, wait) = attempt();
    assert!(matches!(result, Err(Errno(5))) && wait.is_none());
    assert!(disk.objects.contains(inode));
    assert!(attempt().1.is_some());
    assert_eq!(board.complete(REMOVE, Ok(0)).key, encode(Key::Data(inode)));
    assert!(attempt().1.is_some());
    assert!(!disk.objects.contains(inode));
    assert_eq!(
        board.complete(CREATE_ONCE, Ok(0)).key,
        encode(Key::Data(inode))
    );
    let (file, wait) = attempt();
    assert!(wait.is_none());
    let file = file.unwrap();
    assert_eq!(file.inode(), Some(inode));
    assert!(!disk.objects.contains(inode));
    assert!(board.first().is_none());
    board.active.store(false, Relaxed);
    drop(creation);
    assert!(!disk.objects.contains(inode));
    drop(file);
    assert!(disk.objects.contains(inode));
}

fn new_file(v: &Vfs, path: &[u8], flags: u32) -> FileWork {
    let files = crate::FileEpoch::default().capture(v, true);
    let paths = v.path_queries();
    assert_eq!(
        paths.open_at_resolve(AT_FDCWD, path, flags, 0o600, 0, &files),
        None
    );
    paths.take_open_work().unwrap()
}
#[test]
fn create_cancellation_only_retires_an_acknowledged_new_object() {
    for ok in [true, false] {
        let (_dir, board, mut v, fd, _) = fixture();
        let disk = v.fs.borrow().disk.as_ref().unwrap().clone();
        let inode = v.fs.borrow().next_inode;
        let work = new_file(&v, b"/cancelled", 0xc2);
        assert!(!work.ready());
        assert_eq!(v.fs.borrow().next_inode, inode + 1);
        let other = v.eventfd(1, 0).unwrap();
        assert_eq!(other, fd + 2);
        drop(work);
        assert_eq!(v.eventfd(2, 0).unwrap(), fd + 1);
        assert!(!disk.objects.contains(inode));
        board.complete(CREATE_ONCE, if ok { Ok(0) } else { Err(Errno(17)) });
        assert_eq!(disk.objects.contains(inode), ok);
        assert!(matches!(v.stat_at(AT_FDCWD, b"/cancelled"), Err(Errno(2))));
        assert!(board.first().is_none());
        board.active.store(false, Relaxed);
    }
}
#[test]
fn new_file_rechecks_the_name_and_keeps_the_original_fd_reservation() {
    let (_dir, board, v, fd, _) = fixture();
    let disk = v.fs.borrow().disk.as_ref().unwrap().clone();
    let inode = v.fs.borrow().next_inode;
    let first = new_file(&v, b"/race", 0xc2);
    let second = new_file(&v, b"/race", 0xc2);
    assert_eq!(v.fs.borrow().next_inode, inode + 2);
    assert_eq!(
        board.complete(CREATE_ONCE, Ok(0)).key,
        encode(Key::Data(inode))
    );
    assert_eq!(
        board.complete(CREATE_ONCE, Ok(0)).key,
        encode(Key::Data(inode + 1))
    );
    let (winner, _) = drain(&board, second.run());
    assert_eq!(winner, (fd + 2) as u64);
    let FileOutcome::Complete(reply) = first.run() else {
        panic!("no second create after a race")
    };
    assert!(matches!(reply.result, Err(Errno(17))));
    assert!(disk.objects.contains(inode));
    assert!(!disk.objects.contains(inode + 1));
    assert_eq!(
        v.stat_at(AT_FDCWD, b"/race").unwrap()[8..16],
        (inode + 1).to_le_bytes()
    );
    while let Some(op) = board.first() {
        assert_eq!(op, WRITE);
        board.complete(op, Ok(usize::MAX));
    }
    board.active.store(false, Relaxed);
}
#[test]
fn tmpfile_is_unpublished_and_owns_the_submitted_inode_until_final_close() {
    let (_dir, board, mut v, fd, _) = fixture();
    let disk = v.fs.borrow().disk.as_ref().unwrap().clone();
    let inode = v.fs.borrow().next_inode;
    let work = new_file(&v, b"/", trames_kernel_files::open::O_TMPFILE | 2);
    board.complete(CREATE_ONCE, Ok(0));
    let (tmp, _) = drain(&board, work.run());
    assert_eq!(tmp, (fd + 1) as u64);
    let stat = v.stat_fd(tmp as u32).unwrap();
    assert_eq!(stat[8..16], inode.to_le_bytes());
    assert_eq!(stat[20..24], [0; 4]);
    assert!(!disk.objects.contains(inode));
    v.close(tmp as u32).unwrap();
    assert!(disk.objects.contains(inode));
    assert!(board.first().is_none());
    board.active.store(false, Relaxed);
}

#[test]
fn regular_mknod_retains_the_creation_across_namespace_waits() {
    let (_dir, board, v, _, _) = fixture();
    let inode = v.fs.borrow().next_inode;
    let paths = v.path_queries();
    let crate::NamespaceAttempt::Retained(work) =
        paths.namespace_attempt(crate::NamespaceCall::Mknod {
            path: b"/regular".to_vec(),
            fd: AT_FDCWD,
            mode: 0o100600,
            device: 0,
        })
    else {
        panic!("expected retained namespace work")
    };
    let work = waiting(work.run());
    assert_eq!(
        board.complete(CREATE_ONCE, Ok(0)).key,
        encode(Key::Data(inode))
    );
    let (code, operations) = drain(&board, work.run());
    assert_eq!(code, 0);
    assert!(!operations.contains(&CREATE_ONCE));
    assert_eq!(
        v.stat_at(AT_FDCWD, b"/regular").unwrap()[8..16],
        inode.to_le_bytes()
    );
    while let Some(op) = board.first() {
        assert_eq!(op, WRITE);
        board.complete(op, Ok(usize::MAX));
    }
    board.active.store(false, Relaxed);
}

#[test]
fn stat_retains_original_allocation_and_does_not_cache_a_stale_reply() {
    let (_dir, board, mut v, fd, target) = fixture();
    let disk = v.fs.borrow().disk.as_ref().unwrap().clone();
    let (source, _) = disk
        .objects
        .files()
        .into_iter()
        .find_map(|f| f.disk_source())
        .unwrap();
    source.allocation_changed();
    let paths = v.path_queries();
    assert!(paths.statx_fd(fd).is_none());
    let original = waiting(paths.take_fuse_stat().unwrap().run());
    v.close(fd).unwrap();
    assert_eq!(v.eventfd(3, 0).unwrap(), fd);
    assert_eq!(
        board.complete(BLOCKS, Ok(0)).key,
        encode(Key::Data(source.inode))
    );
    let write = waiting(FileWork::run_owned(
        &mut v,
        target.clone(),
        write(b"later".to_vec()),
    ));
    board.complete(WRITE_ONCE, Ok(5));
    assert_eq!(count(write.run()), 5);
    let FileOutcome::Complete(reply) = original.run() else {
        panic!()
    };
    let FileValue::FuseStat(stat, _) = reply.result.unwrap() else {
        panic!()
    };
    assert_eq!(stat[8..16], source.inode.to_le_bytes());
    assert_eq!(stat[48..56], 4u64.to_le_bytes());
    assert!(source.files.with(|files| files.blocks.is_none()));
    let fresh = waiting(FileWork::run_owned(&mut v, target, FileCommand::Stat));
    assert_eq!(
        board.complete(BLOCKS, Ok(0)).key,
        encode(Key::Data(source.inode))
    );
    let FileOutcome::Complete(reply) = fresh.run() else {
        panic!()
    };
    let FileValue::Stat(stat) = reply.result.unwrap() else {
        panic!()
    };
    assert_eq!(stat[48..56], 9u64.to_le_bytes());
    assert_eq!(paths.stat_at(AT_FDCWD, b"/file", false), Some(Ok(stat)));
    assert!(board.first().is_none());
    board.active.store(false, Relaxed);
}

#[test]
fn ring_open_and_stat_keep_one_request_when_the_resolver_defers() {
    let (_dir, board, mut v, fd, _) = fixture();
    let files = crate::FileEpoch::default().capture(&v, true);
    let paths = v.path_queries();
    let how = crate::open_ops::options(0xc2, 0o600, 0).unwrap();
    let inode = v.fs.borrow().next_inode;
    assert_eq!(
        paths.uring_open(None, AT_FDCWD, b"/ring", how, &files, None),
        None
    );
    let work = paths.take_open_work().unwrap();
    assert_eq!(board.work.lock().unwrap().len(), 1);
    assert_eq!(
        board.complete(CREATE_ONCE, Ok(0)).key,
        encode(Key::Data(inode))
    );
    let (opened, operations) = drain(&board, work.run());
    while let Some(op) = board.first() {
        assert_eq!(op, WRITE);
        board.complete(op, Ok(usize::MAX));
    }
    assert_eq!(opened, (fd + 1) as u64);
    assert!(!operations.contains(&CREATE_ONCE));
    assert_eq!(v.fs.borrow().next_inode, inode + 1);
    assert!(paths.uring_statx(None, AT_FDCWD, b"/ring", 0).is_none());
    let work = waiting(paths.take_fuse_stat().unwrap().run());
    v.close(opened as u32).unwrap();
    assert_eq!(board.complete(BLOCKS, Ok(0)).key, encode(Key::Data(inode)));
    let FileOutcome::Complete(reply) = work.run() else {
        panic!()
    };
    let FileValue::FuseStat(stat, _) = reply.result.unwrap() else {
        panic!()
    };
    assert_eq!(stat[8..16], inode.to_le_bytes());
    assert!(board.first().is_none());
    board.active.store(false, Relaxed);
}

#[test]
fn ordinary_reads_collect_disk_replies_before_caught_signals() {
    for offset in [None, Some(0)] {
        let (_volume, board, mut v, _fd, target) = fixture();
        let read = waiting(FileWork::run_owned(
            &mut v,
            target,
            FileCommand::Read { count: 4, offset },
        ));
        let submitted = read.interruptible_wait();
        board.complete(READ_ONCE, Ok(4));
        let completed = read.interruptible_wait();
        board.active.store(false, Relaxed);
        assert!(!submitted && !completed);
        let FileOutcome::Complete(reply) = read.run() else {
            panic!("read should collect the original reply");
        };
        match reply.result.unwrap() {
            FileValue::Bytes(bytes) => assert_eq!(bytes, b"base"),
            FileValue::Read(reply) => assert_eq!(reply.into_parts().0.as_slice(), b"base"),
            _ => panic!("missing read bytes"),
        }
    }
}
