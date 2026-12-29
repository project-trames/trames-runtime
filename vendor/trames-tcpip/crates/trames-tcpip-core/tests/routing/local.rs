use super::*;

#[test]
fn identical_link_local_tuples_and_handles_stay_on_their_owner() {
    let mut r = router();
    let handles = [1, 2].map(|id| {
        let mut s = udp(2000);
        s.set_ingress_device(id);
        let h = r.link_mut(id).unwrap().sockets.add(s);
        inject(
            &mut r,
            id,
            packet("fe80::2", "fe80::1", &[id as u8], 64, false),
        );
        h
    });
    assert_eq!(handles[0], handles[1]);
    assert_eq!(r.poll(NOW).received, 2);
    for (i, h) in handles.iter().enumerate() {
        let id = i as u32 + 1;
        let s = r.link_mut(id).unwrap().sockets.get_mut::<udp::Socket>(*h);
        let (data, m) = s.recv().unwrap();
        assert_eq!(data, [id as u8]);
        assert_eq!(m.meta.ingress_index, id);
        assert_eq!(m.local_address, Some(ip("fe80::1")));
        s.send_slice(&data, m).unwrap();
    }
    assert_eq!(r.poll(NOW).transmitted, 2);
    for id in 1..=2 {
        let (bytes, _, hop) = nic(&mut r, id).tx.pop_front().unwrap();
        let p = IpPacket::parse(&bytes).unwrap();
        assert_eq!(hop, ip("fe80::2"));
        assert_eq!(
            transport::Udp::parse(p.payload).unwrap().payload,
            &[id as u8]
        );
    }
    assert_eq!(r.poll_at(NOW), None);
}

#[test]
fn outbound_flow_uses_policy_source_gateway_and_path_mtu() {
    let mut r = router();
    let dst = ip("2001:db8:3::9");
    let gateway = ip("fe80::8");
    r.link_mut(2)
        .unwrap()
        .interface
        .update_ip_addrs(|v| v.push(cidr("fd00:2::6/64")));
    let preferred = ip("fd00:2::6");
    r.add_route(Route {
        table: 55,
        preferred_source: Some(preferred),
        mtu: Some(1280),
        ..Route::default_via(2, gateway, 20)
    })
    .unwrap();
    r.add_rule(Rule {
        mark: 42,
        mask: u32::MAX,
        ..Rule::new(9, Action::Lookup(55))
    })
    .unwrap();
    let q = Query::new(dst).marked(42);
    let (path, owner) = r.outbound(NOW, q).unwrap();
    assert_eq!((path.source, path.index, path.mtu), (preferred, 2, 1280));
    let mut u = udp(1234);
    let mut m = udp::UdpMetadata::from((dst, 80));
    m.meta.mark = q.mark;
    m.meta.dont_fragment = true;
    assert!(matches!(
        u.send_slice_at(&[0; 1233], m, NOW, path.mtu),
        Err(udp::SendError::TooLarge)
    ));
    u.send_slice_at(&[0; 1232], m, NOW, path.mtu).unwrap();
    owner.sockets.add(u);
    let mut stream = tcp::Socket::new(8192, 8192);
    stream.set_mark(q.mark);
    stream
        .connect(
            owner.interface.context(),
            SocketAddr::new(dst, 443),
            SocketAddr::new(path.source, 1234),
        )
        .unwrap();
    owner.sockets.add(stream);
    // Unrelated flow on the same interface keeps its full MTU.
    let mut other = tcp::Socket::new(8192, 8192);
    other
        .connect(
            owner.interface.context(),
            SocketAddr::new(ip("fd00:2::9"), 443),
            3456,
        )
        .unwrap();
    owner.sockets.add(other);
    assert_eq!(r.poll(NOW).transmitted, 3);
    assert!(nic(&mut r, 1).tx.is_empty());
    let mut classes = vec![];
    for (bytes, meta, hop) in nic(&mut r, 2).tx.drain(..) {
        let p = IpPacket::parse(&bytes).unwrap();
        if p.header.destination == dst {
            assert_eq!((p.header.source, hop, meta.mark), (preferred, gateway, 42));
        }
        if p.header.protocol == ip::TCP {
            let syn = transport::Tcp::parse(p.payload).unwrap();
            assert!(syn.has(transport::SYN));
            classes.push(syn.options.mss.unwrap());
        } else {
            assert_eq!(bytes.len(), 1280);
            classes.push(0);
        }
    }
    classes.sort_unstable();
    assert_eq!(classes, [0, 1220, 1440]);
}

