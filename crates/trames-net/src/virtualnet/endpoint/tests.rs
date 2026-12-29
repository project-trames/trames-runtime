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
