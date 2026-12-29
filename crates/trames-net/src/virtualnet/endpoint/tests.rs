// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use std::net::{Shutdown, TcpListener, UdpSocket};
use trames_tcpip_core::wire::transport::{Tcp, Udp, SYN};

const PEER: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 51);
fn datagram(src: Ipv4Addr, dst: Ipv4Addr, sp: u16, dp: u16, payload: &[u8]) -> Vec<u8> {
    let mut data = vec![0; 8 + payload.len()];
    Udp {
        src_port: sp,
        dst_port: dp,
        payload,
    }
    .emit(src.into(), dst.into(), &mut data)
    .unwrap();
    let mut packet = packet::raw_ipv4(src, dst, 17, 64, &data);
    trames_tcpip_core::wire::ip::fill_v4_checksum(&mut packet).expect("IPv4 header");
    packet
}
fn client() -> UdpSocket {
    let s = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    s
}
fn wait(g: &EthernetGateway) {
    native::wait_with_fds(
        &g.network.0.fabric.native_waiters(),
        &[],
        Duration::from_secs(2),
    )
    .unwrap()
}

#[test]
fn private_snapshot_preserves_ethernet_drops_and_device_errors() {
    let mut gateway = EthernetGateway::new(2, NetworkMode::Outbound).unwrap();
    let ip = crate::conntrack::message(
        "10.0.0.2:4100".parse().unwrap(),
        "10.0.0.3:4101".parse().unwrap(),
        6,
        0x18,
        &[5; 4096],
    );
    let frame = Frame::build(gateway.mac, ROUTER, 0x0800, &ip);
    let header = frame.tcp_gso_header().unwrap();
    assert!(!gateway.ingress_tcp_snapshot(&frame.0, &header));
    gateway.enable_private_tcp_gso();
    let mut bad = header;
    bad[4] ^= 1;
    assert!(!gateway.ingress_tcp_snapshot(&frame.0, &bad));
    let dropped = gateway.stats().dropped;
    let mut bytes = frame.0.to_vec();
    for source in [[0; 6], [1; 6]] {
        bytes[6..12].copy_from_slice(&source);
        assert!(Frame::new(&bytes).is_err());
        assert!(gateway.ingress_tcp_snapshot(&bytes, &bad));
    }
    bytes[6..12].copy_from_slice(&gateway.mac);
    bytes[12..14].copy_from_slice(&0x8100u16.to_be_bytes());
    assert!(Frame::new(&bytes[..17]).is_err());
    assert!(gateway.ingress_tcp_snapshot(&bytes[..17], &bad));
    assert_eq!(gateway.stats().dropped, dropped);
    // A valid Ethernet header with the wrong destination passes the
    // device check and reaches ordinary gateway policy.
    bytes.copy_from_slice(&frame.0);
    bytes[0] ^= 2;
    assert!(gateway.ingress_tcp_snapshot(&bytes, &header));
    assert_eq!(gateway.stats().dropped, dropped + 1);
}

#[test]
fn wildcard_publications_own_only_the_requested_address_family() {
    for kind in [1, 2] {
        for first_v6 in [true, false] {
            let mut g = EthernetGateway::new(2, NetworkMode::Full).unwrap();
            let mut hosts = [
                SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
                SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
            ];
            if first_v6 {
                hosts.swap(0, 1);
            }
            let first = g.publish(hosts[0], 9000, kind).unwrap();
            hosts[1].set_port(first.port());
            let second = g.publish(hosts[1], 9000, kind).unwrap();
            assert_eq!(second, hosts[1]);
            g.unpublish(first, kind).unwrap();
            assert!(g.publish(second, 9000, kind).is_err());
            g.unpublish(second, kind).unwrap();
        }
    }
}