#[test]
fn a_blocked_port_does_not_starve_another_timer_or_drop_local_retries() {
    let mut r = Router::with_limits(1, 8).unwrap();
    r.attach(1, link(1)).unwrap();
    r.attach(2, link(2)).unwrap();
    nic(&mut r, 1).credit = 0;
    let mut u = udp(1000);
    for n in 0..3 {
        u.send_slice(&[n], (ip("10.1.0.2"), 2000)).unwrap();
    }
    r.link_mut(1).unwrap().sockets.add(u);
    let l = r.link_mut(2).unwrap();
    let mut stream = tcp::Socket::new(1024, 1024);
    stream
        .connect(
            l.interface.context(),
            SocketAddr::new(ip("10.2.0.2"), 456),
            789,
        )
        .unwrap();
    l.sockets.add(stream);
    assert!(r.poll(NOW).blocked);
    assert!(r.link(1).unwrap().blocked());
    assert!(!r.link(2).unwrap().blocked());
    assert_eq!(nic(&mut r, 2).tx.len(), 1);
    let t = r.poll_at(NOW).unwrap();
    assert!(t > NOW);
    assert!(r.poll(t).blocked);
    assert_eq!(nic(&mut r, 2).tx.len(), 2);
    nic(&mut r, 1).credit = 3;
    for _ in 0..3 {
        r.poll(t);
    }
    assert!(r.poll_at(t).is_none_or(|next| next > t));
    let data: Vec<_> = nic(&mut r, 1)
        .tx
        .iter()
        .map(|(p, _, _)| *p.last().unwrap())
        .collect();
    assert_eq!(data, [0, 1, 2]);
}

#[test]
fn link_loss_clears_retry_and_reassembly_and_never_moves_a_bound_socket() {
    let mut r = Router::with_limits(1, 8).unwrap();
    for id in 1..=2 {
        r.attach(id, link(id)).unwrap();
        r.add_route(Route::default_via(id, ip(&format!("10.{id}.0.2")), id))
            .unwrap();
    }
    let q = Query::new(ip("192.0.2.1"));
    let (path, l) = r.outbound(NOW, q).unwrap();
    assert_eq!(path.index, 1);
    l.device.credit = 0;
    let mut u = udp(2000);
    for n in 0..2 {
        u.send_slice(&[n], (q.destination, 9)).unwrap();
    }
    let h = l.sockets.add(u);
    let mut fragments = trames_tcpip_core::iface::fragment_ip(
        packet("10.1.0.2", "10.1.0.1", &[1; 96], 64, false),
        80,
        77,
    )
    .unwrap();
    inject(&mut r, 1, fragments.remove(0));
    assert!(r.poll(NOW).blocked);
    r.down(1).unwrap();
    assert_eq!(r.outbound(NOW, q).unwrap().0.index, 2);
    assert_eq!(r.poll(ms(1)).transmitted, 0);
    r.up(1, ms(1), 17).unwrap();
    nic(&mut r, 1).credit = 8;
    inject(&mut r, 1, fragments.remove(0));
    assert_eq!(r.poll(ms(1)).transmitted, 0);
    assert!(
        r.link_mut(1)
            .unwrap()
            .sockets
            .get_mut::<udp::Socket>(h)
            .recv()
            .is_err()
    );
    assert!(nic(&mut r, 2).tx.is_empty());
}

#[test]
fn local_destination_is_delivered_without_a_physical_write() {
    let mut r = router();
    let mut s = udp(1000);
    s.send_slice(b"local", (ip("10.2.0.1"), 2000)).unwrap();
    let l = r.link_mut(2).unwrap();
    l.sockets.add(s);
    let h = l.sockets.add(udp(2000));
    assert_eq!(r.poll(NOW).transmitted, 0);
    assert_eq!(r.poll_at(NOW), Some(NOW));
    assert_eq!(r.poll(NOW).received, 0);
    let (body, meta) = r
        .link_mut(2)
        .unwrap()
        .sockets
        .get_mut::<udp::Socket>(h)
        .recv()
        .unwrap();
    assert_eq!(body, b"local");
    assert_eq!(meta.meta.ingress_index, 2);
    assert_eq!(r.poll_at(NOW), None);
}

