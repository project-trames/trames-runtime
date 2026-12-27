// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

#[test]
fn host_backed_ping_uses_linux_options_and_payloads_in_both_families() {
    for (family, protocol, peer, level, error_option, request, reply) in [
        (2, 1, "127.0.0.1:0", 0, 11, 8, 0),
        (10, 58, "[::1]:0", 41, 25, 128, 129),
    ] {
        for kind in [2, 3] {
            let net = crate::Network::new(NetworkMode::Full);
            let socket = net.socket(family, kind, protocol).unwrap();
            socket.set_option(level, error_option, 1).unwrap();
            assert_eq!(socket.get_option(level, error_option), Ok(1));
            socket.set_option(1, 29, 1).unwrap();
            if kind == 3 {
                if family == 2 {
                    socket.set_option(255, 1, 1 << request).unwrap();
                } else {
                    let mut filter = [0; 32];
                    filter[16] = 1;
                    socket.set_option_bytes(58, 1, &filter).unwrap();
                }
            }
            let mut data = echo(family, 0x4321);
            data.extend_from_slice(b"debian-iputils");
            // The IPv6 pseudo-header uses loopback, just like echo().
            if family == 2 {
                trames_tcpip_core::wire::icmp::fill_checksum(
                    Ipv4Addr::LOCALHOST.into(),
                    Ipv4Addr::LOCALHOST.into(),
                    &mut data,
                )
                .unwrap();
            } else {
                trames_tcpip_core::wire::icmp::fill_checksum(
                    Ipv6Addr::LOCALHOST.into(),
                    Ipv6Addr::LOCALHOST.into(),
                    &mut data,
                )
                .unwrap();
            }
            // iputils alternates MSG_CONFIRM after successful IPv6 replies.
            for flags in [0, 0x800, 0, 0x800] {
                socket
                    .send(&data, flags, Some(peer.parse().unwrap()))
                    .unwrap();
                let deadline = Instant::now() + Duration::from_secs(3);
                let received = loop {
                    match socket.recv(128, 0) {
                        Ok(received) => break received,
                        Err(NetError(11)) => {
                            assert!(Instant::now() < deadline);
                            crate::wait(&[(socket.clone(), 1)], Duration::from_millis(1)).unwrap();
                        }
                        Err(error) => panic!("family={family} kind={kind}: {error:?}"),
                    }
                };
                let offset = if family == 2 && kind == 3 { 20 } else { 0 };
                assert_eq!(received.data.len(), offset + data.len());
                assert_eq!(received.data[offset], reply);
                assert_eq!(&received.data[offset + 8..], b"debian-iputils");
                assert!(received.ip.timestamp.is_some());
            }
            assert!(crate::Network::new(NetworkMode::Off)
                .socket(family, kind, protocol)
                .is_err());
        }
    }
}

#[test]
fn virtual_gateway_echo_replies_in_both_ip_families() {
    let fabric = Fabric::new().unwrap();
    let net = crate::Network::virtual_network(&fabric, 2, NetworkMode::Full).unwrap();
    for (family, address, protocol, request, reply) in [
        (2, "10.0.0.1:0", 1, 8, 0),
        (10, "[fd00::1]:0", 58, 128, 129),
    ] {
        let socket = net.socket(family, 2, protocol).unwrap();
        let data = [request, 0, 0, 0, 0, 0, 0, 7, b'e', b'c', b'h', b'o'];
        assert_eq!(
            socket.send(&data, 0, Some(address.parse().unwrap())),
            Ok(data.len())
        );
        let deadline = trames_shared::time::Instant::now() + Duration::from_secs(3);
        let received = loop {
            match socket.recv(64, 0) {
                Ok(received) => break received,
                Err(NetError(11)) => {
                    assert!(
                        trames_shared::time::Instant::now() < deadline,
                        "gateway {address} did not reply"
                    );
                    crate::wait(&[(socket.clone(), 1)], Duration::from_millis(1)).unwrap();
                }
                Err(error) => panic!("gateway {address}: {error:?}"),
            }
        };
        assert_eq!(received.data[0], reply);
        assert_eq!(&received.data[8..], b"echo");
    }
}

