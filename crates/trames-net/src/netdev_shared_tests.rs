// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use core::time::Duration;

#[test]
fn topology_readers_and_other_namespace_packets_progress_independently() {
    fn shared<T: Send + Sync>() {}
    shared::<Topology>();
    shared::<View>();
    let mut topology = Topology::default();
    topology.add_space(1, None, None, Arc::default());
    topology.add_space(2, None, None, Arc::default());
    let graph = Arc::new(RwLock::new(topology));
    let namespace_one = graph.read().unwrap().connections(1);
    let held_state = namespace_one.lock().unwrap();
    let held_topology = graph.read().unwrap();
    let worker = graph.clone();
    let (complete, result) = std::sync::mpsc::channel();
    let task = std::thread::spawn(move || {
        let mut packet = crate::conntrack::message(
            "127.0.0.1:40000".parse().unwrap(),
            "127.0.0.1:80".parse().unwrap(),
            6,
            2,
            &[],
        );
        let graph = worker.read().unwrap();
        assert!(graph.native_policy(2, None, &mut packet, None, 0).is_some());
        complete.send(()).unwrap();
    });
    result
        .recv_timeout(Duration::from_secs(2))
        .expect("unrelated namespace blocked behind a topology reader or conntrack lock");
    drop((held_state, held_topology));
    task.join().unwrap();
}

