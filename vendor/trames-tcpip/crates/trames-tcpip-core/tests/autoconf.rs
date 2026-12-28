#![cfg(feature = "autoconf")]
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use trames_tcpip_core::{
    ethernet::{
        Port,
        autoconf::{Client, DhcpState, Settings},
    },
    iface::Interface,
    time::Instant,
    wire::{
        dhcpv4::{self as dhcp, Message},
        icmp,
        ip::{ICMPV6, IpHeader, IpPacket, UDP},
        link::{Arp, Ethernet},
        ndp::{Flags, Neighbor},
        transport::Udp,
    },
};

const MAC: [u8; 6] = [2, 0, 0, 0, 0, 2];
const SERVER: [u8; 6] = [2, 0, 0, 0, 0, 1];
const ROUTER: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);
const HOST: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 2);
fn ms(n: u64) -> Instant {
    Instant::from_millis(n)
}
fn start(v4: bool, v6: bool) -> (Client, Interface) {
    let port = Port::new(MAC, 1500, 16).unwrap();
    let mut c = Client::new(
        port,
        Settings {
            dhcp_v4: v4,
            interface_id: v6.then_some(2u64.to_be_bytes()),
            seed: 17,
        },
    )
    .unwrap();
    let mut i = Interface::new(Default::default(), ms(0));
    assert!(!c.advance(ms(0), &mut i));
    (c, i)
}
fn frame(kind: u16, destination: [u8; 6], payload: &[u8]) -> Vec<u8> {
    let mut buf = vec![0; 14 + payload.len()];
    Ethernet {
        source: SERVER,
        destination,
        ether_type: kind,
        tags: &[],
        payload,
    }
    .emit(&mut buf)
    .unwrap();
    buf
}
fn ip(frame: &[u8]) -> IpPacket<'_> {
    IpPacket::parse(Ethernet::parse(frame).unwrap().payload).unwrap()
}
fn request(frame: &[u8]) -> Message<'_> {
    Message::parse(Udp::parse(ip(frame).payload).unwrap().payload).unwrap()
}
fn reply(kind: u8, xid: u32, server: Ipv4Addr, secs: u32) -> Vec<u8> {
    let mut payload = vec![0; 240];
    payload[..3].copy_from_slice(&[2, 1, 6]);
    payload[4..8].copy_from_slice(&xid.to_be_bytes());
    payload[16..20].copy_from_slice(&HOST.octets());
    payload[28..34].copy_from_slice(&MAC);
    payload[236..].copy_from_slice(&[99, 130, 83, 99]);
    payload.extend_from_slice(&[53, 1, kind, 54, 4]);
    payload.extend_from_slice(&server.octets());
    payload.extend_from_slice(&[51, 4]);
    payload.extend_from_slice(&secs.to_be_bytes());
    payload.extend_from_slice(&[
        1, 4, 255, 255, 255, 0, 3, 4, 192, 0, 2, 1, 6, 4, 192, 0, 2, 53, 255,
    ]);
    let h = IpHeader::new(server.into(), Ipv4Addr::BROADCAST.into(), UDP);
    let mut p = vec![0; 28 + payload.len()];
    let n = Udp {
        src_port: 67,
        dst_port: 68,
        payload: &payload,
    }
    .emit(h.source, h.destination, &mut p[20..])
    .unwrap();
    h.emit(&mut p, n).unwrap();
    frame(0x800, [255; 6], &p)
}
fn offer(c: &mut Client, i: &mut Interface, secs: u32) -> u32 {
    let discover = c.complete().unwrap();
    let d = request(&discover);
    assert_eq!(d.kind, dhcp::DISCOVER);
    assert!(d.broadcast);
    c.ingest(
        &reply(dhcp::OFFER, d.xid ^ 1, ROUTER, secs),
        Default::default(),
    )
    .unwrap();
    assert_eq!(c.dhcp_state(), Some(DhcpState::Selecting));
    c.ingest(&reply(dhcp::OFFER, d.xid, ROUTER, secs), Default::default())
        .unwrap();
    c.advance(ms(0), i);
    let b = c.complete().unwrap();
    let r = request(&b);
    assert_eq!(r.kind, dhcp::REQUEST);
    assert_eq!(r.number(50), Some(HOST.to_bits()));
    assert_eq!(r.number(54), Some(ROUTER.to_bits()));
    c.ingest(
        &reply(dhcp::ACK, d.xid, Ipv4Addr::new(192, 0, 2, 55), secs),
        Default::default(),
    )
    .unwrap();
    assert_eq!(c.dhcp_state(), Some(DhcpState::Requesting));
    c.ingest(&reply(dhcp::ACK, d.xid, ROUTER, secs), Default::default())
        .unwrap();
    c.advance(ms(0), i);
    assert_eq!(c.dhcp_state(), Some(DhcpState::Probing));
    assert!(c.lease().is_none() && i.ip_addrs().is_empty());
    d.xid
}
fn bound(c: &mut Client, i: &mut Interface, secs: u32) {
    offer(c, i, secs);
    for k in 0..5 {
        if c.front().is_none() {
            c.advance(c.poll_at().unwrap(), i);
        }
        let pkt = c.complete().unwrap();
        let a = Arp::parse(Ethernet::parse(&pkt).unwrap().payload).unwrap();
        assert_eq!(a.target_ip, HOST);
        if k < 3 {
            assert!(a.sender_ip.is_unspecified());
            assert!(i.ip_addrs().is_empty());
        } else {
            assert_eq!(a.sender_ip, HOST);
            assert_eq!(i.ip_addrs()[0].address(), IpAddr::V4(HOST));
        }
    }
    assert_eq!(c.dhcp_state(), Some(DhcpState::Bound));
}
fn arp(from: Ipv4Addr, to: Ipv4Addr, reply: bool) -> Vec<u8> {
    let mut bytes = [0u8; 28];
    Arp {
        reply,
        sender_mac: SERVER,
        sender_ip: from,
        target_mac: MAC,
        target_ip: to,
    }
    .emit(&mut bytes)
    .unwrap();
    frame(0x806, MAC, &bytes)
}
#[test]
fn dhcp_unicast_renewal_rebind_and_expiry_for_an_unresponsive_server() {
    let (mut c, mut i) = start(true, false);
    bound(&mut c, &mut i, 100);
    let lease = c.lease().unwrap();
    assert_eq!(lease.renew_at, ms(50_000));
    assert_eq!(lease.rebind_at, ms(87_500));
    assert_eq!(lease.expires_at, ms(100_000));
    assert_eq!(c.dns_servers(), &[IpAddr::V4(Ipv4Addr::new(192, 0, 2, 53))]);
    assert_eq!(c.port().config().gateway_v4, Some(ROUTER));
    assert_eq!(c.poll_at(), Some(ms(50_000)));
    c.advance(ms(50_000), &mut i);
    assert_eq!(c.dhcp_state(), Some(DhcpState::Renewing));
    assert_eq!(
        Arp::parse(Ethernet::parse(&c.complete().unwrap()).unwrap().payload)
            .unwrap()
            .target_ip,
        ROUTER
    );
    c.ingest(&arp(ROUTER, HOST, true), Default::default())
        .unwrap();
    let first = c.complete().unwrap();
    assert_eq!(ip(&first).header.destination, IpAddr::V4(ROUTER));
    let r = request(&first);
    assert_eq!(r.client, HOST);
    assert!(r.number(50).is_none() && r.number(54).is_none());
    c.advance(ms(87_500), &mut i);
    let packet = c.complete().unwrap();
    assert_eq!(
        ip(&packet).header.destination,
        IpAddr::V4(Ipv4Addr::BROADCAST)
    );
    assert_eq!(request(&packet).xid, r.xid);
    assert_eq!(c.dhcp_state(), Some(DhcpState::Rebinding));
    let peer = Ipv4Addr::new(192, 0, 2, 12);
    c.ingest(&reply(dhcp::ACK, r.xid, peer, 200), Default::default())
        .unwrap();
    c.advance(ms(87_500), &mut i);
    assert_eq!(c.dhcp_state(), Some(DhcpState::Bound));
    let lease = c.lease().unwrap();
    assert_eq!(lease.server, peer);
    let expires = lease.expires_at;
    assert_eq!(expires, ms(287_500));
    assert!(c.advance(expires, &mut i));
    assert!(c.lease().is_none() && i.ip_addrs().is_empty() && c.dns_servers().is_empty());
    assert_eq!(c.port().config().gateway_v4, None);
    assert_eq!(request(&c.complete().unwrap()).kind, dhcp::DISCOVER);
}
#[test]
fn renewal_nak_withdraws_the_address_and_infinite_lease_has_no_timer() {
    let (mut c, mut i) = start(true, false);
    bound(&mut c, &mut i, 60);
    c.advance(ms(30_000), &mut i);
    c.complete().unwrap();
    c.ingest(&arp(ROUTER, HOST, true), Default::default())
        .unwrap();
    let xid = request(&c.complete().unwrap()).xid;
    c.ingest(&reply(dhcp::NAK, xid, ROUTER, 60), Default::default())
        .unwrap();
    assert!(c.advance(ms(30_000), &mut i));
    assert_eq!(c.dhcp_state(), Some(DhcpState::Backoff));
    assert!(i.ip_addrs().is_empty() && c.dns_servers().is_empty());
    let (mut c, mut i) = start(true, false);
    bound(&mut c, &mut i, u32::MAX);
    assert_eq!(c.poll_at(), None);
}
#[test]
fn conflict_during_arp_checks_declines_before_ten_second_backoff() {
    for (src, dst) in [(HOST, ROUTER), (Ipv4Addr::UNSPECIFIED, HOST)] {
        let (mut c, mut i) = start(true, false);
        let xid = offer(&mut c, &mut i, 60);
        c.ingest(&arp(src, dst, false), Default::default()).unwrap();
        c.advance(ms(2), &mut i);
        assert!(i.ip_addrs().is_empty());
        assert_eq!(c.conflicts(), 1);
        let bytes = c.complete().unwrap();
        let decline = request(&bytes);
        assert_eq!(decline.kind, dhcp::DECLINE);
        assert_eq!(decline.xid, xid);
        assert_eq!(c.poll_at(), Some(ms(10_002)));
        c.advance(ms(10_002), &mut i);
        let bytes = c.complete().unwrap();
        assert_ne!(request(&bytes).xid, xid);
    }
}
fn v6_frame(src: Ipv6Addr, dst: Ipv6Addr, payload: &[u8]) -> Vec<u8> {
    let mut h = IpHeader::new(src.into(), dst.into(), ICMPV6);
    h.hop_limit = 255;
    let mut p = vec![0; 40 + payload.len()];
    h.emit(&mut p, payload.len()).unwrap();
    p[40..].copy_from_slice(payload);
    icmp::fill_checksum(h.source, h.destination, &mut p[40..]).unwrap();
    frame(0x86dd, [51, 51, 0, 0, 0, 1], &p)
}
fn ra(
    src: &str,
    prefix: &str,
    flags: u8,
    valid: u32,
    preferred: u32,
    router: u16,
    dns: u32,
) -> Vec<u8> {
    let mut p = [0u8; 72];
    p[0] = 134;
    p[6..8].copy_from_slice(&router.to_be_bytes());
    p[16..20].copy_from_slice(&[3, 4, 64, flags]);
    p[20..24].copy_from_slice(&valid.to_be_bytes());
    p[24..28].copy_from_slice(&preferred.to_be_bytes());
    p[32..48].copy_from_slice(&prefix.parse::<Ipv6Addr>().unwrap().octets());
    p[48..50].copy_from_slice(&[25, 3]);
    p[52..56].copy_from_slice(&dns.to_be_bytes());
    p[56..].copy_from_slice(&"2001:db8::53".parse::<Ipv6Addr>().unwrap().octets());
    v6_frame(src.parse().unwrap(), "ff02::1".parse().unwrap(), &p)
}
fn start_v6() -> (Client, Interface) {
    let (mut c, mut i) = start(false, true);
    c.advance(ms(1000), &mut i);
    let f = c.complete().unwrap();
    let ns = ip(&f);
    assert!(ns.header.source.is_unspecified());
    assert_eq!(ns.header.hop_limit, 255);
    assert_eq!(Neighbor::parse(&ns).unwrap().mac, None);
    assert!(i.ip_addrs().is_empty());
    assert!(c.advance(ms(2000), &mut i));
    assert_eq!(
        i.ip_addrs()[0].address(),
        "fe80::2".parse::<IpAddr>().unwrap()
    );
    let f = c.complete().unwrap();
    let rs = ip(&f);
    assert_eq!(rs.payload[0], 133);
    assert_eq!(rs.header.destination, "ff02::2".parse::<IpAddr>().unwrap());
    assert!(icmp::valid_checksum(
        rs.header.source,
        rs.header.destination,
        rs.payload
    ));
    (c, i)
}
#[test]
fn router_scope_dad_and_independent_router_prefix_and_dns_lifetimes() {
    let (mut c, mut i) = start_v6();
    let announce = |src| ra(src, "2001:db8:1::", 0xc0, 12, 4, 6, 2);
    assert!(
        c.ingest(&announce("2001:db8:1::1"), Default::default())
            .is_err()
    );
    assert!(c.port().config().gateway_v6.is_none());
    c.ingest(&announce("fe80::1"), Default::default()).unwrap();
    assert!(c.advance(ms(2000), &mut i));
    assert_eq!(i.ip_addrs().len(), 1);
    assert_eq!(
        c.dns_servers(),
        &["2001:db8::53".parse::<IpAddr>().unwrap()]
    );
    let probe = c.complete().unwrap();
    assert_eq!(
        Neighbor::parse(&ip(&probe)).unwrap().target,
        "2001:db8:1::2".parse::<Ipv6Addr>().unwrap()
    );
    c.advance(ms(3000), &mut i);
    assert_eq!(i.ip_addrs().len(), 2);
    assert_eq!(
        i.context().source_for("2001:db8:9::1".parse().unwrap()),
        Some("2001:db8:1::2".parse().unwrap())
    );
    assert_eq!(c.poll_at(), Some(ms(4000)));
    assert!(c.advance(ms(4000), &mut i));
    assert!(c.dns_servers().is_empty());
    assert_eq!(c.poll_at(), Some(ms(6000)));
    assert!(c.advance(ms(6000), &mut i));
    assert_eq!(
        c.port().config().gateway_v6,
        Some("fe80::1".parse().unwrap())
    );
    assert!(c.advance(ms(8000), &mut i));
    assert_eq!(c.port().config().gateway_v6, None);
    assert_eq!(i.ip_addrs().len(), 2);
    assert!(c.advance(ms(14_000), &mut i));
    assert_eq!(i.ip_addrs().len(), 1);
    assert!(c.port().config().on_link.is_empty());
}
#[test]
fn autonomous_and_on_link_flags_are_independent_and_deprecation_changes_source_selection() {
    let (mut c, mut i) = start_v6();
    for (prefix, flags) in [
        ("2001:db8:1::", 0x80),
        ("2001:db8:2::", 0x40),
        ("2001:db8:3::", 0xc0),
    ] {
        c.ingest(
            &ra("fe80::1", prefix, flags, 20000, 10000, 300, 400),
            Default::default(),
        )
        .unwrap();
    }
    c.advance(ms(2000), &mut i);
    while c.complete().is_some() {}
    c.advance(ms(3000), &mut i);
    let cfg = c.port().config();
    assert_eq!(cfg.on_link.len(), 2);
    assert_eq!(cfg.addresses.len(), 3);
    assert!(cfg.addresses.iter().any(|a| a.address()
        == "2001:db8:2::2".parse::<IpAddr>().unwrap()
        && a.prefix_len() == 128));
    let dest = "2001:db8:3::99".parse().unwrap();
    assert_eq!(
        i.context().source_for(dest),
        Some("2001:db8:3::2".parse().unwrap())
    );
    c.ingest(
        &ra("fe80::1", "2001:db8:3::", 0xc0, 0, 0, 300, 0),
        Default::default(),
    )
    .unwrap();
    assert!(c.advance(ms(3000), &mut i));
    assert_eq!(c.port().config().on_link.len(), 1);
    assert_eq!(
        i.context().source_for(dest),
        Some("2001:db8:2::2".parse().unwrap())
    );
    assert_eq!(i.ip_addrs().len(), 3);
    // A long address lifetime is clamped to two hours when withdrawn.
    c.advance(ms(7_202_999), &mut i);
    assert_eq!(i.ip_addrs().len(), 3);
    c.advance(ms(7_203_000), &mut i);
    assert_eq!(i.ip_addrs().len(), 2);
}
#[test]
fn duplicate_link_local_never_becomes_usable_or_starts_router_solicitations() {
    let (mut c, mut i) = start(false, true);
    c.advance(ms(1000), &mut i);
    c.complete().unwrap();
    let target = "fe80::2".parse().unwrap();
    let dst = "ff02::1".parse().unwrap();
    let mut p = [0u8; 32];
    let n = Neighbor {
        target,
        mac: Some(SERVER),
        advertisement: Some(Flags::default()),
    }
    .emit(target, dst, &mut p)
    .unwrap();
    c.ingest(&v6_frame(target, dst, &p[..n]), Default::default())
        .unwrap();
    c.advance(ms(5000), &mut i);
    assert_eq!(c.conflicts(), 1);
    assert!(i.ip_addrs().is_empty());
    assert!(c.front().is_none());
    assert_eq!(c.poll_at(), None);
}