fn echo(family: u32, id: u16) -> Vec<u8> {
    let mut data = vec![if family == 2 { 8 } else { 128 }, 0, 0, 0, 0, 0, 0, 1];
    data[4..6].copy_from_slice(&id.to_be_bytes());
    if family == 2 {
        trames_tcpip_core::wire::icmp::fill_checksum(
            Ipv4Addr::LOCALHOST.into(),
            Ipv4Addr::LOCALHOST.into(),
            &mut data,
        )
        .unwrap();
    } else {
        trames_tcpip_core::wire::icmp::fill_checksum(
            Ipv6Addr::LOCALHOST.into(),
            Ipv6Addr::LOCALHOST.into(),
            &mut data,
        )
        .unwrap();
    }
    data
}

#[test]
fn raw_icmp_filter_updates_partial_bytes_and_filters_only_new_arrivals() {
    let fabric = Fabric::new().unwrap();
    let net = crate::Network::virtual_network(&fabric, 2, NetworkMode::Full).unwrap();
    let socket = net.socket(2, 3, 1).unwrap();
    socket.set_option(255, 1, 0xffff0000u32 as i32).unwrap();
    socket.set_option_bytes(255, 1, &[0xff]).unwrap();
    socket.set_option_bytes(255, 1, &[]).unwrap();
    assert_eq!(socket.get_option(255, 1).unwrap() as u32, 0xffff00ff);
    assert_eq!(
        net.socket(2, 3, 17).unwrap().set_option(255, 1, 0),
        Err(NetError(95))
    );
    socket.set_option(255, 1, 1 << 8).unwrap();
    socket
        .send(&echo(2, 0x1234), 0, Some("127.0.0.1:0".parse().unwrap()))
        .unwrap();
    socket.set_option(255, 1, -1).unwrap();
    // The echo request was filtered; the already queued reply survives a later filter change.
    assert_eq!(socket.recv(128, 0).unwrap().data[20], 0);
    assert_eq!(socket.recv(128, 0).map(|r| r.data), Err(NetError(11)));
    socket
        .send(&echo(2, 0x1234), 0, Some("127.0.0.1:0".parse().unwrap()))
        .unwrap();
    assert_eq!(socket.recv(128, 0).map(|r| r.data), Err(NetError(11)));
}

#[test]
fn raw_and_ping_arrival_timestamps_survive_peeks_and_option_changes() {
    for family in [2, 10] {
        for kind in [2, 3] {
            let fabric = Fabric::new().unwrap();
            let net = crate::Network::virtual_network(&fabric, 2, NetworkMode::Full).unwrap();
            let socket = net
                .socket(family, kind, if family == 2 { 1 } else { 58 })
                .unwrap();
            let peer: SocketAddr = if family == 2 {
                "127.0.0.1:0"
            } else {
                "[::1]:0"
            }
            .parse()
            .unwrap();
            socket.bind(peer).unwrap();
            if kind == 3 {
                if family == 2 {
                    socket.set_option(255, 1, 1 << 8).unwrap();
                } else {
                    let mut filter = [0; 32];
                    filter[16] = 1;
                    socket.set_option_bytes(58, 1, &filter).unwrap();
                }
            }
            assert_eq!(socket.last_packet_ns(), Err(NetError(2)));
            socket.send(&echo(family, 0x1234), 0, Some(peer)).unwrap();
            assert!(socket.recv(128, 0).unwrap().ip.timestamp.is_none());
            let first = socket.last_packet_ns().unwrap();
            assert_ne!(first, 0);
            socket.send(&echo(family, 0x1234), 0, Some(peer)).unwrap();
            let mut previous = None;
            for (option, flags) in [(29, MSG_PEEK), (35, MSG_PEEK), (63, MSG_PEEK), (64, 0)] {
                socket.set_option(1, option, 1).unwrap();
                let (returned, ns) = socket.recv(128, flags).unwrap().ip.timestamp.unwrap();
                assert_eq!(returned, option);
                assert!(ns >= first);
                assert_eq!(previous.replace(ns).unwrap_or(ns), ns);
                assert_eq!(socket.last_packet_ns(), Ok(first));
            }
        }
    }
}

