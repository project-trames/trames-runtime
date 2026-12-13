// SPDX-License-Identifier: GPL-3.0-or-later
use super::{
    group::TaskGroup,
    parents::{Parentage, Relationships},
    wait::{ExitSignal, Record, Wait},
    Task,
};
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering::Relaxed};

struct Thread(u32, AtomicBool);
impl Task for Thread {
    fn tid(&self) -> u32 {
        self.0
    }
    fn tgid(&self) -> u32 {
        self.0
    }
    fn live(&self) -> bool {
        self.1.load(Relaxed)
    }
    fn kill_pending(&self) -> bool {
        false
    }
}
fn thread(id: u32) -> Arc<Thread> {
    Arc::new(Thread(id, AtomicBool::new(true)))
}

#[test]
fn cleanup_rejects_reused_ids_and_publishes_the_first_group_status_once() {
    let mut group = TaskGroup::<Thread, ()>::default();
    let (a, b) = (thread(3), thread(4));
    group.register(&a, 3);
    group.register(&b, 4);
    assert_eq!(group.begin_group_exit(42), 42);
    assert_eq!(group.begin_group_exit(2), 42);
    assert_eq!(
        group.begin_exit(4, &b, 1, true, || b.1.store(false, Relaxed)),
        Some(false)
    );
    assert_eq!(group.begin_exit(3, &a, 2, true, || panic!()), None);
    assert_eq!(
        group.begin_exit(3, &a, 2, false, || a.1.store(false, Relaxed)),
        Some(true)
    );
    assert!(group.finish_exit(3, &thread(3)).is_none());
    assert_eq!(group.finish_exit(3, &a).unwrap().status, None);
    assert_eq!(group.exit_status(), None);
    assert_eq!(group.finish_exit(4, &b).unwrap().status, Some(42));
    assert!(group.finish_exit(4, &b).is_none());
    assert_eq!(group.exit_status(), Some(42));
}

#[test]
fn exec_moves_lease_and_stop_only_follows_the_original() {
    let mut group = TaskGroup::<Thread, ()>::default();
    let (a, b) = (thread(3), thread(4));
    group.enter(&a, 3);
    group.enter(&b, 4);
    let wait = group.migrate(&b, Arc::default).unwrap();
    assert_eq!(group.begin_stop(19, || true), Some(true));
    let displaced = group.register(&b, 3).unwrap();
    assert!(Arc::ptr_eq(&a, &displaced.task.unwrap()));
    assert!(group.finish(3, &Arc::downgrade(&a), None).is_empty());
    assert_eq!(group.acknowledge(), None);
    let requests = group.finish(4, &Arc::downgrade(&b), Some(true));
    assert!(requests[0].ptr_eq(&Arc::downgrade(&wait)));
    assert_eq!(group.acknowledge(), None);
    group.hold(3, false);
    assert_eq!(group.acknowledge(), Some(19));
    assert_eq!(group.acknowledge(), None);
    assert_eq!(group.resume().unwrap().code, 6);
    group.begin_stop(20, || true);
    let cont = group.resume().unwrap();
    assert_eq!(
        (cont.interrupted, cont.status, cont.code),
        (Some(20), 20, 5)
    );
}

fn publish(graph: &mut Relationships<Thread>, task: &Arc<Thread>, parent: u32) -> Arc<Parentage> {
    let link = Arc::new(Parentage::default());
    link.set_parent_thread(parent);
    graph.publish(task, task.tid(), &link, None, |_, _| None::<()>);
    link
}
#[test]
fn reparent_preserves_identity_and_defers_parent_death() {
    let mut graph = Relationships::default();
    let (parent, child, reaper) = (thread(3), thread(4), thread(1));
    publish(&mut graph, &parent, 0);
    publish(&mut graph, &reaper, 0);
    let link = publish(&mut graph, &child, 3);
    link.set_death_signal(12);
    assert!(graph.descendant(&child, &parent));
    let changes = graph.retire(
        &parent,
        || Some((1, reaper.clone())),
        Some(|old, new| {
            assert_eq!(link.parent_thread(), 3);
            Some((old, new))
        }),
    );
    assert_eq!(changes.wait_notice, Some((3, 1)));
    assert_eq!(changes.deaths.len(), 1);
    assert!(Arc::ptr_eq(&changes.deaths[0].0, &child));
    assert_eq!(changes.deaths[0].1, 12);
    assert_eq!(link.parent_thread(), 1);
    let reuse = thread(3);
    publish(&mut graph, &reuse, 0);
    assert!(!graph.descendant(&child, &reuse));
    assert!(graph.descendant(&child, &reaper));
    assert!(graph
        .retire(&parent, || panic!(), Some(|_, _| Some(())))
        .deaths
        .is_empty());
    assert!(Arc::ptr_eq(&graph.original(3).unwrap(), &reuse));
}

#[test]
fn zombie_only_transfer_changes_wait_thread_but_retains_clone_class() {
    let mut graph = Relationships::default();
    let (old, new) = (thread(3), thread(4));
    publish(&mut graph, &old, 0);
    publish(&mut graph, &new, 0);
    let owner = Arc::new(Parentage::default());
    owner.set_parent_thread(3);
    let mut child = Record {
        owner: Some(owner),
        exit_signal: ExitSignal::new(10, 1),
        ..Default::default()
    };
    assert_eq!(child.finish(7 << 8, Some((false, 2))), 17);
    let request = |caller, options: u64| {
        Wait::parse(caller, 95, [0, 0, 0, options | 4, 0, 0], |_| panic!()).unwrap()
    };
    let waits = |tid| request(tid, 0xa0000000).matches(&child, |id| id, 0);
    assert!(waits(3));
    let changes = graph.retire(
        &old,
        || Some((4, new)),
        Some(|a, b| child.transfer_owner(a, b).then_some(())),
    );
    assert_eq!(changes.wait_notice, Some(()));
    assert!(!waits(3) && waits(4));
    assert!(!request(4, 0).matches(&child, |id| id, 0));
    let peek = request(4, 0xa1000000).select(&mut child).unwrap();
    assert_eq!(peek.siginfo(2, 501), [17, 0, 1, 2, 501, 7]);
    assert!(!peek.consumed && !child.reaped);
    assert!(request(4, 0xa0000000).select(&mut child).unwrap().consumed);
    assert!(child.reaped && !child.transfer_owner(4, 5));
}

#[test]
fn trap_and_group_events_are_distinct_and_pidfd_is_resolved_once() {
    let mut record = Record {
        id: 13,
        traced_by_parent: true,
        ..Default::default()
    };
    assert!(record.publish(Some((19 << 8) | 127), false));
    assert!(!record.publish(Some((20 << 8) | 127), false));
    assert!(record.trace_event(Some(5)));
    let req = Wait::parse(1, 95, [3, 9, 0, 14, 0, 0], |fd| {
        assert_eq!(fd, 9);
        Ok((13, true))
    })
    .unwrap();
    assert!(req.matches(&record, |_| panic!(), 0));
    assert_eq!(req.select(&mut record).unwrap().code, 4);
    assert_eq!(req.select(&mut record).unwrap().code, 5);
    assert!(req.select(&mut record).is_none());
    assert_eq!(req.unavailable(true), Err(11));
    assert_eq!(req.unavailable(false), Err(10));
    record.finish(0, Some((true, 1)));
    assert!(!record.reaped);
    assert_eq!(req.select(&mut record).unwrap().code, 1);
    assert!(!req.matches(&record, |_| panic!(), 0));
}
