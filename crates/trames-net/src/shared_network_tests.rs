// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use std::sync::Barrier;

#[test]
fn transport_observers_join_the_original_admission_before_accessing_socket_state() {
    struct Wake;
    impl trames_shared::IoWake for Wake {
        fn wake_io(&self, _: &Arc<trames_shared::IoSignal>) {}
    }
    let owner: Arc<dyn trames_shared::IoWake> = Arc::new(Wake);
    let holder = trames_shared::IoSignal::new(1, Arc::downgrade(&owner));
    let fabric = Fabric::new().unwrap();
    let net = Network::virtual_network(&fabric, 2, NetworkMode::Loopback).unwrap();
    for kind in [1, 2] {
        let waiting = trames_shared::IoSignal::new(2, Arc::downgrade(&owner));
        let socket = net.socket(2, kind, 0).unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        if kind == 1 {
            socket.listen(2).unwrap();
        }
        // Both first subscription and reuse of an existing UDP source
        // must release the executor if another CPU is driving packets.
        for _ in 0..2 {
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::scope(|scope| {
                let deferred = fabric
                    .with_admission(&holder, || {
                        let tx = &tx;
                        let waiting = &waiting;
                        let socket = &socket;
                        scope.spawn(move || {
                            tx.send(socket.subscribe_io_ready(waiting, true)).unwrap();
                        });
                        let wait = rx
                            .recv_timeout(core::time::Duration::from_secs(2))
                            .unwrap()
                            .unwrap();
                        assert!(!waiting.ready());
                        wait
                    })
                    .ok()
                    .unwrap();
                assert!(waiting.ready());
                drop(deferred);
                waiting.reset();
                drop(socket.subscribe_io_ready(&waiting, true).unwrap());
            });
        }
    }
}

#[test]
fn revision_observers_do_not_contend_with_packet_processing_or_bypass_control_admission() {
    struct Wake;
    impl trames_shared::IoWake for Wake {
        fn wake_io(&self, _: &Arc<trames_shared::IoSignal>) {}
    }
    let owner: Arc<dyn trames_shared::IoWake> = Arc::new(Wake);
    let holder = trames_shared::IoSignal::new(1, Arc::downgrade(&owner));
    let waiting = trames_shared::IoSignal::new(2, Arc::downgrade(&owner));
    let fabric = Fabric::new().unwrap();
    let net = Network::virtual_network(&fabric, 2, NetworkMode::Loopback).unwrap();
    let socket = net.socket(2, 2, 0).unwrap();
    let expected = socket.wait_revision();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let subscription = fabric
            .with_admission(&holder, || {
                scope.spawn(|| {
                    let revision = socket.wait_revision();
                    let pending = socket
                        .with_control(&waiting, |_| panic!("concurrent packet mutation"))
                        .err()
                        .unwrap();
                    tx.send((revision, pending)).unwrap();
                });
                let (revision, pending) =
                    rx.recv_timeout(core::time::Duration::from_secs(3)).unwrap();
                assert_eq!(revision, expected);
                assert!(!waiting.ready());
                pending
            })
            .ok()
            .unwrap();
        assert!(waiting.ready());
        drop(subscription);
    });
    assert!(socket.with_control(&waiting, |_| ()).is_ok());
}

