use super::*;
use trames_tcpip_core::{device::Device, ethernet::NeighborState};

const A: &str = "fe80::f";
const B: &str = "fe80::1";
const DEST: &str = "2001:db8:8::9";
const ALT: [u8; 6] = [2, 0, 0, 0, 0, 8];
pub(super) fn addr(ip: &str) -> Ipv6Addr {
    ip.parse().unwrap()
}
fn hop(c: &Client, dst: &str) -> Option<IpAddr> {
    c.port().next_hop(addr(dst).into())
}
pub(super) fn advertisement(router: &str, flags: u8, lifetime: u16, opts: &[u8]) -> Vec<u8> {
    let mut data = vec![0; 16];
    data[0] = 134;
    data[5] = flags;
    data[6..8].copy_from_slice(&lifetime.to_be_bytes());
    data.extend_from_slice(opts);
    v6_frame(addr(router), addr("ff02::1"), &data)
}
pub(super) fn pio(prefix: &str, valid: u32, preferred: u32) -> Vec<u8> {
    let mut opt = vec![3, 4, 64, 0xc0];
    opt.extend_from_slice(&valid.to_be_bytes());
    opt.extend_from_slice(&preferred.to_be_bytes());
    opt.extend_from_slice(&[0; 4]);
    opt.extend_from_slice(&addr(prefix).octets());
    opt
}
fn rio(prefix: &str, bits: u8, flags: u8, secs: u32) -> Vec<u8> {
    let mut opt = vec![24, 3, bits, flags];
    opt.extend_from_slice(&secs.to_be_bytes());
    opt.extend_from_slice(&addr(prefix).octets());
    opt
}
fn data(source: &str, size: usize) -> Vec<u8> {
    let mut bytes = vec![0; size];
    IpHeader::new(addr(source).into(), addr(DEST).into(), UDP)
        .emit(&mut bytes, size - 40)
        .unwrap();
    bytes
}
fn alt() -> Vec<u8> {
    let mut opts = pio("2001:db8:2::", 300, 200);
    opts.extend_from_slice(&[1, 1]);
    opts.extend_from_slice(&ALT);
    let mut bytes = advertisement(B, 0, 120, &opts);
    bytes[6..12].copy_from_slice(&ALT);
    bytes
}
fn routers(c: &mut Client, i: &mut Interface) {
    for b in [
        advertisement(A, 8, 120, &pio("2001:db8:1::", 300, 200)),
        alt(),
    ] {
        c.ingest(&b, Default::default()).unwrap();
    }
    c.advance(ms(2000), i);
    while c.complete().is_some() {}
    c.advance(ms(3000), i);
    assert_eq!(c.port().config().gateway_v6, Some(addr(A)));
    assert_eq!(
        c.port().neighbor(addr(B).into()),
        Some((NeighborState::Stale, Some(ALT)))
    );
}
#[test]
fn specific_routes_choose_the_advertisers_source_and_expire_independently() {
    let (mut c, mut i) = start_v6();
    routers(&mut c, &mut i);
    let src = |i: &mut Interface| i.context().source_for(addr(DEST).into()).unwrap();
    assert_eq!(src(&mut i), addr("2001:db8:1::2"));
    let mut opts = rio("2001:db8:8::", 64, 0x18, 3);
    opts.extend(rio("::", 0, 0x18, 12));
    c.ingest(&advertisement(B, 0x08, 1, &opts), Default::default())
        .unwrap();
    assert!(c.advance(ms(3000), &mut i));
    assert_eq!(hop(&c, DEST), Some(addr(B).into()));
    assert_eq!(hop(&c, "2001:db8:9::2"), Some(addr(A).into()));
    assert_eq!(hop(&c, "2001:db8:1::9"), Some(addr("2001:db8:1::9").into()));
    assert_eq!(src(&mut i), addr("2001:db8:2::2"));
    assert_eq!(
        i.context()
            .source_for(addr("2001:db8:2::5").into())
            .unwrap(),
        addr("2001:db8:2::2")
    );
    c.advance(ms(6000), &mut i);
    assert_eq!(hop(&c, DEST), Some(addr(A).into()));
    assert_eq!(src(&mut i), addr("2001:db8:1::2"));
    c.ingest(&advertisement(A, 0, 0, &[]), Default::default())
        .unwrap();
    c.advance(ms(6000), &mut i);
    assert_eq!(hop(&c, DEST), Some(addr(B).into()));
    assert_eq!(c.port().config().on_link.len(), 2);
    c.advance(ms(15000), &mut i);
    assert_eq!(hop(&c, DEST), None);
    assert_eq!(ip(&c.complete().unwrap()).payload[0], 133);
}

