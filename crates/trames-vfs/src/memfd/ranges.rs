// SPDX-License-Identifier: GPL-3.0-or-later
//! Exercise the common range owner with real Hosted inode loans, alongside
//! the ordinary CPU and file paths. No simulated second file cache.
use super::*;
use trames_memory::{
    Access, CgroupMemoryTarget, HardwareWrites, Memory, MemoryCgroup, MemoryError, Permissions,
    PAGE_SIZE as P,
};

const A: u64 = 0x220000;
const B: u64 = 0x510000;
fn inode(tmpfs: bool) -> (Vfs, u32) {
    let mut v = Vfs::default();
    let fd = if tmpfs {
        v.mkdir_at(AT_FDCWD, b"/mnt", 0o755).unwrap();
        v.mount(None, b"/mnt", Some(b"tmpfs"), 0, Some(b"nr_blocks=64"))
            .unwrap();
        v.open_at(AT_FDCWD, b"/mnt/file", 0x42, 0o600).unwrap()
    } else {
        v.memfd_create(b"ranges", 2).unwrap()
    };
    (v, fd)
}
fn blocks(v: &Vfs, fd: u32) -> u64 {
    u64::from_le_bytes(v.stat_fd(fd).unwrap()[64..72].try_into().unwrap()) / 8
}
fn map(v: &Vfs, m: &mut Memory, fd: u32, at: u64, off: u64, n: u64, shared: bool) {
    let first = v
        .mapping_pages(fd, off, P, shared, true)
        .unwrap()
        .pop()
        .unwrap();
    m.map_linear(at, n * P, first, shared, Permissions::RW, false)
        .unwrap();
}
#[test]
fn partial_punch_keeps_edges_cow_position_and_shares_the_refault() {
    for tmpfs in [false, true] {
        for mut mm in [Memory::default(), Memory::unprojected(1 << 25)] {
            let (mut v, fd) = inode(tmpfs);
            v.pwrite(fd, &vec![0x42; (6 * P) as usize], 0).unwrap();
            assert_eq!(v.seek(fd, 77, 0), Ok(77));
            map(&v, &mut mm, fd, A, 0, 6, true);
            map(&v, &mut mm, fd, B, P, 4, false);
            assert_eq!(mm.read_array::<1>(A + 2 * P), Ok([0x42]));
            mm.write_array(B + P, [91]).unwrap();
            let mut child = mm.try_fork().unwrap();
            v.allocate_fd(fd, PUNCH_KEEP_SIZE, P + 7, 3 * P).unwrap();
            assert_eq!(v.seek(fd, 0, 1), Ok(77));
            assert_eq!(v.seek(fd, 0, 2), Ok(6 * P));
            assert_eq!(blocks(&v, fd), 4);
            assert_eq!(v.pread(fd, 2, P + 6).unwrap(), [0x42, 0]);
            assert_eq!(v.pread(fd, 2, 4 * P + 6).unwrap(), [0, 0x42]);
            for m in [&mut mm, &mut child] {
                assert_eq!(m.read_array::<2>(A + P + 6), Ok([0x42, 0]));
                assert_eq!(m.read_array::<2>(A + 4 * P + 6), Ok([0, 0x42]));
                assert_eq!(m.read_array::<1>(A + 2 * P), Ok([0]));
                assert_eq!(m.read_array::<1>(B + P), Ok([91]));
                assert_eq!(m.read_array::<1>(B + 2 * P), Ok([0]));
            }
            child.write_array(A + 2 * P, [17]).unwrap();
            assert_eq!(mm.read_array::<1>(A + 2 * P), Ok([17]));
            mm.discard(B + P, P).unwrap();
            assert_eq!(mm.read_array::<1>(B + P), Ok([17]));
            v.truncate_fd(fd, P).unwrap();
            assert_eq!(child.read_array::<1>(B + P), Err(MemoryError::Bus(B + P)));
            v.truncate_fd(fd, 6 * P).unwrap();
            assert_eq!(child.read_array::<1>(B + P), Ok([0]));
        }
    }
}

