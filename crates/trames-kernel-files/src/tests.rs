// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

struct Slot {
    file: Arc<u32>,
    flag: CloseOnExec,
}
impl Slot {
    fn new(n: u32) -> Self {
        Self {
            file: Arc::new(n),
            flag: false.into(),
        }
    }
}
impl FileSlot for Slot {
    fn flag(&self) -> &CloseOnExec {
        &self.flag
    }
    fn copy_with(&self, flag: CloseOnExec) -> Self {
        Self {
            file: self.file.clone(),
            flag,
        }
    }
}

#[test]
fn failed_pair_has_no_effect_and_drain_preserves_both_reservations() {
    let mut t = Table::default();
    t.insert(1, Slot::new(7));
    assert!(matches!(t.reserve::<2>(2), Err(24)));
    assert_eq!(t.pending(), 0);
    let pair = t.reserve::<2>(3).unwrap();
    assert_eq!(pair.numbers(), [0, 2]);
    assert!(matches!(t.duplicate_to(1, 2, false), Err(16)));
    assert_eq!(t.drain().len(), 1);
    assert_eq!(t.available(0, 3), Some(1));
    let single = t.reserve::<1>(2).unwrap();
    assert_eq!(single.numbers(), [1]);
    assert_eq!(t.available(0, 3), None);
    t.publish(pair, [Slot::new(5), Slot::new(6)]);
    t.cancel(single);
    assert_eq!(t.available(0, 2), Some(1));
    assert_eq!(t.pending(), 0);
    assert_eq!(*t[&2].file, 6);
}

#[test]
fn fork_resolves_only_published_slots_and_keeps_private_exec_flags() {
    let mut parent = Table::default();
    parent.insert(5, Slot::new(1));
    parent.insert(MAX_FDS, Slot::new(99));
    let ticket = parent.reserve::<2>(8).unwrap();
    parent.mark_exec(5, 5).unwrap();
    for mut child in [parent.fork(), parent.fork_incremental()] {
        assert_eq!(child.select_capacity(), 64);
        assert_eq!(child.available(0, 2), Some(0));
        assert!(Arc::ptr_eq(&child[&5].file, &parent[&5].file));
        assert!(!parent[&5].flag.same_slot(&child[&5].flag));
        child[&5].flag.set(false);
        assert!(parent[&5].flag.get());
        child[&5].flag.set(true);
        assert_eq!(child.take_exec().len(), 1);
    }
    parent[&5].flag.set(false);
    assert!(parent.take_exec().is_empty());
    assert_eq!(parent.pending(), 2);
    parent.cancel(ticket);
    assert_eq!(parent.available(0, 2), Some(0));
    assert_eq!(parent.available(MAX_FDS, u32::MAX), None);
}

#[test]
fn late_cleanup_cannot_consume_a_reinstalled_description_even_if_the_ofd_matches() {
    let mut t = Table::default();
    t.insert(0, Slot::new(1));
    let old = t[&0].flag.clone();
    assert_eq!(t.duplicate(0, 0, 2, true), Ok(1));
    let replaced = t.duplicate_to(1, 0, false).unwrap().unwrap();
    assert!(old.same_slot(&replaced.flag));
    assert!(Arc::ptr_eq(&t[&0].file, &replaced.file));
    assert!(t.remove_same(0, &old).is_none());
    assert!(!t[&0].flag.get());
    let new = t[&0].flag.clone();
    assert!(t.remove_same(0, &new).is_some());
    assert!(t[&1].flag.get());
}

#[test]
fn incoming_rights_skip_reservations_and_leave_excess_with_the_caller() {
    let mut t = Table::default();
    let pending = t.reserve::<1>(4).unwrap();
    t.insert(2, Slot::new(12));
    let mut slots = [Slot::new(7), Slot::new(8), Slot::new(9)].into_iter();
    assert_eq!(t.receive(&mut slots, 4), [1, 3]);
    assert_eq!(*slots.next().unwrap().file, 9);
    assert_eq!(t.take_range(1, 3).len(), 3);
    assert!(t.is_empty());
    assert_eq!(t.available(0, 4), Some(1));
    t.cancel(pending);
    assert_eq!(t.available(0, 4), Some(0));
}

#[test]
fn sparse_fork_recomputes_select_size_without_private_aliases() {
    let mut t = Table::default();
    t.insert(4095, Slot::new(1));
    t.insert(127, Slot::new(2));
    t.insert(MAX_FDS, Slot::new(3));
    t.remove(&4095);
    assert_eq!(t.select_capacity(), 4096);
    assert_eq!(t.fork().select_capacity(), 128);
    assert_eq!(t.duplicate(127, MAX_FDS, MAX_FDS, false), Err(22));
    assert_eq!(t.duplicate(127, 0, 0, false), Err(24));
    assert_eq!(t.mark_exec(3, 2), Err(22));
}
