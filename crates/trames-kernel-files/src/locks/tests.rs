// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use alloc::{sync::Arc, vec};

fn lock(owner: u64, kind: u16, start: u64, end: u64) -> RecordLock {
    RecordLock {
        owner,
        kind,
        start,
        end,
    }
}
#[test]
fn signed_ranges_and_end_of_file_match_linux() {
    assert_eq!(
        RecordLock::normalize(WRITE, -4, 1, 0, 1),
        Err(Error::Invalid)
    );
    assert_eq!(
        RecordLock::normalize(WRITE, -1, -4, 9, 1),
        Ok(lock(1, WRITE, 4, 8))
    );
    assert_eq!(
        RecordLock::normalize(READ, i64::MAX, -1, 1, 2),
        Err(Error::Overflow)
    );
    assert_eq!(
        RecordLock::normalize(READ, i64::MAX, 1, 0, 2),
        Ok(lock(2, READ, i64::MAX as u64, u64::MAX))
    );
    assert_eq!(
        RecordLock::normalize(READ, i64::MAX, 2, 0, 2),
        Err(Error::Overflow)
    );
}

#[test]
fn arbitrary_splits_downgrades_and_merges_match_per_byte_ownership() {
    let mut ranges = Ranges::default();
    let mut model = [[UNLOCK; 32]; 4];
    let mut seed = 123u32;
    let mut next = || {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        (seed >> 8) as usize
    };
    for _ in 0..12000 {
        let owner = next() % model.len();
        let mode = (next() % 3) as u16;
        let start = next() % 32;
        let end = start + 1 + next() % (32 - start);
        let req = lock(owner as u64, mode, start as u64, end as u64);
        let blocked = mode != UNLOCK
            && model.iter().enumerate().any(|(i, bytes)| {
                i != owner
                    && bytes[start..end]
                        .iter()
                        .any(|&old| old != UNLOCK && (old == WRITE || mode == WRITE))
            });
        assert_eq!(ranges.conflict(req).is_some(), blocked);
        if blocked {
            assert_eq!(ranges.set(req), Err(Error::Conflict));
        } else {
            let wake = model[owner][start..end]
                .iter()
                .any(|&old| old != UNLOCK && (mode == UNLOCK || mode == READ && old == WRITE));
            assert_eq!(ranges.set(req), Ok(wake));
            model[owner][start..end].fill(mode);
        }
        let mut decoded = [[UNLOCK; 32]; 4];
        let mut last = None::<RecordLock>;
        for &entry in ranges.as_slice() {
            if let Some(previous) = last {
                assert!(
                    previous.owner < entry.owner
                        || previous.owner == entry.owner
                            && (previous.end < entry.start
                                || previous.end == entry.start && previous.kind != entry.kind)
                );
            }
            decoded[entry.owner as usize][entry.start as usize..entry.end as usize]
                .fill(entry.kind);
            last = Some(entry);
        }
        assert_eq!(model, decoded);
    }
}

#[test]
fn ranges_grow_split_and_merge_past_the_old_quota() {
    let mut ranges = Ranges::default();
    for i in 0..4096 {
        ranges.set(lock(1, WRITE, i * 4, i * 4 + 3)).unwrap();
    }
    assert_eq!(ranges.set(lock(1, UNLOCK, 1, 2)), Ok(true));
    assert_eq!(ranges.as_slice().len(), 4097);
    assert_eq!(ranges.set(lock(1, WRITE, 1, 4)), Ok(false));
    assert_eq!(ranges.as_slice().len(), 4095);
    assert!(ranges.held_by(1) && !ranges.held_by(2));
    assert!(ranges.release(1) && !ranges.held_by(1));
}

#[test]
fn dropped_grant_does_not_finish_a_wait_and_only_posix_rechecks_the_fd() {
    let wait = Wait::new((), lock(2, WRITE, 0, 1));
    let mut original = Ranges::default();
    let mut discarded = original.clone();
    assert_eq!(wait.prepare(&mut discarded, || true), Ok(false));
    assert!(wait.pending());
    original.set(lock(1, WRITE, 0, 1)).unwrap();
    let busy = wait.prepare(&mut original, || panic!("still blocked"));
    assert_eq!(busy, Err(Error::Conflict));
    wait.commit(busy);
    assert!(wait.pending());
    original.release(1);
    let stale = wait.prepare(&mut original, || false);
    assert_eq!(stale, Err(Error::BadDescriptor));
    wait.commit(stale);
    assert!(!wait.pending());
    assert_eq!(wait.prepare(&mut original, || true), stale);
    assert!(original.as_slice().is_empty());
    let ofd = Wait::new((), lock(OFD_LOCK_OWNER | 2, WRITE, 0, 1));
    let grant = ofd.prepare(&mut original, || panic!("OFD is retained"));
    ofd.commit(grant);
    assert!(original.release(OFD_LOCK_OWNER | 2));
    assert_eq!(ofd.prepare(&mut original, || panic!()), Ok(false));
    assert!(original.as_slice().is_empty());
}

#[test]
fn multiple_readers_and_ofd_owners_do_not_hide_posix_cycles() {
    let mut files = [Ranges::default(), Ranges::default()];
    for owner in [OFD_LOCK_OWNER + 3, 1, 2] {
        files[0].set(lock(owner, READ, 0, 8)).unwrap();
    }
    files[1].set(lock(3, WRITE, 0, 8)).unwrap();
    let mut graph = WaitGraph::default();
    let inspect = |w: &Wait<usize>, out: &mut Vec<u32>| w.holders(&files[w.resource], out);
    let first = Arc::new(Wait::new(0, lock(3, WRITE, 0, 8)));
    graph.register(&first, inspect).unwrap();
    let back = Arc::new(Wait::new(1, lock(2, WRITE, 0, 8)));
    assert_eq!(graph.register(&back, inspect), Err(Error::Deadlock));
    graph.remove(&first);
    graph.register(&back, inspect).unwrap();
    graph.remove(&back);
    assert!(graph.is_empty());
    let ofd = Arc::new(Wait::new(0, lock(OFD_LOCK_OWNER + 1, WRITE, 0, 8)));
    graph
        .register(&ofd, |_, _| panic!("OFD waits do not traverse the graph"))
        .unwrap();
    assert!(graph.is_empty());
    let mut holders = vec![];
    first.holders(&files[0], &mut holders);
    assert_eq!(holders, vec![1, 2]);
}

#[test]
fn failed_flock_upgrade_releases_the_old_reader() {
    let mut whole = WholeFile::default();
    assert_eq!(whole.apply(1, Flock::Shared), (Ok(()), false));
    assert_eq!(whole.apply(2, Flock::Shared), (Ok(()), false));
    assert_eq!(
        whole.apply(1, Flock::Exclusive),
        (Err(Error::Conflict), true)
    );
    assert_eq!(whole.apply(2, Flock::Exclusive), (Ok(()), true));
    assert!(!whole.release(1));
    assert!(whole.release(2));
}