#[test]
fn punched_reservations_keep_the_original_cgroup_and_refill_only_gaps() {
    for tmpfs in [false, true] {
        let first = MemoryCgroup::new(None);
        let second = MemoryCgroup::new(None);
        let target = Arc::new(CgroupMemoryTarget::default());
        target.set(Some(first.clone()));
        let _scope = target.scope();
        let (mut v, fd) = inode(tmpfs);
        let p = P as usize;
        v.allocate_fd(fd, 1, 0, 16 * P).unwrap();
        assert_eq!(first.current(), 16 * p);
        assert_eq!(v.seek(fd, 0, 2), Ok(0));
        target.set(Some(second.clone()));
        for _ in 0..2 {
            v.allocate_fd(fd, PUNCH_KEEP_SIZE, 3 * P, 7 * P).unwrap();
        }
        assert_eq!(blocks(&v, fd), 9);
        assert_eq!(first.current(), 9 * p);
        v.truncate_fd(fd, 16 * P).unwrap();
        second.set_limit(p);
        v.pwrite(fd, b"x", 12 * P).unwrap();
        assert_eq!(second.current(), 0);
        assert!(v.allocate_fd(fd, 1, 2 * P, 11 * P).is_err());
        assert_eq!((first.current(), second.current()), (9 * p, 0));
        assert_eq!(blocks(&v, fd), 9);
        v.pwrite(fd, b"y", 6 * P).unwrap();
        assert_eq!(second.current(), p);
        v.allocate_fd(fd, PUNCH_KEEP_SIZE, 6 * P, 7 * P).unwrap();
        assert_eq!((first.current(), second.current()), (6 * p, 0));
        v.truncate_fd(fd, 2 * P).unwrap();
        assert_eq!(first.current(), 2 * p);
        v.close(fd).unwrap();
        drop(v);
        assert_eq!(first.current(), 0);
    }
}
#[test]
fn punch_checks_write_seals_without_applying_growth_or_shrink_seals() {
    for seal in [8, 16] {
        let (mut v, fd) = inode(false);
        v.pwrite(fd, b"one", 0).unwrap();
        assert_eq!(v.allocate_fd(fd, 2, 0, P), Err(Errno(95)));
        v.seals(fd, Some(6)).unwrap();
        v.allocate_fd(fd, PUNCH_KEEP_SIZE, 1, 3 * P).unwrap();
        assert_eq!(v.pread(fd, 3, 0).unwrap(), b"o\0\0");
        v.seals(fd, Some(seal)).unwrap();
        assert_eq!(v.allocate_fd(fd, PUNCH_KEEP_SIZE, 0, P), Err(Errno(1)));
        assert_eq!(v.pread(fd, 3, 0).unwrap(), b"o\0\0");
    }
}

fn fault(mm: &mut Memory, at: u64, access: Access, writes: &mut HardwareWrites) -> usize {
    let task = mm.task_memory().unwrap();
    // SAFETY: the test keeps the original loan during simulated PTE installation.
    let grant = unsafe {
        task.mm().hosted_root().resolve_shmem(
            &task.fault(),
            at,
            access,
            true,
            |file, index, count| file.map(index * P as usize, count * P as usize),
        )
    }
    .unwrap();
    let count = grant.as_ref().map_or(0, |g| g.count);
    if let Some(g) = grant.filter(|g| g.writable) {
        writes.bind_shmem(at, &g);
    }
    drop(task);
    mm.publish_joined().unwrap();
    count
}
#[test]
fn small_or_read_only_runs_do_not_seed_write_prefaults() {
    for (file_len, mapped) in [(8 * P, 64), (64 * P, 8), (16 * P - 1, 16)] {
        let (mut v, fd) = inode(false);
        v.allocate_fd(fd, 0, 0, file_len).unwrap();
        let mut mm = Memory::unprojected(1 << 25);
        map(&v, &mut mm, fd, A, 0, mapped, true);
        let mut w = HardwareWrites::with_dirty_tracking();
        for i in 0..5 {
            assert_eq!(fault(&mut mm, A + i * P, Access::Write, &mut w), 1);
        }
        assert_eq!(mm.resident_bytes(), 5 * P as usize);
    }
    let (mut v, fd) = inode(false);
    v.truncate_fd(fd, 64 * P).unwrap();
    let mut mm = Memory::unprojected(1 << 25);
    map(&v, &mut mm, fd, A, 0, 64, true);
    let mut w = HardwareWrites::with_dirty_tracking();
    for i in 0..6 {
        let access = if i < 3 { Access::Read } else { Access::Write };
        assert_eq!(fault(&mut mm, A + i * P, access, &mut w), 1);
    }
    assert_eq!(fault(&mut mm, A + 6 * P, Access::Write, &mut w), 16);
    assert_eq!((mm.resident_bytes(), blocks(&v, fd)), (22 * P as usize, 22));
}