#[test]
fn node_grant_does_not_change_socket_ownership_on_other_fabrics() {
    for mode in [NetworkMode::Off, NetworkMode::Loopback] {
        assert!(matches!(EthernetGateway::new(2, mode), Err(NetError(13))));
    }
    let mut g = EthernetGateway::new(2, NetworkMode::Outbound).unwrap();
    let host = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    assert_eq!(g.publish(host, 9000, 2), Err(NetError(13)));
    let fabric = Fabric::new().unwrap();
    let n = fabric.environment(2, NetworkMode::Full).unwrap();
    assert!(!fabric.0.borrow().nodes[&n.0.key].owns_flow(&Weak::new()));
    let peer = client();
    let port = peer.local_addr().unwrap().port();
    let granted = g.network.0.fabric.clone();
    granted
        .map_host_ip(PEER.into(), Ipv4Addr::LOCALHOST.into())
        .unwrap();
    for (src, dst, mac) in [
        (v4(3), PEER, g.mac),
        (v4(2), PEER, ROUTER),
        (v4(2), v4(3), g.mac),
        (v4(2), Ipv4Addr::LOCALHOST, g.mac),
        (v4(2), Ipv4Addr::new(169, 254, 1, 2), g.mac),
    ] {
        let p = datagram(src, dst, 9000, port, b"blocked");
        g.ingress(&Frame::build(mac, ROUTER, 0x0800, &p));
    }
    assert!(g.poll().is_empty());
    assert_eq!(g.stats().native_flows, 0);
    assert_eq!(g.stats().dropped, 5);
    drop(g);
    assert_eq!(granted.stats().environments, 0);
}

#[test]
fn fragmented_udp_round_trip_and_close_release_native_flow() {
    let mut g = EthernetGateway::new(2, NetworkMode::Outbound).unwrap();
    let fabric = g.network.0.fabric.clone();
    fabric
        .map_host_ip(PEER.into(), Ipv4Addr::LOCALHOST.into())
        .unwrap();
    let peer = client();
    let payload = (0..4096).map(|i| i as u8).collect::<Vec<_>>();
    let packet = datagram(
        v4(2),
        PEER,
        4444,
        peer.local_addr().unwrap().port(),
        &payload,
    );
    let parts = packet::fragment_link(packet, packet::MTU, 313).unwrap();
    assert!(parts.len() > 1);
    for part in parts.iter().rev() {
        g.ingress(&Frame::build(g.mac, ROUTER, 0x0800, part));
    }
    g.poll();
    assert_eq!(g.stats().native_flows, 1);
    let mut bytes = [0; 8192];
    let (n, addr) = peer.recv_from(&mut bytes).unwrap();
    assert_eq!(&bytes[..n], payload);
    peer.send_to(&bytes[..n], addr).unwrap();
    wait(&g);
    let mut rx = Port::default();
    let frames = g.poll();
    assert!(frames.len() > 1);
    for f in frames {
        assert_eq!((f.source(), f.destination()), (ROUTER, g.mac));
        assert!(f.0.len() <= FRAME);
        assert!(rx.receive_packet(f.payload().to_vec()));
    }
    let result = rx.rx.pop_front().unwrap().0;
    assert!(packet::valid_transport(&result));
    let header = packet::header(&result).unwrap();
    assert_eq!(header.tuple.destination.port(), 4444);
    assert_eq!(&result[header.offset + 8..], payload);
    drop(g);
    assert_eq!(fabric.stats().native_flows, 0);
}

#[test]
fn published_udp_reply_uses_original_binding_then_releases_it() {
    let mut g = EthernetGateway::new(2, NetworkMode::Full).unwrap();
    let addr = g.publish((Ipv4Addr::LOCALHOST, 0).into(), 9900, 2).unwrap();
    assert_ne!(addr.port(), 0);
    let peer = client();
    peer.send_to(b"inbound", addr).unwrap();
    wait(&g);
    let frame = g.poll().pop().unwrap();
    let h = packet::header(frame.payload()).unwrap();
    assert_eq!(h.tuple.destination, SocketAddr::from((v4(2), 9900)));
    let reply = datagram(v4(2), v4(1), 9900, h.tuple.source.port(), b"answer");
    g.ingress(&Frame::build(g.mac, ROUTER, 0x0800, &reply));
    g.poll();
    let mut data = [0; 32];
    let (n, src) = peer.recv_from(&mut data).unwrap();
    assert_eq!((&data[..n], src), (&b"answer"[..], addr));
    g.unpublish(addr, 2).unwrap();
    assert_eq!(g.unpublish(addr, 2), Err(NetError(2)));
    UdpSocket::bind(addr).unwrap();
}

