// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

#[test]
fn original_nested_graph_limits_cycles_aliases_and_close_reuse() {
    let mut v = Vfs::default();
    let event = v.eventfd(1, 0).unwrap();
    let nodes: Vec<_> = (0..6).map(|_| v.epoll_create(0).unwrap()).collect();
    v.epoll_ctl(nodes[4], 1, event, 1, 44).unwrap();
    for i in (0..4).rev() {
        v.epoll_ctl(nodes[i], 1, nodes[i + 1], 1, i as u64).unwrap();
    }
    let direct = v.direct_descriptors();
    assert_eq!(
        direct.epoll_control(nodes[4], 1, nodes[5], 1, 55),
        Some(Err(Errno(40)))
    );
    assert_eq!(
        direct.epoll_control(nodes[4], 1, nodes[0], 1, 55),
        Some(Err(Errno(40)))
    );
    assert_eq!(
        v.epoll_wait(nodes[0], 1, |_, _| Ok(None)).unwrap(),
        vec![(1, 0)]
    );
    let alias = v.dup(nodes[1], 0, false).unwrap();
    assert_eq!(
        direct.epoll_control(nodes[0], 1, alias, 1, 99),
        Some(Ok(()))
    );
    let mut ready = v.epoll_wait(nodes[0], 4, |_, _| Ok(None)).unwrap();
    ready.sort_unstable();
    assert_eq!(ready, vec![(1, 0), (1, 99)]);
    assert_eq!(direct.epoll_control(nodes[0], 2, alias, 0, 0), Some(Ok(())));
    let held = direct.epoll(nodes[0]).unwrap().unwrap();
    v.close(nodes[0]).unwrap();
    assert_eq!(v.eventfd(77, 0).unwrap(), nodes[0]);
    assert_eq!(held.epoll_wait(1).unwrap(), vec![(1, 0)]);
    assert_eq!(v.read(nodes[0], 8).unwrap(), 77u64.to_le_bytes());
    v.read(event, 8).unwrap();
    assert!(held.epoll_wait(1).unwrap().is_empty());
}

#[test]
fn opposite_nested_adds_join_foreign_original_graphs_without_a_cycle() {
    for foreign in [false, true] {
        let mut a = Vfs::default();
        let mut b = if foreign { Vfs::default() } else { a.clone() };
        let x = a.epoll_create(0).unwrap();
        let y = b.epoll_create(0).unwrap();
        // Install the original transferred OFDs, with independent descriptor
        // flags, just as a rights receiver does. No control-view copy is used.
        let original_y = b.fds.get(&y).unwrap().open;
        let original_x = a.fds.get(&x).unwrap().open;
        a.fds.insert(
            20,
            Descriptor {
                open: original_y,
                cloexec: false.into(),
            },
        );
        b.fds.insert(
            21,
            Descriptor {
                open: original_x,
                cloexec: false.into(),
            },
        );
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let (send, receive) = std::sync::mpsc::channel();
        let mut workers = Vec::new();
        for (files, fd, target) in [
            (a.direct_descriptors(), x, 20),
            (b.direct_descriptors(), y, 21),
        ] {
            let barrier = barrier.clone();
            let send = send.clone();
            workers.push(std::thread::spawn(move || {
                barrier.wait();
                send.send(files.epoll_control(fd, 1, target, 1, 7)).unwrap();
            }));
        }
        let results: Vec<_> = (0..2)
            .map(|_| {
                receive
                    .recv_timeout(core::time::Duration::from_secs(5))
                    .unwrap()
            })
            .collect();
        assert_eq!(
            results
                .iter()
                .filter(|result| **result == Some(Ok(())))
                .count(),
            1
        );
        assert_eq!(
            results
                .iter()
                .filter(|result| **result == Some(Err(Errno(40))))
                .count(),
            1
        );
        for worker in workers {
            worker.join().unwrap();
        }
    }
}

#[test]
fn nested_graph_churn_and_flat_mod_do_not_lock_recursive_watch_state() {
    let mut v = Vfs::default();
    let a = v.epoll_create(0).unwrap();
    let b = v.epoll_create(0).unwrap();
    let event = v.eventfd(1, 0).unwrap();
    v.epoll_ctl(b, 1, event, 1, 1).unwrap();
    v.epoll_ctl(a, 1, b, 1, 2).unwrap();
    let direct = v.direct_descriptors();
    let original = direct.epoll(a).unwrap().unwrap();
    let (send, receive) = std::sync::mpsc::channel();
    let mut workers = Vec::new();
    for kind in 0..3 {
        let direct = direct.clone();
        let original = original.clone();
        let send = send.clone();
        workers.push(std::thread::spawn(move || {
            for i in 0..1500 {
                match kind {
                    0 => {
                        assert_eq!(direct.epoll_control(a, 2, b, 0, 0), Some(Ok(())));
                        assert_eq!(direct.epoll_control(b, 1, a, 1, 3), Some(Ok(())));
                        assert_eq!(direct.epoll_control(b, 2, a, 0, 0), Some(Ok(())));
                        assert_eq!(direct.epoll_control(a, 1, b, 1, 2), Some(Ok(())));
                    }
                    1 => {
                        assert_eq!(direct.epoll_control(b, 3, event, 1, i), Some(Ok(())));
                    }
                    _ => {
                        let _ = original.epoll_wait(2).unwrap();
                        let _ = original.next_deadline();
                    }
                }
            }
            send.send(()).unwrap();
        }));
    }
    for _ in 0..3 {
        receive
            .recv_timeout(core::time::Duration::from_secs(10))
            .unwrap();
    }
    for worker in workers {
        worker.join().unwrap();
    }
}

