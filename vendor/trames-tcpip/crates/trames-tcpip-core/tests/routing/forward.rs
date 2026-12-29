use super::*;

fn forwarding() -> Net {
    let mut r = router();
    for i in 1..=2 {
        r.link_mut(i).unwrap().forwarding = Forwarding::BOTH;
    }
    r
}

#[test]
fn forwarding_is_opt_in_per_family_and_updates_only_one_hop() {
    for (src, dst) in endpoints() {
        let mut r = router();
        let original = packet(src, dst, b"hello", 8, true);
        inject(&mut r, 1, original.clone());
        assert_eq!(r.poll(NOW).transmitted, 0);
        r.link_mut(1).unwrap().forwarding.ipv4 = ip(dst).is_ipv6();
        r.link_mut(1).unwrap().forwarding.ipv6 = ip(dst).is_ipv4();
        inject(&mut r, 1, original.clone());
        assert_eq!(r.poll(NOW).transmitted, 0);
        r.link_mut(1).unwrap().forwarding = Forwarding::BOTH;
        inject(&mut r, 1, original.clone());
        let stats = r.poll(NOW);
        assert_eq!(
            (stats.received, stats.transmitted, stats.forwarded),
            (1, 1, 1)
        );
        let (bytes, m, next) = nic(&mut r, 2).tx.pop_front().unwrap();
        let p = IpPacket::parse(&bytes).unwrap();
        let before = IpPacket::parse(&original).unwrap();
        assert!(p.valid_checksum());
        assert_eq!(
            p.header,
            IpHeader {
                hop_limit: 7,
                ..before.header
            }
        );
        assert_eq!(p.payload, before.payload);
        assert_eq!(
            (m.mark, m.ingress_index, m.hop_limit, m.traffic_class, next),
            (0xe7, 1, Some(7), 0x2b, ip(dst))
        );
        assert_eq!(r.link(1).unwrap().stats().filtered, 2);
        assert_eq!(r.poll_at(NOW), None);
    }
}

#[test]
fn time_exceeded_unreachable_admin_and_size_quote_the_unchanged_packet() {
    for (src, dst) in endpoints() {
        let mut r = forwarding();
        let v6 = ip(dst).is_ipv6();
        let router_ip = ip(if v6 { "fd00:1::1" } else { "10.1.0.1" });
        let remote = if v6 { "2001:db8::4" } else { "192.0.2.4" };
        nic(&mut r, 2).mtu = 1280;
        for (input, expected) in [
            (
                packet(src, dst, b"limit", 1, false),
                if v6 { (3, 0, 0) } else { (11, 0, 0) },
            ),
            (
                packet(src, remote, b"no route", 10, false),
                if v6 { (1, 0, 0) } else { (3, 0, 0) },
            ),
            (
                packet(src, dst, &[77; 1400], 10, true),
                if v6 { (2, 0, 1280) } else { (3, 4, 1280) },
            ),
            (
                packet(src, dst, b"denied", 5, false),
                if v6 { (1, 1, 0) } else { (3, 13, 0) },
            ),
        ] {
            if expected.1 == 1 || expected.1 == 13 {
                r.add_rule(Rule {
                    ingress: Some(1),
                    ..Rule::new(3, Action::Prohibit)
                })
                .unwrap();
            }
            inject(&mut r, 1, input.clone());
            assert_eq!(r.poll(NOW).transmitted, 1);
            let (bytes, _, next) = nic(&mut r, 1).tx.pop_front().unwrap();
            let p = IpPacket::parse(&bytes).unwrap();
            assert!(p.valid_checksum() && icmp::valid_checksum(router_ip, ip(src), p.payload));
            assert_eq!(
                (p.header.source, p.header.destination, next),
                (router_ip, ip(src), ip(src))
            );
            let msg = icmp::Message::parse(p.payload).unwrap();
            assert_eq!(
                (msg.kind, msg.code, u32::from_be_bytes(msg.parameter)),
                expected
            );
            assert_eq!(msg.data, &input[..msg.data.len()]);
            assert_eq!(
                bytes.len(),
                (input.len() + p.header.size() + 8).min(if v6 { 1280 } else { 576 })
            );
            assert_eq!(
                msg.quote().unwrap().header.hop_limit,
                IpPacket::parse(&input).unwrap().header.hop_limit
            );
        }
        assert!(nic(&mut r, 2).tx.is_empty());
    }
}