#[test]
fn neighbor_failure_moves_pending_packet_then_demand_probes_restore_priority() {
    let (mut c, mut i) = start_v6();
    routers(&mut c, &mut i);
    let packet = data("2001:db8:1::2", 80);
    c.transmit(packet.clone(), Default::default()).unwrap();
    for tick in [3000, 4000, 5000] {
        c.advance(ms(tick), &mut i);
        let buf = c.complete().unwrap();
        assert_eq!(Neighbor::parse(&ip(&buf)).unwrap().target, addr(A));
        assert_eq!(ip(&buf).header.source, addr("fe80::2"));
    }
    assert_eq!(c.port().pending_packets(), 1);
    assert!(c.advance(ms(6000), &mut i));
    assert_eq!(hop(&c, DEST), Some(addr(B).into()));
    assert_eq!(c.port().pending_packets(), 0);
    assert_eq!(c.port().stats().pending_drops, 0);
    let sent = c.complete().unwrap();
    let e = Ethernet::parse(&sent).unwrap();
    assert_eq!(e.destination, ALT);
    assert_eq!(e.payload, packet);
    assert_eq!(
        i.context().source_for(addr(DEST).into()).unwrap(),
        addr("2001:db8:2::2")
    );
    c.confirm(addr(B).into());
    c.advance(ms(66000), &mut i);
    assert!(c.front().is_none());
    c.transmit(packet.clone(), Default::default()).unwrap();
    c.complete().unwrap();
    assert_eq!(
        Neighbor::parse(&ip(&c.complete().unwrap())).unwrap().target,
        addr(A)
    );
    c.transmit(packet, Default::default()).unwrap();
    c.complete().unwrap();
    assert!(c.front().is_none());
    let mut body = [0; 32];
    let n = Neighbor {
        target: addr(A),
        mac: Some(SERVER),
        advertisement: Some(Flags {
            router: true,
            solicited: true,
            override_mac: true,
        }),
    }
    .emit(addr(A), addr("fe80::2"), &mut body)
    .unwrap();
    let mut na = v6_frame(addr(A), addr("fe80::2"), &body[..n]);
    na[..6].copy_from_slice(&MAC);
    c.ingest(&na, Default::default()).unwrap();
    assert!(c.advance(ms(66000), &mut i));
    assert_eq!(hop(&c, DEST), Some(addr(A).into()));
    body[4] &= !0x80;
    let mut na = v6_frame(addr(A), addr("fe80::2"), &body[..n]);
    na[..6].copy_from_slice(&MAC);
    c.ingest(&na, Default::default()).unwrap();
    assert!(c.advance(ms(66000), &mut i));
    assert_eq!(hop(&c, DEST), Some(addr(B).into()));
}

