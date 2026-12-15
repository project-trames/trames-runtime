// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use alloc::{vec, vec::Vec};
use core::cell::RefCell;

fn setup(flags: u32, cq: u32, sq: u32) -> Result<(Layout, [u8; 120])> {
    let mut p = [0; 120];
    p[4..8].copy_from_slice(&cq.to_le_bytes());
    p[8..12].copy_from_slice(&flags.to_le_bytes());
    p[12..20].fill(7);
    p[24..28].fill(9);
    p[40..].fill(0xff);
    let layout = Layout::setup(sq, &mut p)?;
    Ok((layout, p))
}

#[test]
fn linux_capacity_rounding_and_reserved_fields() {
    for (sq, cq, flags, want) in [
        (0, 0, CLAMP, None),
        (1, 0, 0, Some((1, 2))),
        (4097, 0, 0, Some((8192, 16384))),
        (32768, 0, 0, Some((32768, 65536))),
        (32769, 0, 0, None),
        (u32::MAX, 0, CLAMP, Some((32768, 65536))),
        (3, 3, CQSIZE, Some((4, 4))),
        (4, 3, CQSIZE, Some((4, 4))),
        (4, 2, CQSIZE, None),
        (1, 0, CQSIZE | CLAMP, None),
        (1, 65537, CQSIZE, None),
        (1, u32::MAX, CQSIZE | CLAMP, Some((1, 65536))),
        (1, 0, 1 << 31, None),
    ] {
        let got = setup(flags, cq, sq);
        if let Some((entries, cq_entries)) = want {
            let (l, p) = got.unwrap();
            assert_eq!((l.entries(), l.cq_entries()), (entries, cq_entries));
            assert_eq!(&p[12..20], &[7; 8]);
            assert_eq!(&p[24..28], &[9; 4]);
            assert_eq!(&p[68..80], &[0; 12]);
            assert_eq!(&p[108..120], &[0; 12]);
        } else {
            assert_eq!(got, Err(Errno(22)));
        }
    }
    for i in 28..40 {
        let mut p = [0; 120];
        p[i] = 1;
        let original = p;
        assert_eq!(Layout::setup(1, &mut p), Err(Errno(22)));
        assert_eq!(p, original);
    }
    assert_eq!(file_count(0, 1024), Err(Errno(22)));
    assert_eq!(file_count(1025, 1024), Err(Errno(24)));
    assert_eq!(file_count(1 << 20, 1 << 20), Ok(()));
    assert_eq!(file_count((1 << 20) + 1, u32::MAX), Err(Errno(24)));
}

