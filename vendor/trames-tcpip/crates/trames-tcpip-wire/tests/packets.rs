use std::net::IpAddr;
use trames_tcpip_wire::{Error, buf::*, checksum, icmp, ip::*, link::Ethernet, transport::*};

fn peers() -> [(IpAddr, IpAddr); 2] {
    [("192.0.2.1", "192.0.2.2"), ("2001:db8::1", "2001:db8::2")]
        .map(|(a, b)| (a.parse().unwrap(), b.parse().unwrap()))
}

#[test]
fn in_place_tcp_checksums_match_wrapped_and_contiguous_payloads() {
    let payload: Vec<_> = (0..1459).map(|i| (i % 251) as u8).collect();
    for (src, dst) in peers() {
        for timestamp in [None, Some((u32::MAX, 1234))] {
            let mut tcp = Tcp {
                src_port: 1200,
                dst_port: 2400,
                seq: u32::MAX - 200,
                ack: 0x12003456,
                flags: ACK | PSH,
                window: 8192,
                payload: &payload,
                ..Default::default()
            };
            tcp.options.timestamp = timestamp;
            let head = tcp.header_len();
            let mut expected = vec![0; head + payload.len()];
            tcp.emit(src, dst, &mut expected).unwrap();
            let mut packet = vec![0xa5; expected.len()];
            tcp.payload = &payload[..17];
            tcp.emit_with_tail(src, dst, &mut packet, &payload[17..])
                .unwrap();
            assert_eq!(packet, expected);
            packet[..head].fill(0xff);
            assert_eq!(
                tcp.emit_in_place(src, dst, &mut packet[..head - 1]),
                Err(Error::Short)
            );
            tcp.emit_in_place(src, dst, &mut packet).unwrap();
            assert_eq!(packet, expected);
            assert!(valid_checksum(src, dst, TCP, &packet));
            assert_eq!(Tcp::parse(&packet).unwrap().payload, payload);
        }
    }
}
#[test]
fn odd_boundaries_and_incremental_update() {
    let bytes: Vec<_> = (0..=255).chain([7]).collect();
    let check = checksum::internet(&bytes);
    for i in 0..=bytes.len() {
        let mut sum = checksum::Sum::default();
        sum.add(&bytes[..i]);
        sum.add(&[]);
        sum.add(&bytes[i..]);
        assert_eq!(sum.finish(), check);
    }
    let mut bytewise = checksum::Sum::default();
    for b in &bytes {
        bytewise.add(std::slice::from_ref(b));
    }
    assert_eq!(bytewise.finish(), check);
    assert_eq!(checksum::replace(0xdd2f, 0x5555, 0x3285), 0);
    assert_eq!(
        checksum::internet(&[0, 1, 0xf2, 3, 0xf4, 0xf5, 0xf6, 0xf7]),
        0x220d
    );
}
#[test]
fn buffer_limits_and_recycling() {
    let mut pool = PacketPool::new(4, 1);
    let mut packet = pool.take();
    packet.append(b"data").unwrap();
    assert_eq!(packet.append(b"x"), Err(Error::TooLarge));
    packet.prepend(4).unwrap().copy_from_slice(b"head");
    assert_eq!(packet.prepend(HEADROOM), Err(Error::TooLarge));
    assert_eq!(packet.bytes(), b"headdata");
    packet.consume(4).unwrap();
    assert_eq!(packet.bytes(), b"data");
    assert_eq!(packet.consume(5), Err(Error::Short));
    packet.meta.checksum = ChecksumState::Verified;
    pool.recycle(packet);
    let mut next = pool.take();
    assert!(next.bytes().is_empty());
    assert_eq!(next.meta, PacketMeta::default());
    assert_eq!(next.prepend(4).unwrap(), [0; 4]);
}
#[test]
fn dual_stack_data_and_quotes() {
    for (a, b) in peers() {
        let header = IpHeader {
            traffic_class: 0xb7,
            ..IpHeader::new(a, b, UDP)
        };
        let n = header.size();
        let mut data = vec![0xa5; n + 16];
        header.emit(&mut data, 13).unwrap();
        let u = Udp {
            src_port: 1234,
            dst_port: 443,
            payload: b"hello",
        };
        u.emit(a, b, &mut data[n..]).unwrap();
        let ip = IpPacket::parse(&data).unwrap();
        assert_eq!(ip.header, header);
        assert!(ip.valid_checksum());
        assert_eq!(ip.payload.len(), 13);
        assert_eq!(Udp::parse(ip.payload), Ok(u));
        assert!(valid_checksum(a, b, UDP, ip.payload));
        assert!(IpPacket::parse(&data[..n + 8]).is_err());
        let quoted = IpPacket::quoted(&data[..n + 8]).unwrap();
        assert_eq!(quoted.payload_len, 13);
        assert_eq!(quoted.payload.len(), 8);
        data[n + 8] ^= 1;
        assert!(!valid_checksum(a, b, UDP, &data[n..]));
        data[n + 6..n + 8].fill(0);
        assert_eq!(valid_checksum(a, b, UDP, &data[n..]), a.is_ipv4());
        let msg = icmp::Message {
            kind: if a.is_ipv4() { 3 } else { 1 },
            code: 0,
            parameter: [0; 4],
            data: &data[..n + 8],
        };
        let mut icmp = vec![0; n + 16];
        msg.emit(b, a, &mut icmp).unwrap();
        assert!(icmp::valid_checksum(b, a, &icmp));
        assert_eq!(
            icmp::Message::parse(&icmp).unwrap().quote().unwrap().header,
            header
        );
    }
}
#[test]
fn sack_edges_in_an_ack_are_word_aligned() {
    let mut bytes = [0; 64];
    let (a, b) = peers()[0];
    let ack = Tcp {
        flags: ACK,
        options: Options {
            sack: [(9, 18), (0, 0), (0, 0), (0, 0)],
            ..Default::default()
        },
        ..Default::default()
    };
    let len = ack.emit(a, b, &mut bytes).unwrap();
    assert_eq!(&bytes[20..len], &[1, 1, 5, 10, 0, 0, 0, 9, 0, 0, 0, 18]);
    assert_eq!(Tcp::parse(&bytes[..len]), Ok(ack));
}

