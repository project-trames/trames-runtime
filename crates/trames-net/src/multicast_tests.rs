// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux listener semantics through the virtual Ethernet and socket APIs.
use super::*;
use core::net::{IpAddr, SocketAddr};
use trames_tcpip_core::wire::{
    checksum,
    ip::{self, IpHeader, IpPacket},
    multicast::{self as wire, Kind, Message},
};
fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}
fn storage(a: IpAddr) -> [u8; 128] {
    let mut s = [0; 128];
    match a {
        IpAddr::V4(v) => {
            s[0] = 2;
            s[4..8].copy_from_slice(&v.octets());
        }
        IpAddr::V6(v) => {
            s[0] = 10;
            s[8..24].copy_from_slice(&v.octets());
        }
    }
    s
}
fn request(index: u32, g: IpAddr) -> Vec<u8> {
    let mut v = index.to_le_bytes().to_vec();
    v.extend([0; 4]);
    v.extend(storage(g));
    v
}
fn source(index: u32, g: IpAddr, s: IpAddr) -> Vec<u8> {
    let mut v = request(index, g);
    v.extend(storage(s));
    v
}
fn filter(index: u32, g: IpAddr, mode: u32, addresses: &[IpAddr]) -> Vec<u8> {
    let mut v = request(index, g);
    v.extend(mode.to_le_bytes());
    v.extend((addresses.len() as u32).to_le_bytes());
    for &a in addresses {
        v.extend(storage(a));
    }
    v
}
fn cases() -> [(u32, u32, IpAddr, IpAddr, IpAddr); 2] {
    [
        (2, 0, ip("239.10.20.30"), ip("10.0.0.2"), ip("10.0.0.4")),
        (10, 41, ip("ff05::1234"), ip("fd00::2"), ip("fd00::4")),
    ]
}
#[test]
fn per_source_filtering_drives_only_matching_udp_readiness() {
    struct Reader;
    impl trames_shared::IoWake for Reader {
        fn wake_io(&self, _: &Arc<trames_shared::IoSignal>) {}
    }
    let owner: Arc<dyn trames_shared::IoWake> = Arc::new(Reader);
    for (family, level, g, a, b) in cases() {
        let f = Fabric::new().unwrap();
        let first = Network::virtual_network(&f, 2, NetworkMode::Outbound).unwrap();
        let second = Network::virtual_network(&f, 4, NetworkMode::Outbound).unwrap();
        let peer = Network::virtual_network(&f, 3, NetworkMode::Outbound).unwrap();
        let target = SocketAddr::new(g, 5353);
        let tx = |n: &Network, src: IpAddr| {
            let s = n.socket(family, 2, 0).unwrap();
            s.bind(SocketAddr::new(src, 0)).unwrap();
            if family == 10 {
                s.set_option(41, 17, 2).unwrap();
            }
            s
        };
        let txa = tx(&first, a);
        let txb = tx(&second, b);
        let rx = |idx| {
            let s = peer.socket(family, 2, 0).unwrap();
            s.set_option(1, 2, 1).unwrap();
            s.bind(SocketAddr::new(
                ip(if family == 10 { "::" } else { "0.0.0.0" }),
                5353,
            ))
            .unwrap();
            let signal = trames_shared::IoSignal::new(idx, Arc::downgrade(&owner));
            let watch = s.subscribe_udp_readable(&signal).unwrap();
            (s, signal, watch)
        };
        let (include, i, _i) = rx(1);
        let (exclude, x, _x) = rx(2);
        let (inherited, all, _all) = rx(3);
        include
            .set_option_bytes(level, 46, &source(2, g, a))
            .unwrap();
        exclude.set_option_bytes(level, 42, &request(2, g)).unwrap();
        exclude
            .set_option_bytes(level, 43, &source(2, g, a))
            .unwrap();
        txa.send(b"first", 0, Some(target)).unwrap();
        assert!(i.ready() && all.ready() && !x.ready());
        assert_eq!(include.recv(16, 0).unwrap().data, b"first");
        assert_eq!(inherited.recv(16, 0).unwrap().data, b"first");
        assert_eq!(exclude.poll(1), Ok(0));
        txb.send(b"second", 0, Some(target)).unwrap();
        assert!(x.ready());
        assert_eq!(exclude.recv(16, 0).unwrap().data, b"second");
        assert_eq!(inherited.recv(16, 0).unwrap().data, b"second");
        assert_eq!(include.poll(1), Ok(0));
        drop(exclude);
        txb.send(b"withdrawn", 0, Some(target)).unwrap();
        assert_eq!(inherited.poll(1), Ok(0));
        txa.send(b"still active", 0, Some(target)).unwrap();
        assert_eq!(inherited.recv(16, 0).unwrap().data, b"still active");
        include
            .set_option_bytes(level, 47, &source(2, g, a))
            .unwrap();
        txa.send(b"no listener", 0, Some(target)).unwrap();
        assert_eq!(inherited.poll(1), Ok(0));
    }
}