#[test]
fn link_change_forgets_dynamic_addresses_and_restarts_with_an_independent_transaction() {
    let (mut client, mut iface) = start(true, false);
    bound(&mut client, &mut iface, 3600);
    assert!(!client.dns_servers().is_empty());
    client.restart(ms(12_000), &mut iface, 77);
    assert!(
        iface.ip_addrs().is_empty() && client.dns_servers().is_empty() && client.lease().is_none()
    );
    let old = request(&client.complete().unwrap()).xid;
    client.restart(ms(12_500), &mut iface, 78);
    let next = request(&client.complete().unwrap()).xid;
    assert_ne!(old, next);
    client
        .ingest(&reply(dhcp::OFFER, old, ROUTER, 3600), Default::default())
        .unwrap();
    assert_eq!(client.dhcp_state(), Some(DhcpState::Selecting));
}
#[test]
fn a_one_frame_driver_rechecks_deadlines_after_becoming_writable() {
    let port = Port::new(MAC, 1500, 1).unwrap();
    let mut c = Client::new(
        port,
        Settings {
            dhcp_v4: true,
            interface_id: Some(2u64.to_be_bytes()),
            seed: 99,
        },
    )
    .unwrap();
    let mut i = Interface::new(Default::default(), ms(0));
    c.advance(ms(1000), &mut i);
    assert_eq!(c.poll_at(), None);
    let f = c.complete().unwrap();
    assert_eq!(request(&f).kind, dhcp::DISCOVER);
    assert!(c.poll_at().unwrap() <= ms(1000));
    c.advance(ms(1000), &mut i);
    let ns = c.complete().unwrap();
    assert!(Neighbor::parse(&ip(&ns)).is_ok());
    assert_eq!(c.poll_at(), Some(ms(2000)));
}

#[path = "autoconf/routers.rs"]
mod routers;

#[path = "autoconf/privacy.rs"]
mod privacy;

#[path = "autoconf/dhcpv6.rs"]
mod dhcpv6;