#[test]
fn mtu_dns_and_retransmission_parameters_have_independent_scope() {
    let (mut c, mut i) = start_v6();
    let mut opts = vec![5, 1, 0, 0, 0, 0, 5, 0, 31, 3, 0, 0, 0, 0, 0, 3];
    opts.extend_from_slice(b"\x03LAB\x03dev\0\x03net\0\0\0");
    opts.extend(pio("2001:db8:1::", 200, 100));
    let mut ra = advertisement(A, 0, 0, &opts);
    let data = &mut ra[54..];
    data[8..12].copy_from_slice(&1000u32.to_be_bytes());
    data[12..16].copy_from_slice(&250u32.to_be_bytes());
    icmp::fill_checksum(addr(A).into(), addr("ff02::1").into(), data).unwrap();
    c.ingest(&ra, Default::default()).unwrap();
    c.advance(ms(2000), &mut i);
    assert_eq!(c.mtu(), 1500);
    assert_eq!(c.ipv6_mtu(), 1280);
    assert_eq!(c.search_domains(), ["lab.dev", "net"]);
    assert_eq!(c.poll_at(), Some(ms(5000))); // DNSSL expires while DAD is queued.
    c.complete().unwrap();
    assert_eq!(c.poll_at(), Some(ms(2250)));
    c.advance(ms(2250), &mut i);
    assert_eq!(i.ip_addrs().len(), 2);
    for invalid in [1279u32, 1501] {
        let mut o = vec![5, 1, 0, 0];
        o.extend(invalid.to_be_bytes());
        o.extend([31, 2, 0, 0, 0, 0, 0, 88, 0xc0, 0, 0, 0, 0, 0, 0, 0]);
        c.ingest(&advertisement(A, 0, 60, &o), Default::default())
            .unwrap();
        c.advance(ms(2250), &mut i);
        assert_eq!(c.ipv6_mtu(), 1280);
        assert_eq!(c.search_domains(), ["lab.dev", "net"]);
    }
    assert!(c.advance(ms(5000), &mut i));
    assert!(c.search_domains().is_empty());
    c.restart(ms(5100), &mut i, 31);
    assert_eq!(c.ipv6_mtu(), 1500);
    assert_eq!(hop(&c, DEST), None);
}
#[test]
fn blocked_interface_does_not_leak_a_datagram_onto_the_next_link() {
    use trames_tcpip_core::{iface::SocketSet, socket::udp, storage::PacketQueue};
    let mut c = Client::new(
        Port::new(MAC, 1500, 1).unwrap(),
        Settings {
            dhcp_v4: false,
            interface_id: Some(2u64.to_be_bytes()),
            seed: 17,
        },
    )
    .unwrap();
    let mut i = Interface::new(Default::default(), ms(0));
    c.advance(ms(1000), &mut i);
    c.complete().unwrap();
    c.advance(ms(2000), &mut i);
    assert_eq!(ip(c.front().unwrap()).payload[0], 133);
    let mut socket = udp::Socket::new(PacketQueue::new(1, 128), PacketQueue::new(1, 128));
    socket
        .bind("[fe80::2]:1000".parse::<std::net::SocketAddr>().unwrap())
        .unwrap();
    socket
        .send_slice(
            b"old link",
            "[ff02::1]:1001".parse::<std::net::SocketAddr>().unwrap(),
        )
        .unwrap();
    let mut sockets = SocketSet::new(vec![]);
    sockets.add(socket);
    assert!(i.poll(ms(2000), &mut c, &mut sockets).blocked);
    c.restart(ms(2001), &mut i, 91);
    assert_eq!(i.poll(ms(2001), &mut c, &mut sockets).transmitted, 0);
    assert!(c.front().is_none());
    c.advance(ms(3001), &mut i);
    assert_eq!(ip(&c.complete().unwrap()).payload[0], 135);
    assert!(c.front().is_none());
}
#[test]
fn router_mtu_applies_to_the_tcp_syn_and_a_later_udp_datagram() {
    use trames_tcpip_core::{
        iface::SocketSet,
        socket::{tcp, udp},
        storage::PacketQueue,
        wire::transport::Tcp,
    };
    let (mut c, mut i) = start_v6();
    let mut options = pio("2001:db8:1::", 180, 100);
    options.extend([1, 1]);
    options.extend(SERVER);
    options.extend([5, 1, 0, 0, 0, 0, 5, 0]);
    c.ingest(&advertisement(A, 8, 120, &options), Default::default())
        .unwrap();
    c.advance(ms(2000), &mut i);
    c.complete().unwrap();
    c.advance(ms(3000), &mut i);
    let mut sockets = SocketSet::new(vec![]);
    let mut tx = tcp::Socket::new(8192, 8192);
    let dst = std::net::SocketAddr::new(addr(DEST).into(), 443);
    tx.connect(i.context(), dst, 31000).unwrap();
    let h = sockets.add(tx);
    i.poll(ms(3000), &mut c, &mut sockets);
    let f = c.complete().unwrap();
    let syn = ip(&f);
    assert_eq!(syn.header.source, addr("2001:db8:1::2"));
    assert_eq!(Tcp::parse(syn.payload).unwrap().options.mss, Some(1220));
    assert_eq!(sockets.get::<tcp::Socket>(h).path_mtu(ms(3000)), 1280);
    assert_eq!(c.mtu(), 1500);
    let mut tx = udp::Socket::new(PacketQueue::new(1, 100), PacketQueue::new(1, 2048));
    tx.bind(31000).unwrap();
    tx.send_slice(&[1; 1400], dst).unwrap();
    sockets.add(tx);
    i.poll(ms(3001), &mut c, &mut sockets);
    for _ in 0..2 {
        let f = c.complete().unwrap();
        assert!(ip(&f).fragment.is_some() && f.len() <= 14 + 1280);
    }
    assert!(c.front().is_none());
}
#[test]
fn duplicate_detection_waits_for_the_driver_even_if_a_router_came_and_went() {
    let (mut c, mut i) = start(false, true);
    c.advance(ms(1000), &mut i);
    let target = addr("fe80::2");
    assert_eq!(
        Neighbor::parse(&ip(c.front().unwrap())).unwrap().target,
        target
    );
    c.ingest(&advertisement(A, 8, 1, &[]), Default::default())
        .unwrap();
    c.advance(ms(1000), &mut i);
    c.advance(ms(8000), &mut i);
    assert!(i.ip_addrs().is_empty());
    assert_eq!(c.poll_at(), None);
    c.complete().unwrap();
    assert_eq!(c.poll_at(), Some(ms(9000)));
    c.advance(ms(8999), &mut i);
    assert!(i.ip_addrs().is_empty());
    assert!(c.front().is_none());
    c.advance(ms(9000), &mut i);
    assert_eq!(i.ip_addrs()[0].address(), target);
    assert_eq!(ip(&c.complete().unwrap()).payload[0], 133);
}