#[test]
fn dns_reply_wakes_the_retained_native_wait_without_polling_or_a_guest_tick() {
    for (kind, connected) in [(2, false), (2, true), (1, true)] {
        let network = Network::new(NetworkMode::Outbound);
        let socket = network.socket(2, kind, 0).unwrap();
        let peer = "169.254.0.53:53".parse().unwrap();
        if connected {
            socket.connect(peer).unwrap();
        } else {
            // Acquire this unconnected socket's DNS endpoint before arming.
            socket.send(b"xx", 0, Some(peer)).unwrap();
            socket.recv(512, 0).unwrap();
        }
        let (sources, delay) = socket.wait_interests();
        assert!(delay.is_none(), "native DNS must not need a periodic timer");
        let mut wait = trames_shared::HostWait::new().unwrap();
        wait.begin();
        let mut notifications = 0;
        for source in &sources {
            if matches!(source, WaitSource::Local(_)) {
                let observer = source.open().unwrap();
                source.drain();
                wait.watch_owned(observer, false).unwrap();
                notifications += 1;
            }
        }
        assert_eq!(
            notifications, 1,
            "DNS completion must be an actual wait source"
        );
        let query = b"\x12\x34\x01\x00\x00\x01\0\0\0\0\0\0\x09localhost\0\0\x01\0\x01";
        let start = trames_shared::time::Instant::now();
        wait.until(start + Duration::from_secs(2));
        std::thread::scope(|scope| {
            let socket = &socket;
            scope.spawn(move || {
                let framed;
                let bytes = if kind == 1 {
                    framed = [&(query.len() as u16).to_be_bytes()[..], query].concat();
                    &framed[..]
                } else {
                    &query[..]
                };
                socket.send(bytes, 0, (!connected).then_some(peer)).unwrap();
            });
            wait.wait().unwrap();
            // An idle observer also wakes to arm the first query deadline.
            // If that won, drain and recheck before waiting for delivery.
            if matches!(socket.recv(512, MSG_PEEK), Err(NetError(11))) {
                // The first HostWait has its own self-wake pending after
                // dispatching the observer. Use a fresh wait for the reply.
                let mut wait = trames_shared::HostWait::new().unwrap();
                wait.begin();
                for source in &sources {
                    if matches!(source, WaitSource::Local(_)) {
                        wait.watch_owned(source.open().unwrap(), false).unwrap();
                    }
                }
                wait.until(start + Duration::from_secs(2));
                if matches!(socket.recv(512, MSG_PEEK), Err(NetError(11))) {
                    wait.wait().unwrap();
                }
            }
        });
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "wait slept until its timeout"
        );
        let response = socket.recv(512, 0).unwrap().data;
        let response = if kind == 1 {
            &response[2..]
        } else {
            &response[..]
        };
        assert_eq!(&response[..2], &query[..2]);
        assert_eq!(response[3] & 15, 0);
    }
}

#[test]
fn complete_network_graph_is_shared_and_concurrent_creation_has_one_quota() {
    fn shared<T: Send + Sync>() {}
    shared::<Network>();
    shared::<Socket>();
    shared::<Fabric>();
    let fabric = Fabric::new().unwrap();
    let mut network = Network::virtual_network(&fabric, 2, NetworkMode::Outbound).unwrap();
    const LIMIT: usize = 128;
    Arc::get_mut(&mut network.1)
        .expect("unpublished namespace")
        .socket_count = Arc::new(crate::socket_quota::Quota::with_limit(LIMIT));
    let ready = Barrier::new(9);
    let release = Barrier::new(9);
    std::thread::scope(|scope| {
        for _ in 0..8 {
            let (network, ready, release) = (&network, &ready, &release);
            scope.spawn(move || {
                let sockets: Vec<_> = (0..LIMIT / 8 + 1)
                    .filter_map(|_| match network.socket(2, 2, 0) {
                        Ok(s) => Some(s),
                        Err(e) => {
                            assert_eq!(e, NetError(24));
                            None
                        }
                    })
                    .collect();
                ready.wait();
                release.wait();
                drop(sockets);
            });
        }
        ready.wait();
        let live = network.live_sockets();
        let saturated = matches!(network.socket(2, 2, 0), Err(NetError(24)));
        release.wait();
        assert_eq!(live, LIMIT);
        assert!(saturated);
    });
    assert_eq!(network.live_sockets(), 0);
    drop(network);
    assert_eq!(fabric.stats().environments, 0);
}