#[test]
fn invalid_group_link_local_foreign_local_and_error_inputs_do_not_escape() {
    let mut r = forwarding();
    for (src, dst) in [
        ("10.1.0.2", "10.2.0.1"),
        ("10.1.0.2", "10.2.0.255"),
        ("10.1.0.2", "255.255.255.255"),
        ("10.1.0.2", "239.1.2.3"),
        ("10.1.0.255", "10.2.0.2"),
        ("127.0.0.2", "10.2.0.2"),
        ("169.254.3.4", "10.2.0.2"),
        ("10.1.0.2", "169.254.3.4"),
        ("0.0.0.0", "10.2.0.2"),
        ("10.2.0.1", "10.2.0.2"),
        ("fd00:1::2", "fd00:2::1"),
        ("fd00:1::2", "ff02::fb"),
        ("fe80::2", "fd00:2::2"),
        ("fd00:1::2", "fe80::2"),
        ("::", "fd00:2::2"),
        ("::1", "fd00:2::2"),
    ] {
        inject(&mut r, 1, packet(src, dst, b"filtered", 5, false));
    }
    for (src, dst) in endpoints() {
        let mut h = IpHeader::new(
            ip(src),
            ip(dst),
            if ip(src).is_ipv4() {
                ip::ICMP
            } else {
                ip::ICMPV6
            },
        );
        h.hop_limit = 1;
        let mut bytes = vec![0; h.size() + 8];
        h.emit(&mut bytes, 8).unwrap();
        icmp::Message {
            kind: 3,
            code: 0,
            parameter: [0; 4],
            data: &[],
        }
        .emit(ip(src), ip(dst), &mut bytes[h.size()..])
        .unwrap();
        inject(&mut r, 1, bytes);
    }
    let mut bad = packet("10.1.0.2", "10.2.0.2", b"bad", 5, false);
    bad[10] ^= 1;
    inject(&mut r, 1, bad);
    inject(&mut r, 1, vec![0x45; 10]);
    assert_eq!(r.poll(NOW).transmitted, 0);
    assert_eq!(r.link(1).unwrap().stats().invalid, 2);
    let mut rule = Rule::new(1, Action::Blackhole);
    rule.ingress = Some(1);
    r.add_rule(rule).unwrap();
    inject(
        &mut r,
        1,
        packet("10.1.0.2", "10.2.0.2", b"silent", 1, false),
    );
    assert_eq!(r.poll(NOW).transmitted, 0);
}

#[test]
fn diagnostics_are_rate_limited_per_ingress_and_refill_without_timer() {
    let mut r = forwarding();
    for _ in 0..12 {
        inject(
            &mut r,
            1,
            packet("10.1.0.2", "10.2.0.2", b"limit", 1, false),
        );
    }
    inject(
        &mut r,
        2,
        packet("10.2.0.2", "10.1.0.2", b"other", 1, false),
    );
    assert_eq!(r.poll(NOW).transmitted, 11);
    assert_eq!(r.link(1).unwrap().stats().errors_limited, 2);
    assert_eq!(r.poll_at(NOW), None);
    for t in [99, 100] {
        inject(
            &mut r,
            1,
            packet("10.1.0.2", "10.2.0.2", b"again", 1, false),
        );
        assert_eq!(r.poll(ms(t)).transmitted, usize::from(t == 100));
    }
}

#[test]
fn incoming_mark_and_source_choose_a_gateway_and_are_rechecked_on_retry() {
    let mut r = forwarding();
    let q = Query::new(ip("192.0.2.9"))
        .from(ip("10.1.0.2"))
        .marked(0xe7);
    let a = ip("10.2.0.9");
    let b = ip("10.2.0.8");
    let route = Route {
        table: 22,
        ..Route::default_via(2, a, 9)
    };
    r.add_route(route).unwrap();
    r.add_rule(Rule {
        source: Some(cidr("10.1.0.0/24")),
        mark: 7,
        mask: 0xf,
        ingress: Some(1),
        ..Rule::new(5, Action::Lookup(22))
    })
    .unwrap();
    assert_eq!(r.lookup(NOW, q), Err(Error::Unreachable));
    nic(&mut r, 2).credit = 0;
    inject(
        &mut r,
        1,
        packet("10.1.0.2", "192.0.2.9", b"retry", 7, false),
    );
    assert!(r.poll(NOW).blocked);
    assert_eq!(r.poll_at(NOW), None);
    r.replace_route(Route {
        gateway: Some(b),
        ..route
    })
    .unwrap();
    nic(&mut r, 2).credit = 1;
    r.poll(ms(1));
    let (p, m, hop) = nic(&mut r, 2).tx.pop_front().unwrap();
    let h = IpPacket::parse(&p).unwrap().header;
    assert_eq!(
        (h.destination, h.hop_limit, m.mark, hop),
        (q.destination, 6, 0xe7, b)
    );
    inject(
        &mut r,
        1,
        packet("10.1.0.2", "192.0.2.9", b"stale", 7, false),
    );
    assert!(r.poll(ms(2)).blocked);
    r.remove_route(route).unwrap();
    nic(&mut r, 2).credit = 1;
    assert_eq!(r.poll(ms(3)).transmitted, 0);
    assert_eq!(r.link(2).unwrap().stats().stale_drops, 1);
}
#[test]
fn ipv4_refragmentation_preserves_id_offsets_options_and_blocked_suffix() {
    let mut r = forwarding();
    let port = nic(&mut r, 2);
    port.mtu = 80;
    port.credit = 1;
    let data: Vec<u8> = (0..218).collect();
    let original = packet("10.1.0.2", "10.2.0.2", &data, 7, false);
    let fragments = trames_tcpip_core::iface::fragment_ip(original.clone(), 132, 0x1234).unwrap();
    assert_eq!(fragments.len(), 3);
    for (i, mut part) in fragments.into_iter().enumerate() {
        // One copied option and one local to the initial fragment.
        if i == 0 {
            part.splice(20..20, [0x94, 4, 0, 0, 0x44, 4, 5, 0]);
            part[0] = 0x47;
            let n = part.len() as u16;
            part[2..4].copy_from_slice(&n.to_be_bytes());
            ip::fill_v4_checksum(&mut part).unwrap();
        }
        inject(&mut r, 1, part);
    }
    let first = r.poll(NOW);
    assert_eq!(
        (first.forwarded, first.transmitted, first.blocked),
        (3, 1, true)
    );
    assert_eq!(r.poll_at(NOW), None);
    for t in 1..=10 {
        nic(&mut r, 2).credit = 1;
        if !r.poll(ms(t)).blocked {
            break;
        }
    }
    assert_eq!(r.link(2).unwrap().pending(), 0);
    let mut payload = Vec::new();
    for (i, (bytes, _, _)) in nic(&mut r, 2).tx.drain(..).enumerate() {
        assert!(bytes.len() <= 80);
        let p = IpPacket::parse(&bytes).unwrap();
        assert!(p.valid_checksum());
        assert_eq!((p.header.hop_limit, p.header.id), (6, 0x1234));
        let frag = p.fragment.unwrap();
        assert_eq!(usize::from(frag.offset), payload.len());
        if i == 0 {
            assert_eq!(p.prefix.len(), 28);
        }
        if (1..=2).contains(&i) {
            assert_eq!(&p.prefix[20..], &[0x94, 4, 0, 0]);
        }
        payload.extend_from_slice(p.payload);
        assert_eq!(frag.more, payload.len() < original.len() - 20);
    }
    assert_eq!(payload, original[20..]);
}