#[test]
fn explicit_per_user_limit_covers_nested_and_flat_interests_beyond_1024() {
    let mut v = Vfs::default();
    v.set_descriptor_limit(4096);
    v.next_open.epoll_limits.set(1026);
    let root = v.epoll_create(0).unwrap();
    let child = v.epoll_create(0).unwrap();
    v.epoll_ctl(root, 1, child, 1, 1).unwrap();
    let mut events = Vec::new();
    for i in 0..1025 {
        let event = v.eventfd(0, 0).unwrap();
        v.epoll_ctl(root, 1, event, 1, i).unwrap();
        events.push(event);
    }
    let extra = v.eventfd(0, 0).unwrap();
    assert_eq!(
        v.direct_descriptors().epoll_control(root, 1, extra, 1, 5),
        Some(Err(Errno(28)))
    );
    let event = events.pop().unwrap();
    let other = v.epoll_create(0).unwrap();
    assert_eq!(v.epoll_ctl(other, 1, event, 1, 0), Err(Errno(28)));
    assert_eq!(v.epoll_ctl(root, 1, event, 1, 0), Err(Errno(17)));
    let alias = v.dup(event, 0, false).unwrap();
    v.close(event).unwrap();
    assert_eq!(v.epoll_ctl(other, 1, alias, 1, 0), Err(Errno(28)));
    v.close(alias).unwrap();
    assert_eq!(
        v.direct_descriptors().epoll_control(root, 1, extra, 1, 5),
        Some(Ok(()))
    );
}

#[test]
fn nested_signalfd_uses_waiting_callers_signal_reader_without_a_frozen_owner_table() {
    struct Signals(bool);
    impl SignalReader for Signals {
        fn poll(&self, mask: u64) -> (u16, [u64; 2]) {
            (u16::from(self.0 && mask & 1 != 0), [0; 2])
        }
        fn take(&self, _: u64) -> Option<[u8; 128]> {
            None
        }
        fn subscribe(&self, _: &Arc<IoSignal>) -> Vec<IoSubscription> {
            Vec::new()
        }
    }
    let mut v = Vfs::default();
    let signal = v.signalfd(-1, 1, 0).unwrap();
    let child = v.epoll_create(0).unwrap();
    let root = v.epoll_create(0).unwrap();
    v.epoll_ctl(child, 1, signal, 1, 11).unwrap();
    v.epoll_ctl(root, 1, child, 1, 42).unwrap();
    let files = v.direct_descriptors();
    assert!(
        files.epoll(root).is_none(),
        "a genuinely absent caller provider remains explicit"
    );
    let a = files
        .clone()
        .with_signal_reader(Some(Arc::new(Signals(false))));
    let b = files.with_signal_reader(Some(Arc::new(Signals(true))));
    assert!(a
        .epoll(root)
        .unwrap()
        .unwrap()
        .epoll_wait(1)
        .unwrap()
        .is_empty());
    assert_eq!(
        b.epoll(root).unwrap().unwrap().epoll_wait(1).unwrap(),
        vec![(1, 42)]
    );
    assert!(a
        .epoll(root)
        .unwrap()
        .unwrap()
        .epoll_wait(1)
        .unwrap()
        .is_empty());
}

#[test]
fn epoll_creator_quota_follows_original_files_and_ignores_stale_snapshots() {
    let mut v = Vfs::default();
    v.next_open.epoll_limits.set(1);
    let first = v.epoll_create(0).unwrap();
    let second = v.epoll_create(0).unwrap();
    let event = v.eventfd(1, 0).unwrap();
    let other = v.eventfd(1, 0).unwrap();
    let mut receiver = v.clone();
    receiver.credentials = Credentials::user(1001, 1001);
    let foreign = receiver.epoll_create(0).unwrap();
    receiver.epoll_ctl(first, 1, event, 1, 9).unwrap();
    assert_eq!(v.epoll_ctl(second, 1, other, 1, 1), Err(Errno(28)));
    receiver.epoll_ctl(foreign, 1, other, 1, 1).unwrap();
    let ctl = v.prepare_epoll_control(first, 3, event, 1, 10).unwrap();
    let snapshot = ctl.live.snapshot();
    ctl.run_blocking().unwrap();
    drop(ctl);
    receiver.close(first).unwrap();
    assert_eq!(v.epoll_ctl(second, 1, event, 1, 2), Err(Errno(28)));
    v.close(first).unwrap();
    assert!(!snapshot[0].1.state.get().armed);
    v.epoll_ctl(second, 1, event, 1, 2).unwrap();
    v.epoll_ctl(second, 2, event, 0, 0).unwrap();
    v.epoll_ctl(second, 1, other, 1, 3).unwrap();
    assert_eq!(
        v.epoll_wait(second, 1, |_, _| Ok(None)).unwrap(),
        vec![(1, 3)]
    );
}

