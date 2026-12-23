// SPDX-License-Identifier: GPL-3.0-or-later
use super::{
    group::{self, TaskGroup},
    parents::{Parentage, Relationships},
    wait::{ExitSignal, Record, Wait},
    Task,
};
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering::Relaxed};

struct Thread(u32, AtomicBool, group::Execution<(), u32>);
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
impl group::Participant for Thread {
    type Wait = ();
    type Interrupt = u32;
    fn execution(&self) -> &group::Execution<(), u32> {
        &self.2
    }
    fn cpu_time(&self) -> core::time::Duration {
        core::time::Duration::from_secs(self.0 as u64)
    }
    fn io_usage(&self) -> crate::usage::IoUsage {
        let io = crate::usage::TaskIo::default();
        io.complete_return(63, 0, self.0 as u64);
        io.snapshot()
    }
}
fn thread(id: u32) -> Arc<Thread> {
    Arc::new(Thread(id, AtomicBool::new(true), Default::default()))
}

#[test]
fn cleanup_rejects_reused_ids_and_publishes_the_first_group_status_once() {
    let mut group = TaskGroup::<Thread>::default();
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
    let mut group = TaskGroup::<Thread>::default();
    let (a, b) = (thread(3), thread(4));
    group.register(&a, 3);
    a.2.enter(None).unwrap();
    group.register(&b, 4);
    b.2.enter(None).unwrap();
    let wait = b.2.migrate(|| true, Arc::default).unwrap().wait.unwrap();
    assert_eq!(group.begin_stop(19, || true), Some(true));
    let displaced = group.register(&b, 3).unwrap();
    assert!(Arc::ptr_eq(&a, &displaced.task.unwrap()));
    assert!(a.2.finish(None).is_none());
    assert_eq!(group.acknowledge(), None);
    let request = b.2.finish(Some(true)).unwrap().migration.unwrap();
    assert!(Arc::ptr_eq(&request, &wait));
    assert_eq!(group.acknowledge(), None);
    group.hold(3, &a, false);
    assert_eq!(group.acknowledge(), None);
    group.hold(4, &b, false);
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
    let key = crate::files::pid::descriptor::WaitKey::fresh();
    let mut record = Record {
        id: 13,
        pidfd_key: Some(key),
        traced_by_parent: true,
        ..Default::default()
    };
    assert!(record.publish(Some((19 << 8) | 127), false));
    assert!(!record.publish(Some((20 << 8) | 127), false));
    assert!(record.trace_event(Some(5)));
    let req = Wait::parse(1, 95, [3, 9, 0, 14, 0, 0], |fd| {
        assert_eq!(fd, 9);
        Ok((13, key, true))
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

#[test]
fn displacement_and_late_exit_do_not_steal_a_migration_or_charge_twice() {
    let mut group = TaskGroup::<Thread>::default();
    let (a, b) = (thread(3), thread(4));
    group.register(&a, 3);
    group.register(&b, 4);
    b.2.enter(None).unwrap();
    let wait = b.2.migrate(|| true, Arc::default).unwrap().wait.unwrap();
    let check = |group: &TaskGroup<Thread>| {
        let usage = group.usage(8192);
        assert_eq!(usage.peak_bytes, 8192);
        assert_eq!(usage.cpu, core::time::Duration::from_secs(7));
        assert_eq!(usage.io.text(), b"rchar: 7\nwchar: 0\nsyscr: 2\nsyscw: 0\n");
        assert_eq!(usage.cpu, group.cpu_time());
        assert_eq!(usage.io.text(), group.io_usage().text());
    };
    check(&group);
    group.register(&b, 3).unwrap();
    assert!(group.retire(3, &a).is_none());
    assert!(!b.2.quiescent());
    check(&group);
    let departure = group.retire(4, &b).unwrap();
    assert!(Arc::ptr_eq(
        departure
            .release
            .as_ref()
            .unwrap()
            .migration
            .as_ref()
            .unwrap(),
        &wait
    ));
    assert!(group.retire(3, &b).is_none());
    assert!(!group.has_live_members());
    drop((departure, a, b));
    check(&group);
}

#[test]
fn accounting_moves_only_on_matching_final_cleanup() {
    let mut group = TaskGroup::<Thread>::default();
    let a = thread(8);
    group.register(&a, 8);
    assert_eq!(
        group.begin_exit(8, &a, 9, false, || a.1.store(false, Relaxed)),
        Some(true)
    );
    assert_eq!(group.cpu_time().as_secs(), 8);
    assert!(group.finish_exit(8, &thread(8)).is_none());
    assert_eq!(group.finish_exit(8, &a).unwrap().status, Some(9));
    assert!(group.finish_exit(8, &a).is_none());
    drop(a);
    assert_eq!(group.cpu_time().as_secs(), 8);
    assert_eq!(
        group.io_usage().text(),
        b"rchar: 8\nwchar: 0\nsyscr: 1\nsyscw: 0\n"
    );
}

#[test]
fn slot_tokens_follow_rekeyed_leases_and_pending_work_without_backend_callbacks() {
    let mut group = TaskGroup::<Thread>::default();
    let (a, b) = (thread(3), thread(4));
    group.register(&a, 3);
    a.2.enter(None).unwrap();
    group.register(&b, 4);
    b.2.enter(None).unwrap();
    assert_eq!(a.2.bind_interrupt(10).unwrap().pending, None);
    let migration = b.2.migrate(|| true, Arc::default).unwrap();
    let wait = migration.wait.unwrap();
    let target = migration.target;
    assert_eq!(target, None);
    assert_eq!(
        group.register(&b, 3).unwrap().release.unwrap().interrupt,
        Some(10)
    );
    assert_eq!(a.2.bind_interrupt(77).err(), Some(77));
    let binding = b.2.bind_interrupt(11).unwrap();
    assert_eq!(binding.pending, Some(11));
    assert_eq!(binding.previous, None);
    assert_eq!(a.2.interrupt_target(), None);
    assert_eq!(b.2.interrupt_target(), Some(11));
    assert!(a.2.quiescent());
    assert!(!b.2.quiescent());
    let calls = core::cell::RefCell::new(alloc::vec::Vec::new());
    group.targets().deliver(
        |target| calls.borrow_mut().push(target),
        || calls.borrow_mut().push(0),
        |task| calls.borrow_mut().push(task.tid()),
    );
    assert_eq!(calls.into_inner(), [11, 0, 4]);
    let released = b.2.finish(None).unwrap();
    assert_eq!(released.interrupt, Some(11));
    assert!(Arc::ptr_eq(&released.migration.unwrap(), &wait));
    group.targets().deliver(|_| panic!(), || {}, |_| {});
    assert_eq!(b.2.bind_interrupt(12).err(), Some(12));
    group.register(&b, 3);
    b.2.enter(None).unwrap();
    group.kill();
    assert_eq!(b.2.bind_interrupt(13).unwrap().pending, Some(13));
}

#[test]
fn original_exit_targets_survive_cleanup_and_are_delivered_once() {
    let mut group = TaskGroup::<Thread>::default();
    let termination = group::Termination::default();
    let (a, b) = (thread(3), thread(4));
    group.register(&a, 3);
    a.2.enter(None).unwrap();
    group.register(&b, 4);
    b.2.enter(None).unwrap();
    a.2.bind_interrupt(30).unwrap();
    b.2.bind_interrupt(40).unwrap();
    group
        .begin_exit(3, &a, 0, false, || a.1.store(false, Relaxed))
        .unwrap();
    group.begin_group_exit(-1);
    let (status, targets) = group.request_exit(&termination, 9);
    assert_eq!(status, -1);
    assert!(group.killed());
    assert_eq!(termination.pending(), Some(-1));
    assert!(group.request_exit(&termination, 2).1.is_none());
    group.finish_exit(3, &a).unwrap();
    group
        .begin_exit(4, &b, 0, false, || b.1.store(false, Relaxed))
        .unwrap();
    assert_eq!(group.finish_exit(4, &b).unwrap().status, Some(-1));
    let calls = core::cell::RefCell::new(alloc::vec::Vec::new());
    targets.unwrap().deliver(
        |target| calls.borrow_mut().push(target),
        || calls.borrow_mut().push(0),
        |task| calls.borrow_mut().push(task.tid()),
    );
    assert_eq!(calls.into_inner(), [30, 40, 0, 4]);
}
