use super::*;
use trames_tcpip_core::{
    device::{Packet, UDP_MAX_SEGMENTS, segment_udp},
    socket::udp::SendError,
    wire::{ip, transport},
};

fn data() -> Vec<u8> {
    (0..3_605).map(|i| (i / 1200 + 7) as u8).collect()
}
fn send(a: SocketAddr, b: SocketAddr) -> (Interface, SocketSet<'static>, Link) {
    let mut source = SocketSet::new(vec![]);
    let mut s = udp(a);
    let mut meta = udp::UdpMetadata::from(b);
    meta.meta.mark = 45;
    s.send_segmented_at(&data(), meta, 1200, NOW, 1280).unwrap();
    source.add(s);
    let link = Link {
        gso: 65535,
        credit: 8,
        ..Link::default()
    };
    (iface(a.ip()), source, link)
}
fn aggregate(a: SocketAddr, b: SocketAddr) -> Packet {
    let (mut tx, mut set, mut link) = send(a, b);
    assert_eq!(tx.poll(NOW, &mut link, &mut set).transmitted, 1);
    assert_eq!(
        tx.transport_counters().udp_out,
        if a.is_ipv4() { 4 } else { 0 }
    );
    let packet = link.tx.pop_front().unwrap();
    assert_eq!(packet.1.udp_segment_size, 1200);
    packet
}
#[test]
fn atomic_admission_accounts_for_each_header() {
    for (a, b) in pairs() {
        let mut s = udp(a);
        let mut m = udp::UdpMetadata::from(b);
        let n = 1280 - if b.is_ipv4() { 28 } else { 48 };
        assert_eq!(
            s.send_segmented_at(&data(), b, n + 1, NOW, 1280),
            Err(SendError::TooLarge)
        );
        assert_eq!(
            s.send_segmented_at(&[1; UDP_MAX_SEGMENTS + 1], b, 1, NOW, 1280),
            Err(SendError::InvalidSegment)
        );
        m.meta.omit_udp_checksum = true;
        assert_eq!(
            s.send_segmented_at(&data(), m, n, NOW, 1280),
            Err(SendError::InvalidSegment)
        );
        assert_eq!(s.send_queue(), 0);
        s.resize_send_buffer(1, UDP_MAX_SEGMENTS);
        assert_eq!(
            s.send_segmented_at(&data(), b, n, NOW, 1280),
            Err(SendError::BufferFull)
        );
        assert_eq!(s.send_queue(), 0);
        s.send_segmented_at(&[3; UDP_MAX_SEGMENTS], b, 1, NOW, 1280)
            .unwrap();
        assert_eq!(s.send_queue(), UDP_MAX_SEGMENTS);
        let mut set = SocketSet::new(vec![]);
        set.add(s);
        let mut link = Link {
            credit: 256,
            ..Link::default()
        };
        let mut tx = iface(a.ip());
        while tx.poll(NOW, &mut link, &mut set).budget_exhausted {}
        assert_eq!(link.tx.len(), UDP_MAX_SEGMENTS);
    }
}
#[test]
fn grant_can_be_withdrawn_between_retries() {
    for (a, b) in pairs() {
        let (mut tx, mut set, mut link) = send(a, b);
        let mut s = udp(a);
        s.send_slice(b"after", b).unwrap();
        link.credit = 0;
        assert!(tx.poll(NOW, &mut link, &mut set).blocked);
        set.add(s);
        link.gso = 0;
        for i in 1..=5 {
            link.credit = 1;
            let p = tx.poll(NOW, &mut link, &mut set);
            assert_eq!(p.transmitted, 1);
            assert_eq!(p.blocked, i != 5);
            assert_eq!(link.tx.len(), i);
        }
        let mut expected = data().chunks(1200).map(Vec::from).collect::<Vec<_>>();
        expected.push(b"after".to_vec());
        for ((bytes, m), d) in link.tx.iter().zip(expected) {
            let p = IpPacket::parse(bytes).unwrap();
            assert_eq!(m.udp_segment_size, 0);
            assert!(p.valid_checksum() && p.fragment.is_none() && bytes.len() <= 1280);
            assert!(transport::valid_checksum(
                a.ip(),
                b.ip(),
                ip::UDP,
                p.payload
            ));
            assert_eq!(transport::Udp::parse(p.payload).unwrap().payload, d);
        }
        assert_eq!(tx.poll_at(NOW, &mut set), None);
    }
}
#[test]
fn gro_is_opt_in_and_ordinary_replies_are_untagged() {
    for (a, b) in pairs() {
        let packet = aggregate(a, b);
        for gro in [false, true] {
            let mut link = Link {
                credit: 10,
                ..Link::default()
            };
            link.rx.push_back(packet.clone());
            let mut set = SocketSet::new(vec![]);
            let mut socket = udp(b);
            socket.set_gro(gro);
            let h = set.add(socket);
            let mut rx = Interface::new(
                Config {
                    batch: 1,
                    ..Config::default()
                },
                NOW,
            );
            rx.update_ip_addrs(|ips| ips.push(IpCidr::new(b.ip(), 24)));
            let mut n = 0;
            loop {
                let p = rx.poll(NOW, &mut link, &mut set);
                n += p.received;
                if !p.budget_exhausted {
                    break;
                }
                assert_eq!(rx.poll_at(NOW, &mut set), Some(NOW));
            }
            assert_eq!(n, 1);
            let s = set.get_mut::<udp::Socket>(h);
            let expected = if gro { 65535 } else { 1200 };
            for d in data().chunks(expected) {
                let (peek, m) = s.peek().unwrap();
                assert_eq!(peek, d);
                assert_eq!(m.meta.udp_segment_size, if gro { 1200 } else { 0 });
                assert_eq!(m.meta.mark, 45);
                let (received, from) = s.recv().unwrap();
                assert_eq!(received, d);
                assert_eq!(m.meta, from.meta);
                s.send_slice(b"reply", m).unwrap();
            }
            assert!(!s.can_recv());
            while rx.poll(NOW, &mut link, &mut set).budget_exhausted {}
            assert!(link.tx.iter().all(|(_, m)| m.udp_segment_size == 0));
            assert_eq!(link.tx.len(), if gro { 1 } else { 4 });
        }
    }
}
#[test]
fn filters_and_raw_sockets_always_see_individual_packets() {
    for (a, b) in pairs() {
        for filter in [false, true] {
            let mut link = Link::default();
            let packet = aggregate(a, b);
            let expected = segment_udp(&packet.0, 1200).unwrap();
            link.rx.push_back(packet);
            let mut set = SocketSet::new(vec![]);
            let mut socket = udp(b);
            socket.set_gro(true);
            let r = if filter {
                socket.set_receive_filter(Some(Arc::new(First)));
                None
            } else {
                Some(set.add(raw::Socket::new(b.is_ipv6(), ip::UDP, 8, 5000)))
            };
            let h = set.add(socket);
            iface(b.ip()).poll(NOW, &mut link, &mut set);
            let s = set.get_mut::<udp::Socket>(h);
            if filter {
                assert_eq!(s.recv().unwrap().0, [7]);
                assert!(!s.can_recv());
            } else {
                for d in data().chunks(1200) {
                    assert_eq!(s.recv().unwrap().0, d);
                }
                let raw = set.get_mut::<raw::Socket>(r.unwrap());
                for p in expected {
                    assert_eq!(raw.recv_with_metadata().unwrap().1, p);
                }
            }
        }
    }
}
#[test]
fn malformed_aggregate_is_never_repaired_or_delivered() {
    for (a, b) in pairs() {
        let (mut bytes, meta) = aggregate(a, b);
        let mut link = Link::default();
        for m in [
            PacketMeta {
                tcp_segment_size: 1200,
                ..meta
            },
            PacketMeta {
                udp_segment_size: 1,
                ..meta
            },
            PacketMeta {
                udp_segment_size: 4000,
                ..meta
            },
        ] {
            link.rx.push_back((bytes.clone(), m));
        }
        *bytes.last_mut().unwrap() ^= 8;
        assert!(segment_udp(&bytes, 1200).is_err());
        link.rx.push_back((bytes, meta));
        let mut set = SocketSet::new(vec![]);
        let mut s = udp(b);
        s.set_gro(true);
        let h = set.add(s);
        iface(b.ip()).poll(NOW, &mut link, &mut set);
        assert!(!set.get::<udp::Socket>(h).can_recv());
    }
}

