use super::*;

#[test]
fn connected_static_default_and_expiration_use_live_links() {
    let mut r = router();
    assert_eq!(r.indices(), [1, 2]);
    assert_eq!(r.attach(0, link(3)), Err(Error::Invalid));
    assert_eq!(r.attach(1, link(3)), Err(Error::Duplicate));
    assert_eq!(r.poll_at(NOW), None);
    for (a, b, dst, net, host, src) in [
        (
            "10.1.0.254",
            "10.2.0.254",
            "203.0.113.9",
            "203.0.113.0/24",
            "203.0.113.9/32",
            "10.2.0.1",
        ),
        (
            "fe80::a",
            "fe80::b",
            "2001:db8::9",
            "2001:db8::/48",
            "2001:db8::9/128",
            "fd00:2::1",
        ),
    ] {
        let q = Query::new(ip(dst));
        assert_eq!(r.lookup(NOW, q), Err(Error::Unreachable));
        let slow = Route::default_via(1, ip(a), 90);
        let fast = Route::default_via(2, ip(b), 20);
        r.add_route(slow).unwrap();
        r.add_route(fast).unwrap();
        assert_eq!(r.add_route(slow), Err(Error::Duplicate));
        let p = r.lookup(NOW, q).unwrap();
        assert_eq!(
            (p.index, p.source, p.next_hop, p.metric),
            (2, ip(src), ip(b), 20)
        );
        assert_eq!(r.lookup(NOW, q.on(1)).unwrap().index, 1);
        assert_eq!(
            r.lookup(NOW, q.on(1).from(ip(src))),
            Err(Error::Unreachable)
        );
        let specific = Route {
            metric: 9999,
            ..Route::via(cidr(net), 1, ip(a))
        };
        r.add_route(specific).unwrap();
        assert_eq!(r.lookup(NOW, q).unwrap().prefix, cidr(net));
        let exclusive = Route {
            expires: Some(ms(50)),
            mtu: Some(1300),
            ..Route::direct(cidr(host), 2)
        };
        r.add_route(exclusive).unwrap();
        let p = r.lookup(ms(49), q).unwrap();
        assert_eq!((p.index, p.next_hop, p.mtu), (2, ip(dst), 1300));
        assert_eq!(r.poll_at(NOW), Some(ms(50)));
        let permanent = Route {
            expires: Some(ms(100)),
            ..exclusive
        };
        assert_eq!(r.replace_route(permanent).unwrap(), Some(exclusive));
        assert_eq!(r.poll_at(NOW), Some(ms(100)));
        assert_eq!(r.lookup(ms(100), q).unwrap().index, 1);
        r.advance(ms(100));
        assert_eq!(r.poll_at(ms(100)), None);
        assert_eq!(r.remove_route(exclusive), None);
        assert_eq!(r.remove_route(specific), Some(specific));
        r.down(2).unwrap();
        assert_eq!(r.lookup(ms(100), q).unwrap().index, 1);
        assert_eq!(r.lookup(ms(100), q.on(2)), Err(Error::Unreachable));
        r.up(2, ms(100), 77).unwrap();
        assert_eq!(r.lookup(ms(100), q).unwrap().index, 2);
    }
}

