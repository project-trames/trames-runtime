#![cfg(feature = "multicast")]
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use trames_tcpip_core::{
    multicast::{Dispatch, Filter, Host},
    time::{Duration, Instant},
    wire::{
        checksum,
        ip::{self, IpHeader, IpPacket},
        multicast::{self as wire, Kind, Message, Version},
    },
};
const NOW: Instant = Instant::ZERO;
fn ms(n: u64) -> Instant {
    Instant::from_millis(n)
}
fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}
fn octets(a: IpAddr) -> Vec<u8> {
    match a {
        IpAddr::V4(a) => a.octets().to_vec(),
        IpAddr::V6(a) => a.octets().to_vec(),
    }
}
fn query(v: Version, group: Option<IpAddr>, sources: &[IpAddr], code: u16, rv: u8) -> Vec<u8> {
    let v6 = v.ipv6();
    let (src, dst, prefix, group) = if v6 {
        (
            ip("fe80::1"),
            group.unwrap_or(wire::ALL_NODES),
            48,
            group.unwrap_or(Ipv6Addr::UNSPECIFIED.into()),
        )
    } else {
        (
            ip("192.0.2.1"),
            group.unwrap_or(wire::ALL_HOSTS),
            if v == Version::IgmpV1 { 20 } else { 24 },
            group.unwrap_or(Ipv4Addr::UNSPECIFIED.into()),
        )
    };
    let mut b = if v6 {
        vec![130, 0, 0, 0, (code >> 8) as u8, code as u8, 0, 0]
    } else {
        vec![17, code as u8, 0, 0]
    };
    b.extend(octets(group));
    if v.modern() {
        b.extend([rv, 0x81, 0, sources.len() as u8]);
        for &a in sources {
            b.extend(octets(a));
        }
    }
    let c = if v6 {
        checksum::transport(src, dst, 58, &b).unwrap()
    } else {
        checksum::internet(&b)
    };
    b[2..4].copy_from_slice(&c.to_be_bytes());
    let mut p = vec![0; prefix];
    p.extend(b);
    let mut h = IpHeader::new(src, dst, if v6 { 0 } else { 2 });
    h.hop_limit = 1;
    let n = p.len() - h.size();
    h.emit(&mut p, n).unwrap();
    if v6 {
        p[40..48].copy_from_slice(&[58, 0, 5, 2, 0, 0, 1, 0]);
    } else if prefix == 24 {
        p[0] = 0x46;
        p[20..24].copy_from_slice(&[148, 4, 0, 0]);
        ip::fill_v4_checksum(&mut p).unwrap();
    }
    p
}
fn take(host: &mut Host, at: Instant, mtu: usize) -> Vec<u8> {
    let mut packet = None;
    assert_eq!(
        host.dispatch(at, mtu, mtu, |p| {
            packet = Some(p);
            true
        }),
        Dispatch::Sent
    );
    packet.unwrap()
}
fn record(packet: &[u8]) -> (u8, IpAddr, Vec<IpAddr>) {
    let Message::Report(mut items) = wire::parse(packet).unwrap() else {
        panic!()
    };
    assert_eq!(items.len(), 1);
    let r = items.next().unwrap();
    (r.kind, r.group, r.sources.collect())
}
fn expect(host: &mut Host, at: Instant, kind: Kind, g: IpAddr, sources: &[IpAddr]) {
    assert_eq!(
        record(&take(host, at, 1500)),
        (kind as u8, g, sources.to_vec())
    );
}
#[path = "multicast/control.rs"]
mod control;
#[path = "multicast/datagrams.rs"]
mod datagrams;
