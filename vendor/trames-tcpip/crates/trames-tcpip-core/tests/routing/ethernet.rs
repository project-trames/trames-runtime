use super::*;
use trames_tcpip_core::{
    ethernet::{Config as EthernetConfig, NeighborState, Port},
    wire::{
        link::{Arp, Ethernet},
        ndp::Neighbor,
    },
};

fn eth(mac: u8, n: u8) -> Link<'static, Port> {
    let mut iface = Interface::new(
        Config {
            random_seed: mac.into(),
            ..Default::default()
        },
        NOW,
    );
    let mut p = Port::new([2, 1, 0, 0, 0, mac], 1500, 16).unwrap();
    p.configure(
        &mut iface,
        EthernetConfig {
            addresses: vec![
                cidr(&format!("192.0.2.{n}/24")),
                cidr(&format!("fe80::{n}/64")),
                cidr(&format!("fd00:{mac}::{n}/64")),
            ],
            ..Default::default()
        },
    )
    .unwrap();
    Link::new(p, iface, SocketSet::new(vec![]))
}

#[test]
fn same_gateway_on_two_ports_resolves_independently_without_rewriting_ip() {
    for (dst, gateway) in [("198.51.100.9", "192.0.2.2"), ("2001:db8::1", "fe80::2")] {
        let mut r = Router::new();
        let dst = ip(dst);
        let gateway = ip(gateway);
        for id in [1, 2] {
            let mut owner = eth(id as u8, 1);
            let mut u = udp(9001);
            u.send_slice(&[id as u8], (dst, 9002)).unwrap();
            owner.sockets.add(u);
            r.attach(id, owner).unwrap();
            r.add_route(Route::default_via(id, gateway, 50)).unwrap();
        }
        assert_eq!(r.poll(NOW).transmitted, 2);
        assert_eq!(r.poll_at(NOW), Some(ms(1000)));
        for id in [2, 1] {
            let mut peer = eth(10 + id as u8, 2).device;
            let out = &mut r.link_mut(id).unwrap().device;
            assert_eq!(out.next_hop(dst), None);
            let probe = out.complete().unwrap();
            let request = Ethernet::parse(&probe).unwrap();
            if gateway.is_ipv4() {
                assert_eq!(Arp::parse(request.payload).unwrap().target_ip, gateway);
            } else {
                assert_eq!(
                    Neighbor::parse(&IpPacket::parse(request.payload).unwrap())
                        .unwrap()
                        .target,
                    gateway
                );
            }
            assert!(peer.ingest(&probe, Default::default()).unwrap());
            assert!(
                out.ingest(&peer.complete().unwrap(), Default::default())
                    .unwrap()
            );
            assert_eq!(
                out.neighbor(gateway),
                Some((NeighborState::Reachable, Some(peer.mac())))
            );
            let frame = out.complete().unwrap();
            let frame = Ethernet::parse(&frame).unwrap();
            assert_eq!(frame.destination, peer.mac());
            let p = IpPacket::parse(frame.payload).unwrap();
            assert_eq!(p.header.destination, dst);
            assert_eq!(
                transport::Udp::parse(p.payload).unwrap().payload,
                &[id as u8]
            );
            if id == 2 {
                assert_eq!(
                    r.link(1).unwrap().device.neighbor(gateway),
                    Some((NeighborState::Incomplete, None))
                );
            }
        }
        assert_eq!(r.poll_at(NOW), None);
        r.down(1).unwrap();
        assert!(r.link(1).unwrap().device.neighbor(gateway).is_none());
        assert!(r.link(2).unwrap().device.neighbor(gateway).is_some());
    }
}

#[test]
fn link_broadcast_cannot_turn_into_transit_and_ndp_reports_router_role() {
    let mut r = Router::new();
    let mut a = eth(1, 1);
    a.forwarding = Forwarding::BOTH;
    r.attach(1, a).unwrap();
    r.attach(2, eth(2, 1)).unwrap();
    r.advance(NOW);
    let mut peer = eth(8, 2).device;
    let data = packet("192.0.2.2", "198.51.100.8", b"group", 8, false);
    let mut bytes = vec![0; data.len() + 14];
    Ethernet {
        destination: [255; 6],
        source: peer.mac(),
        ether_type: 0x800,
        tags: &[],
        payload: &data,
    }
    .emit(&mut bytes)
    .unwrap();
    r.link_mut(1)
        .unwrap()
        .device
        .ingest(&bytes, Default::default())
        .unwrap();
    assert_eq!(r.poll(NOW).transmitted, 0);
    assert_eq!(r.link(1).unwrap().stats().filtered, 1);
    peer.transmit(
        packet("fe80::2", "fe80::1", b"ndp", 1, false),
        Default::default(),
    )
    .unwrap();
    let a = &mut r.link_mut(1).unwrap().device;
    assert!(
        a.ingest(&peer.complete().unwrap(), Default::default())
            .unwrap()
    );
    let answer = a.complete().unwrap();
    let p = IpPacket::parse(Ethernet::parse(&answer).unwrap().payload).unwrap();
    assert!(Neighbor::parse(&p).unwrap().advertisement.unwrap().router);
}

#[test]
fn ethernet_driver_on_link_and_default_routes_follow_configuration() {
    let mut r = Router::new();
    let mut l = eth(1, 1);
    let mut config = l.device.config().clone();
    config.gateway_v4 = Some("192.0.2.2".parse().unwrap());
    config.on_link.push(cidr("198.51.100.0/24"));
    l.device.configure(&mut l.interface, config).unwrap();
    r.attach(1, l).unwrap();
    let direct = ip("198.51.100.10");
    let remote = Query::new(ip("203.0.113.10"));
    assert_eq!(r.lookup(NOW, Query::new(direct)).unwrap().next_hop, direct);
    assert_eq!(r.lookup(NOW, remote).unwrap().next_hop, ip("192.0.2.2"));
    let l = r.link_mut(1).unwrap();
    l.device
        .configure(&mut l.interface, Default::default())
        .unwrap();
    assert_eq!(r.lookup(NOW, remote), Err(Error::Unreachable));
}