struct Pages(RefCell<Vec<u8>>);
impl RingMemory for Pages {
    fn load_word(&self, i: usize) -> u32 {
        u32::from_le_bytes(self.0.borrow()[i..i + 4].try_into().unwrap())
    }
    fn store_word(&self, i: usize, v: u32) {
        self.0.borrow_mut()[i..i + 4].copy_from_slice(&v.to_le_bytes());
    }
    fn read_submission(&self, i: usize) -> [u8; 64] {
        assert!(i.is_multiple_of(64));
        self.0.borrow()[i..i + 64].try_into().unwrap()
    }
    fn write_completion(&self, i: usize, b: &[u8]) {
        assert!(i.is_multiple_of(b.len()));
        self.0.borrow_mut()[i..i + b.len()].copy_from_slice(b);
    }
}
#[test]
fn all_formats_preserve_wrapping_indices_and_flush_in_order() {
    for flags in [0, SQE128, CQE32, SQE128 | CQE32] {
        for flags in [flags, flags | NO_SQARRAY] {
            let (l, p) = setup(flags | CQSIZE, 2, 2).unwrap();
            let size = l.ring_bytes() + l.sqe_bytes();
            assert_eq!(size, 8192);
            let mem = Pages(RefCell::new(vec![0; size as usize]));
            l.initialize(&mem);
            assert_eq!(mem.load_word(8), 1);
            assert_eq!(mem.load_word(76), 2);
            mem.store_word(4, 1);
            let array = u32::from_le_bytes(p[64..68].try_into().unwrap());
            assert_eq!(array == 0, flags & NO_SQARRAY != 0);
            if array != 0 {
                mem.store_word(array as usize + 4, 2);
                assert!(l.sqe(&mem, u32::MAX).is_none());
                mem.store_word(array as usize + 4, 1);
            }
            mem.store_word(4096 + l.sqe_size() + 32, 42);
            assert_eq!(l.sqe(&mem, u32::MAX).unwrap().user_data(), 42);
            l.publish(&mem, 1, 3);
            assert_eq!((mem.load_word(0), mem.load_word(20)), (1, 3));
            let mut q = Queue::default();
            q.tail = u32::MAX;
            q.overflow.extend([(1, -9, 2), (2, 6, 0), (3, 4, 0)]);
            mem.store_word(64, u32::MAX);
            let first = l.cqes() + l.cqe_size();
            mem.0.borrow_mut()[first..first + l.cqe_size()].fill(0xff);
            assert_eq!(q.flush(l, &mem), Ok(2));
            assert_eq!((mem.load_word(16), mem.load_word(68)), (2, 1));
            assert_eq!(
                (mem.load_word(first), mem.load_word(first + 8) as i32),
                (1, -9)
            );
            assert!(mem.0.borrow()[first + 16..first + l.cqe_size()]
                .iter()
                .all(|&b| b == 0));
            mem.store_word(64, 2);
            assert_eq!(q.flush(l, &mem), Err(Errno(22)));
            assert_eq!(q.overflow.len(), 1);
            mem.store_word(64, 0);
            assert_eq!(q.flush(l, &mem), Ok(1));
            assert_eq!(
                (mem.load_word(16), mem.load_word(68), mem.load_word(first)),
                (0, 2, 3)
            );
            assert_eq!(l.mapping_offset(0x08000000, 4096, true), Ok(0));
            assert_eq!(l.mapping_offset(0x10000000, 4096, true), Ok(4096));
            assert_eq!(l.mapping_offset(0, 4097, true), Ok(0));
            assert_eq!(l.mapping_offset(0, 4096, false), Ok(0));
        }
    }
}

#[test]
fn drain_dependencies_cancel_once_and_keep_multishot_parent_live() {
    let mut q = Queue::default();
    let mut poll = UringSqe([0; 64]);
    poll.0[0] = 6;
    poll.0[24] = 1;
    let mut drain = UringSqe([0; 64]);
    drain.0[1] = 2;
    let first = Entry {
        sequence: 1,
        sqe: &poll,
        dependency: None,
        timeout_target: None,
        started: true,
    };
    let second = Entry {
        sequence: 2,
        sqe: &drain,
        dependency: Some((1, false)),
        ..first
    };
    let third = Entry {
        sequence: 3,
        ..first
    };
    for request in [first, second, second, third] {
        q.insert(request);
    }
    assert_eq!(q.dependencies[&1], 1);
    q.post(first, Ok(1), 2, None);
    assert!(!q.eligible(second) && !q.eligible(third));
    q.post(first, Err(Errno(125)), 0, Some(false));
    assert!(q.eligible(second) && q.cancelled_link(second));
    assert!(!q.cancelled_link(Entry {
        dependency: Some((1, true)),
        ..second
    }));
    q.post(second, Err(Errno(125)), 0, Some(false));
    assert!(q.eligible(third) && q.dependencies.is_empty() && q.completed.is_empty());
    q.post(third, Ok(1), 0, Some(true));
    assert_eq!(q.completion_count, 4);
    assert!(q.active.is_empty());
}

#[test]
fn probe_only_reports_supported_ops_and_requires_zeroed_input() {
    for count in [0, 1, 32, 58, 256, u32::MAX] {
        let mut p = vec![0; probe_size(count)];
        p[10] = 1;
        assert_eq!(probe(count, &mut p), Err(Errno(22)));
        p[10] = 0;
        probe(count, &mut p).unwrap();
        assert_eq!(p[1] as u32, count.min(p[0] as u32 + 1));
        for (i, op) in p[16..].chunks_exact(8).enumerate() {
            assert_eq!(op[0], i as u8);
            assert_eq!(op[2] == 1, URING_OPS.contains(&op[0]));
        }
    }
}