#[test]
fn epoll_graph_wait_tracks_busy_resource_and_never_publishes_a_partial_edge() {
    struct Wake;
    impl IoWake for Wake {
        fn wake_io(&self, _: &Arc<IoSignal>) {}
    }
    let mut v = Vfs::default();
    v.next_open.epoll_limits.set(1);
    let source = v.epoll_create(0).unwrap();
    let child = v.epoll_create(0).unwrap();
    let call = v.prepare_epoll_control(source, 1, child, 1, 42).unwrap();
    let graph = &call.live.graph;
    let held = epoll_graph::Graph::join(graph, graph).ok().unwrap();
    let busy = call.attempt_wait().unwrap().unwrap();
    assert!(call.live.gate.ready() && call.live.snapshot().is_empty());
    let task: Arc<dyn IoWake> = Arc::new(Wake);
    let signal = IoSignal::new(1, Arc::downgrade(&task));
    let _listener = busy.subscribe(&signal);
    assert!(!signal.ready());
    drop(held);
    assert!(signal.ready());
    signal.reset();
    let _late = busy.subscribe(&signal);
    assert!(signal.ready());
    assert!(call.attempt().unwrap());
    assert_eq!(call.live.snapshot().len(), 1);
}

#[test]
fn epoll_sysctl_is_shared_permission_checked_and_does_not_evict_existing_watches() {
    let mut v = Vfs::default();
    v.set_runtime_info(
        1,
        RuntimeInfo {
            memory_limit: 25 * 4096 * 10,
            ..Default::default()
        },
    );
    let fd = v.open_at(AT_FDCWD, quota::PATH, 2, 0).unwrap();
    assert_eq!(v.pread(fd, 64, 0).unwrap(), b"222\n");
    let mut child = v.clone();
    child.unshare_user().unwrap();
    assert_eq!(child.pwrite(fd, b"9", 0), Err(Errno(13)));
    assert_eq!(v.pwrite(fd, b"bogus", 0), Err(Errno(22)));
    assert_eq!(v.write(fd, b"0x1\n"), Ok(4));
    assert_eq!(v.write(fd, b"900"), Ok(3));
    assert_eq!(child.pread(fd, 64, 0).unwrap(), b"1\n");
    let ep = v.epoll_create(0).unwrap();
    let a = v.eventfd(1, 0).unwrap();
    let b = v.eventfd(1, 0).unwrap();
    v.epoll_ctl(ep, 1, a, 1, 0).unwrap();
    v.pwrite(fd, b"0", 0).unwrap();
    v.epoll_ctl(ep, 3, a, 1, 99).unwrap();
    assert_eq!(v.epoll_wait(ep, 2, |_, _| Ok(None)).unwrap(), vec![(1, 99)]);
    assert_eq!(v.epoll_ctl(ep, 1, b, 1, 0), Err(Errno(28)));
    v.epoll_ctl(ep, 2, a, 0, 0).unwrap();
    assert_eq!(v.epoll_ctl(ep, 1, b, 1, 0), Err(Errno(28)));
    v.pwrite(fd, b"2", 0).unwrap();
    v.epoll_ctl(ep, 1, b, 1, 0).unwrap();
}

#[test]
fn epoll_dup_watch_survives_number_reuse_until_the_last_original_close() {
    let mut v = Vfs::default();
    v.set_descriptor_limit(2048);
    let ep = v.epoll_create(0).unwrap();
    let fd = v.eventfd(0, 0).unwrap();
    let mut copies: Vec<_> = (0..1100).map(|_| v.dup(fd, 0, false).unwrap()).collect();
    for &copy in &copies {
        v.epoll_ctl(ep, 1, copy, 1, copy as u64).unwrap();
    }
    let last = copies.pop().unwrap();
    v.close(last).unwrap();
    let fresh = v.eventfd(0, 0).unwrap();
    assert_eq!(fresh, last);
    v.epoll_ctl(ep, 1, fresh, 1, 9999).unwrap();
    v.write(fd, &1u64.to_le_bytes()).unwrap();
    assert_eq!(v.epoll_wait(ep, 1101, |_, _| Ok(None)).unwrap().len(), 1100);
    for copy in copies {
        v.close(copy).unwrap();
    }
    v.close(fd).unwrap();
    assert!(v.epoll_wait(ep, 1101, |_, _| Ok(None)).unwrap().is_empty());
    v.write(fresh, &1u64.to_le_bytes()).unwrap();
    assert_eq!(
        v.epoll_wait(ep, 1101, |_, _| Ok(None)).unwrap(),
        vec![(1, 9999)]
    );
}