#[test]
fn batch_preserves_unaccepted_input_and_output_without_recopying() {
    use trames_tcpip_core::device::{Batch, coalesce};
    for (a, b) in pairs() {
        let (original, m) = aggregate(a, b);
        let parts = segment_udp(&original, 1200).unwrap();
        let mut input = VecDeque::from_iter(parts.iter().cloned().map(|p| {
            (
                p,
                PacketMeta {
                    mark: m.mark,
                    ..Default::default()
                },
            )
        }));
        let mut q = Batch::new(1280, 3);
        let first = input[0].0.as_ptr();
        assert_eq!(q.receive_batch(&mut input), 3);
        assert_eq!(input.len(), 1);
        assert_eq!(q.receive_capacity(), 0);
        let packet = q.receive().unwrap();
        assert_eq!(first, packet.0.as_ptr());
        q.transmit(packet.0, packet.1).unwrap();
        assert_eq!(q.receive_batch(&mut input), 1);
        for _ in 0..2 {
            let (p, m) = q.receive().unwrap();
            q.transmit(p, m).unwrap();
        }
        let (tail, m) = q.receive().unwrap();
        let tail = q.transmit(tail, m).unwrap_err();
        assert!(q.complete(4).is_err());
        assert_eq!(q.pending().0[0].0, parts[0]);
        q.complete(1).unwrap();
        q.transmit(tail, m).unwrap();
        let mut out = VecDeque::from([(parts[0].clone(), m)]);
        assert_eq!(q.transmit_batch(&mut out), 3);
        assert_eq!(coalesce(&mut out), 3);
        assert_eq!(out[0].0, original);
        assert_eq!(out[0].1.udp_segment_size, 1200);
        assert_eq!(segment_udp(&out[0].0, 1200).unwrap(), parts);
        assert_eq!(q.receive_batch(&mut out), 1);
        assert_eq!(q.gro(), 0);
        let mut sink = SocketSet::new(vec![]);
        let mut s = udp(b);
        s.set_gro(true);
        let key = sink.add(s);
        iface(b.ip()).poll(NOW, &mut q, &mut sink);
        assert_eq!(sink.get_mut::<udp::Socket>(key).recv().unwrap().0, data());
    }
}

