// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use trames_shared::io::{Read, Write};

#[test]
fn internal_dns_resolves_both_live_members_by_short_and_qualified_names() {
    let directory = std::env::temp_dir().join(format!("tn-short-dns-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let a = Fabric::new().unwrap();
    let b = Fabric::new().unwrap();
    a.attach_named(&directory, 2, false, Some("alpha")).unwrap();
    b.attach_named(&directory, 3, false, Some("bravo")).unwrap();
    let na = crate::Network::virtual_network(&a, 2, NetworkMode::Outbound).unwrap();
    let nb = crate::Network::virtual_network(&b, 3, NetworkMode::Outbound).unwrap();
    for (n, name, id) in [(&na, "bravo", 3), (&nb, "alpha", 2)] {
        let socket = n.socket(2, 2, 0).unwrap();
        for name in [
            name.to_owned(),
            format!("{name}.trames"),
            format!("{name}.env.trames"),
        ] {
            for kind in [1u16, 28] {
                let mut query = vec![0x12, 0x34, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
                for label in name.split('.') {
                    query.push(label.len() as u8);
                    query.extend_from_slice(label.as_bytes());
                }
                query.push(0);
                query.extend_from_slice(&kind.to_be_bytes());
                query.extend_from_slice(&1u16.to_be_bytes());
                assert_eq!(
                    socket.send(&query, 0, Some("10.0.0.1:53".parse().unwrap())),
                    Ok(query.len())
                );
                let reply = tests::until(&socket, || socket.recv(1024, 0)).data;
                assert_eq!(&reply[..2], &query[..2]);
                assert_eq!(reply[3] & 15, 0);
                assert_eq!(&reply[6..8], &[0, 1]);
                let expected = if kind == 1 {
                    v4(id).octets().to_vec()
                } else {
                    v6(id).octets().to_vec()
                };
                assert!(
                    reply.ends_with(&expected),
                    "wrong member address for {name}"
                );
            }
        }
    }
    let dns = na.socket(2, 2, 0).unwrap();
    let query = b"\x12\x34\x01\x00\x00\x01\0\0\0\0\0\0\x07example\x03com\0\0\x01\0\x01";
    dns.send(query, 0, Some("10.0.0.1:53".parse().unwrap()))
        .unwrap();
    let reply = tests::until(&dns, || dns.recv(1024, 0)).data;
    assert_eq!(
        reply[3] & 15,
        5,
        "internal DNS must not forward public questions to the host resolver"
    );
    assert_eq!(&reply[6..8], &[0, 0]);
    drop((dns, na, nb, a, b));
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn tcp_256_and_udp_128_flows_share_one_gateway_without_native_quota_failures() {
    let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    udp.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let host = "127.0.0.1".parse().unwrap();
    let ip = "198.18.0.1".parse().unwrap();
    let tcp_addr = SocketAddr::new(ip, tcp.local_addr().unwrap().port());
    let udp_addr = SocketAddr::new(ip, udp.local_addr().unwrap().port());
    let (release, released) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            let mut peers: Vec<_> = (0..256).map(|_| tcp.accept().unwrap().0).collect();
            for p in &mut peers {
                p.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
                let mut byte = [0; 2];
                p.read_exact(&mut byte).unwrap();
                p.write_all(&byte).unwrap();
            }
            for _ in 0..128 {
                let mut bytes = [0; 2];
                let (n, peer) = udp.recv_from(&mut bytes).unwrap();
                assert_eq!(n, 2);
                assert_eq!(udp.send_to(&bytes, peer).unwrap(), 2);
            }
            let _ = released.recv_timeout(Duration::from_secs(30));
        });
        let fabric = Fabric::new().unwrap();
        fabric.map_host_ip(ip, host).unwrap();
        let n = crate::Network::virtual_network(&fabric, 2, NetworkMode::Outbound).unwrap();
        let tcp: Vec<_> = (0u16..256)
            .map(|i| {
                let s = n.socket(2, 1, 0).unwrap();
                assert_eq!(s.connect(tcp_addr), Err(NetError(115)));
                tests::until(&s, || {
                    if s.connect_complete()? {
                        Ok(())
                    } else {
                        Err(NetError(11))
                    }
                });
                assert_eq!(tests::until(&s, || s.send(&i.to_le_bytes(), 0, None)), 2);
                s
            })
            .collect();
        let udp: Vec<_> = (0u16..128)
            .map(|i| {
                let s = n.socket(2, 2, 0).unwrap();
                assert_eq!(s.send(&i.to_le_bytes(), 0, Some(udp_addr)), Ok(2));
                s
            })
            .collect();
        for (i, s) in tcp.iter().enumerate() {
            assert_eq!(
                tests::until(s, || s.recv(2, 0)).data,
                (i as u16).to_le_bytes()
            );
        }
        for (i, s) in udp.iter().enumerate() {
            assert_eq!(
                tests::until(s, || s.recv(2, 0)).data,
                (i as u16).to_le_bytes()
            );
        }
        let stats = fabric.stats();
        assert_eq!(stats.native_flows, 384);
        assert_eq!(stats.gateway_rejected, 0);
        // Repeated unrelated ticks leave all idle native endpoints unprobed by
        // per-flow recv/send. Only one batch level sample feeds each transaction.
        let attempts = || {
            let inner = fabric.0.borrow();
            inner
                .gateway
                .tcp
                .iter()
                .map(|f| f.io_attempts)
                .sum::<usize>()
                + inner
                    .gateway
                    .udp
                    .iter()
                    .map(|f| f.io_attempts)
                    .sum::<usize>()
        };
        fabric.tick(); // drain the final reply readiness
        let idle = attempts();
        for _ in 0..4 {
            fabric.tick();
        }
        assert_eq!(attempts(), idle, "idle flows performed native I/O");
        assert_eq!(fabric.stats().native_flows, 384);
        release.send(()).unwrap();
    });
}