#[test]
fn expired_and_old_link_sources_cannot_escape_through_a_live_router() {
    let (mut c, mut i) = start_v6();
    c.ingest(
        &advertisement(A, 8, 30, &pio("2001:db8:1::", 4, 2)),
        Default::default(),
    )
    .unwrap();
    c.ingest(&alt(), Default::default()).unwrap();
    c.advance(ms(2000), &mut i);
    while c.complete().is_some() {}
    c.advance(ms(3000), &mut i);
    let old = data("2001:db8:1::2", 80);
    c.advance(ms(4000), &mut i);
    c.transmit(old.clone(), Default::default()).unwrap();
    assert_eq!(c.port().pending_packets(), 1);
    while c.complete().is_some() {}
    c.advance(ms(6000), &mut i);
    assert_eq!(c.port().pending_packets(), 0);
    while c.complete().is_some() {}
    let drops = c.port().stats().no_route;
    c.transmit(old.clone(), Default::default()).unwrap();
    assert_eq!(c.port().stats().no_route, drops + 1);
    assert!(c.front().is_none());
    let prior_link = data("2001:db8:2::2", 80);
    c.restart(ms(6010), &mut i, 91);
    c.advance(ms(7010), &mut i);
    c.complete().unwrap();
    c.advance(ms(8010), &mut i);
    c.complete().unwrap();
    let mut opts = pio("2001:db8:3::", 100, 50);
    opts.extend([1, 1]);
    opts.extend(SERVER);
    c.ingest(&advertisement(A, 8, 30, &opts), Default::default())
        .unwrap();
    c.advance(ms(8010), &mut i);
    c.complete().unwrap();
    c.advance(ms(9010), &mut i);
    assert_eq!(hop(&c, DEST), Some(addr(A).into()));
    c.transmit(prior_link, Default::default()).unwrap();
    assert!(c.front().is_none());
    let new = data("2001:db8:3::2", 80);
    c.transmit(new.clone(), Default::default()).unwrap();
    assert_eq!(
        Ethernet::parse(&c.complete().unwrap()).unwrap().payload,
        new
    );
}
#[test]
fn bound_source_uses_its_upstream_and_rechecks_queued_frames_after_pio_changes() {
    let (mut c, mut i) = start_v6();
    routers(&mut c, &mut i);
    let source = "2001:db8:2::2";
    let next = |c: &Client| {
        c.port()
            .next_hop_from(addr(source).into(), addr(DEST).into())
    };
    assert_eq!(hop(&c, DEST), Some(addr(A).into()));
    assert_eq!(next(&c), Some(addr(B).into()));
    let payload = data(source, 128);
    c.transmit(payload.clone(), Default::default()).unwrap();
    assert_eq!(
        Ethernet::parse(c.front().unwrap()).unwrap().destination,
        ALT
    );
    // A shares B's upstream for three seconds. Neither L nor A is set.
    // The more preferred A should take over even for the buffered datagram.
    let mut p = pio("2001:db8:2::", 3, 0);
    p[3] = 0;
    p.extend([1, 1]);
    p.extend(SERVER);
    c.ingest(&advertisement(A, 8, 120, &p), Default::default())
        .unwrap();
    c.advance(ms(3000), &mut i);
    assert_eq!(next(&c), Some(addr(A).into()));
    assert_eq!(
        Ethernet::parse(c.front().unwrap()).unwrap().destination,
        SERVER
    );
    c.advance(ms(6000), &mut i);
    assert_eq!(next(&c), Some(addr(B).into()));
    let frame = c.complete().unwrap();
    let packet = Ethernet::parse(&frame).unwrap();
    assert_eq!(packet.destination, ALT);
    assert_eq!(packet.payload, payload);
    assert_eq!(c.port().pending_packets(), 0);
    assert!(c.front().is_none());
    assert_eq!(c.port().config().on_link.len(), 2);
    assert_eq!(i.ip_addrs().len(), 3);
    let specific = rio("2001:db8:8::", 64, 0, 20);
    c.ingest(&advertisement(A, 8, 120, &specific), Default::default())
        .unwrap();
    c.advance(ms(6100), &mut i);
    assert_eq!(next(&c), Some(addr(A).into()));
}