#[test]
fn gro_boundaries_preserve_metadata_corruption_and_order() {
    use trames_tcpip_core::device::coalesce;
    for (a, b) in pairs() {
        let (p, _) = aggregate(a, b);
        let parts = segment_udp(&p, 1200).unwrap();
        for fault in 0..4 {
            let mut q =
                VecDeque::from_iter(parts.iter().cloned().map(|p| (p, PacketMeta::default())));
            match fault {
                0 => q[1].1.mark = 8,
                1 => *q[1].0.last_mut().unwrap() ^= 1,
                2 => q[1].1.ingress_index = 1,
                _ => q[1].1.udp_segment_size = 1200,
            }
            let before = q.clone();
            assert_eq!(coalesce(&mut q), 1);
            assert_eq!(q[0], before[0]);
            assert_eq!(q[1], before[1]);
            assert_eq!(segment_udp(&q[2].0, 1200).unwrap(), parts[2..]);
        }
    }
}

#[test]
fn consecutive_client_ports_cover_every_queue_in_both_directions() {
    use trames_tcpip_core::iface::QueueMap;
    for width in [1, 2, 3, 4, 7, 8, 64] {
        let map = QueueMap::new(width.try_into().unwrap(), u64::MAX).with_port_striping();
        for (mut a, b) in pairs() {
            for protocol in [ip::UDP, ip::TCP] {
                let mut count = vec![0; width];
                for port in (65536 - width)..65536 {
                    a.set_port(port as u16);
                    let owner = map.flow(protocol, a, b);
                    assert_eq!(map.flow(protocol, b, a), owner);
                    if protocol == ip::UDP {
                        let (p, _) = aggregate(a, b);
                        assert_eq!(map.packet(&p), Ok(owner));
                    }
                    count[owner] += 1;
                }
                assert_eq!(count, vec![1; width]);
            }
        }
    }
}
#[test]
fn queue_maps_follow_quotes_and_reordered_fragments() {
    use trames_tcpip_core::{
        iface::{FragmentQueue, QueueMap, fragment_ip},
        wire::icmp::Message,
    };
    let map = QueueMap::new(7.try_into().unwrap(), 8732);
    for (a, b) in pairs() {
        let (packet, _) = aggregate(a, b);
        let owner = map.flow(ip::UDP, a, b);
        assert_eq!(map.flow(ip::UDP, b, a), owner);
        assert_eq!(map.packet(&packet), Ok(owner));
        let mut queue = FragmentQueue::new(map, 65536);
        let mut parts = fragment_ip(packet.clone(), 1280, 987).unwrap();
        let slot = map.fragment(&parts[0]).unwrap();
        let mut assembled = None;
        for part in parts.drain(..).rev() {
            assert_eq!(map.fragment(&part), Ok(slot));
            assert!(map.packet(&part).is_err());
            assembled = queue.receive(NOW, (part, PacketMeta::default()));
            assert_eq!(queue.poll_at().is_none(), assembled.is_some());
        }
        let (idx, (whole, _)) = assembled.unwrap();
        assert_eq!(idx, owner);
        assert_eq!(
            IpPacket::parse(&whole).unwrap().payload,
            IpPacket::parse(&packet).unwrap().payload
        );
        let mut router = b;
        router.set_ip(
            if a.is_ipv4() { "10.1.0.5" } else { "fd01::5" }
                .parse()
                .unwrap(),
        );
        let v4 = a.is_ipv4();
        let header = ip::IpHeader::new(router.ip(), a.ip(), if v4 { ip::ICMP } else { ip::ICMPV6 });
        let n = header.size();
        let mut reply = vec![0; 2 * n + 16];
        let len = Message {
            kind: if v4 { 3 } else { 1 },
            code: if v4 { 3 } else { 4 },
            parameter: [0; 4],
            data: &packet[..n + 8],
        }
        .emit(router.ip(), a.ip(), &mut reply[n..])
        .unwrap();
        header.emit(&mut reply, len).unwrap();
        assert_eq!(map.packet(&reply), Ok(owner));
    }
}
#[test]
fn independent_owners_process_distinct_peers_on_the_same_port() {
    use trames_tcpip_core::{device::Batch, iface::QueueMap};
    let map = QueueMap::new(4.try_into().unwrap(), 813);
    for (mut a, b) in pairs() {
        let mut queues: [VecDeque<Packet>; 4] = Default::default();
        for port in 10000..10128 {
            a.set_port(port);
            let (p, m) = aggregate(a, b);
            queues[map.packet(&p).unwrap()].push_back((p, m));
        }
        let mut workers = Vec::new();
        for (idx, mut q) in queues.into_iter().enumerate() {
            assert!(!q.is_empty());
            workers.push(std::thread::spawn(move || {
                let mut rx = iface(b.ip());
                let mut s = udp(b);
                s.set_gro(true);
                s.resize_receive_buffer(q.len(), q.len() * data().len());
                let mut set = SocketSet::new(vec![]);
                let key = set.add(s);
                let mut batch = Batch::new(1280, 8);
                while batch.receive_batch(&mut q) != 0 {
                    rx.poll(NOW, &mut batch, &mut set);
                }
                let s = set.get_mut::<udp::Socket>(key);
                let mut ports = Vec::new();
                while let Ok((d, m)) = s.recv() {
                    assert_eq!(d, data());
                    assert_eq!(idx, map.flow(ip::UDP, b, m.endpoint));
                    ports.push(m.endpoint.port());
                }
                assert_eq!(rx.poll_at(NOW, &mut set), None);
                ports
            }));
        }
        let mut ports = workers
            .into_iter()
            .flat_map(|w| w.join().unwrap())
            .collect::<Vec<_>>();
        ports.sort_unstable();
        assert!(ports.into_iter().eq(10000..10128));
    }
}