#[test]
fn poll_tracks_both_wrapping_cursors_and_unflushed_overflow() {
    let (layout, _) = setup(CQSIZE, 2, 2).unwrap();
    let mem = Pages(RefCell::new(vec![0; 8192]));
    let mut q = Queue::default();
    layout.initialize(&mem);
    assert_eq!(q.poll(layout, &mem, !0), (0x104, [0, 0]));
    q.head = u32::MAX;
    mem.store_word(4, 1);
    assert_eq!(q.poll(layout, &mem, !0).0, 0);
    q.head = 0;
    q.tail = 9;
    mem.store_word(64, 8);
    assert_eq!(q.poll(layout, &mem, !0), (0x145, [9, 0]));
    assert_eq!(q.poll(layout, &mem, 0x140).0, 0x140);
    mem.store_word(64, 9);
    q.overflow.push_back((7, 2, 0));
    assert_eq!(q.poll(layout, &mem, 1).0, 1);
    assert_eq!(q.overflow.len(), 1);
    assert_eq!(mem.load_word(68), 0);
    assert_eq!(q.flush(layout, &mem), Ok(1));
    mem.store_word(64, 10);
    assert_eq!(q.poll(layout, &mem, !0), (0x104, [10, 0]));
}

#[test]
fn mapping_selector_preserves_region_boundaries() {
    let (layout, _) = setup(SQE128, 0, 256).unwrap();
    assert_eq!(layout.mapping_offset(4096, 4096, false), Ok(0));
    assert_eq!(layout.mapping_offset(0x08001000, 65536, true), Ok(0));
    assert_eq!(layout.mapping_offset(1, 4096, true), Err(Errno(22)));
    assert_eq!(
        layout.mapping_offset(0x20000000, 4096, true),
        Err(Errno(12))
    );
    assert_eq!(
        layout.mapping_offset(0x10000000, 28672, true),
        Err(Errno(14))
    );
    assert_eq!(
        layout.mapping_offset(0x10000000, 28673, true),
        Ok(layout.ring_bytes())
    );
}

#[test]
fn speculative_batch_wraps_and_commits_only_the_valid_prefix() {
    let (l, _) = setup(0, 0, 4).unwrap();
    let m = Pages(RefCell::new(vec![
        0;
        (l.ring_bytes() + l.sqe_bytes()) as usize
    ]));
    l.initialize(&m);
    let mut q = Queue::default();
    q.head = u32::MAX;
    q.next = 17;
    q.dropped = u32::MAX;
    m.store_word(4, 9);
    m.store_word(URING_SQ_ARRAY + 12, 1);
    m.store_word(URING_SQ_ARRAY, 4);
    m.store_word(l.ring_bytes() as usize + 64, 4 << 8);
    {
        let mut abandoned = q.batch(l, &m, 4);
        assert_eq!(abandoned.take().unwrap().sequence, 18);
    }
    assert_eq!((q.head, q.next, m.load_word(0)), (u32::MAX, 17, 0));
    let mut b = q.batch(l, &m, 4);
    let first = b.take().unwrap();
    assert_eq!(first.sequence, 18);
    assert!(b.take().is_none());
    assert!(b.take().is_none());
    assert_eq!(b.commit(&mut q), (1, true));
    assert_eq!(
        (q.head, q.next, q.dropped, m.load_word(0), m.load_word(20)),
        (1, 18, 0, 1, 0)
    );
    m.store_word(URING_SQ_ARRAY, 0);
    let mut b = q.batch(l, &m, u32::MAX);
    for i in 19..23 {
        let item = b.take().unwrap();
        assert_eq!(item.sequence, i);
        if i == 19 {
            assert_eq!(item.dependency, None);
        }
    }
    assert!(b.take().is_none());
    assert_eq!(b.commit(&mut q), (4, true));
}