#[test]
fn noninitial_fragments_do_not_start_an_ipv4_error_exchange() {
    let mut r = forwarding();
    let mut split = trames_tcpip_core::iface::fragment_ip(
        packet("10.1.0.2", "10.2.0.2", &[1; 128], 1, false),
        100,
        4,
    )
    .unwrap();
    inject(&mut r, 1, split.remove(1));
    assert_eq!(r.poll(NOW).transmitted, 0);
    inject(&mut r, 1, split.remove(0));
    assert_eq!(r.poll(NOW).transmitted, 1);
    assert_eq!(r.link(1).unwrap().stats().time_exceeded, 2);
}

#[test]
fn tiny_queues_rotate_competing_ingresses_and_detach_discards_transit() {
    let mut r = Router::with_limits(1, 1).unwrap();
    for id in 1..=3 {
        let mut l = link(id);
        l.forwarding = Forwarding::BOTH;
        r.attach(id, l).unwrap();
    }
    for id in 1..=2 {
        for _ in 0..3 {
            inject(
                &mut r,
                id,
                packet(&format!("10.{id}.0.2"), "10.3.0.2", &[id as u8], 5, false),
            );
        }
    }
    for _ in 0..3 {
        let p = r.poll(NOW);
        assert_eq!((p.transmitted, p.received, p.forwarded), (1, 2, 1));
        assert!(p.budget_exhausted);
        assert_eq!(r.poll_at(NOW), Some(NOW));
    }
    assert_eq!(r.link(3).unwrap().stats().queue_drops, 3);
    let seen: Vec<_> = nic(&mut r, 3)
        .tx
        .iter()
        .map(|(_, m, _)| m.ingress_index)
        .collect();
    assert_eq!(seen, [1, 2, 1]);
    nic(&mut r, 3).credit = 0;
    inject(&mut r, 1, packet("10.1.0.2", "10.3.0.2", b"old", 64, false));
    assert!(r.poll(NOW).blocked);
    r.detach(1).unwrap();
    nic(&mut r, 3).credit = 8;
    assert_eq!(r.poll(NOW).transmitted, 0);
    assert_eq!(r.poll_at(NOW), None);
    assert_eq!(r.link(3).unwrap().stats().stale_drops, 1);
}
#[test]
fn an_unrelated_broadcast_does_not_hide_a_point_to_point_peer() {
    let mut r = forwarding();
    let mut p2p = link(3);
    p2p.interface
        .update_ip_addrs(|v| v.push(cidr("10.2.0.254/31")));
    r.attach(3, p2p).unwrap();
    let bytes = packet("10.1.0.2", "10.2.0.255", b"peer", 64, false);
    inject(&mut r, 1, bytes.clone());
    assert_eq!(r.poll(NOW).forwarded, 1);
    assert_eq!(nic(&mut r, 3).tx.pop_front().unwrap().2, ip("10.2.0.255"));
    r.down(3).unwrap();
    inject(&mut r, 1, bytes);
    assert_eq!(r.poll(NOW).transmitted, 0);
}