#[test]
fn prefixes_bindings_scopes_and_deterministic_ties() {
    let mut r = router();
    for (s, n) in [
        ("198.51.100.255/0", "0.0.0.0/0"),
        ("10.2.3.255/31", "10.2.3.254/31"),
        ("2001:db8::1/0", "::/0"),
        ("2001:db8:1:2:ffff::1/65", "2001:db8:1:2:8000::/65"),
    ] {
        assert_eq!(cidr(s).network(), cidr(n));
    }
    assert!(!cidr("10.2.3.0/31").is_broadcast(ip("10.2.3.1")));
    assert!(cidr("10.2.3.0/30").is_broadcast(ip("10.2.3.3")));
    assert!(!cidr("::/0").is_broadcast(ip("10.2.3.3")));
    for dst in [
        "fe80::2",
        "ff02::1",
        "169.254.1.2",
        "224.0.0.251",
        "255.255.255.255",
    ] {
        let q = Query::new(ip(dst));
        assert_eq!(r.lookup(NOW, q), Err(Error::ScopeRequired));
        for i in 1..=2 {
            let p = r.lookup(NOW, q.on(i)).unwrap();
            assert_eq!((p.index, p.next_hop), (i, ip(dst)));
            if ip(dst).is_ipv6() {
                assert_eq!(p.source, ip("fe80::1"));
            }
        }
    }
    let q = Query::new(ip("10.2.0.42"));
    assert_eq!(r.lookup(NOW, q).unwrap().index, 2);
    r.link_mut(1)
        .unwrap()
        .interface
        .update_ip_addrs(|a| a.push(cidr("10.2.0.9/24")));
    assert_eq!(r.lookup(NOW, q).unwrap().source, ip("10.2.0.9"));
    r.link_mut(1).unwrap().metric = 1;
    assert_eq!(r.lookup(NOW, q).unwrap().index, 2);
    assert_eq!(r.lookup(NOW, q.from(ip("10.2.0.9"))).unwrap().index, 1);
    assert_eq!(r.lookup(NOW, q.on(9)), Err(Error::UnknownInterface));
}

#[test]
fn gateway_source_and_mtu_changes_are_atomic() {
    let mut r = router();
    let q = Query::new(ip("192.0.2.10"));
    let route = Route::default_via(1, ip("10.1.0.2"), 0);
    r.add_route(route).unwrap();
    for a in [
        "::1",
        "0.0.0.0",
        "fe80::2",
        "127.0.0.1",
        "10.1.0.255",
        "10.1.0.1",
        "224.1.2.3",
        "10.2.0.2",
    ] {
        assert_eq!(
            r.replace_route(Route {
                gateway: Some(ip(a)),
                ..route
            }),
            Err(Error::InvalidGateway)
        );
    }
    assert_eq!(
        r.replace_route(Route {
            preferred_source: Some(ip("10.2.0.1")),
            ..route
        }),
        Err(Error::InvalidSource)
    );
    assert_eq!(
        r.replace_route(Route {
            mtu: Some(67),
            ..route
        }),
        Err(Error::Invalid)
    );
    assert_eq!(
        r.add_route(Route {
            mtu: Some(1279),
            ..Route::default_via(1, ip("fe80::2"), 0)
        }),
        Err(Error::Invalid)
    );
    assert_eq!(r.lookup(NOW, q).unwrap().next_hop, ip("10.1.0.2"));
    let other = Route {
        on_link: true,
        gateway: Some(ip("192.0.2.1")),
        ..route
    };
    assert_eq!(r.replace_route(other).unwrap(), Some(route));
    assert_eq!(r.lookup(NOW, q).unwrap().next_hop, ip("192.0.2.1"));
    r.link_mut(1)
        .unwrap()
        .interface
        .update_ip_addrs(|a| a.push(cidr("10.1.0.5/24")));
    r.replace_route(Route {
        preferred_source: Some(ip("10.1.0.1")),
        ..route
    })
    .unwrap();
    assert_eq!(r.lookup(NOW, q).unwrap().source, ip("10.1.0.1"));
    r.link_mut(1)
        .unwrap()
        .interface
        .update_ip_addrs(|a| a.retain(|c| c.address() != ip("10.1.0.1")));
    assert_eq!(r.lookup(NOW, q), Err(Error::Unreachable));
}

