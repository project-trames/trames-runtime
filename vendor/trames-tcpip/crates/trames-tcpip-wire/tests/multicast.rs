use std::net::IpAddr;
use trames_tcpip_wire::{
    checksum,
    ip::{self, IpPacket},
    multicast::{self, Kind, Message, Version},
};

fn ip(addr: &str) -> IpAddr {
    addr.parse().unwrap()
}

fn fix(p: &mut [u8]) {
    let h = IpPacket::parse(p).unwrap().header;
    let offset = if h.source.is_ipv4() {
        ip::fill_v4_checksum(p).unwrap();
        24
    } else {
        48
    };
    let body = &mut p[offset..];
    body[2..4].fill(0);
    let c = if h.source.is_ipv4() {
        checksum::internet(body)
    } else {
        checksum::transport(h.source, h.destination, ip::ICMPV6, body).unwrap()
    };
    body[2..4].copy_from_slice(&c.to_be_bytes());
}

#[test]
fn reports_have_router_alert_checked_envelopes_and_borrowed_source_lists() {
    for (src, group, router, s1, s2) in [
        (
            "192.0.2.2",
            "239.0.0.2",
            "224.0.0.22",
            "192.0.2.9",
            "192.0.2.12",
        ),
        (
            "fe80::2",
            "ff02::fb",
            "ff02::16",
            "2001:db8::9",
            "2001:db8::c",
        ),
    ] {
        let (src, group) = (ip(src), ip(group));
        let sources = [ip(s1), ip(s2)];
        for kind in [
            Kind::IsInclude,
            Kind::IsExclude,
            Kind::ToInclude,
            Kind::ToExclude,
            Kind::Allow,
            Kind::Block,
        ] {
            let out = multicast::report(src, group, kind, &sources).unwrap();
            let p = IpPacket::parse(&out).unwrap();
            assert_eq!(p.header.hop_limit, 1);
            assert_eq!(p.header.source, src);
            assert_eq!(p.header.destination, ip(router));
            if src.is_ipv4() {
                assert_eq!(&p.prefix[20..], &[148, 4, 0, 0]);
                assert_eq!(checksum::internet(p.payload), 0);
            } else {
                assert_eq!(&p.prefix[40..], &[58, 0, 5, 2, 0, 0, 1, 0]);
                assert_eq!(
                    checksum::transport(src, ip(router), 58, p.payload).unwrap(),
                    0
                );
            }
            let Message::Report(mut reports) = multicast::parse(&out).unwrap() else {
                panic!()
            };
            assert_eq!(reports.len(), 1);
            let r = reports.next().unwrap();
            assert_eq!(r.group, group);
            assert_eq!(r.kind, kind as u8);
            assert!(r.sources.eq(sources));
            assert!(r.auxiliary.is_empty());
            assert!(reports.next().is_none());
            for i in 0..out.len() {
                assert!(multicast::parse(&out[..i]).is_err());
            }
            let mut bad = out.clone();
            *bad.last_mut().unwrap() ^= 1;
            assert!(multicast::parse(&bad).is_err());
            for pos in if src.is_ipv4() {
                [8, 20, 23, 31, 35]
            } else {
                [7, 42, 45, 55, 59]
            } {
                let mut bad = out.clone();
                bad[pos] ^= 4;
                fix(&mut bad);
                assert!(multicast::parse(&bad).is_err(), "position {pos}");
            }
        }
    }
}

#[test]
fn unknown_record_and_auxiliary_do_not_hide_the_second_record() {
    let src = ip("192.0.2.1");
    let group = ip("239.1.2.3");
    let mut out = multicast::report(src, group, Kind::Allow, &[src]).unwrap();
    out[32] = 44;
    out[33] = 1;
    out.extend_from_slice(&[1, 2, 3, 4]);
    out.extend_from_slice(&[2, 0, 0, 0, 239, 4, 5, 6]);
    out[31] = 2;
    out[3] = out.len() as u8;
    fix(&mut out);
    let Message::Report(mut r) = multicast::parse(&out).unwrap() else {
        panic!()
    };
    assert_eq!(r.len(), 2);
    let first = r.next().unwrap();
    assert_eq!(first.kind, 44);
    assert_eq!(first.auxiliary, [1, 2, 3, 4]);
    assert_eq!(r.next().unwrap().group, ip("239.4.5.6"));
    out[33] = 2;
    fix(&mut out);
    assert!(multicast::parse(&out).is_err());
}

#[test]
fn legacy_has_the_correct_destination_and_address_family() {
    for (src, g, v) in [
        ("0.0.0.0", "224.0.0.251", Version::IgmpV1),
        ("192.0.2.1", "239.255.255.250", Version::IgmpV2),
        ("::", "ff02::1:ff12:3456", Version::MldV1),
        ("fe80::2", "ff02::c", Version::MldV1),
    ] {
        let (src, g) = (ip(src), ip(g));
        for leave in [false, true] {
            let result = multicast::legacy(src, g, v, leave);
            if leave && v == Version::IgmpV1 {
                assert!(result.is_err());
                continue;
            }
            let out = result.unwrap();
            let expected = if !leave {
                g
            } else if g.is_ipv6() {
                ip("ff02::2")
            } else {
                ip("224.0.0.2")
            };
            assert_eq!(IpPacket::parse(&out).unwrap().header.destination, expected);
            assert!(
                matches!(multicast::parse(&out),Ok(Message::Legacy{version,group,leave:l})
                    if version==v && group==g && l==leave)
            );
        }
    }
    assert!(multicast::legacy(ip("::1"), ip("ff02::c"), Version::MldV1, false).is_err());
    assert!(multicast::report(ip("192.0.2.1"), ip("ff02::2"), Kind::Block, &[]).is_err());
    assert!(multicast::report(ip("fe80::1"), ip("ff02::2"), Kind::Allow, &[ip("::")]).is_err());
}