#[test]
fn whole_filter_update_is_atomic_and_returns_linux_source_count() {
    for (family, level, g, a, b) in cases() {
        let f = Fabric::new().unwrap();
        let net = Network::virtual_network(&f, 2, NetworkMode::Outbound).unwrap();
        let s = net.socket(family, 2, 0).unwrap();
        let mut list = filter(2, g, 1, &[b, a]);
        assert_eq!(s.set_option_bytes(level, 48, &list), Err(NetError(22)));
        s.set_option_bytes(level, 42, &request(2, g)).unwrap();
        s.set_option_bytes(level, 48, &list).unwrap();
        assert_eq!(
            s.set_option_bytes(level, 48, &list[..list.len() - 1]),
            Err(NetError(22))
        );
        assert_eq!(
            s.set_option_bytes(level, 48, &filter(2, g, 2, &[a])),
            Err(NetError(22))
        );
        assert_eq!(
            s.set_option_bytes(level, 48, &filter(2, g, 0, &[g])),
            Err(NetError(22))
        );
        let large = vec![a; if family == 2 { 11 } else { 65 }];
        assert_eq!(
            s.set_option_bytes(level, 48, &filter(2, g, 1, &large)),
            Err(NetError(105))
        );
        assert_eq!(s.multicast_filter(level, 48, &list[..144]).unwrap(), list);
        for cap in [0, 1] {
            let mut q = list[..144].to_vec();
            q[140..144].copy_from_slice(&(cap as u32).to_le_bytes());
            let got = s.multicast_filter(level, 48, &q).unwrap();
            assert_eq!(got, list[..144 + 128 * cap]);
        }
        list[140..144].fill(0);
        s.set_option_bytes(level, 48, &list[..144]).unwrap();
        assert_eq!(
            s.multicast_filter(level, 48, &list[..144]),
            Err(NetError(99))
        );
    }
}
fn general_query(v6: bool) -> Vec<u8> {
    let (src, dst, proto, n, mut b) = if v6 {
        let mut b = vec![0; 28];
        b[0] = 130;
        b[24] = 2;
        b[25] = 125;
        (ip("fe80::aa"), wire::ALL_NODES, 0, 48, b)
    } else {
        (
            ip("10.0.0.3"),
            wire::ALL_HOSTS,
            2,
            24,
            vec![17, 0, 0, 0, 0, 0, 0, 0, 2, 125, 0, 0],
        )
    };
    let sum = if v6 {
        checksum::transport(src, dst, 58, &b).unwrap()
    } else {
        checksum::internet(&b)
    };
    b[2..4].copy_from_slice(&sum.to_be_bytes());
    let mut p = vec![0; n];
    p.extend(b);
    let mut h = IpHeader::new(src, dst, proto);
    h.hop_limit = 1;
    let payload = p.len() - h.size();
    h.emit(&mut p, payload).unwrap();
    if v6 {
        p[40..48].copy_from_slice(&[58, 0, 5, 2, 0, 0, 1, 0]);
    } else {
        p[0] = 0x46;
        p[20..24].copy_from_slice(&[148, 4, 0, 0]);
        ip::fill_v4_checksum(&mut p).unwrap();
    }
    assert!(matches!(wire::parse(&p), Ok(Message::Query(_))));
    p
}
fn records(capture: &Socket, group: IpAddr) -> Vec<(u8, Vec<IpAddr>)> {
    let mut result = Vec::new();
    while let Ok(msg) = capture.recv(2048, 0) {
        if let Ok(Message::Report(items)) = wire::parse(&msg.data) {
            let h = IpPacket::parse(&msg.data).unwrap().header;
            assert_eq!(h.hop_limit, 1);
            for r in items {
                if r.group == group {
                    result.push((r.kind, r.sources.collect()));
                }
            }
        }
    }
    result
}