#[test]
fn gateway_syn_negotiates_scaling_and_advertises_more_than_64k_after_handshake() {
    let now = trames_tcpip_core::time::Instant::ZERO;
    let mut a = make_node(1, now).unwrap();
    let mut b = make_node(2, now).unwrap();
    let mut client = gateway_tcp_socket(GATEWAY_BUFFER);
    client
        .connect(
            a.iface.context(),
            SocketAddr::new(v4(2).into(), 8080),
            SocketAddr::new(v4(1).into(), 40000),
        )
        .unwrap();
    let client = a.sockets.add(client);
    let mut listener = gateway_tcp_socket(GATEWAY_BUFFER);
    listener.listen(8080).unwrap();
    b.sockets.add(listener);
    let mut mss = 0;
    let mut syn_scale = None;
    let mut large_window = false;
    for _ in 0..8 {
        for reverse in [false, true] {
            let (source, target) = if reverse {
                (&mut b, &mut a)
            } else {
                (&mut a, &mut b)
            };
            source
                .iface
                .poll(now, &mut source.port, &mut source.sockets);
            while let Some(packet::Outgoing { bytes, .. }) = source.port.tx.pop_front() {
                let h = packet::header(&bytes).unwrap();
                let repr = Tcp::parse(&bytes[h.offset..]).unwrap();
                assert!(transport::valid_checksum(
                    h.tuple.source.ip(),
                    h.tuple.destination.ip(),
                    6,
                    &bytes[h.offset..]
                ));
                if repr.has(SYN) {
                    assert!(repr.options.scale.is_some_and(|shift| shift > 0));
                    syn_scale = repr.options.scale;
                    mss = usize::from(repr.options.mss.unwrap());
                } else if let Some(shift) = syn_scale {
                    large_window |= (usize::from(repr.window) << shift) > 65535;
                }
                assert!(target.port.receive_packet(bytes));
            }
        }
    }
    assert!(large_window, "negotiated window never exceeded 64 KiB");
    assert_eq!(mss, 1460);
    let socket = a.sockets.get::<tcp::Socket>(client);
    assert!(socket.timestamp_enabled());
    // SYN MSS excludes TCP options. Two full data packets each spend
    // twelve bytes on the timestamp and its alignment.
    let mss = socket.send_mss();
    assert_eq!(mss, 1448);
    // Observe the existing ACK policy on real emitted segments, using a
    // deterministic protocol clock rather than high-resolution wall sampling.
    let at = trames_tcpip_core::time::Instant::from_millis(1);
    a.sockets
        .get_mut::<tcp::Socket>(client)
        .send_slice(&vec![7; 2 * mss])
        .unwrap();
    for _ in 0..2 {
        a.iface.poll(at, &mut a.port, &mut a.sockets);
    }
    let mut segments = 0;
    while let Some(packet::Outgoing { bytes, .. }) = a.port.tx.pop_front() {
        segments += 1;
        assert!(b.port.receive_packet(bytes));
    }
    assert_eq!(segments, 2);
    b.iface.poll(at, &mut b.port, &mut b.sockets);
    assert!(
        !b.port.tx.is_empty(),
        "two full segments must ACK immediately"
    );
    while let Some(packet::Outgoing { bytes, .. }) = b.port.tx.pop_front() {
        a.port.receive_packet(bytes);
    }
    a.iface.poll(at, &mut a.port, &mut a.sockets);
    assert!(a.port.tx.is_empty());
    a.sockets
        .get_mut::<tcp::Socket>(client)
        .send_slice(&[9])
        .unwrap();
    let at = trames_tcpip_core::time::Instant::from_millis(2);
    a.iface.poll(at, &mut a.port, &mut a.sockets);
    while let Some(packet::Outgoing { bytes, .. }) = a.port.tx.pop_front() {
        b.port.receive_packet(bytes);
    }
    b.iface.poll(at, &mut b.port, &mut b.sockets);
    assert!(b.port.tx.is_empty(), "odd tail should use delayed ACK");
    b.iface.poll(
        trames_tcpip_core::time::Instant::from_millis(11),
        &mut b.port,
        &mut b.sockets,
    );
    assert!(b.port.tx.is_empty());
    b.iface.poll(
        trames_tcpip_core::time::Instant::from_millis(12),
        &mut b.port,
        &mut b.sockets,
    );
    assert!(
        !b.port.tx.is_empty(),
        "tail ACK must fire at the existing 10 ms deadline"
    );
}