#[test]
fn raw_error_queue_matches_the_original_echo_independently_of_its_data_filter() {
    for kind in [2, 3] {
        let fabric = Fabric::new().unwrap();
        let net = crate::Network::virtual_network(&fabric, 2, NetworkMode::Full).unwrap();
        let client = net.socket(2, kind, 1).unwrap();
        let other = net.socket(2, kind, 1).unwrap();
        let wrong_device = net.socket(2, kind, 1).unwrap();
        let peer = "127.0.0.1:0".parse().unwrap();
        for (socket, id) in [(&client, 0x1234), (&other, 0x5678)] {
            if kind == 3 {
                socket.set_option(255, 1, -1).unwrap();
            }
            socket
                .bind(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), id))
                .unwrap();
            socket.set_option(0, 11, 1).unwrap();
            socket.send(&echo(2, id), 0, Some(peer)).unwrap();
        }
        wrong_device.set_option(0, 11, 1).unwrap();
        wrong_device.set_option_bytes(1, 25, b"eth0\0").unwrap();
        let crate::SocketBackend::Virtual(socket) = &wrong_device.backend else {
            unreachable!()
        };
        socket.state.borrow_mut().raw_identifiers.insert(0x1234);
        let data = echo(2, 0x1234);
        let mut quoted = packet::raw_ipv4(Ipv4Addr::LOCALHOST, Ipv4Addr::LOCALHOST, 1, 64, &data);
        trames_tcpip_core::wire::ip::fill_v4_checksum(&mut quoted).expect("IPv4 header");
        let mut error = vec![3, 1, 0, 0, 0, 0, 0, 0];
        error.extend_from_slice(&quoted);
        trames_tcpip_core::wire::icmp::fill_checksum(
            Ipv4Addr::LOCALHOST.into(),
            Ipv4Addr::LOCALHOST.into(),
            &mut error,
        )
        .unwrap();
        let reporter = net.socket(2, 3, 1).unwrap();
        reporter.send(&error, 0, Some(peer)).unwrap();
        assert_eq!(client.poll(1).unwrap() & 8, 8);
        assert_eq!(client.get_option(1, 4), Ok(113));
        let received = client.recv(128, crate::MSG_ERRQUEUE).unwrap();
        assert_eq!(received.data, data);
        let error = received.ip.error.unwrap();
        assert_eq!(
            (error.errno, error.origin, error.kind, error.code),
            (113, 2, 3, 1)
        );
        assert_eq!(
            other.recv(128, crate::MSG_ERRQUEUE).err(),
            Some(NetError(11))
        );
        assert_eq!(
            wrong_device.recv(128, crate::MSG_ERRQUEUE).err(),
            Some(NetError(11))
        );
        if kind == 3 {
            assert_eq!(client.recv(128, 0).err(), Some(NetError(11)));
        }
    }
}

#[test]
fn raw_error_options_reject_the_other_ip_family() {
    let fabric = Fabric::new().unwrap();
    let net = crate::Network::virtual_network(&fabric, 2, NetworkMode::Full).unwrap();
    for (family, protocol, level, option) in [(2, 1, 41, 25), (10, 58, 0, 11)] {
        for kind in [2, 3] {
            let socket = net.socket(family, kind, protocol).unwrap();
            assert!(socket.set_option(level, option, 1).is_err());
            assert!(socket.get_option(level, option).is_err());
        }
    }
}

#[test]
fn ping_queue_growth_obeys_byte_and_record_limits() {
    let peer = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let mut socket = icmp::Socket::new_owned(3, 64);
    assert_eq!(socket.packet_send_capacity(), 3);
    assert_eq!(socket.payload_recv_capacity(), 64);
    assert!(socket.can_send());
    socket.send(8, peer).unwrap().fill(1);
    socket.send(32, peer).unwrap().fill(2);
    assert_eq!(socket.send_queue(), 40);
    assert!(socket.send(25, peer).is_err());
    socket.send(24, peer).unwrap().fill(3);
    assert_eq!(socket.send_queue(), 64);
    assert!(!socket.can_send());
}