#[test]
fn link_observes_membership_queries_and_final_close_on_both_families() {
    for (family, level, g, a, _) in cases() {
        let f = Fabric::new().unwrap();
        let member = Network::virtual_network(&f, 2, NetworkMode::Outbound).unwrap();
        let observer = Network::virtual_network(&f, 3, NetworkMode::Outbound).unwrap();
        let v6 = family == 10;
        let proto: u16 = if v6 { 0x86dd } else { 0x800 };
        let capture = observer.socket(17, 2, u32::from(proto.to_be())).unwrap();
        let join = || {
            let s = member.socket(family, 2, 0).unwrap();
            s.set_option_bytes(level, 46, &source(2, g, a)).unwrap();
            s
        };
        let first = join();
        let second = join();
        assert_eq!(
            records(&capture, g).first(),
            Some(&(Kind::Allow as u8, vec![a]))
        );
        let mac = if v6 {
            [0x33, 0x33, 0, 0, 0, 1]
        } else {
            [1, 0, 94, 0, 0, 1]
        };
        let target = crate::packet_socket::address(2, proto, 0, mac);
        let q = general_query(v6);
        capture.send_bytes(&q, 0, Some(&target)).unwrap();
        f.tick();
        assert!(records(&capture, g).contains(&(Kind::IsInclude as u8, vec![a])));
        drop(first);
        assert!(!records(&capture, g)
            .iter()
            .any(|(k, _)| *k == Kind::Block as u8));
        drop(second);
        assert!(records(&capture, g).contains(&(Kind::Block as u8, vec![a])));
    }
}

#[test]
fn linux_legacy_source_options_mix_with_generic_membership() {
    let f = Fabric::new().unwrap();
    let n = Network::virtual_network(&f, 2, NetworkMode::Outbound).unwrap();
    let s = n.socket(2, 2, 0).unwrap();
    let g = ip("232.2.3.4");
    let a = ip("10.0.0.1");
    let group = [232, 2, 3, 4, 10, 0, 0, 2];
    let m = [group.as_slice(), &[10, 0, 0, 1]].concat();
    assert_eq!(s.set_option_bytes(0, 38, &m), Err(NetError(22)));
    s.set_option_bytes(0, 35, &group).unwrap();
    s.set_option_bytes(0, 38, &m).unwrap();
    assert_eq!(
        s.set_option_bytes(0, 43, &source(2, g, a)),
        Err(NetError(99))
    );
    assert_eq!(s.set_option_bytes(0, 39, &m), Err(NetError(22)));
    s.set_option_bytes(0, 44, &source(2, g, a)).unwrap();
    s.set_option_bytes(0, 39, &m).unwrap();
    let f = filter(2, g, 1, &[a]);
    assert_eq!(s.multicast_filter(0, 48, &f[..144]).unwrap(), f);
    s.set_option_bytes(0, 40, &m).unwrap();
    assert_eq!(s.set_option_bytes(0, 36, &group), Err(NetError(99)));
}
#[test]
fn static_link_advertises_solicited_node_only_after_valid_mld_query() {
    let f = Fabric::new().unwrap();
    let _member = Network::virtual_network(&f, 2, NetworkMode::Outbound).unwrap();
    let observer = Network::virtual_network(&f, 3, NetworkMode::Outbound).unwrap();
    let capture = observer
        .socket(17, 2, u32::from(0x86ddu16.to_be()))
        .unwrap();
    let group = ip("ff02::1:ff00:2");
    let target = crate::packet_socket::address(2, 0x86dd, 0, [0x33, 0x33, 0, 0, 0, 1]);
    let good = general_query(true);
    let mut bad = good.clone();
    bad[50] ^= 1;
    f.tick();
    assert!(records(&capture, group).is_empty());
    capture.send_bytes(&bad, 0, Some(&target)).unwrap();
    f.tick();
    assert!(records(&capture, group).is_empty());
    capture.send_bytes(&good, 0, Some(&target)).unwrap();
    f.tick();
    assert!(records(&capture, group).contains(&(Kind::IsExclude as u8, vec![])));
}