#[test]
fn failed_window_extension_keeps_the_original_rss_and_writer() {
    let (mut v, fd) = inode(false);
    v.truncate_fd(fd, 64 * P).unwrap();
    let mut mm = Memory::unprojected(1 << 25);
    map(&v, &mut mm, fd, A, 0, 64, true);
    let mut w = HardwareWrites::with_dirty_tracking();
    for i in 0..3 {
        assert_eq!(fault(&mut mm, A + i * P, Access::Write, &mut w), 1);
    }
    let task = mm.task_memory().unwrap();
    // SAFETY: no physical loan escapes the failed admission.
    let grant = unsafe {
        task.mm().hosted_root().resolve_shmem(
            &task.fault(),
            A + 3 * P,
            Access::Write,
            true,
            |_, _, n| {
                assert_eq!(n, 16);
                Err::<(), _>(trames_shared::io::ErrorKind::OutOfMemory.into())
            },
        )
    }
    .unwrap();
    assert!(grant.is_none());
    drop(task);
    mm.publish_joined().unwrap();
    assert_eq!((mm.resident_bytes(), blocks(&v, fd)), (3 * P as usize, 3));
    let mut ranges = Vec::new();
    w.harvest_shmem(|at, n| {
        ranges.push((at, n));
        0
    });
    assert_eq!(ranges, [(A, 3)]);
    assert_eq!(fault(&mut mm, A + 3 * P, Access::Write, &mut w), 16);
    assert_eq!(mm.resident_bytes(), 19 * P as usize);
    let mut ranges = Vec::new();
    w.harvest_shmem(|at, n| {
        ranges.push((at, n));
        0
    });
    assert_eq!(ranges, [(A, 19)]);
    mm.unmap(A, 64 * P).unwrap();
    assert_eq!(mm.resident_bytes(), 0);
}

#[test]
fn a_window_loan_survives_discard_before_alias_registration() {
    let (mut v, fd) = inode(false);
    v.truncate_fd(fd, 128 * P).unwrap();
    let file = v.shared_file(fd).unwrap();
    let offset = 64 * P;
    // No descriptor or alias pins this second directory entry yet.
    let loan = shared_account::window(&file, offset).unwrap();
    v.allocate_fd(fd, PUNCH_KEEP_SIZE, offset, offset).unwrap();
    assert!(Arc::ptr_eq(
        &loan,
        &shared_account::window(&file, offset).unwrap()
    ));
    let old = Arc::downgrade(&loan);
    drop(loan);
    v.truncate_fd(fd, 0).unwrap();
    assert!(old.upgrade().is_none());
}

