use std::net::IpAddr;
use trames_tcpip_wire::{Error, buf::*, checksum, icmp, ip::*, link::Ethernet, transport::*};

fn peers() -> [(IpAddr, IpAddr); 2] {
    [("192.0.2.1", "192.0.2.2"), ("2001:db8::1", "2001:db8::2")]
        .map(|(a, b)| (a.parse().unwrap(), b.parse().unwrap()))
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