#[test]
fn listeners_rejoin_after_link_recovery_and_address_replacement() {
    for (family, level, group, _, _) in cases() {
        let f = Fabric::new().unwrap();
        let member = Network::virtual_network(&f, 2, NetworkMode::Outbound).unwrap();
        let observer = Network::virtual_network(&f, 3, NetworkMode::Outbound).unwrap();
        let proto: u16 = if family == 10 { 0x86dd } else { 0x800 };
        let capture = observer.socket(17, 2, u32::from(proto.to_be())).unwrap();
        let socket = member.socket(family, 2, 0).unwrap();
        socket
            .set_option_bytes(level, 42, &request(2, group))
            .unwrap();
        let join = (Kind::ToExclude as u8, vec![]);
        assert!(records(&capture, group).contains(&join));
        member.set_device_up(2, false).unwrap();
        f.tick();
        assert!(records(&capture, group).is_empty());
        member.set_device_up(2, true).unwrap();
        f.tick();
        assert!(records(&capture, group).contains(&join));
        if family == 2 {
            member
                .set_device_ipv4(2, Some([10, 0, 0, 8].into()), Some(24))
                .unwrap();
            f.tick();
            let mut seen = false;
            while let Ok(m) = capture.recv(2048, 0) {
                if let Ok(Message::Report(mut items)) = wire::parse(&m.data) {
                    if items.any(|r| r.group == group && r.kind == join.0) {
                        let h = IpPacket::parse(&m.data).unwrap().header;
                        assert_eq!(h.source, ip("10.0.0.8"));
                        seen = true;
                    }
                }
            }
            assert!(seen);
        }
    }
}
#[test]
fn tun_carries_ip_reports_queries_and_source_filtered_udp_both_ways() {
    for (family, level, group, a, b) in cases() {
        let root = Network::new(NetworkMode::Full);
        let net = root.isolated().unwrap();
        let tun = net.open_tun();
        tun.attach(b"tun0", 0x1001, true).unwrap();
        let index = net
            .devices()
            .into_iter()
            .find(|d| d.name == b"tun0")
            .unwrap()
            .index;
        let v6 = family == 10;
        let local = if v6 { "fd00::9" } else { "10.0.0.9" };
        crate::routing_tests::assign(&net, index, local, if v6 { 64 } else { 24 });
        let rx = net.socket(family, 2, 0).unwrap();
        rx.bind(SocketAddr::new(ip(if v6 { "::" } else { "0.0.0.0" }), 5353))
            .unwrap();
        let dst = SocketAddr::new(group, 5353);
        let filter = source(index, group, a);
        let reports = |kind: Kind| {
            let mut seen = false;
            tun.poll(1);
            while let Ok(p) = tun.read(2048) {
                assert_eq!(IpPacket::parse(&p).unwrap().header.hop_limit, 1);
                let Message::Report(items) = wire::parse(&p).unwrap() else {
                    panic!("expected listener report")
                };
                for r in items {
                    if r.group == group && r.kind == kind as u8 {
                        assert_eq!(r.sources.collect::<Vec<_>>(), vec![a]);
                        seen = true;
                    }
                }
            }
            assert!(seen, "missing {kind:?} for {group}");
        };
        rx.set_option_bytes(level, 46, &filter).unwrap();
        reports(Kind::Allow);
        tun.write(&general_query(v6)).unwrap();
        reports(Kind::IsInclude);
        let inject = |from| {
            let p = crate::conntrack::message(SocketAddr::new(from, 9999), dst, 17, 0, b"accepted");
            assert_eq!(tun.write(&p), Ok(p.len()));
        };
        inject(b);
        assert_eq!(rx.poll(1), Ok(0));
        inject(a);
        assert_eq!(rx.recv(16, 0).unwrap().data, b"accepted");
        let tx = net.socket(family, 2, 0).unwrap();
        tx.set_bound_device(b"tun0", true).unwrap();
        tx.send(b"outbound", 0, Some(dst)).unwrap();
        // The wall clock can also make a retransmission due on this tick.
        let p = loop {
            let p = tun.read(2048).unwrap();
            if !matches!(wire::parse(&p), Ok(Message::Report(_))) {
                break p;
            }
        };
        let packet = IpPacket::parse(&p).unwrap();
        assert_eq!(packet.header.source, ip(local));
        assert_eq!(packet.header.destination, group);
        assert_eq!(packet.header.hop_limit, 1);
        assert_eq!(
            trames_tcpip_core::wire::transport::Udp::parse(packet.payload)
                .unwrap()
                .payload,
            b"outbound"
        );
        rx.set_option_bytes(level, 47, &filter).unwrap();
        reports(Kind::Block);
        inject(a);
        assert_eq!(rx.poll(1), Ok(0));
    }
}