#[test]
fn discard_during_acquire_cancels_the_entire_provisional_run() {
    for prefix in [0, 3] {
        for truncate in [false, true] {
            let (mut v, fd) = inode(false);
            v.truncate_fd(fd, 64 * P).unwrap();
            let mut mm = Memory::unprojected(1 << 25);
            map(&v, &mut mm, fd, A, 0, 64, true);
            let mut w = HardwareWrites::with_dirty_tracking();
            for i in 0..prefix {
                assert_eq!(fault(&mut mm, A + i * P, Access::Write, &mut w), 1);
            }
            let task = mm.task_memory().unwrap();
            let at = A + prefix * P;
            // Drive the file admission directly to put discard precisely
            // between registering RSS and pinning the new frames. No sleep
            // or assumption about the VFS layout scheduler is needed.
            // SAFETY: the loan is held through resolution, no PTE escapes.
            let grant = unsafe {
                task.mm().hosted_root().resolve_shmem(
                    &task.fault(),
                    at,
                    Access::Write,
                    true,
                    |file, first, count| {
                        assert_eq!(first as u64, prefix);
                        assert_eq!(count, if prefix == 0 { 1 } else { 16 });
                        let last = (first + count - 1) * P as usize;
                        std::thread::scope(|scope| {
                            scope.spawn(|| {
                                if truncate {
                                    file.set_len(last).unwrap();
                                    file.set_len(64 * P as usize).unwrap();
                                } else {
                                    file.punch_hole(last, P as usize).unwrap();
                                }
                            });
                        });
                        file.map(first * P as usize, count * P as usize)
                    },
                )
            }
            .unwrap();
            assert!(grant.is_none());
            drop(task);
            mm.publish_joined().unwrap();
            assert_eq!(mm.resident_bytes(), (prefix * P) as usize);
            let mut seen = Vec::new();
            w.harvest_shmem(|base, n| {
                seen.push((base, n));
                0
            });
            if prefix == 0 {
                assert!(seen.is_empty());
            } else {
                assert_eq!(seen, [(A, 3)]);
            }
            let n = fault(&mut mm, at, Access::Write, &mut w);
            assert_eq!(n, if prefix == 0 { 1 } else { 16 });
            assert_eq!(mm.resident_bytes(), (prefix as usize + n) * P as usize);
            let page = at + (n - 1) as u64 * P;
            w.removed_dirty(page);
            mm.publish_joined().unwrap();
            assert!(shared_account::cell(&v.shared_file(fd).unwrap(), page - A)
                .unwrap()
                .dirty());
            w.remove_range(A..A + 64 * P);
            mm.unmap(A, 64 * P).unwrap();
            assert_eq!(mm.resident_bytes(), 0);
        }
    }
}

#[test]
fn a_late_discard_rejects_a_grant_only_for_overlapping_file_bits() {
    for truncate in [false, true] {
        let (mut v, fd) = inode(false);
        v.allocate_fd(fd, 0, 0, 64 * P).unwrap();
        let file = v.shared_file(fd).unwrap();
        let mut mm = Memory::unprojected(1 << 25);
        map(&v, &mut mm, fd, A, 5 * P, 16, true);
        let task = mm.task_memory().unwrap();
        // SAFETY: retain the loan through the same check as the table writer.
        let grant = unsafe {
            task.mm().hosted_root().resolve_shmem(
                &task.fault(),
                A,
                Access::Read,
                true,
                |file, first, count| file.map(first * P as usize, count * P as usize),
            )
        }
        .unwrap()
        .unwrap();
        assert_eq!(grant.count, 16);
        assert!(grant.is_current());
        file.punch_hole(4 * P as usize, P as usize).unwrap();
        assert!(grant.is_current());
        if truncate {
            file.set_len(20 * P as usize).unwrap();
            file.set_len(64 * P as usize).unwrap();
        } else {
            file.punch_hole(20 * P as usize, P as usize).unwrap();
        }
        assert!(!grant.is_current());
        drop(grant);
        drop(task);
        mm.publish_joined().unwrap();
        assert_eq!(mm.resident_bytes(), 15 * P as usize);
        assert_eq!(mm.read_array::<1>(A + 15 * P), Ok([0]));
        assert_eq!(mm.resident_bytes(), 16 * P as usize);
        mm.unmap(A, 16 * P).unwrap();
        assert_eq!(mm.resident_bytes(), 0);
    }
}

#[test]
fn prior_write_hint_needs_contiguous_matching_file_bindings() {
    let (mut v, fd) = inode(false);
    v.truncate_fd(fd, 64 * P).unwrap();
    let other = v.memfd_create(b"other", 2).unwrap();
    v.allocate_fd(other, 0, 0, 64 * P).unwrap();
    let mut mm = Memory::unprojected(1 << 25);
    for at in [A, B] {
        map(&v, &mut mm, fd, at, 0, 64, true);
    }
    let mut w = HardwareWrites::with_dirty_tracking();
    for i in 0..4 {
        fault(&mut mm, A + i * P, Access::Write, &mut w);
    }
    let task = mm.task_memory().unwrap();
    // SAFETY: the mapping stays live until the simulated table edits finish.
    let grant = unsafe {
        task.mm()
            .hosted_root()
            .resolve_shmem(&task.fault(), B, Access::Read, true, |f, i, n| {
                f.map(i * P as usize, n * P as usize)
            })
    }
    .unwrap()
    .unwrap();
    assert_eq!(grant.count, 19);
    assert_eq!(w.prior_shmem(B, &grant), Some(A));
    assert_eq!(w.prior_shmem(A, &grant), None);
    w.remove_range(A + P..A + 2 * P);
    assert_eq!(w.prior_shmem(B, &grant), None);
    drop(task);
    mm.publish_joined().unwrap();
    // Reuse the same VA and offset for a different file. Even a valid
    // local table at the old hint must not pass the identity check.
    w.remove_range(A..A + 64 * P);
    mm.unmap(A, 64 * P).unwrap();
    map(&v, &mut mm, other, A, 0, 64, true);
    assert_eq!(fault(&mut mm, A, Access::Write, &mut w), 64);
    assert_eq!(w.prior_shmem(B, &grant), None);
}

