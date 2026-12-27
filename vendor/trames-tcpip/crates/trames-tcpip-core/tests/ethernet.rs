#![cfg(feature = "ethernet")]
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use trames_tcpip_core::{
    device::{Device, PacketMeta},
    ethernet::{Config, NeighborState::*, Port},
    iface::{Interface, IpCidr},
    time::Instant,
    wire::{
        Error,
        ip::{ICMPV6, IpHeader, IpPacket, UDP},
        link::{Arp, Ethernet},
        ndp::{Neighbor, solicited_node},
    },
};

fn ms(n: u64) -> Instant {
    Instant::from_millis(n)
}
fn addr(n: u8, v6: bool) -> IpAddr {
    if v6 {
        Ipv6Addr::new(0x2001, 0xdb8, 1, 0, 0, 0, 0, n.into()).into()
    } else {
        Ipv4Addr::new(192, 0, 2, n).into()
    }
}
fn host(n: u8, capacity: usize) -> Port {
    let mut port = Port::new([2, 0, 0, 0, 0, n], 1500, capacity).unwrap();
    let mut iface = Interface::new(Default::default(), ms(0));
    port.configure(
        &mut iface,
        Config {
            addresses: vec![
                IpCidr::new(addr(n, false), 24),
                IpCidr::new(addr(n, true), 64),
            ],
            ..Config::default()
        },
    )
    .unwrap();
    assert_eq!(iface.ip_addrs(), port.config().addresses);
    port
}
fn datagram(from: IpAddr, to: IpAddr, value: u8) -> Vec<u8> {
    let header = IpHeader::new(from, to, UDP);
    let mut p = vec![value; header.size() + 9];
    header.emit(&mut p, 9).unwrap();
    p
}
fn relay(from: &mut Port, to: &mut Port) {
    let packet = from.complete().unwrap();
    assert!(
        to.ingest(
            &packet,
            PacketMeta {
                ingress_index: 3,
                ..Default::default()
            }
        )
        .unwrap()
    );
}
#[test]
fn resolves_padded_frames_then_probes_only_after_use() {
    for v6 in [false, true] {
        let (mut a, mut b) = (host(1, 4), host(2, 4));
        let (src, dst) = (addr(1, v6), addr(2, v6));
        let p = datagram(src, dst, 99);
        a.transmit(p.clone(), Default::default()).unwrap();
        assert_eq!(a.neighbor(dst), Some((Incomplete, None)));
        assert_eq!(a.poll_at(), Some(ms(1000)));
        let request = Ethernet::parse(a.front().unwrap()).unwrap();
        if v6 {
            assert_eq!(request.destination, [51, 51, 255, 0, 0, 2]);
            let ip = IpPacket::parse(request.payload).unwrap();
            assert_eq!(Neighbor::parse(&ip).unwrap().advertisement, None);
        } else {
            assert_eq!(request.destination, [255; 6]);
            let arp = Arp::parse(request.payload).unwrap();
            assert!(!arp.reply);
            assert_eq!(IpAddr::from(arp.target_ip), dst);
        }
        relay(&mut a, &mut b);
        relay(&mut b, &mut a);
        assert_eq!(a.neighbor(dst), Some((Reachable, Some(b.mac()))));
        assert_eq!(a.pending_packets(), 0);
        assert_eq!(a.poll_at(), None);
        assert_eq!(
            Ethernet::parse(a.front().unwrap()).unwrap().destination,
            b.mac()
        );
        relay(&mut a, &mut b);
        let (wire, meta) = b.receive().unwrap();
        assert_eq!(wire, p);
        assert_eq!(meta.ingress_index, 3);
        a.advance(ms(60_000));
        assert_eq!(a.neighbor(dst), Some((Stale, Some(b.mac()))));
        assert_eq!(a.poll_at(), None);
        a.transmit(p, Default::default()).unwrap();
        relay(&mut a, &mut b);
        assert_eq!(a.neighbor(dst).unwrap().0, Delay);
        assert_eq!(a.poll_at(), Some(ms(65_000)));
        a.advance(ms(65_000));
        assert_eq!(a.neighbor(dst).unwrap().0, Probe);
        assert_eq!(
            Ethernet::parse(a.front().unwrap()).unwrap().destination,
            b.mac()
        );
        relay(&mut a, &mut b);
        relay(&mut b, &mut a);
        assert_eq!(a.poll_at(), None);
        assert_eq!(a.neighbor(dst).unwrap().0, Reachable);
    }
}
#[test]
fn unresolved_destination_does_not_block_others_and_has_bounded_lifetime() {
    let mut a = host(1, 3);
    let mut b = host(2, 3);
    let (src, dst, absent) = (addr(1, false), addr(2, false), addr(3, false));
    a.transmit(datagram(src, absent, 1), Default::default())
        .unwrap();
    a.complete().unwrap();
    a.transmit(datagram(src, dst, 2), Default::default())
        .unwrap();
    relay(&mut a, &mut b);
    relay(&mut b, &mut a);
    relay(&mut a, &mut b);
    assert_eq!(b.receive().unwrap().0.last(), Some(&2));
    for i in 0..100 {
        a.transmit(datagram(src, absent, i), Default::default())
            .unwrap();
    }
    assert_eq!(a.pending_packets(), 3);
    assert_eq!(a.stats().pending_drops, 98);
    for at in [1000, 2000] {
        a.advance(ms(at));
        a.complete().unwrap();
    }
    a.advance(ms(3000));
    assert_eq!(a.pending_packets(), 0);
    assert_eq!(a.neighbor(absent), None);
    assert_eq!(a.stats().resolution_failures, 1);
    assert_eq!(a.stats().pending_drops, 101);
    assert_eq!(a.poll_at(), None);
}
#[test]
fn resolution_under_backpressure_and_link_reconfiguration_preserve_ownership() {
    let (mut a, mut b) = (host(1, 1), host(2, 1));
    let (src, dst) = (addr(1, true), addr(2, true));
    let p = datagram(src, dst, 3);
    a.transmit(p.clone(), Default::default()).unwrap();
    b.ingest(a.front().unwrap(), Default::default()).unwrap();
    relay(&mut b, &mut a);
    assert_eq!(a.pending_packets(), 1);
    assert_eq!(a.transmit(p.clone(), Default::default()), Err(p.clone()));
    a.complete().unwrap();
    relay(&mut a, &mut b);
    assert_eq!(b.receive().unwrap().0, p);
    let mut iface = Interface::new(Default::default(), ms(0));
    let gw = Ipv4Addr::new(192, 0, 2, 9);
    let mut config = a.config().clone();
    config.gateway_v4 = Some(gw);
    a.configure(&mut iface, config).unwrap();
    assert_eq!(a.neighbor(dst), None);
    let target = "203.0.113.2".parse().unwrap();
    a.transmit(datagram(addr(1, false), target, 4), Default::default())
        .unwrap();
    let arp = Arp::parse(Ethernet::parse(a.front().unwrap()).unwrap().payload).unwrap();
    assert_eq!(arp.target_ip, gw);
    a.flush();
    assert_eq!(a.pending_packets(), 0);
    assert_eq!(a.front(), None);
    assert_eq!(a.poll_at(), None);
}
#[test]
fn joins_mapped_destinations_without_resolution_and_ignores_foreign_vlans() {
    let mut a = host(1, 2);
    for (dst, expected) in [
        ("192.0.2.255", [255; 6]),
        ("255.255.255.255", [255; 6]),
        ("239.129.2.3", [1, 0, 94, 1, 2, 3]),
        ("ff02::1", [51, 51, 0, 0, 0, 1]),
    ] {
        let dst: IpAddr = dst.parse().unwrap();
        a.transmit(datagram(addr(1, dst.is_ipv6()), dst, 5), Default::default())
            .unwrap();
        assert_eq!(
            Ethernet::parse(&a.complete().unwrap()).unwrap().destination,
            expected
        );
        assert_eq!(a.pending_packets(), 0);
    }
    let p = datagram(addr(2, false), addr(1, false), 1);
    let frame = Ethernet {
        source: [2, 0, 0, 0, 0, 2],
        destination: a.mac(),
        ether_type: 0x800,
        tags: &[0x81, 0x00, 0, 9],
        payload: &p,
    };
    let mut buf = [0; 60];
    frame.emit(&mut buf).unwrap();
    assert_eq!(a.ingest(&buf, Default::default()), Ok(false));
}
#[test]
fn dad_reply_and_ndp_admission_require_a_complete_valid_message() {
    let mut a = host(1, 2);
    let IpAddr::V6(target) = addr(1, true) else {
        unreachable!()
    };
    let src = Ipv6Addr::UNSPECIFIED;
    let dst = solicited_node(target);
    let mut buf = [0; 64];
    let n = Neighbor {
        target,
        mac: None,
        advertisement: None,
    }
    .emit(src, dst, &mut buf[40..])
    .unwrap();
    let mut h = IpHeader::new(src.into(), dst.into(), ICMPV6);
    h.hop_limit = 255;
    h.emit(&mut buf, n).unwrap();
    let mut frame = [0; 78];
    Ethernet {
        source: [2, 0, 0, 0, 0, 2],
        destination: [51, 51, 255, 0, 0, 1],
        ether_type: 0x86dd,
        tags: &[],
        payload: &buf,
    }
    .emit(&mut frame)
    .unwrap();
    frame[21] = 254;
    assert_eq!(a.ingest(&frame, Default::default()), Err(Error::Invalid));
    frame[21] = 255;
    frame[56] ^= 1;
    assert_eq!(a.ingest(&frame, Default::default()), Err(Error::Invalid));
    frame[56] ^= 1;
    assert_eq!(a.ingest(&frame, Default::default()), Ok(true));
    let reply = Ethernet::parse(a.front().unwrap()).unwrap();
    assert_eq!(reply.destination, [51, 51, 0, 0, 0, 1]);
    let ip = IpPacket::parse(reply.payload).unwrap();
    assert!(
        !Neighbor::parse(&ip)
            .unwrap()
            .advertisement
            .unwrap()
            .solicited
    );
    assert!(a.neighbor(src.into()).is_none());
}
