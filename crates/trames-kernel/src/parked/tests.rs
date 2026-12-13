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
    queue.insert(6, Job::at(9));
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
