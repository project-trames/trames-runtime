// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use alloc::vec;
use core::cell::Cell;

#[derive(Default)]
struct Job {
    when: Cell<Option<u64>>,
    reads: Cell<usize>,
    current: Cell<Interest>,
    cached: Interest,
}
impl Job {
    fn at(when: u64) -> Self {
        Self {
            when: Cell::new(Some(when)),
            ..Self::default()
        }
    }
}
impl Wait for Job {
    type Time = u64;
    fn deadline(&self) -> Option<Self::Time> {
        self.reads.set(self.reads.get() + 1);
        self.when.get()
    }
    fn interest(&self) -> Interest {
        self.current.get()
    }
    fn registration(&mut self) -> &mut Interest {
        &mut self.cached
    }
}

#[test]
fn withdrawal_uses_registration_even_after_interest_changes() {
    let mut queue = Parked::default();
    for id in [7, 8] {
        let job = Job::at(4);
        job.current.set(Interest {
            external: true,
            device: true,
            compiling: true,
        });
        queue.register(id);
        queue.insert(id, job);
        queue[&id].current.set(Interest::default());
    }
    assert_eq!(queue.compile_count(), 2);
    let old = queue.insert(7, Job::at(4)).unwrap();
    assert!(old.cached.external);
    assert_eq!(queue.compile_count(), 1);
    assert!(queue.external() && queue.device_pending());
    queue.remove(&8).unwrap();
    assert!(!queue.external() && !queue.device_pending());
    assert_eq!(queue.compile_count(), 0);
    assert!(queue.remove(&8).is_none());
    assert_eq!(queue.expired(4), vec![7]);
    assert!(queue.expired(4).is_empty());
}

#[test]
fn only_due_records_are_rechecked_and_rearmed() {
    let mut queue = Parked::default();
    for id in 1..=1024 {
        queue.register(id);
        queue.insert(id, Job::at(id as u64));
    }
    queue[&1].when.set(Some(9));
    queue[&2].when.set(None);
    assert_eq!(queue.expired(3), vec![3]);
    for (id, job) in queue.iter() {
        assert_eq!(job.reads.get(), if *id <= 3 { 2 } else { 1 });
    }
    assert_eq!(queue.next_deadline(), Some(4));
    assert_eq!(queue.expired(9), vec![4, 5, 6, 7, 8, 1, 9]);
    // Expiry selects candidates. The original domain can still reclaim a
    // sibling before the scheduler reaches it.
    assert!(queue.remove(&9).is_some());
    assert!(queue.remove(&9).is_none());
}

#[test]
fn reproject_after_clock_change_and_replace_original_number() {
    let mut queue = Parked::default();
    queue.register(6);
    queue.insert(6, Job::at(9));
    queue.register(7);
    queue.insert(7, Job::at(12));
    queue[&7].when.set(Some(2));
    queue.reindex_deadlines();
    assert_eq!(queue.next_deadline(), Some(2));
    queue.insert(7, Job::at(15)).unwrap();
    assert!(queue.expired(2).is_empty());
    assert_eq!(queue.next_deadline(), Some(9));
    assert_eq!(
        queue.into_iter().map(|(id, _)| id).collect::<Vec<_>>(),
        vec![6, 7]
    );
}

#[test]
fn partial_extraction_never_rearms_untouched_records() {
    let mut queue = Parked::default();
    for id in 1..=1024 {
        let job = Job::at(id as u64);
        job.current.set(Interest {
            external: true,
            device: true,
            compiling: true,
        });
        queue.register(id);
        queue.insert(id, job);
    }
    for job in queue.values() {
        job.current.set(Interest::default());
    }
    let first = queue
        .extract_if(|job| job.when.get().unwrap() % 2 == 0)
        .next()
        .unwrap();
    assert_eq!(first.when.get(), Some(2));
    assert_eq!(queue.compile_count(), 1023);
    assert_eq!(
        queue
            .extract_if(|job| job.when.get().unwrap() % 2 == 0)
            .count(),
        511
    );
    assert_eq!(queue.compile_count(), 512);
    assert!(queue.external() && queue.device_pending());
    assert!(queue.values().all(|job| job.reads.get() == 1));
    assert_eq!(queue.expired(6), vec![1, 3, 5]);
    assert_eq!(queue.next_deadline(), Some(7));
    assert_eq!(queue.extract_if(|_| true).count(), 512);
    assert!(!queue.external() && !queue.device_pending());
    assert_eq!(queue.compile_count(), 0);
    assert!(queue.is_empty() && queue.next_deadline().is_none());
}