#[test]
fn connected_dns_wait_is_local_and_subsequent_reply_is_observable() {
    struct Wake;
    impl trames_shared::IoWake for Wake {
        fn wake_io(&self, _: &Arc<trames_shared::IoSignal>) {}
    }
    let target: Arc<dyn trames_shared::IoWake> = Arc::new(Wake);
    let signal = trames_shared::IoSignal::new(1, Arc::downgrade(&target));
    for kind in [1, 2] {
        let network = Network::new(NetworkMode::Loopback);
        let socket = network.socket(2, kind, 0).unwrap();
        socket.connect("127.0.0.53:53".parse().unwrap()).unwrap();
        let mut subscriptions = Vec::new();
        let (fds, delay) = socket
            .subscribe_sources(&signal, &mut subscriptions)
            .unwrap();
        assert!(fds.is_empty() && delay.is_none());
        assert_eq!(subscriptions.len(), 1);
        for _ in 0..2 {
            signal.reset();
            let bytes = if kind == 1 { &[0, 11][..] } else { b"xx" };
            socket.send(bytes, 0, None).unwrap();
            assert!(signal.ready());
            if kind == 1 {
                break;
            }
            socket.recv(512, 0).unwrap();
        }
    }
}
#[test]
fn socket_admission_defers_control_and_data_before_effects() {
    struct Wake;
    impl trames_shared::IoWake for Wake {
        fn wake_io(&self, _: &Arc<trames_shared::IoSignal>) {}
    }
    let owner: Arc<dyn trames_shared::IoWake> = Arc::new(Wake);
    let current = trames_shared::IoSignal::new(1, Arc::downgrade(&owner));
    let next = trames_shared::IoSignal::new(2, Arc::downgrade(&owner));
    let net = Network::virtual_network(&Fabric::new().unwrap(), 2, NetworkMode::Full).unwrap();
    let socket = net.socket(2, 2, 0).unwrap();
    let address = "127.0.0.1:38562".parse().unwrap();
    let wait = socket
        .with_data(&current, |s| {
            let waiting = std::thread::scope(|threads| {
                threads
                    .spawn(|| s.with_control(&next, |s| s.bind(address)).err().unwrap())
                    .join()
                    .unwrap()
            });
            assert_eq!(s.local_addr().unwrap().port(), 0);
            assert!(!next.ready());
            waiting
        })
        .ok()
        .unwrap();
    assert!(next.ready());
    drop(wait);
    next.reset();
    let wait = socket
        .with_control(&next, |s| {
            s.bind(address).unwrap();
            s.set_io_timeout(true, Some(Duration::from_secs(1)));
            assert_eq!(s.local_addr(), Ok(address));
            let waiting = std::thread::scope(|threads| {
                threads
                    .spawn(|| {
                        s.with_data(&current, |s| s.send(b"early", 0, Some(address)))
                            .err()
                            .unwrap()
                    })
                    .join()
                    .unwrap()
            });
            assert!(!current.ready());
            waiting
        })
        .ok()
        .unwrap();
    assert!(current.ready());
    drop(wait);
    current.reset();
    socket
        .with_data(&current, |s| {
            assert!(matches!(s.recv(8, 0), Err(NetError(11))));
            assert_eq!(s.send(b"retry", 0, Some(address)), Ok(5));
            assert_eq!(s.recv(8, 0).unwrap().data, b"retry");
        })
        .ok()
        .unwrap();
}
#[test]
fn competing_virtual_binds_publish_one_port_and_close_on_the_worker() {
    let fabric = Fabric::new().unwrap();
    let network = Network::virtual_network(&fabric, 2, NetworkMode::Outbound).unwrap();
    let original_handles = fabric.stats().stack_sockets;
    let gate = Barrier::new(8);
    let address = "10.0.0.2:32123".parse().unwrap();
    let sockets: Vec<_> = (0..8).map(|_| network.socket(2, 2, 0).unwrap()).collect();
    let results: Vec<_> = std::thread::scope(|scope| {
        sockets
            .iter()
            .map(|s| {
                let gate = &gate;
                scope.spawn(move || {
                    gate.wait();
                    s.bind(address)
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|j| j.join().unwrap())
            .collect()
    });
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    assert!(results
        .iter()
        .all(|r| *r == Ok(()) || *r == Err(NetError(98))));
    std::thread::spawn(move || drop(sockets)).join().unwrap();
    assert_eq!(network.live_sockets(), 0);
    assert_eq!(fabric.stats().stack_sockets, original_handles);
}

#[test]
fn independent_virtual_udp_operations_progress_on_the_same_fabric() {
    let fabric = Fabric::new().unwrap();
    let a = Network::virtual_network(&fabric, 2, NetworkMode::Outbound).unwrap();
    let b = Network::virtual_network(&fabric, 3, NetworkMode::Outbound).unwrap();
    let pairs: Vec<_> = (0..4)
        .map(|i| {
            let tx = a.socket(2, 2, 0).unwrap();
            let rx = b.socket(2, 2, 0).unwrap();
            rx.bind(SocketAddr::new("10.0.0.3".parse().unwrap(), 33000 + i))
                .unwrap();
            (tx, rx)
        })
        .collect();
    std::thread::scope(|scope| {
        for (tx, rx) in &pairs {
            scope.spawn(move || {
                let peer = rx.local_addr().unwrap();
                for n in 0u32..100 {
                    tx.send(&n.to_le_bytes(), 0, Some(peer)).unwrap();
                    let end = trames_shared::time::Instant::now() + Duration::from_secs(3);
                    loop {
                        match rx.recv(4, 0) {
                            Ok(r) => {
                                assert_eq!(r.data, n.to_le_bytes());
                                break;
                            }
                            Err(NetError(11)) if trames_shared::time::Instant::now() < end => {
                                wait(&[(rx.clone(), 1)], Duration::from_millis(1)).unwrap();
                            }
                            Err(e) => panic!("UDP did not progress: {e:?}"),
                        }
                    }
                }
            });
        }
    });
}

#[test]
fn separate_fabrics_exchange_packets_and_isolate_named_links() {
    let directory = std::env::temp_dir().join(format!("trames-link-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let a = Fabric::new().unwrap();
    let b = Fabric::new().unwrap();
    a.attach(&directory, 2, false).unwrap();
    b.attach(&directory, 3, false).unwrap();
    assert!(Fabric::new().unwrap().attach(&directory, 2, false).is_err());
    let na = Network::virtual_network(&a, 2, NetworkMode::Outbound).unwrap();
    let nb = Network::virtual_network(&b, 3, NetworkMode::Outbound).unwrap();
    let tx = na.socket(2, 2, 0).unwrap();
    let rx = nb.socket(2, 2, 0).unwrap();
    rx.bind("0.0.0.0:32001".parse().unwrap()).unwrap();
    tx.send(b"separate", 0, Some("10.0.0.3:32001".parse().unwrap()))
        .unwrap();
    // The library caller drives both explicit fabrics during ARP resolution;
    // product execution registers each fabric as an original protocol resource.
    wait(&[(tx.clone(), 0), (rx.clone(), 1)], Duration::from_secs(1)).unwrap();
    assert_eq!(rx.recv(64, 0).unwrap().data, b"separate");
    let (sources, _) = rx.wait_interests();
    assert!(sources.iter().any(|s| matches!(s, WaitSource::Wire(_))));
    // A different directory can reuse the same address and port without joining.
    let other = directory.join("other");
    std::fs::create_dir(&other).unwrap();
    let c = Fabric::new().unwrap();
    c.attach(&other, 3, false).unwrap();
    let nc = Network::virtual_network(&c, 3, NetworkMode::Outbound).unwrap();
    let isolated = nc.socket(2, 2, 0).unwrap();
    isolated.bind("0.0.0.0:32001".parse().unwrap()).unwrap();
    assert!(matches!(isolated.recv(64, 0), Err(NetError(11))));
    drop((sources, isolated, nc, c, rx, tx, nb, na, a, b));
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn separate_fabrics_transfer_8mib_tcp_and_64_fragmented_udp_records_over_real_wire() {
    #[track_caller]
    fn until<T>(s: &Arc<Socket>, mut f: impl FnMut() -> Result<T>) -> T {
        let end = trames_shared::time::Instant::now() + Duration::from_secs(30);
        loop {
            match f() {
                Ok(v) => return v,
                Err(NetError(11 | 115)) => (),
                Err(e) => panic!("{e}"),
            }
            assert!(
                trames_shared::time::Instant::now() < end,
                "wire transfer timed out"
            );
            wait(&[(s.clone(), 5)], Duration::from_millis(2)).unwrap();
        }
    }
    let directory = std::env::temp_dir().join(format!("trames-wire-bulk-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let a = Fabric::new().unwrap();
    let b = Fabric::new().unwrap();
    a.attach(&directory, 2, false).unwrap();
    b.attach(&directory, 3, false).unwrap();
    let na = Network::virtual_network(&a, 2, NetworkMode::Outbound).unwrap();
    let nb = Network::virtual_network(&b, 3, NetworkMode::Outbound).unwrap();
    let listener = nb.socket(2, 1, 0).unwrap();
    listener.bind("0.0.0.0:32002".parse().unwrap()).unwrap();
    listener.listen(4).unwrap();
    let rx = nb.socket(2, 2, 0).unwrap();
    rx.bind("0.0.0.0:32003".parse().unwrap()).unwrap();
    let payload: Vec<_> = (0..8 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
    let (finished, completion) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let bytes = &payload;
        let listener = &listener;
        let rx = &rx;
        scope.spawn(move || {
            let accepted = until(listener, || listener.accept()).0;
            trames_shared::eprintln!("wire server accepted");
            let mut got = Vec::new();
            while got.len() < bytes.len() {
                got.extend(until(&accepted, || accepted.recv(65536, 0)).data);
            }
            assert_eq!(&got, bytes);
            trames_shared::eprintln!("wire server received {}", got.len());
            let mut sent = 0;
            while sent < got.len() {
                sent += until(&accepted, || {
                    accepted.send(&got[sent..(sent + 65536).min(got.len())], 0, None)
                });
            }
            trames_shared::eprintln!("wire server sent {}", sent);
            for i in 0..64 {
                let r = until(rx, || rx.recv(60000, 0));
                assert_eq!(r.data.len(), 60000);
                assert!(r.data.iter().all(|b| *b == i));
                assert_eq!(until(rx, || rx.send(&r.data, 0, r.address)), 60000);
            }
            // Standalone library tests have no Runtime executor. Keep driving
            // the original server fabric until the final UDP fragments drain.
            let end = trames_shared::time::Instant::now() + Duration::from_secs(30);
            while completion.try_recv().is_err() {
                assert!(trames_shared::time::Instant::now() < end);
                wait(&[(rx.clone(), 1)], Duration::from_millis(2)).unwrap();
            }
        });
        let client = na.socket(2, 1, 0).unwrap();
        assert_eq!(
            client.connect("10.0.0.3:32002".parse().unwrap()),
            Err(NetError(115))
        );
        until(&client, || {
            if client.connect_complete()? {
                Ok(())
            } else {
                Err(NetError(11))
            }
        });
        trames_shared::eprintln!("wire client connected");
        let mut sent = 0;
        while sent < payload.len() {
            sent += until(&client, || {
                client.send(&payload[sent..(sent + 65536).min(payload.len())], 0, None)
            });
        }
        trames_shared::eprintln!("wire client sent {}", sent);
        let mut got = Vec::new();
        while got.len() < payload.len() {
            got.extend(until(&client, || client.recv(65536, 0)).data);
        }
        assert_eq!(got, payload);
        trames_shared::eprintln!("wire client received {}", got.len());
        let tx = na.socket(2, 2, 0).unwrap();
        for i in 0..64 {
            let bytes = vec![i; 60000];
            assert_eq!(
                until(&tx, || tx.send(
                    &bytes,
                    0,
                    Some("10.0.0.3:32003".parse().unwrap())
                )),
                60000
            );
            assert_eq!(until(&tx, || tx.recv(60000, 0)).data, bytes);
        }
        finished.send(()).unwrap();
    });
    drop((listener, rx, nb, na, a, b));
    assert!(!directory.join("p2").exists() && !directory.join("p3").exists());
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn published_tcp_and_udp_reuse_existing_gateway_and_waiters() {
    use trames_shared::io::{Read, Write};
    let fabric = Fabric::new().unwrap();
    let net = Network::virtual_network(&fabric, 2, NetworkMode::Outbound).unwrap();
    let listener = net.socket(2, 1, 0).unwrap();
    listener.bind("0.0.0.0:35000".parse().unwrap()).unwrap();
    listener.listen(4).unwrap();
    let reservation = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let host = reservation.local_addr().unwrap();
    drop(reservation);
    fabric
        .publish(host, "10.0.0.2:35000".parse().unwrap(), 1)
        .unwrap();
    let worker = std::thread::spawn(move || {
        let mut c = std::net::TcpStream::connect(host).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        c.write_all(b"tcp").unwrap();
        let mut b = [0; 3];
        c.read_exact(&mut b).unwrap();
        assert_eq!(&b, b"ok!");
    });
    let end = trames_shared::time::Instant::now() + Duration::from_secs(3);
    let accepted = loop {
        match listener.accept() {
            Ok((s, _)) => break s,
            Err(NetError(11)) if trames_shared::time::Instant::now() < end => {
                wait(&[(listener.clone(), 1)], Duration::from_millis(20)).unwrap()
            }
            other => panic!("accept: {}", other.err().unwrap()),
        }
    };
    loop {
        match accepted.recv(3, 0) {
            Ok(r) => {
                assert_eq!(r.data, b"tcp");
                break;
            }
            Err(NetError(11)) if trames_shared::time::Instant::now() < end => {
                wait(&[(accepted.clone(), 1)], Duration::from_millis(20)).unwrap()
            }
            other => panic!("recv: {}", other.err().unwrap()),
        }
    }
    accepted.send(b"ok!", 0, None).unwrap();
    // Drive the original stack while the host consumes its reply.
    while !worker.is_finished() && trames_shared::time::Instant::now() < end {
        wait(&[(accepted.clone(), 1)], Duration::from_millis(5)).unwrap();
    }
    worker.join().unwrap();
    let udp = net.socket(2, 2, 0).unwrap();
    udp.bind("0.0.0.0:35001".parse().unwrap()).unwrap();
    let reservation = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let host = reservation.local_addr().unwrap();
    drop(reservation);
    fabric
        .publish(host, "10.0.0.2:35001".parse().unwrap(), 2)
        .unwrap();
    let client = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    client.send_to(b"udp", host).unwrap();
    let received = loop {
        match udp.recv(3, 0) {
            Ok(r) => break r,
            Err(NetError(11)) if trames_shared::time::Instant::now() < end => {
                wait(&[(udp.clone(), 1)], Duration::from_millis(5)).unwrap()
            }
            other => panic!("udp recv: {}", other.err().unwrap()),
        }
    };
    assert_eq!(received.data, b"udp");
    udp.send(b"ok", 0, received.address).unwrap();
    for _ in 0..3 {
        wait(&[(udp.clone(), 1)], Duration::from_millis(1)).unwrap();
    }
    let mut bytes = [0; 2];
    assert_eq!(client.recv(&mut bytes).unwrap(), 2);
    assert_eq!(&bytes, b"ok");
}

#[test]
fn socket_storage_reuses_lowest_holes_with_owned_and_borrowed_storage() {
    use trames_tcpip_core::{
        iface::{SocketSet, SocketStorage},
        socket::udp,
        storage::PacketQueue,
    };
    fn socket() -> udp::Socket {
        udp::Socket::new(PacketQueue::new(0, 0), PacketQueue::new(0, 0))
    }
    let mut set = SocketSet::new(Vec::new());
    let handles: Vec<_> = (0..256).map(|_| set.add(socket())).collect();
    set.remove(handles[101]);
    set.remove(handles[7]);
    assert_eq!(set.add(socket()).slot(), handles[7].slot());
    assert!(!set.contains(handles[7]));
    assert_eq!(set.add(socket()).slot(), handles[101].slot());
    assert!(!set.contains(handles[101]));
    assert_eq!(set.add(socket()).slot(), 256);
    let mut slots: Vec<_> = (0..4).map(|_| SocketStorage::EMPTY).collect();
    let mut borrowed = SocketSet::new(&mut slots[..]);
    let handles: Vec<_> = (0..4).map(|_| borrowed.add(socket())).collect();
    borrowed.remove(handles[2]);
    borrowed.remove(handles[0]);
    assert_eq!(borrowed.add(socket()).slot(), handles[0].slot());
    assert!(!borrowed.contains(handles[0]));
    assert_eq!(borrowed.add(socket()).slot(), handles[2].slot());
    assert!(!borrowed.contains(handles[2]));
    assert_eq!(borrowed.iter().count(), 4);
}

#[test]
fn inet_inode_snapshots_retain_each_original_description_until_last_close() {
    let net = Network::virtual_network(&Fabric::new().unwrap(), 2, NetworkMode::Full).unwrap();
    let sockets: Vec<_> = (0..128)
        .map(|i| {
            let socket = net.socket(2, 2, 0).unwrap();
            socket.publish_inode(1 + i % 2, (1000, 1000));
            socket
        })
        .collect();
    let pinned = net.inet_inodes();
    assert_eq!(pinned.len(), 128);
    std::thread::spawn(move || drop(sockets)).join().unwrap();
    assert_eq!(net.inet_inodes().len(), 128);
    drop(pinned);
    assert!(net.inet_inodes().is_empty());
}

#[test]
fn admitted_binding_waits_for_the_fabric_before_any_port_change() {
    struct Wake;
    impl trames_shared::IoWake for Wake {
        fn wake_io(&self, _: &Arc<trames_shared::IoSignal>) {}
    }
    let target: Arc<dyn trames_shared::IoWake> = Arc::new(Wake);
    let signal = |id| trames_shared::IoSignal::new(id, Arc::downgrade(&target));
    let owner = signal(1);
    let control = signal(2);
    let data = signal(3);
    let fabric = Fabric::new().unwrap();
    let network = Network::virtual_network(&fabric, 2, NetworkMode::Full).unwrap();
    let first = network.socket(2, 2, 0).unwrap();
    let second = network.socket(2, 2, 0).unwrap();
    let address = "127.0.0.1:38999".parse().unwrap();
    let (binding, send) = first
        .with_data(&owner, |_| {
            std::thread::scope(|threads| {
                threads
                    .spawn(|| {
                        let binding = second
                            .with_control(&control, |_| panic!("binding ran before admission"))
                            .err()
                            .unwrap();
                        let send = second
                            .with_data(&data, |_| panic!("send ran before admission"))
                            .err()
                            .unwrap();
                        assert!(!control.ready() && !data.ready());
                        (binding, send)
                    })
                    .join()
                    .unwrap()
            })
        })
        .ok()
        .unwrap();
    assert!(control.ready() && data.ready());
    drop((binding, send));
    control.reset();
    data.reset();
    assert_eq!(second.local_addr().unwrap().port(), 0);
    second
        .with_control(&control, |socket| socket.bind(address))
        .ok()
        .unwrap()
        .unwrap();
    assert_eq!(first.bind(address), Err(NetError(98)));
    first
        .with_data(&data, |socket| socket.send(b"retry", 0, Some(address)))
        .ok()
        .unwrap()
        .unwrap();
    let packet = second.recv(10, 0).unwrap();
    assert_eq!(packet.data, b"retry");
    assert!(matches!(second.recv(10, 0), Err(NetError(11))));
}

#[test]
fn namespace_first_use_publishes_one_live_node_until_last_close() {
    let network = Network::new(NetworkMode::Loopback);
    let fabric = network.1.fabric.fabric().unwrap().clone();
    assert_eq!(fabric.stats().environments, 0);
    let gate = Barrier::new(8);
    std::thread::scope(|threads| {
        for _ in 0..8 {
            threads.spawn(|| {
                gate.wait();
                let stack = network.1.root_stack().unwrap();
                assert!(stack.fabric().same(&fabric));
                assert_eq!(fabric.stats().environments, 1);
            });
        }
    });
    let child = network.isolated().unwrap();
    assert_eq!(fabric.stats().environments, 2);
    let keep = network.socket(16, 3, 0).unwrap();
    drop(network);
    assert_eq!(fabric.stats().environments, 2);
    drop(keep);
    assert_eq!(fabric.stats().environments, 1);
    drop(child);
    assert_eq!(fabric.stats().environments, 0);
}

#[test]
fn hybrid_first_datagrams_share_one_port_across_send_interfaces() {
    let receiver = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    receiver
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let address = receiver.local_addr().unwrap();
    let network = Network::new(NetworkMode::Full);
    let sender = network.socket(2, 2, 0).unwrap();
    assert!(sender.may_bind());
    let gate = Barrier::new(8);
    std::thread::scope(|scope| {
        for id in 0u8..8 {
            let gate = &gate;
            let sender = &sender;
            scope.spawn(move || {
                gate.wait();
                let result = if id % 2 == 0 {
                    sender.send(&[id], 0, Some(address))
                } else {
                    sender.send_datagram(&[id], 0, Some(address), Default::default())
                };
                assert_eq!(result, Ok(1));
            });
        }
    });
    assert!(!sender.may_bind());
    let port = sender.local_addr().unwrap().port();
    let mut seen = 0u8;
    for _ in 0..8 {
        let mut byte = [0];
        let (n, source) = receiver.recv_from(&mut byte).unwrap();
        assert_eq!((n, source.port()), (1, port));
        seen |= 1 << byte[0];
    }
    assert_eq!(seen, 255);
}

#[test]
fn hybrid_admission_covers_the_live_packet_path_and_keeps_native_tcp_independent() {
    struct Wake;
    impl trames_shared::IoWake for Wake {
        fn wake_io(&self, _: &Arc<trames_shared::IoSignal>) {}
    }
    let owner: Arc<dyn trames_shared::IoWake> = Arc::new(Wake);
    let signal = |id| trames_shared::IoSignal::new(id, Arc::downgrade(&owner));
    let first = signal(1);
    let contender = signal(2);
    let net = Network::new(NetworkMode::Full);
    let socket = net.socket(2, 2, 0).unwrap();
    let stream = net.socket(2, 1, 0).unwrap();
    let lazy = net.socket(2, 2, 0).unwrap();
    let pending = signal(4);
    let waiting = net
        .with_packet_path(&first, |_| {
            Ok(std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        let subscription = lazy
                            .with_control(&pending, |_| panic!("premature first bind"))
                            .err()
                            .unwrap();
                        assert!(!pending.ready());
                        assert!(net.1.stack.get().is_none());
                        subscription
                    })
                    .join()
                    .unwrap()
            }))
        })
        .ok()
        .unwrap()
        .unwrap();
    assert!(pending.ready());
    drop(waiting);
    assert_eq!(lazy.local_addr().unwrap().port(), 0);
    socket
        .with_control(&first, |s| s.bind("0.0.0.0:0".parse().unwrap()))
        .ok()
        .unwrap()
        .unwrap();
    let fabric = net.1.stack.get().unwrap().fabric();
    let wait = fabric
        .with_admission(&first, || {
            std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        let wait = socket
                            .with_data(&contender, |_| panic!("busy fabric"))
                            .err()
                            .unwrap();
                        stream
                            .with_data(&signal(3), |s| assert!(s.direct_control().is_some()))
                            .ok()
                            .unwrap();
                        assert!(!contender.ready());
                        wait
                    })
                    .join()
                    .unwrap()
            })
        })
        .ok()
        .unwrap();
    assert!(contender.ready());
    drop(wait);
    contender.reset();
    socket
        .with_data(&contender, |s| {
            assert_ne!(s.local_addr().unwrap().port(), 0)
        })
        .ok()
        .unwrap();
}