#[test]
fn prefix_only_advertisements_overlap_without_creating_addresses_or_routes() {
    let (mut c, mut i) = start_v6();
    for prefix in ["2001:db8:8::", "2001:db8:9::"] {
        let mut opts = pio(prefix, 120, 60);
        opts[3] = 0x40;
        c.ingest(&advertisement(B, 0, 120, &opts), Default::default())
            .unwrap();
    }
    let mut opts = vec![];
    for (network, bits, secs) in [
        ("2001:db8:9::", 64, 3),
        ("2001:db8:9::1", 128, 20),
        ("2001:db8:9::2", 128, 5),
    ] {
        let mut opt = pio(network, secs, 0);
        opt[2] = bits;
        opt[3] = 0;
        opts.extend(opt);
    }
    c.ingest(&advertisement(A, 8, 120, &opts), Default::default())
        .unwrap();
    c.advance(ms(2000), &mut i);
    while c.complete().is_some() {}
    let src = |i: &mut Interface| i.context().source_for(addr(DEST).into()).unwrap();
    for t in [3000, 5000] {
        c.advance(ms(t), &mut i);
        assert_eq!(src(&mut i), addr("2001:db8:9::2"));
        assert!(c.port().config().on_link.is_empty());
        assert_eq!(hop(&c, DEST), Some(addr(A).into()));
    }
    c.advance(ms(7000), &mut i);
    assert_eq!(src(&mut i), addr("2001:db8:8::2"));
    assert_eq!(i.ip_addrs().len(), 3);
}
#[cfg(feature = "routing")]
#[test]
fn multi_link_lookup_includes_ra_specific_routes_and_follows_their_lifetime() {
    use trames_tcpip_core::{
        iface::SocketSet,
        routing::{Link, Query, Router},
    };
    let mut r = Router::new();
    for index in 1..=2 {
        let (mut c, mut i) = start_v6();
        routers(&mut c, &mut i);
        if index == 2 {
            let options = rio("2001:db8:8::", 64, 0, 3);
            c.ingest(&advertisement(B, 0, 20, &options), Default::default())
                .unwrap();
        }
        let mut link = Link::new(c, i, SocketSet::new(vec![]));
        link.metric = index;
        r.attach(index, link).unwrap();
    }
    r.advance(ms(3000));
    let q = Query::new(addr(DEST).into());
    let p = r.lookup(ms(3000), q).unwrap();
    assert_eq!((p.index, p.prefix.prefix_len()), (2, 64));
    assert_eq!(p.next_hop, addr(B));
    assert_eq!(p.source, addr("2001:db8:2::2"));
    r.advance(ms(6000));
    let p = r.lookup(ms(6000), q).unwrap();
    assert_eq!((p.index, p.prefix.prefix_len()), (1, 0));
    assert_eq!(p.next_hop, addr(A));
    let route = trames_tcpip_core::routing::Route::via(
        trames_tcpip_core::iface::IpCidr::new(q.destination, 128),
        1,
        addr(B).into(),
    );
    r.add_route(route).unwrap();
    let explicit = r.lookup(ms(6000), q).unwrap();
    assert_eq!(explicit.next_hop, addr(B));
    assert_eq!(explicit.source, addr("2001:db8:2::2"));
    r.remove_route(route).unwrap();
    r.down(1).unwrap();
    assert_eq!(r.lookup(ms(6000), q).unwrap().index, 2);
    r.up(1, ms(6001), 0x1234).unwrap();
    assert_eq!(r.lookup(ms(6001), q).unwrap().index, 2);
}
