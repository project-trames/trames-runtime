// SPDX-License-Identifier: GPL-3.0-or-later
//! The freestanding allocator rejects allocations or frees under short gates.
use super::{Errno, Result, PREEMPT};
use alloc::{sync::Arc, vec, vec::Vec};
use trames_shared::state::Catalog;
#[path = "../../../../crates/trames-vfs/src/perf/producer.rs"]
mod producer;
#[path = "../../../../crates/trames-vfs/src/perf/resources.rs"]
mod resources;
use producer::{Producer, Record};
use resources::{Cpus, Usage};

pub(super) fn probe() {
    let cpus = Cpus::default();
    let winner = cpus.get_or_insert(65536, || {
        assert!(!PREEMPT.disabled());
        cpus.get_or_insert(65536, || 17);
        42
    });
    assert_eq!(*winner, 17);
    assert!(Arc::ptr_eq(&winner, &cpus.get(65536).unwrap()));
    assert!(cpus.get(32).is_none());

    let usage = Catalog::<Usage>::default();
    let reservation = || usage.edit(|s| s.reserve(1, 2, 8192, 4096, Some(4096)));
    usage.edit(|s| s.alias(1, 4096));
    assert_eq!(reservation(), Err(Errno(1)));
    usage.edit(|s| s.release(1, 2, 4096, 0));
    assert_eq!(reservation(), Ok((4096, 4096)));
    assert_eq!(reservation(), Err(Errno(1)));
    usage.edit(|s| s.release(1, 2, 4096, 4096));

    let producer = Producer::default();
    let record = || Record {
        size: 128,
        len: 16,
        watermark: 64,
        samples: Some(1),
    };
    let tail = || {
        assert!(!PREEMPT.disabled());
        Some(0)
    };
    let prefix = || {
        assert!(!PREEMPT.disabled());
        vec![0; 24]
    };
    let mut commits = Vec::new();
    producer.pause(true);
    assert_eq!(
        producer.submit(
            record(),
            tail,
            prefix,
            |_, _| unreachable!(),
            |_, _| unreachable!()
        ),
        None
    );
    producer.pause(false);
    let first = producer.submit(
        record(),
        tail,
        prefix,
        |at, lost| {
            assert!(!PREEMPT.disabled());
            assert_eq!(at, 0);
            assert_eq!(lost[16..24], 1u64.to_le_bytes());
            let later = producer.submit(
                record(),
                tail,
                prefix,
                |at, p| {
                    assert_eq!(at, 40);
                    assert!(p.is_empty());
                },
                |_, _| unreachable!(),
            );
            assert_eq!(later, Some(false));
        },
        |head, wakes| {
            assert!(!PREEMPT.disabled());
            commits.push((head, wakes));
            if head == 56 {
                // Two further completions during the leader's store transfer
                // their latest contiguous cursor, preserving both wake epochs.
                for at in [56, 72] {
                    assert_eq!(
                        producer.submit(
                            record(),
                            tail,
                            prefix,
                            |start, _| assert_eq!(start, at),
                            |_, _| unreachable!()
                        ),
                        Some(false)
                    );
                }
            }
        },
    );
    assert_eq!(first, Some(true));
    assert_eq!(commits, [(56, 2), (88, 2)]);
}