#[test]
fn stream_shutdown_rejects_partial_prefix_payload_and_bad_length() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    for (data, kind) in [
        (&[0u8, 0][..], io::ErrorKind::UnexpectedEof),
        (&[0, 0, 0, 14, 1], io::ErrorKind::UnexpectedEof),
        (&[0, 0, 0, 13], io::ErrorKind::InvalidData),
        (&[0, 1, 0, 0], io::ErrorKind::InvalidData),
    ] {
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (peer, _) = listener.accept().unwrap();
        client.write_all(data).unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        let g = EthernetGateway::new(2, NetworkMode::Outbound).unwrap();
        assert_eq!(g.serve(peer).unwrap_err().kind(), kind);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn regular_files_cannot_be_attached_as_tap_devices() {
    let file = std::fs::File::open("/dev/null").unwrap();
    let g = EthernetGateway::new(2, NetworkMode::Outbound).unwrap();
    assert!(g.serve_tap(file, std::io::stdin().as_fd()).is_err());
}

#[test]
fn published_tcp_reset_reaps_native_half_open_before_sleep() {
    let mut g = EthernetGateway::new(2, NetworkMode::Full).unwrap();
    let addr = g.publish((Ipv4Addr::LOCALHOST, 0).into(), 9901, 1).unwrap();
    let _client = TcpStream::connect(addr).unwrap();
    wait(&g);
    let syn = g.poll().pop().unwrap();
    let h = packet::header(syn.payload()).unwrap();
    let segment = Tcp::parse(&syn.payload()[h.offset..]).unwrap();
    assert!(segment.has(SYN));
    let mut bytes = [0; 20];
    segment
        .reset()
        .unwrap()
        .emit(v4(2).into(), v4(1).into(), &mut bytes)
        .unwrap();
    let mut p = packet::raw_ipv4(v4(2), v4(1), 6, 64, &bytes);
    trames_tcpip_core::wire::ip::fill_v4_checksum(&mut p).expect("IPv4 header");
    g.ingress(&Frame::build(g.mac, ROUTER, 0x0800, &p));
    g.poll();
    assert_eq!(g.stats().native_flows, 0);
    g.unpublish(addr, 1).unwrap();
}

#[test]
fn device_wait_distinguishes_ordinary_kicks_from_cpu_exit() {
    let gateway = EthernetGateway::new(2, NetworkMode::Outbound).unwrap();
    let bell = client();
    let console = client();
    let cpu = client();
    let sender = client();
    let events = [bell.as_fd(), console.as_fd()];
    // The gateway may wake immediately for protocol work. Establish
    // descriptor readiness before asking which kind of wake it is.
    for (target, shutdown) in [(&bell, false), (&console, false), (&cpu, true)] {
        sender.send_to(&[1], target.local_addr().unwrap()).unwrap();
        assert_eq!(target.peek_from(&mut [0]).unwrap().0, 1);
        assert_eq!(
            gateway.wait_device(&events, Some(cpu.as_fd())).unwrap(),
            shutdown
        );
        assert_eq!(target.recv(&mut [0]).unwrap(), 1);
    }
}

#[test]
fn host_alias_requires_explicit_grant_and_dies_with_the_endpoint() {
    let mut outbound = EthernetGateway::new(2, NetworkMode::Outbound).unwrap();
    assert_eq!(outbound.host_services(), Err(NetError(13)));
    let mut host = EthernetGateway::new(2, NetworkMode::Full).unwrap();
    host.host_services().unwrap();
    let peer = client();
    let IpAddr::V4(alias) = HOST_V4 else {
        unreachable!()
    };
    let packet = datagram(
        v4(2),
        alias,
        41111,
        peer.local_addr().unwrap().port(),
        b"host",
    );
    host.ingress(&Frame::build(host.mac, ROUTER, 0x0800, &packet));
    host.poll();
    let mut out = [0; 8];
    let (n, _) = peer.recv_from(&mut out).unwrap();
    assert_eq!(&out[..n], b"host");
    drop(host);
    assert!(!outbound
        .network
        .0
        .fabric
        .0
        .borrow()
        .gateway
        .mappings
        .contains_key(&HOST_V4));
    let fresh = EthernetGateway::new(2, NetworkMode::Full).unwrap();
    assert!(!fresh
        .network
        .0
        .fabric
        .0
        .borrow()
        .gateway
        .mappings
        .contains_key(&HOST_V6));
}

#[test]
fn publication_has_one_live_owner_and_releases_the_port_on_drop() {
    for kind in [1, 2] {
        let mut first = EthernetGateway::new(2, NetworkMode::Full).unwrap();
        let mut second = EthernetGateway::new(2, NetworkMode::Full).unwrap();
        let addr = first
            .publish((Ipv4Addr::LOCALHOST, 0).into(), 8080, kind)
            .unwrap();
        assert!(second.publish(addr, 8081, kind).is_err());
        drop(first);
        assert_eq!(second.publish(addr, 8081, kind).unwrap(), addr);
    }
}

#[cfg(unix)]
#[test]
fn attached_devices_route_peer_frames_by_lease_and_wake_the_monitor() {
    let root = std::env::temp_dir().join(format!("trames-wire-gate-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let mut left = EthernetGateway::new(2, NetworkMode::Outbound).unwrap();
    let mut right = EthernetGateway::new(3, NetworkMode::Outbound).unwrap();
    left.enable_private_tcp_gso();
    left.attach_named(&root, Some("left")).unwrap();
    right.attach_named(&root, Some("right")).unwrap();
    right.enable_private_tcp_gso();
    assert_eq!(discovery::resolve(&root, "RIGHT.trames"), Some(3));
    // Negotiating the private router path must never upgrade the leased wire.
    let packet = crate::conntrack::message(
        "10.0.0.3:4001".parse().unwrap(),
        "10.0.0.2:4002".parse().unwrap(),
        6,
        0x18,
        &[5; 4096],
    );
    let batch = Frame::build(right.mac, left.mac, 0x0800, &packet);
    let drops = right.stats().dropped;
    assert!(right.ingress_tcp_batch(&batch, &batch.tcp_gso_header().unwrap()));
    assert!(right.ingress(&batch).is_none());
    assert_eq!(right.stats().dropped, drops + 2);
    let mut other = EthernetGateway::new(4, NetworkMode::Full).unwrap();
    assert_eq!(other.attach_named(&root, Some("RIGHT")), Err(NetError(98)));
    assert!(!root.join("p4").exists());
    let mut wait = trames_shared::HostWait::new().unwrap();
    let poll = |dev: &mut EthernetGateway, wait: &mut trames_shared::HostWait| {
        let end = Instant::now() + Duration::from_secs(2);
        loop {
            wait.begin();
            let frames = dev.poll();
            if !frames.is_empty() {
                return frames;
            }
            assert!(Instant::now() < end, "no peer packet");
            wait.until(end);
            dev.interest(wait).unwrap();
            wait.wait().unwrap();
        }
    };
    let frame = Frame::build(left.mac, right.mac, 0x88b5, b"direct");
    wait.begin();
    right.interest(&mut wait).unwrap();
    let end = Instant::now() + Duration::from_secs(2);
    wait.until(end);
    assert!(left.ingress(&frame).is_none());
    assert!(left.poll().is_empty());
    wait.wait().unwrap();
    assert!(Instant::now() < end, "monitor was not notified");
    assert_eq!(poll(&mut right, &mut wait)[0].0, frame.0);
    let frame = Frame::build(right.mac, [255; 6], 0x88b5, b"broadcast");
    right.ingress(&frame);
    assert!(right.poll().is_empty());
    assert_eq!(poll(&mut left, &mut wait)[0].0, frame.0);

    let mut peer = wire::Wire::bind(root.join("p4"), 4).unwrap();
    let own = [2, 0x54, 0x72, 0x61, 0, 4];
    for (src, dst) in [(left.mac, right.mac), (own, left.mac), (own, right.mac)] {
        assert!(peer.enqueue(3, Frame::build(src, dst, 0x88b5, b"filter")));
    }
    assert_eq!(peer.flush(), 0);
    let drops = right.stats().dropped;
    let frames = poll(&mut right, &mut wait);
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].source(), own);
    assert_eq!(right.stats().dropped, drops + 2);
    drop(peer);
    drop(right);
    assert_eq!(discovery::resolve(&root, "right.trames"), None);
    drop(left);
    std::fs::remove_dir_all(root).unwrap();
}
#[test]
fn private_queue_checks_the_owner_and_hands_reassembled_tcp_to_it() {
    for v6 in [false, true] {
        let mut gateway = EthernetGateway::new(2, NetworkMode::Full).unwrap();
        gateway.host_services().unwrap();
        let loopback: IpAddr = if v6 {
            Ipv6Addr::LOCALHOST.into()
        } else {
            Ipv4Addr::LOCALHOST.into()
        };
        let listener = TcpListener::bind((loopback, 0)).unwrap();
        let (guest, remote, protocol) = if v6 {
            (IpAddr::V6(super::v6(2)), HOST_V6, 0x86dd)
        } else {
            (IpAddr::V4(v4(2)), HOST_V4, 0x0800)
        };
        let destination = SocketAddr::new(remote, listener.local_addr().unwrap().port());
        let source = (30000..31000)
            .map(|port| SocketAddr::new(guest, port))
            .find(|&source| {
                crate::virtio::tcp_pair(
                    4,
                    Tuple {
                        source,
                        destination,
                    },
                ) == 2
            })
            .unwrap();
        let mac = gateway.mac;
        let (observer, mut queues) = gateway.split_private(4).unwrap();
        assert_eq!(observer.active_networks().count(), 1);
        let syn = crate::conntrack::message(source, destination, 6, SYN, &[]);
        let frame = Frame::build(mac, ROUTER, protocol, &syn);
        for i in [0, 1, 3] {
            queues[i].ingress(&frame);
            assert_eq!(queues[i].stats().dropped, 1);
            assert_eq!(queues[i].stats().native_flows, 0);
        }
        let packet = crate::conntrack::message(source, destination, 6, SYN, &[0x55; 2048]);
        let fragments = packet::fragment_link(packet, packet::MTU, 17).unwrap();
        assert!(fragments.len() > 1);
        for fragment in fragments.iter().rev() {
            assert_eq!(crate::virtio::packet_pair(4, fragment), 0);
            queues[0].ingress(&Frame::build(mac, ROUTER, protocol, fragment));
        }
        assert_eq!(queues[0].stats().native_flows, 0);
        assert_eq!(queues[2].stats().native_flows, 1);
        assert_eq!(observer.active_networks().count(), 2);
        assert_eq!(queues[2].stats().dropped, 0);
        queues[2].ingress(&frame);
        assert_eq!(queues[2].stats().native_flows, 1);
        let fabric = queues[2].network.0.fabric.clone();
        drop(queues);
        drop(observer);
        assert_eq!(fabric.stats().native_flows, 0);
        assert_eq!(fabric.stats().environments, 0);
    }
}

#[test]
fn private_queue_owners_have_disjoint_progress_locks_and_one_publication() {
    let mut gateway = EthernetGateway::new(2, NetworkMode::Full).unwrap();
    let addr = gateway
        .publish((Ipv4Addr::LOCALHOST, 0).into(), 9901, 2)
        .unwrap();
    let (observer, mut queues) = gateway.split_private(3).unwrap();
    let peer = client();
    peer.send_to(b"published", addr).unwrap();
    // Hold one owner for the entire turn on the other two. The original
    // listener can still receive, and a distinct data owner can poll.
    let (left, right) = queues.split_at_mut(1);
    let first = left[0].network.0.fabric.clone();
    let _held = first.0.borrow_mut();
    std::thread::scope(|scope| {
        for owner in right {
            scope.spawn(move || {
                assert!(owner.poll().is_empty());
                assert!(owner.network.0.fabric.native_waiters().is_empty());
            });
        }
    });
    drop(_held);
    drop(first);
    wait(&observer);
    let frame = queues[0].poll().pop().unwrap();
    assert_eq!(
        packet::header(frame.payload())
            .unwrap()
            .tuple
            .destination
            .port(),
        9901
    );
    drop(queues);
    drop(observer);
    UdpSocket::bind(addr).unwrap();
}

#[test]
fn private_neighbor_replies_survive_a_full_control_ring_in_order() {
    let gateway = EthernetGateway::new(2, NetworkMode::Full).unwrap();
    let (observer, mut queues) = gateway.split_private(2).unwrap();
    let request = |gateway: &mut EthernetGateway, last| {
        let mut arp = vec![0, 1, 8, 0, 6, 4, 0, 1];
        arp.extend_from_slice(&gateway.mac);
        arp.extend_from_slice(&[10, 0, 0, last]);
        arp.extend_from_slice(&[0; 6]);
        arp.extend_from_slice(&v4(1).octets());
        gateway.ingress_device(&Frame::build(gateway.mac, [255; 6], 0x0806, &arp));
    };
    assert!(queues[0].host_services().is_err());
    assert!(queues[1]
        .publish((Ipv4Addr::LOCALHOST, 0).into(), 80, 1)
        .is_err());
    request(&mut queues[1], 4);
    assert!(queues[1].pending.is_empty());
    let owner = &mut queues[0];
    request(owner, 2);
    owner.poll_device(|_, _, _| false);
    assert_eq!(observer.active_networks().count(), 0);
    request(owner, 3);
    let mut delivered = Vec::new();
    owner.poll_device(|eth, arp, header| {
        assert!(header.is_none());
        assert_eq!(&eth[12..], &[8, 6]);
        delivered.push(arp[27]);
        true
    });
    assert_eq!(delivered, [2, 3]);
    assert_eq!(observer.active_networks().count(), 1);
}

// Simulate a single posted RX descriptor. A whole packet and its offload
// tag must survive multiple wakes without another native receive turn.
#[test]
fn private_queue_retries_only_the_unsent_suffix_after_an_rx_refill() {
    let gateway = EthernetGateway::new(2, NetworkMode::Outbound).unwrap();
    let (observer, mut queues) = gateway.split_private(3).unwrap();
    let data = &mut queues[1];
    // This fixture injects output below ingress, so enable the owner
    // just as its first valid TX would. Queue two remains dormant.
    data.queues[1].start();
    data.enable_private_tcp_gso();
    let inject = |network: &Network, value| {
        let mut inner = network.0.fabric.0.borrow_mut();
        let port = &mut inner.nodes.get_mut(&network.0.key).unwrap().port;
        let ip = crate::conntrack::message(
            "192.0.2.2:80".parse().unwrap(),
            "10.0.0.2:10000".parse().unwrap(),
            6,
            0x18,
            &[value; 4000],
        );
        assert!(port.receive_batch(ip, 2, 1460));
    };
    for n in 1..=3 {
        inject(&data.network, n);
    }
    let mut seen = Vec::new();
    data.poll_device(|_, bytes, header| {
        assert!(header.is_some());
        seen.push(bytes[40]);
        bytes[40] == 1
    });
    assert_eq!(seen, [1, 2]);
    assert_eq!(observer.active_networks().count(), 1);
    assert_eq!(data.pending.len(), 2);
    inject(&data.network, 4);
    data.poll_device(|_, bytes, _| {
        assert_eq!(bytes[40], 2);
        false
    });
    assert_eq!(data.pending.len(), 2);
    assert_eq!(observer.active_networks().count(), 1);
    seen.clear();
    data.poll_device(|eth, bytes, header| {
        assert_eq!(eth[..6], [2, 0x54, 0x72, 0x61, 0, 2]);
        assert_eq!(header.unwrap()[4..6], 1460u16.to_le_bytes());
        seen.push(bytes[40]);
        true
    });
    assert_eq!(seen, [2, 3, 4]);
    assert!(data.pending.is_empty());
    assert_eq!(observer.active_networks().count(), 2);
    inject(&data.network, 5);
    data.poll_device(|_, _, _| false);
    inject(&data.network, 6);
    let frames = data.poll();
    assert_eq!(
        frames.iter().map(|p| p.payload()[40]).collect::<Vec<_>>(),
        [5, 6]
    );
    assert_eq!(observer.active_networks().count(), 2);
}
// Compose an ordinary Ethernet run, then exercise the exact immutable
// descriptor API used by the monitor and the native UDP relay.
#[test]
fn udp_queue_validates_owner_and_preserves_datagrams_across_refill_and_fragments() {
    use trames_tcpip_core::wire::ip::{IpHeader, UDP};
    for ipv6 in [false, true] {
        let mut gateway = EthernetGateway::new(2, NetworkMode::Full).unwrap();
        gateway.host_services().unwrap();
        let mac = gateway.mac;
        let (guest, remote, protocol, host) = if ipv6 {
            (
                IpAddr::V6(v6(2)),
                HOST_V6,
                0x86dd,
                IpAddr::V6(Ipv6Addr::LOCALHOST),
            )
        } else {
            (
                IpAddr::V4(v4(2)),
                HOST_V4,
                0x0800,
                IpAddr::V4(Ipv4Addr::LOCALHOST),
            )
        };
        let peer = UdpSocket::bind((host, 0)).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let dst = peer.local_addr().unwrap().port();
        let build = |src, payload: &[u8]| {
            let ip = IpHeader::new(guest, remote, UDP);
            let mut b = vec![0; ip.size() + 8 + payload.len()];
            ip.emit(&mut b, 8 + payload.len()).unwrap();
            Udp {
                src_port: src,
                dst_port: dst,
                payload,
            }
            .emit(guest, remote, &mut b[ip.size()..])
            .unwrap();
            b
        };
        let src = (32000..32004)
            .find(|port| {
                crate::virtio::route(4, &packet::header(&build(*port, b"x")).unwrap(), true).0 == 2
            })
            .unwrap();
        let (_, mut queues) = gateway.split_private(4).unwrap();
        let frame = Frame::build(mac, ROUTER, protocol, &build(src, b"AAAABBBBcc"));
        let tag = crate::virtio::udp::header(protocol, 4);
        assert!(!queues[2].ingress_snapshot(&frame.0, &tag));
        for q in &mut queues {
            q.enable_private_udp_gso();
        }
        let mut bad = tag;
        bad[9] = 1;
        assert!(!queues[2].ingress_snapshot(&frame.0, &bad));
        assert!(queues[0].ingress_snapshot(&frame.0, &tag));
        queues[0].poll();
        assert_eq!(queues[0].stats().native_flows, 0);
        assert_eq!(queues[0].stats().dropped, 3);
        assert!(queues[2].ingress_snapshot(&frame.0, &tag));
        queues[2].poll();
        let mut receive = [0; 5000];
        let mut address = None;
        for data in [b"AAAA".as_slice(), b"BBBB", b"cc"] {
            let (n, addr) = peer.recv_from(&mut receive).unwrap();
            assert_eq!(data, &receive[..n]);
            assert_eq!(*address.get_or_insert(addr), addr);
            peer.send_to(data, addr).unwrap();
        }
        // A native readiness event promises at least one reply, not
        // a particular GRO boundary. Verify the real datagrams first.
        let mut replies = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        while replies.len() < 3 {
            assert!(Instant::now() < deadline, "missing UDP replies");
            wait(&queues[2]);
            replies.extend(queues[2].poll());
        }
        assert_eq!(replies.len(), 3);
        // Stage one deterministic device turn after the native relay.
        // No host scheduler timing can separate the three records here.
        {
            let net = &queues[2].network;
            let mut inner = net.0.fabric.0.borrow_mut();
            let port = &mut inner.nodes.get_mut(&net.0.key).unwrap().port;
            for (i, (reply, expected)) in replies
                .iter()
                .zip([b"AAAA".as_slice(), b"BBBB", b"cc"])
                .enumerate()
            {
                let mut ip = reply.payload().to_vec();
                assert!(packet::valid_transport(&ip));
                let h = packet::header(&ip).unwrap();
                assert_eq!(&ip[h.offset + 8..], expected);
                assert_eq!(h.tuple.source, SocketAddr::new(remote, dst));
                assert_eq!(h.tuple.destination, SocketAddr::new(guest, src));
                if !ipv6 {
                    ip[4..6].copy_from_slice(&(i as u16).to_be_bytes());
                    trames_tcpip_core::wire::ip::fill_v4_checksum(&mut ip).unwrap();
                }
                assert!(port.receive_on(ip, 2));
            }
        }
        let mut offered = None;
        queues[2].poll_device(|eth, ip, h| {
            assert!(offered.is_none());
            let (run, _) = crate::virtio::udp::parse(eth, ip, &h.unwrap()).unwrap();
            assert_eq!(
                run.payloads().collect::<Vec<_>>(),
                [b"AAAA".as_slice(), b"BBBB", b"cc"]
            );
            offered = Some(ip.to_vec());
            false
        });
        assert!(offered.is_some());
        queues[2].poll_device(|_, ip, header| {
            assert_eq!(offered.as_deref(), Some(ip));
            assert_eq!(header, Some(tag));
            false
        });
        let plain = queues[2].poll();
        assert_eq!(plain.len(), 3);
        for (frame, expected) in plain.iter().zip([b"AAAA".as_slice(), b"BBBB", b"cc"]) {
            assert!(packet::valid_transport(frame.payload()));
            let h = packet::header(frame.payload()).unwrap();
            assert_eq!(&frame.payload()[h.offset + 8..], expected);
        }
        let data = vec![7; 4096];
        let fragments = packet::fragment_link(build(src, &data), packet::MTU, 314).unwrap();
        for part in fragments.into_iter().rev() {
            queues[0].ingress(&Frame::build(mac, ROUTER, protocol, &part));
        }
        queues[0].poll();
        queues[2].poll();
        let (n, addr) = peer.recv_from(&mut receive).unwrap();
        assert_eq!(address, Some(addr));
        assert_eq!(data, &receive[..n]);
        assert_eq!(queues[0].stats().native_flows, 0);
        assert_eq!(queues[2].stats().native_flows, 1);
    }
}