#[test]
fn receiving_interface_checks_opt_in_and_rechecks_on_delivery() {
    for (a, b) in pairs() {
        let (packet, _) = aggregate(a, b);
        let parts = segment_udp(&packet, 1200).unwrap();
        let mut rx = iface(b.ip());
        let mut set = SocketSet::new(vec![]);
        let key = set.add(udp(b));
        let mut link = Link::default();
        for p in &parts {
            link.rx.push_back((p.clone(), PacketMeta::default()));
        }
        assert_eq!(rx.coalesce(NOW, &mut set, &mut link.rx), 0);
        set.get_mut::<udp::Socket>(key).set_gro(true);
        assert_eq!(rx.coalesce(NOW, &mut set, &mut link.rx), 3);
        set.get_mut::<udp::Socket>(key).set_gro(false);
        rx.poll(NOW, &mut link, &mut set);
        for d in data().chunks(1200) {
            assert_eq!(set.recv_udp(key).unwrap().0, d);
        }
        assert_eq!(rx.poll_at(NOW, &mut set), None);
    }
}
#[test]
fn bounded_udp_burst_recreates_each_datagram_and_short_tail() {
    use trames_tcpip_core::device::{UdpBurst, UdpSegments};
    for (a, b) in pairs() {
        let (mut bytes, _) = aggregate(a, b);
        if a.is_ipv4() {
            bytes[4..6].copy_from_slice(&u16::MAX.to_be_bytes());
            ip::fill_v4_checksum(&mut bytes).unwrap();
        }
        let parts = segment_udp(&bytes, 1200).unwrap();
        let [one, two, three, short] = parts.as_slice() else {
            panic!()
        };
        assert!(UdpBurst::from_pair(one, two, one.len() + 1199).is_none());
        let mut bounded = UdpBurst::from_pair(one, two, one.len() + 1200).unwrap();
        assert!(!bounded.try_push(three));
        assert_eq!(bounded.segments(), 2);
        let (partial, size) = bounded.finish();
        assert_eq!(segment_udp(&partial, size).unwrap(), parts[..2]);
        let mut run = UdpBurst::from_pair(one, two, bytes.len()).unwrap();
        assert!(run.try_push(three));
        assert!(run.try_push(short));
        assert!(!run.try_push(one));
        assert_eq!(run.segments(), 4);
        let (whole, size) = run.finish();
        assert_eq!(whole, bytes);
        let view = UdpSegments::parse(&whole, size).unwrap();
        assert_eq!((view.source(), view.destination()), (a, b));
        assert_eq!(view.packet_size(), one.len());
        assert_eq!(view.ip_bytes(), parts.iter().map(Vec::len).sum::<usize>());
        assert!(view.packets().rev().eq(parts.iter().rev().cloned()));
        assert_eq!(
            view.payloads().collect::<Vec<_>>(),
            data().chunks(1200).collect::<Vec<_>>()
        );
        assert_eq!(view.packets().skip(2).collect::<Vec<_>>(), parts[2..]);
        let mut broken = two.clone();
        *broken.last_mut().unwrap() ^= 1;
        assert!(UdpBurst::from_pair(one, &broken, usize::MAX).is_none());
        if a.is_ipv4() {
            assert!(UdpBurst::from_pair(one, three, usize::MAX).is_none());
        } else {
            let mut other = two.clone();
            other[3] ^= 1;
            assert!(UdpBurst::from_pair(one, &other, usize::MAX).is_none());
        }
    }
}
#[test]
fn udp_burst_limits_segments_even_for_tiny_payloads() {
    use trames_tcpip_core::device::UdpBurst;
    for (a, b) in pairs() {
        let packet = |id| {
            let mut h = ip::IpHeader::new(a.ip(), b.ip(), ip::UDP);
            h.id = id;
            let mut bytes = vec![0; h.size() + 9];
            h.emit(&mut bytes, 9).unwrap();
            transport::Udp {
                src_port: a.port(),
                dst_port: b.port(),
                payload: &[1],
            }
            .emit(a.ip(), b.ip(), &mut bytes[h.size()..])
            .unwrap();
            bytes
        };
        let mut run = UdpBurst::from_pair(&packet(0), &packet(1), usize::MAX).unwrap();
        for index in 2..UDP_MAX_SEGMENTS {
            assert!(run.try_push(&packet(index as u16)));
        }
        assert!(!run.try_push(&packet(UDP_MAX_SEGMENTS as u16)));
        let (whole, size) = run.finish();
        assert_eq!(size, 1);
        assert_eq!(segment_udp(&whole, size).unwrap().len(), UDP_MAX_SEGMENTS);
    }
}
