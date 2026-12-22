// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::{
    barrier::Dispatch,
    completion::Local,
    sync::{mutex::Wake, Hosted},
};

#[derive(Clone)]
struct Unused;
impl Wake for Unused {
    fn wake(&self) {
        panic!("no waiter");
    }
}
type Running = Lease<usize, u32, Local<Hosted, Unused>>;

#[test]
fn entry_and_late_binding_respect_ownership_and_stop() {
    let pending = Arc::default();
    assert!(Running::enter(&pending, false, true, false).is_none());
    assert!(Running::enter(&pending, false, false, true).is_none());
    let mut stopped = Running::enter(&pending, true, true, true).unwrap();
    assert_eq!(stopped.bind(12, true), (None, false));
    stopped.retire();
    let mut scoped = Running::enter(&pending, true, true, false).unwrap();
    assert_eq!(scoped.bind(12, true), (None, true));
    assert_eq!(scoped.interrupt(), (Some(&12), None));
    assert_eq!(scoped.bind(13, true), (Some(12), false));
    scoped.retire();
    let mut normal = Running::enter(&pending, false, false, false).unwrap();
    assert_eq!(normal.bind(14, true), (None, false));
    normal.retire();
}

#[test]
fn earlier_barrier_rejects_handoff_without_taking_the_view() {
    let pending = Arc::default();
    let mut lease = Running::enter(&pending, false, false, false).unwrap();
    let request = Dispatch::begin();
    assert_eq!(lease.barrier(&mut request.participant(2, 1)), None);
    let view = Arc::new(42);
    assert!(!lease.park(&view));
    assert_eq!(Arc::strong_count(&view), 1);
    assert_eq!(lease.bind(8, false), (None, false));
    let request = request.publish();
    assert!(!request.ready());
    lease.retire();
    assert_eq!(request.finish(), Some(0));
}

#[test]
fn only_original_handoff_may_clear_mapping_request() {
    let pending = Arc::default();
    for stopped in [false, true] {
        let mut lease = Running::enter(&pending, false, false, false).unwrap();
        assert_eq!(lease.interrupt(), (None, None));
        let original = Arc::new(9);
        assert!(lease.park(&original));
        assert!(!lease.park(&Arc::new(10)));
        lease.resume(&Arc::new(9), false);
        assert!(pending.load(Relaxed));
        assert!(Arc::ptr_eq(lease.interrupt().1.unwrap(), &original));
        lease.resume(&original, stopped);
        assert_eq!(pending.load(Relaxed), stopped);
        lease.interrupt();
        lease.resume(&original, false);
        assert!(pending.load(Relaxed));
        lease.retire();
    }
}

#[test]
fn late_barrier_survives_successful_mapping_handoff() {
    let pending = Arc::default();
    let mut lease = Running::enter(&pending, false, false, false).unwrap();
    assert_eq!(lease.bind(42, false), (None, true));
    lease.interrupt();
    let record = Arc::new(1);
    assert!(lease.park(&record));
    let barrier = Dispatch::begin();
    assert_eq!(lease.barrier(&mut barrier.participant(2, 2)), None);
    assert_eq!(lease.barrier(&mut barrier.participant(2, 3)), Some(&42));
    let request = barrier.publish();
    lease.resume(&record, false);
    assert!(pending.load(Relaxed));
    assert!(!request.ready());
    lease.retire();
    assert!(request.ready());
}