#[test]
fn bulk_transfer_preserves_original_interests_and_already_issued_expiries() {
    let mut queue = Parked::default();
    for id in 1..=100 {
        let job = Job::at(id as u64);
        job.current.set(Interest {
            external: true,
            device: true,
            compiling: true,
        });
        queue.register(id);
        queue.insert(id, job);
    }
    assert_eq!(queue.expired(1), vec![1]);
    for job in queue.values() {
        job.current.set(Interest::default());
    }
    let mut moved = 0;
    queue.transfer_if(|job| job.when.get().unwrap() > 3, |_| moved += 1);
    assert_eq!(moved, 97);
    assert_eq!(queue.compile_count(), 3);
    assert_eq!(queue.next_deadline(), Some(2));
    assert_eq!(queue[&1].reads.get(), 2);
    assert_eq!(queue[&2].reads.get(), 1);
    assert_eq!(queue.expired(3), vec![2, 3]);
    queue.transfer_if(|_| true, |_| moved += 1);
    assert!(queue.is_empty() && !queue.external() && !queue.device_pending());
    assert_eq!(moved, 100);
}

#[test]
fn resource_deadlines_preserve_ownership_until_the_operation_finishes() {
    use super::Expiry;
    let mut registration = Some(17);
    assert_eq!(Expiry::Recheck.apply(&mut registration, |_| 1), None);
    assert_eq!(registration, Some(17));
    assert_eq!(
        Expiry::Complete.apply(&mut registration, |v| v + 1),
        Some(18)
    );
    assert_eq!(Expiry::Complete.apply(&mut registration, |_| 1), None);
    let mut delay = Some(42);
    assert_eq!(Expiry::Retry.apply(&mut delay, |_| 1), None);
    assert!(delay.is_none());
}

#[test]
fn recheck_observes_provider_time_without_extending_the_scan() {
    let mut queue = Parked::default();
    for (id, at) in [(1, 5), (2, 5), (3, 5), (4, 6)] {
        queue.register(id);
        queue.insert(id, Job::at(at));
    }
    queue[&1].when.set(Some(6)); // provider reports ready as of its query
    queue[&2].when.set(Some(9)); // actual deferral
    let mut reads = 0;
    let mut clock = || {
        reads += 1;
        6
    };
    assert_eq!(
        queue.pop_expired(5, &mut clock).unwrap().when.get(),
        Some(6)
    );
    assert_eq!(
        queue.pop_expired(5, &mut clock).unwrap().when.get(),
        Some(5)
    );
    assert!(queue.pop_expired(5, &mut clock).is_none());
    assert_eq!(reads, 2);
    assert_eq!(queue[&4].reads.get(), 1);
    assert_eq!(queue.expired(6), [4]);
    assert_eq!(queue.next_deadline(), Some(9));
}

#[test]
fn subscribed_review_preserves_wakes_during_the_provider_query() {
    use super::Review;
    let notified = core::cell::Cell::new(false);
    let pending = Review::sample(
        || false,
        || {
            notified.set(true);
            Some(42)
        },
    );
    assert_eq!(pending.deadline(), Some(42));
    assert!(pending.runnable(|| notified.replace(false)));
    assert!(!pending.runnable(|| notified.get()));
    let ready = Review::<u64>::sample(|| true, || panic!());
    assert!(ready.runnable(|| panic!()));
    assert_eq!(ready.deadline(), None);
}

#[test]
fn reusing_a_task_slot_cannot_reallocate_or_resurrect_deadlines() {
    let mut queue = Parked::<Job>::default();
    for pid in 1..=257 {
        queue.register(pid);
    }
    let storage = queue.index.deadlines.as_ptr();
    for turn in 0..3u32 {
        for id in 1..=257u32 {
            if (id + turn) % 2 == 0 {
                assert!(queue.insert_directed(id, Job::default()).is_ok());
            } else {
                assert!(queue
                    .insert(id, Job::at(((id * 67 + turn) % 257).into()))
                    .is_none());
            }
        }
        let mut expected = alloc::collections::BTreeSet::new();
        for pid in 1..=257 {
            if pid % 3 == 0 {
                queue.remove(&pid).unwrap();
            } else if let Some(when) = queue[&pid].when.get() {
                expected.insert((when, pid));
            }
        }
        assert_eq!(
            queue.expired(300),
            expected.into_iter().map(|(_, id)| id).collect::<Vec<_>>()
        );
        queue.transfer_if(|_| true, |_| {});
        assert_eq!(queue.index.deadlines.as_ptr(), storage);
        assert!(queue.is_empty());
    }
    queue.retire(1);
    queue.register(1);
    assert!(queue.get(&1).is_none() && queue.next_deadline().is_none());
}