#[test]
fn chain_failure_file_visibility_and_submit_all_are_per_batch() {
    for flags in [NO_SQARRAY, NO_SQARRAY | SUBMIT_ALL] {
        let (l, _) = setup(flags, 0, 8).unwrap();
        let m = Pages(RefCell::new(vec![
            0;
            (l.ring_bytes() + l.sqe_bytes()) as usize
        ]));
        l.initialize(&m);
        let offset = l.ring_bytes() as usize;
        for (i, word) in [8 << 8, 4 << 8, 0, 20, 0, 0, 0, 0].into_iter().enumerate() {
            m.store_word(offset + i * 64, word);
        }
        m.store_word(4, 8);
        let mut q = Queue::default();
        let mut b = q.batch(l, &m, 8);
        let first = b.take().unwrap();
        assert!(!first.defer_file);
        let next = b.take().unwrap();
        assert_eq!(next.dependency, Some((1, true)));
        assert!(next.defer_file);
        assert_eq!(b.fail_preparation(), 0..1);
        let last = b.take().unwrap();
        assert_eq!(last.dependency, Some((2, false)));
        assert!(last.cancelled);
        let close = b.take().unwrap();
        assert!(!close.defer_file && !close.cancelled);
        assert!(b.take().unwrap().defer_file);
        assert_eq!(b.fail_preparation(), 4..4);
        let all = flags & SUBMIT_ALL != 0;
        assert_eq!(b.take().is_some(), all);
        assert_eq!(b.commit(&mut q), (if all { 6 } else { 5 }, true));
        assert!(!q.batch(l, &m, 1).take().unwrap().defer_file);
    }
}

#[test]
fn more_requires_room_after_staged_completions() {
    let (l, _) = setup(0, 0, 1).unwrap();
    let m = Pages(RefCell::new(vec![0; 8192]));
    let mut q = Queue::default();
    q.tail = u32::MAX;
    m.store_word(64, u32::MAX - 1);
    assert!(q.shot_fits(l, &m));
    q.overflow.push_back((1, 0, 2));
    assert!(!q.shot_fits(l, &m));
    assert_eq!(q.flush(l, &m), Ok(1));
    assert!(!q.shot_fits(l, &m));
    m.store_word(64, u32::MAX);
    assert!(q.shot_fits(l, &m));
}

#[test]
fn registration_validates_before_copy_and_tracks_async_publications_across_overflow() {
    use registration::{Authority, Registry};
    use resources::{Failure, Import, Source, Tables};
    struct Input(Vec<u8>);
    impl Source for Input {
        type File = u32;
        type Buffer = ();
        fn read<const N: usize>(&mut self, at: u64) -> Import<[u8; N]> {
            let mut b = [0; N];
            self.read_bytes(at, &mut b)?;
            Ok(b)
        }
        fn file(&mut self, fd: u32) -> Import<u32> {
            Ok(fd)
        }
        fn pin(&mut self, _: u64, _: u64) -> Import<()> {
            unreachable!()
        }
    }
    impl Authority for Input {
        type Descriptors = ();
        fn read_bytes(&mut self, at: u64, b: &mut [u8]) -> Import<()> {
            if at == 0 {
                return Err(Failure::Retry);
            }
            b.copy_from_slice(&self.0[..b.len()]);
            Ok(())
        }
        fn write_bytes(&mut self, _: u64, b: &[u8]) -> Import<()> {
            self.0[..b.len()].copy_from_slice(b);
            Ok(())
        }
        fn is_event_file(&self, f: &u32) -> bool {
            *f == 7
        }
        fn descriptors(&mut self, _: buffers::Allocation) -> Import<()> {
            unreachable!()
        }
    }
    let (l, _) = setup(0, 0, 1).unwrap();
    let m = Pages(RefCell::new(vec![0; 8192]));
    let mut q = Queue::default();
    let mut event = None;
    let mut input = Input(vec![0; probe_size(256)]);
    {
        let mut registry = Registry {
            tables: Tables {
                files: &mut None,
                buffers: &mut None,
                queue: &mut q,
            },
            provided: &mut buffers::Pools::default(),
            eventfd: &mut event,
        };
        let mut call = |op, arg, n| registry.register([0, op, arg, n, 0, 0], 8, 1, &mut input).0;
        for op in [8, 22, 23, 26] {
            assert!(matches!(call(op, 0, 1), Err(Failure::Error(Errno(22)))));
        }
        assert!(matches!(call(4, 0, 1), Err(Failure::Retry)));
        assert!(matches!(call(4, 1, 1), Err(Failure::Error(Errno(22)))));
        assert!(matches!(call(8, 1, 257), Err(Failure::Error(Errno(22)))));
        assert!(matches!(call(8, 1, 256), Ok(0)));
        assert_eq!(input.0[18], 1);
        input.0[..4].copy_from_slice(&7u32.to_le_bytes());
        assert!(matches!(
            registry
                .register([0, (1 << 31) | 7, 1, (1 << 32) | 1, 0, 0], 8, 1, &mut input)
                .0,
            Ok(0)
        ));
        assert!(matches!(
            registry.register([0, 4, 0, 1, 0, 0], 8, 1, &mut input).0,
            Err(Failure::Error(Errno(16)))
        ));
    }
    let ev = event.as_mut().unwrap();
    let mut s = UringSqe([0; 64]);
    for flags in [0, 0, 16, 0, 16, 0, 0] {
        s.0[1] = flags;
        ev.issued(&q, &s);
        q.overflow.push_back((0, 0, 0));
    }
    q.tail = u32::MAX;
    for (i, want) in [None, Some(&7), None, None].into_iter().enumerate() {
        m.store_word(64, q.tail);
        m.store_word(84, u32::from(i == 2));
        assert_eq!(
            q.publish_completions(l, &m, Some(ev)),
            Ok(if i == 3 { 1 } else { 2 })
        );
        assert_eq!(ev.notification(&m), want);
    }
}