#[test]
fn tcp_options_and_sequence_wrap() {
    for (a, b) in peers() {
        let mut bytes = [0x55; 128];
        let mut t = Tcp {
            src_port: 9,
            dst_port: 10,
            flags: SYN,
            seq: u32::MAX,
            window: 65535,
            options: Options {
                mss: Some(1420),
                timestamp: Some((9, 12)),
                scale: Some(7),
                sack_permitted: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let len = t.emit(a, b, &mut bytes).unwrap();
        assert!(valid_checksum(a, b, TCP, &bytes[..len]));
        assert_eq!(Tcp::parse(&bytes[..len]), Ok(t));
        assert_eq!(t.reset().unwrap().ack, 0);
        t.flags = ACK;
        t.ack = 22;
        t.payload = b"odd";
        t.options = Options {
            sack: [(8, 10), (15, 19), (22, 28), (0, 0)],
            timestamp: Some((10, 12)),
            ..Default::default()
        };
        let len = t.emit(a, b, &mut bytes).unwrap();
        assert_eq!(Tcp::parse(&bytes[..len]), Ok(t));
        assert_eq!(t.reset().unwrap().seq, 22);
        bytes[21] = 0;
        assert!(Tcp::parse(&bytes).is_err());
        t.options.sack[3] = (40, 50);
        assert_eq!(t.emit(a, b, &mut bytes), Err(Error::TooLarge));
    }
}
#[test]
fn ipv6_extension_and_fragment() {
    let (a, b) = peers()[1];
    let mut data = [0; 64];
    IpHeader::new(a, b, 0).emit(&mut data, 24).unwrap();
    data[40] = 44;
    data[48] = UDP;
    data[51] = 9;
    data[55] = 77;
    let packet = IpPacket::parse(&data).unwrap();
    assert_eq!(packet.header.protocol, UDP);
    assert_eq!(
        packet.fragment,
        Some(Fragment {
            id: 77,
            more: true,
            offset: 8
        })
    );
    assert_eq!(packet.payload.len(), 8);
    data[41] = 255;
    assert!(IpPacket::parse(&data).is_err());
}
#[test]
fn vlan_and_short_frames() {
    let eth = Ethernet {
        destination: [2; 6],
        source: [4; 6],
        tags: &[0x88, 0xa8, 0, 1, 0x81, 0, 0, 2],
        ether_type: 0x86dd,
        payload: b"packet",
    };
    let mut data = [0; 28];
    eth.emit(&mut data).unwrap();
    assert_eq!(Ethernet::parse(&data), Ok(eth));
    for n in 0..22 {
        assert!(Ethernet::parse(&data[..n]).is_err());
    }
}
#[test]
fn malformed_lengths_do_not_panic() {
    for lead in 0..=255 {
        let mut bytes = [lead; 128];
        for n in 0..=128 {
            bytes[2..4].copy_from_slice(&(n as u16).to_be_bytes());
            bytes[4..6].copy_from_slice(&(n as u16).saturating_sub(40).to_be_bytes());
            let data = &bytes[..n];
            let _ = IpPacket::parse(data);
            let _ = IpPacket::quoted(data);
            let _ = Tcp::parse(data);
            let _ = Udp::parse(data);
            let _ = icmp::Message::parse(data);
            let _ = Ethernet::parse(data);
        }
    }
}

#[test]
fn checksum_carries_across_long_runs_and_odd_slices() {
    let mut bytes = vec![0xff; 4 * 65536 + 23];
    for i in (0..bytes.len()).step_by(251) {
        bytes[i] = (i % 127) as u8;
    }
    for n in [0, 1, 3, 7, 1280, 1500, 65535, 262143, 262144, bytes.len()] {
        let data = &bytes[..n];
        let mut reference = 0u64;
        for pair in data.chunks(2) {
            reference += u64::from(u16::from_be_bytes([
                pair[0],
                pair.get(1).copied().unwrap_or(0),
            ]));
        }
        while reference > 65535 {
            reference = (reference >> 16) + (reference & 65535);
        }
        let expected = !(reference as u16);
        assert_eq!(checksum::internet(data), expected);
        let mut sum = checksum::Sum::default();
        for part in data.chunks(1001) {
            sum.add(part);
        }
        assert_eq!(sum.finish(), expected);
    }
}

#[test]
fn arp_fields_and_option_chain_bounds() {
    use trames_tcpip_wire::{link::Arp, ndp::Options};
    let arp = Arp {
        reply: false,
        sender_mac: [2, 1, 2, 3, 4, 5],
        sender_ip: "192.0.2.1".parse().unwrap(),
        target_mac: [0; 6],
        target_ip: "192.0.2.2".parse().unwrap(),
    };
    let mut buf = [0u8; 46];
    assert_eq!(arp.emit(&mut buf), Ok(28));
    for n in 0..28 {
        assert!(Arp::parse(&buf[..n]).is_err());
        assert!(arp.emit(&mut buf[..n]).is_err());
    }
    assert_eq!(Arp::parse(&buf), Ok(arp));
    buf[5] = 16;
    assert_eq!(Arp::parse(&buf), Err(Error::Unsupported));
    let mut opts = [1, 1, 2, 1, 2, 3, 4, 5, 99, 1, 0, 0, 0, 0, 0, 0];
    assert_eq!(
        Options::parse(&opts).unwrap().source_mac(),
        Some(arp.sender_mac)
    );
    for n in 1..16 {
        assert_eq!(Options::parse(&opts[..n]).is_ok(), n == 8);
    }
    opts[9] = 0;
    assert!(Options::parse(&opts).is_err());
}

#[test]
fn neighbor_discovery_requires_local_scope_and_no_fragment_header() {
    use trames_tcpip_wire::ndp::{Flags, Neighbor};
    let src = "fe80::42".parse().unwrap();
    let dst = "ff02::1".parse().unwrap();
    let mut h = IpHeader::new(src, dst, ICMPV6);
    h.hop_limit = 255;
    let mut p = [0; 80];
    let mut nd = Neighbor {
        target: "2001:db8::42".parse().unwrap(),
        mac: Some([2, 0, 0, 0, 0, 1]),
        advertisement: Some(Flags {
            solicited: true,
            ..Default::default()
        }),
    };
    let n = nd
        .emit(
            "fe80::42".parse().unwrap(),
            "ff02::1".parse().unwrap(),
            &mut p[40..],
        )
        .unwrap();
    h.emit(&mut p, n).unwrap();
    assert!(Neighbor::parse(&IpPacket::parse(&p).unwrap()).is_err());
    nd.advertisement.as_mut().unwrap().solicited = false;
    nd.emit(
        "fe80::42".parse().unwrap(),
        "ff02::1".parse().unwrap(),
        &mut p[40..],
    )
    .unwrap();
    assert_eq!(Neighbor::parse(&IpPacket::parse(&p).unwrap()), Ok(nd));
    p.copy_within(40..72, 48);
    p[40..48].copy_from_slice(&[58, 0, 0, 0, 0, 0, 0, 1]);
    h.protocol = 44;
    h.emit(&mut p, n + 8).unwrap();
    assert!(Neighbor::parse(&IpPacket::parse(&p).unwrap()).is_err());
}

#[test]
fn dhcpv4_round_trip_and_truncated_or_ambiguous_options() {
    use trames_tcpip_wire::dhcpv4::{Message, REQUEST, Request};
    let r = Request {
        kind: REQUEST,
        xid: 17,
        seconds: 7,
        mac: [2, 0, 0, 0, 0, 2],
        client: "0.0.0.0".parse().unwrap(),
        requested: Some("192.0.2.2".parse().unwrap()),
        server: Some("192.0.2.1".parse().unwrap()),
    };
    let mut bytes = [0; Request::LEN];
    assert_eq!(r.emit(&mut bytes), Ok(300));
    let p = Message::parse(&bytes).unwrap();
    assert_eq!(
        (p.kind, p.xid, p.seconds, p.mac),
        (REQUEST, r.xid, 7, r.mac)
    );
    assert_eq!(p.number(54), Some(r.server.unwrap().to_bits()));
    assert_eq!(p.number(50), Some(r.requested.unwrap().to_bits()));
    let end = bytes.iter().rposition(|b| *b == 255).unwrap();
    for n in 0..=end {
        assert!(Message::parse(&bytes[..n]).is_err());
    }
    bytes[end..end + 4].copy_from_slice(&[53, 1, REQUEST, 255]);
    assert!(Message::parse(&bytes).is_err());
    bytes[end..end + 4].copy_from_slice(&[6, 1, 1, 255]);
    assert!(Message::parse(&bytes).is_err());
}
#[test]
fn hop_consumption_preserves_options_and_expired_input_for_quoting() {
    use trames_tcpip_wire::ip::{IpHeader, IpPacket, decrement_hop_limit, fill_v4_checksum};
    for (src, dst) in [("192.0.2.1", "192.0.2.2"), ("fd00::1", "fd00::2")] {
        let mut h = IpHeader::new(src.parse().unwrap(), dst.parse().unwrap(), 17);
        h.hop_limit = 2;
        let mut bytes = vec![0; h.size() + 12];
        h.emit(&mut bytes, 12).unwrap();
        if h.source.is_ipv4() {
            bytes[0] = 0x46;
            bytes[20..24].copy_from_slice(&[0x94, 4, 0, 0]);
            fill_v4_checksum(&mut bytes).unwrap();
        }
        for n in 0..IpPacket::parse(&bytes).unwrap().prefix.len() {
            let mut truncated = bytes[..n].to_vec();
            assert!(decrement_hop_limit(&mut truncated).is_err());
            assert_eq!(truncated, &bytes[..n]);
        }
        assert!(decrement_hop_limit(&mut bytes).unwrap());
        let parsed = IpPacket::parse(&bytes).unwrap();
        assert_eq!(parsed.header.hop_limit, 1);
        assert!(parsed.valid_checksum());
        if h.source.is_ipv4() {
            assert_eq!(&parsed.prefix[20..], &[0x94, 4, 0, 0]);
        }
        let before = bytes.clone();
        assert!(!decrement_hop_limit(&mut bytes).unwrap());
        assert_eq!(bytes, before);
    }
}
#[test]
fn fast_open_requests_and_cookies_fit_the_syn_header() {
    for (a, b) in peers() {
        for n in 0..=17 {
            let raw = [0x87; 17];
            let opt = if n == 0 {
                FastOpen::REQUEST
            } else if n < 4 || n % 2 != 0 || n > 16 {
                assert_eq!(FastOpen::cookie(&raw[..n]), Err(Error::Invalid));
                continue;
            } else {
                FastOpen::cookie(&raw[..n]).unwrap()
            };
            let t = Tcp {
                flags: SYN,
                options: Options {
                    mss: Some(1440),
                    scale: Some(14),
                    timestamp: Some((2, 1)),
                    sack_permitted: true,
                    fast_open: Some(opt),
                    ..Default::default()
                },
                payload: b"hi",
                ..Default::default()
            };
            let mut buf = [0; 64];
            let len = t.emit(a, b, &mut buf).unwrap();
            assert!(len <= 62 && valid_checksum(a, b, TCP, &buf[..len]));
            assert_eq!(Tcp::parse(&buf[..len]), Ok(t));
            buf[13] = ACK;
            assert!(Tcp::parse(&buf[..len]).unwrap().options.fast_open.is_none());
            assert_eq!(
                Tcp { flags: ACK, ..t }.emit(a, b, &mut buf),
                Err(Error::Invalid)
            );
        }
    }
    for raw in [
        &[34, 3, 0, 0][..],
        &[34, 4, 0, 1],
        &[34, 2, 34, 2],
        &[34, 7, 0, 0, 0, 0, 0, 0],
    ] {
        assert_eq!(Options::parse(raw).unwrap().fast_open, None);
    }
}