#[test]
fn distinct_driver_types_can_share_a_router_and_a_deadline() {
    use trames_tcpip_core::device::Batch;
    let mut r = Router::<Box<dyn Driver>>::new();
    let a = link(1);
    let b = link(2);
    r.attach(1, Link::new(Box::new(a.device), a.interface, a.sockets))
        .unwrap();
    r.attach(
        2,
        Link::new(Box::new(Batch::new(1280, 4)), b.interface, b.sockets),
    )
    .unwrap();
    assert_eq!(
        r.lookup(NOW, Query::new(ip("fd00:2::2"))).unwrap().mtu,
        1280
    );
    assert_eq!(r.poll_at(NOW), None);
}
#[cfg(feature = "multicast")]
#[test]
fn automatic_membership_and_local_multicast_loop_use_the_owning_index() {
    for (src, group) in [("10.2.0.2", "239.1.2.3"), ("fe80::2", "ff02::123")] {
        let mut r = router();
        let mut listener = udp(2000);
        listener.set_ingress_device(2);
        listener.join_multicast(ip(group)).unwrap();
        let h = r.link_mut(2).unwrap().sockets.add(listener);
        let mut sender = udp(1111);
        sender.set_multicast_hops(0);
        sender.send_slice(b"loop", (ip(group), 2000)).unwrap();
        r.link_mut(2).unwrap().sockets.add(sender);
        for id in [1, 2] {
            r.link_mut(id).unwrap().forwarding = Forwarding::BOTH;
            inject(&mut r, id, packet(src, group, &[id as u8], 1, false));
        }
        assert_eq!(r.poll(NOW).forwarded, 0);
        let listener = r.link_mut(2).unwrap().sockets.get_mut::<udp::Socket>(h);
        let mut payloads = Vec::new();
        while let Ok((data, m)) = listener.recv() {
            assert_eq!(m.meta.ingress_index, 2);
            payloads.push(data);
        }
        payloads.sort();
        assert_eq!(payloads, [vec![2], b"loop".to_vec()]);
        assert!(nic(&mut r, 1).tx.is_empty());
        for (p, _, _) in &nic(&mut r, 2).tx {
            assert_ne!(IpPacket::parse(p).unwrap().header.protocol, ip::UDP);
        }
    }
}

#[test]
fn off_link_ipv4_prefers_the_gateways_subnet_and_preserves_explicit_binds() {
    use trames_tcpip_core::socket::icmp as echo;
    let mut r = router();
    r.link_mut(1)
        .unwrap()
        .interface
        .update_ip_addrs(|v| v.push(cidr("172.17.1.1/24")));
    r.add_route(Route::default_via(1, ip("10.1.0.2"), 0))
        .unwrap();
    let dst = ip("192.0.2.8");
    assert_eq!(
        r.lookup(NOW, Query::new(dst)).unwrap().source,
        ip("10.1.0.1")
    );
    let mut u = udp(3000);
    u.send_slice(b"automatic", (dst, 3001)).unwrap();
    let mut m = udp::UdpMetadata::from((dst, 3001));
    m.local_address = Some(ip("172.17.1.1"));
    u.send_slice(b"explicit", m).unwrap();
    let mut echo = echo::Socket::new_owned(4, 128);
    echo.bind(7).unwrap();
    echo.send(8, dst)
        .unwrap()
        .copy_from_slice(&[8, 0, 0, 0, 0, 7, 0, 1]);
    let l = r.link_mut(1).unwrap();
    l.sockets.add(u);
    l.sockets.add(echo);
    assert_eq!(r.poll(NOW).transmitted, 3);
    for (bytes, _, hop) in &nic(&mut r, 1).tx {
        assert_eq!(*hop, ip("10.1.0.2"));
        let p = IpPacket::parse(bytes).unwrap();
        let expected = if p.payload.ends_with(b"explicit") {
            ip("172.17.1.1")
        } else {
            ip("10.1.0.1")
        };
        assert_eq!(p.header.source, expected);
        if p.header.protocol == ip::ICMP {
            assert!(icmp::valid_checksum(expected, dst, p.payload));
        }
    }
}