#[test]
fn final_dirty_bits_survive_disjoint_and_detached_leaf_removal() {
    let (mut v, fd) = inode(false);
    v.allocate_fd(fd, 0, 0, 128 * P).unwrap();
    let mut mm = Memory::unprojected(1 << 25);
    map(&v, &mut mm, fd, A, 0, 128, true);
    let mut w = HardwareWrites::with_dirty_tracking();
    for at in [A, A + 64 * P] {
        assert_eq!(fault(&mut mm, at, Access::Write, &mut w), 64);
    }
    let file = v.shared_file(fd).unwrap();
    let seen = |index: u64| shared_account::cell(&file, index * P).unwrap().dirty();
    {
        let mut batch = w.retirements();
        for index in [63, 2, 2, 70, 127, 64, 30] {
            batch(A + index * P);
        }
    }
    w.remove_range(A..A + 64 * P);
    w.remove_file_leaves(A + 64 * P..A + 96 * P, |va| va == A + 77 * P);
    w.remove_range(A + 64 * P..A + 128 * P);
    assert!(w.is_empty());
    mm.publish_joined().unwrap();
    let actual = (0..128).filter(|i| seen(*i)).collect::<Vec<_>>();
    assert_eq!(actual, [2, 30, 63, 64, 70, 77, 127]);
}

#[test]
fn same_file_two_vas_keep_distinct_rss_and_precise_dirty_intervals() {
    let (mut v, fd) = inode(false);
    v.allocate_fd(fd, 0, 0, 70 * P).unwrap();
    let mut m = Memory::unprojected(1 << 25);
    for at in [A, B] {
        map(&v, &mut m, fd, at, 2 * P, 65, true);
    }
    let mut w = HardwareWrites::with_dirty_tracking();
    for at in [A, B] {
        assert_eq!(fault(&mut m, at, Access::Read, &mut w), 62);
        assert_eq!(fault(&mut m, at + 62 * P, Access::Write, &mut w), 3);
    }
    assert_eq!(m.resident_bytes(), 130 * P as usize);
    let cell = shared_account::cell(&v.shared_file(fd).unwrap(), 4 * P).unwrap();
    let version = cell.version();
    assert!(w.harvest_shmem(|va, _| if va == A {
        5
    } else if va == B {
        4
    } else {
        0
    }));
    m.publish_joined().unwrap();
    let pages = v.mapping_pages(fd, 2 * P, 4 * P, true, true).unwrap();
    let dirty = || pages.iter().map(|p| p.proc_dirty()).collect::<Vec<_>>();
    assert_eq!(dirty(), [true, false, true, false]);
    assert_eq!(
        cell.version(),
        version + 1,
        "publish one write per inode offset"
    );
    v.sync_file_range(fd, 4 * P, P, 7).unwrap();
    assert_eq!(dirty(), [true, false, false, false]);
    w.remove_range(A + P..A + 2 * P);
    w.removed_dirty(A + P);
    w.removed_dirty(A + 3 * P);
    m.publish_joined().unwrap();
    assert_eq!(dirty(), [true, false, false, true]);
    w.remove_range(0..u64::MAX);
    assert!(w.is_empty());
    // A single CPU pin demotes only the accessed bit, with no RSS spike.
    assert_eq!(m.read_array::<1>(A + 5 * P), Ok([0]));
    assert_eq!(m.resident_bytes(), 130 * P as usize);
    let mut child = m.try_fork().unwrap();
    assert_eq!(child.resident_bytes(), 130 * P as usize);
    child.protect(A + P, P, Permissions::R).unwrap();
    child.unmap(A + P, 3 * P).unwrap();
    assert_eq!(child.resident_bytes(), 127 * P as usize);
    child
        .remap(B + 4 * P, 8 * P, 0x880000, 5 * P, false)
        .unwrap();
    assert_eq!(child.resident_bytes(), 124 * P as usize);
    child.unmap(0x880000, 5 * P).unwrap();
    assert_eq!(child.resident_bytes(), 119 * P as usize);
    assert_eq!(m.resident_bytes(), 130 * P as usize);
    m.unmap(A, 65 * P).unwrap();
    m.unmap(B, 65 * P).unwrap();
    assert_eq!(m.resident_bytes(), 0);
}