#[test]
fn packet_accounting_needs_no_topology_writer_and_survives_link_move() {
    let root = crate::Network::new(crate::NetworkMode::Full);
    let source = root.isolated().unwrap();
    let destination = root.isolated().unwrap();
    let src = source.namespace_id();
    let dst = destination.namespace_id();
    let loopback = source.1.loopback.clone().unwrap();
    loopback.set(true);
    let graph = source.1.graph.clone();
    let (link, _) = graph
        .write()
        .unwrap()
        .create_veth(src, b"one", dst, b"two")
        .unwrap();
    graph.read().unwrap().account(src, link, 17, true, false);
    let reader = graph.read().unwrap();
    std::thread::scope(|scope| {
        for _ in 0..8 {
            let graph = &graph;
            scope.spawn(move || {
                let graph = graph.read().unwrap();
                for _ in 0..1000 {
                    graph.account(src, 1, 64, true, false);
                    graph.account(src, 1, 32, false, true);
                }
            });
        }
    });
    let stats = reader.device(src, 1).unwrap().stats;
    assert_eq!(
        (stats.tx_packets, stats.tx_bytes, stats.tx_dropped),
        (8000, 512000, 0)
    );
    assert_eq!(
        (stats.rx_packets, stats.rx_bytes, stats.rx_dropped),
        (8000, 256000, 8000)
    );
    loopback.set(false);
    assert!(!reader.device(src, 1).unwrap().up);
    drop(reader);
    let worker = graph.clone();
    std::thread::spawn(move || {
        worker.read().unwrap().account(src, 1, 1, true, false);
    })
    .join()
    .unwrap();
    assert_eq!(
        graph
            .read()
            .unwrap()
            .device(src, 1)
            .unwrap()
            .stats
            .tx_packets,
        8001
    );
    let mut graph = graph.write().unwrap();
    graph
        .change_link(
            src,
            link,
            None,
            Some(&destination),
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    assert_eq!(graph.device(dst, link).unwrap().stats.tx_bytes, 17);
    graph.account(dst, link, 3, true, false);
    assert_eq!(graph.device(dst, link).unwrap().stats.tx_bytes, 20);
}

#[test]
fn unchanged_native_refresh_does_not_wait_for_topology_readers() {
    let info = NetworkInfo {
        id: 0,
        ipv4: "192.0.2.2".parse().unwrap(),
        ipv6: Ipv6Addr::UNSPECIFIED,
        gateway4: "192.0.2.1".parse().unwrap(),
        gateway6: Ipv6Addr::UNSPECIFIED,
        mtu: 1500,
        prefix4: 24,
        prefix6: 0,
    };
    let mut topology = Topology::default();
    topology.add_space(1, None, Some(info), Arc::default());
    topology.refresh_direct(1, true, Some(info));
    let graph = Arc::new(RwLock::new(topology));
    let held = graph.read().unwrap();
    let revision = held.revision();
    let worker = graph.clone();
    let (complete, result) = std::sync::mpsc::channel();
    let task = std::thread::spawn(move || {
        refresh_native(&worker, 1, true, Some(info));
        complete.send(()).unwrap();
    });
    result
        .recv_timeout(Duration::from_secs(2))
        .expect("unchanged refresh needs no writer");
    assert_eq!(held.revision(), revision);
    drop(held);
    task.join().unwrap();
    refresh_native(&graph, 1, true, Some(NetworkInfo { mtu: 1400, ..info }));
    assert_eq!(graph.read().unwrap().device(1, 2).unwrap().mtu, 1400);
    assert_ne!(graph.read().unwrap().revision(), revision);
}

#[test]
fn namespace_topology_and_automatic_names_grow_past_legacy_slots() {
    let root = crate::Network::new(crate::NetworkMode::Loopback);
    let children: Vec<_> = (0..270).map(|_| root.isolated().unwrap()).collect();
    let graph = &root.1.graph;
    let id = children.last().unwrap().namespace_id();
    let peer = children[0].namespace_id();
    {
        let mut g = graph.write().unwrap();
        for i in 0..270 {
            g.create_dummy(id, format!("test{i}").as_bytes()).unwrap();
        }
        assert_eq!(
            g.automatic_name(id, "test", Some(b"test270")).unwrap(),
            b"test271"
        );
        assert_eq!(g.automatic_name(peer, "test", None).unwrap(), b"test0");
        g.create_veth(id, b"a", peer, b"b").unwrap();
        assert_eq!(g.devices(id).len(), 272);
    }
    drop(children);
    assert!(graph.read().unwrap().devices(id).is_empty());
    assert!(graph.read().unwrap().devices(peer).is_empty());
}
#[test]
fn namespace_routes_keep_linux_order_and_per_device_broadcast_scope() {
    let net = crate::Network::new(crate::NetworkMode::Loopback)
        .isolated()
        .unwrap();
    let ns = net.namespace_id();
    let mut g = net.1.graph.write().unwrap();
    let a = g.create_dummy(ns, b"edge0").unwrap();
    let b = g.create_dummy(ns, b"edge1").unwrap();
    let addr = |s: &str, prefix: u8| Address {
        ip: s.parse().unwrap(),
        prefix,
    };
    for (index, v4, v6) in [
        (a, addr("192.0.2.1", 24), addr("fd01::1", 64)),
        (b, addr("198.51.100.2", 31), addr("fd02::1", 64)),
    ] {
        g.change_link(ns, index, None, None, Some(true), None, None, None, None)
            .unwrap();
        g.address(ns, index, v4, true, false).unwrap();
        g.address(ns, index, v6, true, false).unwrap();
    }
    let broadcast = "192.0.2.255".parse().unwrap();
    assert!(g.directed_broadcast(ns, Some(a), broadcast));
    assert!(!g.directed_broadcast(ns, Some(b), broadcast));
    assert!(!g.directed_broadcast(ns, None, "198.51.100.3".parse().unwrap()));
    for (network, peer) in [
        (addr("203.0.113.0", 24), addr("203.0.113.5", 32)),
        (addr("2001:db8:55::", 64), addr("2001:db8:55::5", 128)),
    ] {
        for device in [b, a] {
            g.route(
                ns,
                Route {
                    destination: network,
                    device,
                    metric: 100,
                    gateway: None,
                    onlink: false,
                    protocol: 3,
                },
                true,
                false,
                false,
            )
            .unwrap();
        }
        assert_eq!(g.source(ns, peer.ip).unwrap().1, b);
        let bound = RouteContext {
            device: Some(a),
            ..Default::default()
        };
        assert_eq!(g.source_for(ns, peer.ip, bound).unwrap().1, a);
        let precise = Route {
            destination: peer,
            device: a,
            metric: 200,
            gateway: None,
            onlink: false,
            protocol: 3,
        };
        g.route(ns, precise, true, false, false).unwrap();
        assert_eq!(g.source(ns, peer.ip).unwrap().1, a);
        g.route(ns, precise, false, false, false).unwrap();
        let invalid = Route {
            destination: Address {
                prefix: peer.prefix + 1,
                ..peer
            },
            ..precise
        };
        assert_eq!(g.route(ns, invalid, true, false, false), Err(NetError(95)));
        assert_eq!(
            g.policy_route(
                ns,
                100,
                PolicyRoute {
                    route: invalid,
                    kind: 1
                },
                true,
                false,
                false
            ),
            Err(NetError(22))
        );
    }
    g.change_link(ns, b, None, None, Some(false), None, None, None, None)
        .unwrap();
    for dst in ["203.0.113.5", "2001:db8:55::5"] {
        assert_eq!(g.source(ns, dst.parse().unwrap()).unwrap().1, a);
    }
}