#[test]
fn policy_fallthrough_order_and_hot_unplug() {
    let mut r = router();
    let q = Query::new(ip("203.0.113.10")).marked(0x1e7);
    r.add_route(Route::default_via(1, ip("10.1.0.2"), 0))
        .unwrap();
    r.add_route(Route {
        table: 7,
        ..Route::default_via(2, ip("10.2.0.2"), 0)
    })
    .unwrap();
    let rule = Rule {
        mark: 0xe0,
        mask: 0xf0,
        destination: Some(cidr("203.0.113.0/24")),
        ..Rule::new(40, Action::Lookup(7))
    };
    r.add_rule(rule).unwrap();
    r.add_rule(Rule::new(20, Action::Lookup(8))).unwrap();
    assert_eq!(r.add_rule(rule), Err(Error::Duplicate));
    assert_eq!(r.lookup(NOW, q).unwrap().table, 7);
    assert_eq!(r.lookup(NOW, q.marked(0)).unwrap().table, MAIN);
    assert_eq!(r.lookup(NOW, q.on(1)).unwrap().index, 1);
    let stop = Rule {
        source: Some(cidr("10.2.0.0/24")),
        output: Some(2),
        ..Rule::new(10, Action::Prohibit)
    };
    r.add_rule(stop).unwrap();
    assert_eq!(
        r.lookup(NOW, q.on(2).from(ip("10.2.0.1"))),
        Err(Error::Prohibited)
    );
    assert_eq!(r.lookup(NOW, q.on(2)).unwrap().table, 7);
    assert!(r.detach(2).is_some());
    assert!(r.detach(2).is_none());
    assert_eq!(r.rules().count(), 2);
    assert_eq!(r.routes().count(), 1);
    r.attach(2, link(2)).unwrap();
    assert_eq!(r.lookup(NOW, q).unwrap().index, 1);
    assert_eq!(r.remove_rule(40), Some(rule));
}
#[test]
fn indexed_selection_agrees_with_a_flat_scan_across_replacements_and_expiry() {
    use std::cmp::Reverse;
    use std::net::{Ipv4Addr, Ipv6Addr};
    let mut r = router();
    let mut routes = Vec::new();
    let mut queries = Vec::new();
    for n in 0..1024u32 {
        let a = IpAddr::V4(Ipv4Addr::from(0xcb00_0000 | (n << 8) | 0x5a));
        let b = IpAddr::V6(Ipv6Addr::from(
            (0x2001_0db8u128 << 96) | (u128::from(n) << 64) | 0x99,
        ));
        for (ip, width) in [(a, 32), (b, 128)] {
            for prefix in [width, if width == 32 { 20 } else { 56 }, 0] {
                let index = 1 + n % 2;
                let mut route = Route {
                    metric: n % 7,
                    expires: (prefix == width).then_some(ms(50)),
                    ..Route::direct(IpCidr::new(ip, prefix), index)
                };
                if r.add_route(route).is_err() {
                    continue;
                }
                if n % 5 == 0 {
                    let old = route;
                    route.mtu = Some(1337);
                    route.expires = None;
                    assert_eq!(r.replace_route(route).unwrap(), Some(old));
                }
                routes.push(route);
            }
            if n % 19 == 0 {
                queries.push(Query::new(ip));
            }
        }
    }
    assert!(routes.len() > 2048);
    for (now, down) in [(NOW, false), (ms(49), true), (ms(50), false)] {
        if down {
            r.down(1).unwrap();
        } else {
            r.up(1, now, 222).unwrap();
        }
        r.advance(now);
        for &q in &queries {
            let expected = routes
                .iter()
                .filter(|p| {
                    (!down || p.index == 2)
                        && p.expires.is_none_or(|at| at > now)
                        && p.prefix.contains(q.destination)
                })
                .min_by_key(|p| (Reverse(p.prefix.prefix_len()), p.metric, p.index))
                .unwrap();
            let actual = r.lookup(now, q).unwrap();
            assert_eq!(
                (actual.index, actual.prefix, actual.metric, actual.mtu),
                (
                    expected.index,
                    expected.prefix,
                    expected.metric,
                    expected.mtu.unwrap_or(1500)
                )
            );
        }
    }
    assert_eq!(
        r.routes().count(),
        routes.iter().filter(|r| r.expires.is_none()).count()
    );
    assert_eq!(r.poll_at(ms(50)), None);
    for route in routes {
        r.remove_route(route);
    }
    assert_eq!(r.routes().count(), 0);
}