#[test]
fn locked_pages_are_charged_to_the_creator_until_the_last_pin_drops() {
    let mut users = resources::Users::default();
    let first = users.get(1000);
    let lease = first.charge(4095, 2, 8192).unwrap();
    drop(first);
    let second = users.get(1000);
    assert!(matches!(second.charge(0, 1, 8192), Err(Errno(12))));
    let other = users.get(1001).charge(0, 8192, 8192).unwrap();
    drop(lease);
    assert!(second.charge(0, 8192, 8192).is_ok());
    drop(other);
}

#[test]
fn file_control_preserves_width_and_separates_prep_from_issue() {
    use crate::io::{sync_range, FileControl};
    for (op, number, off, addr, len, flags, args) in [
        (3, 82, 2u64, 0u64, 15u32, 0u32, [0; 6]),
        (3, 83, 0, 0, 0, 1, [0; 6]),
        (
            8,
            84,
            1 << 35,
            0,
            u32::MAX,
            7,
            [0, 1 << 35, u32::MAX as u64, 7, 0, 0],
        ),
        (
            17,
            47,
            1 << 36,
            1 << 40,
            1,
            0,
            [0, (1 << 32) | 1, 1 << 36, 1 << 40, 0, 0],
        ),
        (55, 46, 1 << 36, 0, 0, 0, [0, 1 << 36, 0, 0, 0, 0]),
    ] {
        let mut s = UringSqe([0; 64]);
        s.0[0] = op;
        s.0[8..16].copy_from_slice(&off.to_le_bytes());
        s.0[16..24].copy_from_slice(&addr.to_le_bytes());
        s.0[24..28].copy_from_slice(&len.to_le_bytes());
        s.0[28..32].copy_from_slice(&flags.to_le_bytes());
        assert_eq!(s.validate(), Ok(()));
        assert!(s.takes_file());
        assert_eq!(s.file_control(), FileControl::syscall(number, args));
        s.0[28] = 8;
        if op == 8 {
            assert_eq!(s.validate(), Ok(()));
        } else {
            assert_eq!(s.validate(), Err(Errno(22)));
        }
        s.0[28] = 0;
        s.0[44] = 1;
        assert_eq!(s.validate(), Err(Errno(22)));
    }
    for flags in 0..8 {
        assert_eq!(sync_range(i64::MAX as u64, 0, flags), Ok(()));
        assert_eq!(sync_range(i64::MAX as u64, 1, flags), Err(Errno(22)));
    }
    assert_eq!(sync_range(0, 1, 8), Err(Errno(22)));
}

mod direct_replay {
    use super::{
        direct::*,
        resources::{Failure, Import, Table},
        *,
    };