#[test]
fn router_size_feedback_reaches_connected_udp_and_error_queue() {
    use trames_tcpip_core::wire::{icmp, ip, transport::Udp};
    for (family, level, err_opt, learn, mtu_opt, src, dst, router, proto, kind, code) in [
        (
            2,
            0,
            11,
            10,
            14,
            "10.0.0.2:32142",
            "10.0.0.3:32141",
            "10.0.0.1",
            ip::ICMP,
            3,
            4,
        ),
        (
            10,
            41,
            25,
            23,
            24,
            "[fd00::2]:32142",
            "[fd00::3]:32141",
            "fd00::1",
            ip::ICMPV6,
            2,
            0,
        ),
    ] {
        let fabric = Fabric::new().unwrap();
        let net = fabric.environment(2, NetworkMode::Full).unwrap();
        let servers = fabric.environment(3, NetworkMode::Full).unwrap();
        let server = servers.socket(family, 2, 0).unwrap();
        let client = net.socket(family, 2, 0).unwrap();
        let src: SocketAddr = src.parse().unwrap();
        let dst: SocketAddr = dst.parse().unwrap();
        let router: IpAddr = router.parse().unwrap();
        server.bind(dst).unwrap();
        client.bind(src).unwrap();
        client.set_option(level, err_opt, 1).unwrap();
        client.set_option(level, learn, 2).unwrap();
        client.connect(dst).unwrap();
        assert_eq!(client.send(&[8; 1400], 0, None), Ok(1400));
        assert_eq!(server.recv(1500, 0).unwrap().length, 1400);
        let mut original = ip::IpHeader::new(src.ip(), dst.ip(), ip::UDP);
        original.dont_fragment = family == 2;
        let mut p = vec![0; original.size() + 1408];
        original.emit(&mut p, 1408).unwrap();
        Udp {
            src_port: src.port(),
            dst_port: dst.port(),
            payload: &[8; 1400],
        }
        .emit(src.ip(), dst.ip(), &mut p[original.size()..])
        .unwrap();
        let msg = icmp::Message {
            kind,
            code,
            parameter: 1280u32.to_be_bytes(),
            data: &p[..original.size() + 12],
        };
        let h = ip::IpHeader::new(router, src.ip(), proto);
        let mut wire = vec![0; h.size() + 8 + msg.data.len()];
        h.emit(&mut wire, 8 + msg.data.len()).unwrap();
        msg.emit(router, src.ip(), &mut wire[h.size()..]).unwrap();
        {
            let mut inner = fabric.0.borrow_mut();
            let node = inner.nodes.get_mut(&net.0.key).unwrap();
            assert!(node.port.receive_packet(wire));
            node.dirty = true;
            inner.tick();
        }
        assert_eq!(client.get_option(level, mtu_opt), Ok(1280));
        assert_eq!(client.get_option(1, 4), Ok(90));
        let record = client.recv(100, crate::MSG_ERRQUEUE).unwrap();
        assert_eq!(record.data, [8; 4]);
        let err = record.ip.error.unwrap();
        assert_eq!(
            (err.kind, err.code, err.info, err.reporter),
            (kind, code, 1280, Some(router))
        );
        assert_eq!(client.send(&[0; 1400], 0, None), Err(NetError(90)));
        assert_eq!(
            client
                .recv(100, crate::MSG_ERRQUEUE)
                .unwrap()
                .ip
                .error
                .unwrap()
                .info,
            1280
        );
        client.set_option(level, learn, 3).unwrap();
        assert_eq!(client.send(&[1; 1400], 0, None), Ok(1400));
        assert_eq!(server.recv(1500, 0).unwrap().length, 1400);
    }
}

#[test]
fn tcp_keepalive_policy_reaches_accepted_and_live_sockets() {
    let fabric = Fabric::new().unwrap();
    let net = fabric.environment(2, NetworkMode::Full).unwrap();
    let listener = net.socket(2, 1, 0).unwrap();
    for (level, name, value) in [(6, 4, 10), (6, 5, 3), (6, 6, 2), (1, 9, 1)] {
        listener.set_option(level, name, value).unwrap();
    }
    let dest = "127.0.0.1:32143".parse().unwrap();
    listener.bind(dest).unwrap();
    listener.listen(3).unwrap();
    let client = net.socket(2, 1, 0).unwrap();
    assert_eq!(client.connect(dest), Err(NetError(115)));
    let (peer, _) = listener.accept().unwrap();
    let policy = || {
        let inner = fabric.0.borrow();
        let state = peer.state.borrow();
        inner.nodes[&net.0.key]
            .sockets
            .get::<tcp::Socket>(state.handles[0])
            .keepalive()
    };
    assert_eq!(
        policy(),
        Some(tcp::KeepAlive {
            idle: Duration::from_secs(10),
            interval: Duration::from_secs(3),
            probes: 2
        })
    );
    peer.set_option(6, 5, 7).unwrap();
    peer.set_option(6, 6, 5).unwrap();
    assert_eq!(policy().unwrap().interval, Duration::from_secs(7));
    assert_eq!(policy().unwrap().probes, 5);
    peer.set_option(1, 9, 0).unwrap();
    assert_eq!(policy(), None);
}