#[test]
fn disjoint_faults_do_not_prefault_the_next_gap_or_share_dirty_bits() {
    let (mut v, fd) = inode(false);
    v.truncate_fd(fd, 64 * P).unwrap();
    let mut mm = Memory::unprojected(1 << 25);
    map(&v, &mut mm, fd, A, 0, 64, true);
    let mut writes = HardwareWrites::with_dirty_tracking();
    for i in [0, 16, 32, 48, 49, 50] {
        assert_eq!(fault(&mut mm, A + i * P, Access::Write, &mut writes), 1);
    }
    assert_eq!((mm.resident_bytes(), blocks(&v, fd)), (6 * P as usize, 6));
    let mut seen = Vec::new();
    writes.harvest_shmem(|at, n| {
        seen.push(((at - A) / P, n));
        u64::from(at == A + 16 * P || at == A + 48 * P)
    });
    assert_eq!(seen, [(0, 1), (16, 1), (32, 1), (48, 3)]);
    mm.publish_joined().unwrap();
    for i in [0, 16, 32, 48, 49, 50] {
        let pages = v.mapping_pages(fd, i * P, P, true, true).unwrap();
        assert_eq!(pages[0].proc_dirty(), matches!(i, 16 | 48));
    }
    writes.remove_range(A + 16 * P..A + 17 * P);
    mm.unmap(A + 16 * P, P).unwrap();
    assert_eq!(mm.resident_bytes(), 5 * P as usize);
    let mut child = mm.try_fork().unwrap();
    assert_eq!(child.resident_bytes(), 5 * P as usize);
    child.unmap(A, 64 * P).unwrap();
    assert_eq!(child.resident_bytes(), 0);
    assert_eq!(mm.resident_bytes(), 5 * P as usize);
    writes.remove_range(0..u64::MAX);
    mm.unmap(A, 64 * P).unwrap();
    assert_eq!(mm.resident_bytes(), 0);
}

#[test]
fn sparse_faults_clip_both_file_and_vma_and_abort_without_a_charge() {
    for (file_size, mapped) in [(8 * P, 8), (1024 * P, 8), (19 * P + 1, 64)] {
        let (mut v, fd) = inode(false);
        v.truncate_fd(fd, file_size).unwrap();
        let mut mm = Memory::unprojected(1 << 25);
        map(&v, &mut mm, fd, A, 0, mapped, true);
        let mut w = HardwareWrites::with_dirty_tracking();
        let task = mm.task_memory().unwrap();
        // SAFETY: admission fails before any PTE or byte loan escapes.
        assert!(unsafe {
            task.mm().hosted_root().resolve_shmem(
                &task.fault(),
                A,
                Access::Write,
                true,
                |_, _, _| Err::<(), _>(trames_shared::io::ErrorKind::OutOfMemory.into()),
            )
        }
        .unwrap()
        .is_none());
        drop(task);
        mm.publish_joined().unwrap();
        assert_eq!((blocks(&v, fd), mm.resident_bytes()), (0, 0));
        for i in 0..3 {
            assert_eq!(fault(&mut mm, A + i * P, Access::Write, &mut w), 1);
        }
        let n = fault(&mut mm, A + 3 * P, Access::Write, &mut w);
        if mapped < 16 {
            assert_eq!(n, 1);
        } else {
            assert_eq!(n, 16);
            assert_eq!(fault(&mut mm, A + 19 * P, Access::Write, &mut w), 1);
            assert_eq!(fault(&mut mm, A + 20 * P, Access::Write, &mut w), 0);
        }
        let expected = if mapped < 16 { 4 } else { 20 };
        assert_eq!(blocks(&v, fd), expected);
        assert_eq!(mm.resident_bytes(), (expected * P) as usize);
        mm.unmap(A, mapped * P).unwrap();
        assert_eq!(mm.resident_bytes(), 0);
    }
}