    struct Fixture {
        table: Option<Table<u32>>,
        queue: Queue,
        bytes: [u8; 8],
        read_wait: bool,
        write_wait: bool,
        pipes: usize,
    }
    impl Fixture {
        fn new() -> Self {
            Self {
                table: Some(Table {
                    size: 2,
                    allocation: Allocation::new(2),
                    slots: Default::default(),
                }),
                queue: Queue::default(),
                bytes: [0; 8],
                read_wait: true,
                write_wait: true,
                pipes: 0,
            }
        }
        fn sqe(op: u8, at: u64) -> UringSqe {
            let mut s = UringSqe([0; 64]);
            s.0[0] = op;
            s.0[16..24].copy_from_slice(&at.to_le_bytes());
            if op == 20 {
                s.0[8..12].copy_from_slice(&ALLOC.to_le_bytes());
                s.0[24] = 1;
            } else {
                s.0[44..48].copy_from_slice(&ALLOC.to_le_bytes());
            }
            s
        }
    }
    impl Access for Fixture {
        type File = u32;
        fn transact<R>(&mut self, f: impl FnOnce(&mut Files<'_, u32>) -> Result<R>) -> Result<R> {
            f(&mut Files {
                table: &mut self.table,
                queue: &mut self.queue,
                retired: &mut Vec::new(),
            })
        }
        fn file(&mut self, fd: u32) -> Result<u32> {
            Ok(fd)
        }
        fn pipe(&mut self, _: u32) -> Result<[u32; 2]> {
            self.pipes += 1;
            Ok([7, 9])
        }
        fn read(&mut self, at: u64, out: &mut [u8]) -> Import<()> {
            if at == 4096 && core::mem::take(&mut self.read_wait) {
                return Err(Failure::Retry);
            }
            let start = at as usize - 4092;
            out.copy_from_slice(&self.bytes[start..start + out.len()]);
            Ok(())
        }
        fn write(&mut self, at: u64, input: &[u8]) -> Import<()> {
            if at == 4096 && core::mem::take(&mut self.write_wait) {
                return Err(Failure::Retry);
            }
            let start = at as usize - 4092;
            self.bytes[start..start + input.len()].copy_from_slice(input);
            Ok(())
        }
    }
    #[test]
    fn auto_update_resumes_unaligned_input_and_output_without_replay() {
        let mut f = Fixture::new();
        let mut op = Operation::default();
        let s = Fixture::sqe(20, 4094);
        f.bytes[2..6].copy_from_slice(&123456u32.to_le_bytes());
        assert!(matches!(op.drive(&mut f, &s, None), Err(Failure::Retry)));
        f.bytes[2..4].fill(255);
        assert!(matches!(op.drive(&mut f, &s, None), Err(Failure::Retry)));
        assert_eq!(&f.bytes[2..4], &[0, 0]);
        f.bytes[2..4].fill(42);
        assert!(matches!(op.drive(&mut f, &s, None), Ok(1)));
        assert_eq!(&f.bytes[2..6], &[42, 42, 0, 0]);
        assert_eq!(
            f.table.unwrap().values().copied().collect::<Vec<_>>(),
            [123456]
        );
    }
    #[test]
    fn failure_or_cancellation_preserves_an_identical_reinstallation() {
        for cancel in [false, true] {
            let mut f = Fixture::new();
            let mut op = Operation::default();
            let s = Fixture::sqe(62, 4092);
            assert!(matches!(op.drive(&mut f, &s, None), Err(Failure::Retry)));
            assert_eq!(f.transact(|t| t.create(1, 7)), Ok(0));
            if cancel {
                f.transact(|t| {
                    op.rollback(t);
                    Ok(())
                })
                .unwrap();
            } else {
                assert!(matches!(
                    op.drive(&mut f, &s, Some(Errno(14))),
                    Err(Failure::Error(Errno(14)))
                ));
            }
            assert!(!op.pending());
            let table = f.table.unwrap();
            assert_eq!(table.get(0), Some(&7));
            assert_eq!(table.get(1), None);
            assert_eq!(f.pipes, 1);
        }
    }
    #[test]
    fn split_pipe_delivery_never_recreates_the_pair() {
        let mut f = Fixture::new();
        let mut op = Operation::default();
        let s = Fixture::sqe(62, 4092);
        assert!(matches!(op.drive(&mut f, &s, None), Err(Failure::Retry)));
        f.bytes[..4].fill(1);
        assert!(matches!(op.drive(&mut f, &s, None), Ok(0)));
        assert_eq!(f.bytes, [1, 1, 1, 1, 1, 0, 0, 0]);
        assert_eq!(f.pipes, 1);
    }
}