#[test]
fn network_configuration_and_capture_wait_before_entering_the_packet_stack() {
    struct Wake;
    impl trames_shared::IoWake for Wake {
        fn wake_io(&self, _: &Arc<trames_shared::IoSignal>) {}
    }
    let target: Arc<dyn trames_shared::IoWake> = Arc::new(Wake);
    let signal = |id| trames_shared::IoSignal::new(id, Arc::downgrade(&target));
    let net = Network::managed_uplink(NetworkMode::Loopback).unwrap();
    let packet = net.socket(17, 2, 0x0800u16.to_be() as u32).unwrap();
    let config = net.socket(16, 3, 0).unwrap();
    let control = signal(1);
    let data = signal(2);
    let (configuration, receive) = net
        .with_packet_path(&signal(3), |_| {
            Ok(std::thread::scope(|threads| {
                threads
                    .spawn(|| {
                        let a = config
                            .with_control(&control, |_| panic!("premature link change"))
                            .err()
                            .unwrap();
                        let b = packet
                            .with_data(&data, |_| panic!("premature packet consume"))
                            .err()
                            .unwrap();
                        assert!(!data.ready() && !control.ready());
                        (a, b)
                    })
                    .join()
                    .unwrap()
            }))
        })
        .ok()
        .unwrap()
        .unwrap();
    assert!(data.ready() && control.ready());
    drop((configuration, receive));
    control.reset();
    data.reset();
    config
        .with_control(&control, |_| {
            let _topology = net.1.graph.try_write().unwrap();
        })
        .ok()
        .unwrap();
    packet
        .with_data(&data, |s| {
            assert!(matches!(s.recv(80, MSG_DONTWAIT), Err(NetError(11))))
        })
        .ok()
        .unwrap();
}