#[test]
fn a_hole_revokes_only_its_own_write_source_and_dontfork_preserves_both_sides() {
    let (mut v, fd) = inode(false);
    v.allocate_fd(fd, 0, 0, 64 * P).unwrap();
    let mut mm = Memory::unprojected(1 << 25);
    map(&v, &mut mm, fd, A, 0, 64, true);
    let mut w = HardwareWrites::with_dirty_tracking();
    assert_eq!(fault(&mut mm, A, Access::Write, &mut w), 64);
    mm.advise_fork(A + 22 * P, 3 * P, 10).unwrap();
    let mut child = mm.try_fork().unwrap();
    assert_eq!(child.resident_bytes(), 61 * P as usize);
    assert!(child.read_array::<1>(A + 23 * P).is_err());
    let file = v.shared_file(fd).unwrap();
    let cell = shared_account::cell(&file, 4 * P).unwrap();
    w.removed_dirty(A + 4 * P);
    v.allocate_fd(fd, PUNCH_KEEP_SIZE, 4 * P, P).unwrap();
    assert_eq!(mm.resident_bytes(), 63 * P as usize);
    assert_eq!(child.resident_bytes(), 60 * P as usize);
    let version = cell.version();
    w.removed_dirty(A + 4 * P);
    w.removed_dirty(A + 5 * P);
    mm.publish_joined().unwrap();
    assert_eq!(cell.version(), version);
    assert!(!cell.dirty());
    assert!(shared_account::cell(&file, 5 * P).unwrap().dirty());
    w.remove_range(A + 4 * P..A + 5 * P);
    child.write_array(A + 4 * P, [123]).unwrap();
    assert_eq!(mm.read_array::<1>(A + 4 * P), Ok([123]));
    assert_eq!(mm.resident_bytes(), 64 * P as usize);
    assert_eq!(child.resident_bytes(), 61 * P as usize);
}

#[test]
fn concurrent_first_faults_share_one_charge_and_one_rss_mask() {
    let (mut v, fd) = inode(false);
    v.truncate_fd(fd, 64 * P).unwrap();
    let mut mm = Memory::unprojected(1 << 25);
    map(&v, &mut mm, fd, A, 0, 64, true);
    let group = MemoryCgroup::new(None);
    group.set_limit(4 * P as usize);
    let target = Arc::new(CgroupMemoryTarget::default());
    target.set(Some(group.clone()));
    let task = mm.task_memory().unwrap();
    let barrier = std::sync::Barrier::new(8);
    let successes = core::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                let _scope = target.scope();
                barrier.wait();
                // SAFETY: mappings retain the inode for the entire callback.
                let grant = unsafe {
                    task.mm().hosted_root().resolve_shmem(
                        &task.fault(),
                        A,
                        Access::Write,
                        true,
                        |f, i, n| f.map(i * P as usize, n * P as usize),
                    )
                }
                .unwrap();
                if grant.is_some() {
                    successes.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                }
            });
        }
    });
    assert!(successes.into_inner() > 0);
    drop(task);
    mm.publish_joined().unwrap();
    assert_eq!(
        (blocks(&v, fd), mm.resident_bytes(), group.current()),
        (1, P as usize, P as usize)
    );
    let mut w = HardwareWrites::with_dirty_tracking();
    let _scope = target.scope();
    for i in 1..4 {
        assert_eq!(fault(&mut mm, A + i * P, Access::Write, &mut w), 1);
    }
    assert_eq!(group.current(), 4 * P as usize);
    assert_eq!(fault(&mut mm, A + 4 * P, Access::Write, &mut w), 0);
    assert_eq!((blocks(&v, fd), mm.resident_bytes()), (4, 4 * P as usize));
    w.remove_range(0..u64::MAX);
    mm.unmap(A, 64 * P).unwrap();
    v.truncate_fd(fd, 0).unwrap();
    assert_eq!(group.current(), 0);
}
