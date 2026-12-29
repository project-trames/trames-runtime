use std::{
    collections::VecDeque,
    net::{IpAddr, SocketAddr},
    sync::Arc,
};
use trames_tcpip_core::{
    device::{Device, Loopback, PacketMeta},
    iface::{Config, Interface, IpCidr, SocketSet},
    socket::{ReceiveFilter, icmp, raw, udp},
    storage::PacketQueue,
    time::Instant,
    wire::ip::IpPacket,
};
const NOW: Instant = Instant::ZERO;
fn iface(addr: IpAddr) -> Interface {
    let mut iface = Interface::new(
        Config {
            receive_clock: || 42,
            ..Default::default()
        },
        NOW,
    );
    iface.update_ip_addrs(|a| a.push(IpCidr::new(addr, if addr.is_ipv4() { 24 } else { 64 })));
    iface
}
fn udp(addr: SocketAddr) -> udp::Socket {
    let mut socket = udp::Socket::new(PacketQueue::new(6, 400000), PacketQueue::new(6, 400000));
    socket.bind(addr).unwrap();
    socket
}
fn pairs() -> [(SocketAddr, SocketAddr); 2] {
    [
        ("10.1.0.1:3000", "10.1.0.2:4000"),
        ("[fd01::1]:3000", "[fd01::2]:4000"),
    ]
    .map(|(a, b)| (a.parse().unwrap(), b.parse().unwrap()))
}
#[derive(Default)]
struct Link {
    rx: VecDeque<(Vec<u8>, PacketMeta)>,
    tx: VecDeque<(Vec<u8>, PacketMeta)>,
    credit: usize,
    gso: usize,
}
impl Device for Link {
    fn udp_gso_max_size(&self, _: SocketAddr, _: SocketAddr) -> usize {
        self.gso
    }
    fn mtu(&self) -> usize {
        1280
    }
    fn receive(&mut self) -> Option<(Vec<u8>, PacketMeta)> {
        self.rx.pop_front()
    }
    fn transmit(&mut self, p: Vec<u8>, m: PacketMeta) -> Result<(), Vec<u8>> {
        if self.credit == 0 {
            return Err(p);
        }
        self.credit -= 1;
        self.tx.push_back((p, m));
        Ok(())
    }
}
#[test]
fn mtu_and_short_writes_preserve_large_datagrams() {
    for (a, b) in pairs() {
        let mut tx = iface(a.ip());
        let mut rx = iface(b.ip());
        let mut source = SocketSet::new(vec![]);
        let mut sink = SocketSet::new(vec![]);
        let mut link = Link::default();
        let key = sink.add(udp(b));
        let mut sender = udp(a);
        let size = if a.is_ipv4() { 65507 } else { 65527 };
        for n in 1..=3 {
            sender.send_slice(&vec![n; size], b).unwrap();
        }
        source.add(sender);
        loop {
            link.credit = 3;
            let result = tx.poll(NOW, &mut link, &mut source);
            if !result.blocked {
                break;
            }
            assert_eq!(result.transmitted, 3);
        }
        assert_eq!(tx.poll_at(NOW, &mut source), None);
        let mut batch = VecDeque::new();
        while let Some((bytes, meta)) = link.tx.pop_front() {
            assert!(bytes.len() <= 1280);
            let p = IpPacket::parse(&bytes).unwrap();
            assert!(p.valid_checksum());
            let last = !p.fragment.unwrap().more;
            batch.push_front((bytes, meta));
            if last {
                link.rx.append(&mut batch);
            }
        }
        rx.poll(NOW, &mut link, &mut sink);
        assert_eq!(rx.poll_at(NOW, &mut sink), None);
        for n in 1..=3 {
            let (d, m) = sink.get_mut::<udp::Socket>(key).recv().unwrap();
            assert_eq!(d, vec![n; size]);
            assert_eq!(m.endpoint, a);
        }
    }
}
#[test]
fn incomplete_and_overlapping_data_retire_on_original_deadline() {
    for (a, b) in pairs() {
        let mut tx = iface(a.ip());
        let mut rx = iface(b.ip());
        let mut sockets = SocketSet::new(vec![]);
        let mut sender = udp(a);
        sender.send_slice(&[1; 2100], b).unwrap();
        sockets.add(sender);
        let key = sockets.add(udp(b));
        let mut link = Link {
            credit: 2,
            ..Default::default()
        };
        tx.poll(NOW, &mut link, &mut sockets);
        let first = link.tx[0].clone();
        link.rx.push_back(first.clone());
        rx.poll(NOW, &mut link, &mut sockets);
        let expiry = rx.poll_at(NOW, &mut sockets).unwrap();
        link.rx.extend(link.tx.clone());
        rx.poll(Instant::from_millis(1), &mut link, &mut sockets);
        assert!(!sockets.get::<udp::Socket>(key).can_recv());
        assert_eq!(rx.poll_at(NOW, &mut sockets), Some(expiry));
        link.rx.append(&mut link.tx);
        rx.poll(expiry, &mut link, &mut sockets);
        assert!(sockets.get::<udp::Socket>(key).can_recv());
        assert_eq!(rx.poll_at(expiry, &mut sockets), None);
    }
}
#[test]
fn idle_endpoint_population_does_not_generate_protocol_turns() {
    let (a, b) = pairs()[0];
    let mut network = iface(a.ip());
    let mut set = SocketSet::new(vec![]);
    let mut loopback = Loopback::new(1500);
    for port in 10000..20000 {
        set.add(udp(SocketAddr::new(a.ip(), port)));
    }
    let mut stale = udp(a);
    stale.send_slice(b"retired", b).unwrap();
    let h = set.add(stale);
    assert_eq!(network.poll_at(NOW, &mut set), Some(NOW));
    set.remove(h);
    let fresh = set.add(udp(a));
    assert_ne!(fresh, h);
    assert!(set.contains(fresh));
    assert!(!set.contains(h));
    assert_eq!(set.len(), 10_001);
    assert_eq!(network.poll_at(NOW, &mut set), None);
    let result = network.poll(NOW, &mut loopback, &mut set);
    assert_eq!(result.transmitted, 0);
    assert_eq!(result.received, 0);
}
#[derive(Debug)]
struct First;
impl ReceiveFilter for First {
    fn keep(&self, data: &[u8]) -> usize {
        if data.len() == 8 || data[8] == 7 {
            9
        } else {
            0
        }
    }
}

#[test]
#[cfg(target_has_atomic = "ptr")]
fn shared_filters_keep_the_native_arc_and_socket_traits() {
    use trames_tcpip_core::socket::{Shared, Socket, tcp};

    fn require_send_sync<T: Send + Sync>() {}
    require_send_sync::<Socket>();
    require_send_sync::<SocketSet<'static>>();

    let filter: Arc<dyn ReceiveFilter> = Shared::new(First);
    let mut tcp = tcp::Socket::new(1024, 1024);
    tcp.set_receive_filter(Some(filter.clone()));
    let inherited: Arc<dyn ReceiveFilter> = tcp.receive_filter().unwrap();
    assert!(Arc::ptr_eq(&filter, &inherited));
    let mut udp = udp(pairs()[0].1);
    udp.set_receive_filter(Some(inherited));
    tcp.set_receive_filter(None);
    assert_eq!(Arc::strong_count(&filter), 2);
    drop(udp);
    assert_eq!(Arc::strong_count(&filter), 1);
}

#[test]
fn oversized_receive_is_opt_in_and_keeps_the_queue_charged() {
    use trames_tcpip_core::wire::transport::Udp;
    for (src, dst) in pairs() {
        let mut rx = udp(dst);
        rx.resize_receive_buffer(3, 16);
        let deliver = |s: &mut udp::Socket, n| {
            let mut wire = vec![0; 8 + n];
            Udp {
                src_port: src.port(),
                dst_port: dst.port(),
                payload: &vec![27; n],
            }
            .emit(src.ip(), dst.ip(), &mut wire)
            .unwrap();
            s.deliver(src, dst, PacketMeta::default(), &wire, 5)
        };
        assert!(deliver(&mut rx, 17).is_err());
        rx.set_allow_oversized_receive(true);
        assert!(deliver(&mut rx, 17).unwrap());
        assert_eq!(rx.recv_queue(), 17);
        assert_eq!(rx.payload_recv_capacity(), 16);
        assert!(deliver(&mut rx, 1).is_err());
        assert!(deliver(&mut rx, 0).is_err());
        assert_eq!(rx.recv().unwrap().0, vec![27; 17]);
        // A queued empty datagram occupies a record even at zero byte use.
        assert!(deliver(&mut rx, 0).unwrap());
        assert!(deliver(&mut rx, 17).is_err());
        assert!(rx.recv().unwrap().0.is_empty());
        assert!(deliver(&mut rx, 60_000).unwrap());
        assert_eq!(rx.recv().unwrap().0.len(), 60_000);
        rx.resize_receive_buffer(0, 16);
        assert!(deliver(&mut rx, 17).is_err());
        rx.resize_receive_buffer(1, 0);
        assert!(deliver(&mut rx, 17).is_err());
    }
}

#[test]
fn peer_selection_filter_and_live_shrink() {
    let (a, b) = pairs()[0];
    let b = SocketAddr::new(a.ip(), b.port());
    let mut network = iface(a.ip());
    let mut set = SocketSet::new(vec![]);
    let mut link = Loopback::new(1500);
    let mut rx = udp(b);
    rx.observe_readable(19);
    rx.set_receive_peer(Some(a));
    rx.set_receive_filter(Some(Arc::new(First)));
    let h = set.add(rx);
    let other = set.add(udp(b));
    let mut tx = udp(a);
    tx.send_slice(&[8], b).unwrap();
    tx.send_slice(&[7, 1, 2], b).unwrap();
    tx.send_slice(&[], b).unwrap();
    set.add(tx);
    network.poll(NOW, &mut link, &mut set);
    assert_eq!(network.drain_udp_readable().collect::<Vec<_>>(), [19]);
    assert!(!set.get::<udp::Socket>(other).can_recv());
    let rx = set.get_mut::<udp::Socket>(h);
    rx.resize_receive_buffer(1, 0);
    assert_eq!(rx.peek().unwrap().1.received_ns, 42);
    assert_eq!(rx.recv().unwrap().0, [7]);
    assert_eq!(rx.recv().unwrap().0.len(), 0);
    assert!(rx.recv().is_err());
}
#[test]
fn raw_and_echo_observe_same_replies() {
    for (a, _) in pairs() {
        let mut network = iface(a.ip());
        let mut set = SocketSet::new(vec![]);
        let mut link = Loopback::new(1500);
        let mut ping = icmp::Socket::new_owned(2, 128);
        ping.bind(9).unwrap();
        let mut data = [8, 0, 0, 0, 0, 9, 0, 8, 4];
        if a.is_ipv6() {
            data[0] = 128;
        }
        ping.send(9, a.ip()).unwrap().copy_from_slice(&data);
        let h = set.add(ping);
        let r = set.add(raw::Socket::new(
            a.is_ipv6(),
            if a.is_ipv6() { 58 } else { 1 },
            2,
            128,
        ));
        network.poll(NOW, &mut link, &mut set);
        let (reply, meta) = set.get_mut::<icmp::Socket>(h).recv().unwrap();
        assert_eq!(meta.peer, a.ip());
        assert_eq!(meta.received_ns, 42);
        assert_eq!(reply[0], if a.is_ipv4() { 0 } else { 129 });
        let raw = set.get_mut::<raw::Socket>(r);
        raw.recv_with_metadata().unwrap();
        let (_, packet) = raw.recv_with_metadata().unwrap();
        assert_eq!(IpPacket::parse(&packet).unwrap().payload, reply);
    }
}

#[test]
fn reassembly_pressure_admits_a_complete_datagram_without_waiting_for_timeout() {
    for (a, b) in pairs() {
        let mut tx = iface(a.ip());
        let mut rx = Interface::new(
            Config {
                reassembly_bytes: 2600,
                ..Config::default()
            },
            NOW,
        );
        rx.update_ip_addrs(|ips| ips.push(IpCidr::new(b.ip(), if b.is_ipv4() { 24 } else { 64 })));
        let mut sockets = SocketSet::new(vec![]);
        let mut sender = udp(a);
        sender.send_slice(&[1; 2100], b).unwrap();
        sender.send_slice(&[2; 2100], b).unwrap();
        sockets.add(sender);
        let key = sockets.add(udp(b));
        let mut link = Link {
            credit: 4,
            ..Default::default()
        };
        tx.poll(NOW, &mut link, &mut sockets);
        assert_eq!(link.tx.len(), 4);
        link.tx.remove(1);
        link.rx.append(&mut link.tx);
        rx.poll(NOW, &mut link, &mut sockets);
        assert_eq!(rx.poll_at(NOW, &mut sockets), None);
        assert_eq!(
            sockets.get_mut::<udp::Socket>(key).recv().unwrap().0,
            vec![2; 2100]
        );
    }
}

#[test]
fn small_polls_do_not_starve_senders_or_hide_full_datagram_queues() {
    let (a, b) = pairs()[0];
    let mut server = Interface::new(
        Config {
            batch: 1,
            ..Config::default()
        },
        NOW,
    );
    server.update_ip_addrs(|ips| ips.push(IpCidr::new(b.ip(), 24)));
    let mut receiver = udp(b);
    receiver.resize_receive_buffer(1, 64);
    receiver.send_slice(b"out", a).unwrap();
    let mut sockets = SocketSet::new(vec![]);
    sockets.add(receiver);
    let mut source = SocketSet::new(vec![]);
    let mut sender = udp(a);
    sender.send_slice(b"hello", b).unwrap();
    source.add(sender);
    let mut link = Link {
        credit: 10,
        ..Default::default()
    };
    iface(a.ip()).poll(NOW, &mut link, &mut source);
    let packet = link.tx.pop_front().unwrap();
    link.rx.extend(std::iter::repeat_n(packet, 10));
    let first = server.poll(NOW, &mut link, &mut sockets);
    assert!(first.udp_pressure);
    assert_eq!(first.received, 1);
    server.poll(NOW, &mut link, &mut sockets);
    server.poll(NOW, &mut link, &mut sockets);
    assert_eq!(link.tx.len(), 1);
    assert_eq!(link.rx.len(), 9);
}

#[test]
fn raw_empty_queue_exception_is_opt_in_and_peek_does_not_release_credit() {
    use trames_tcpip_core::wire::ip::{IpHeader, UDP};
    for (a, b) in pairs() {
        let header = IpHeader::new(a.ip(), b.ip(), UDP);
        let mut packet = vec![0; header.size() + 32];
        header.emit(&mut packet, 32).unwrap();
        let mut sink = raw::Socket::new(a.is_ipv6(), UDP, 2, packet.len() - 1);
        assert!(!sink.enqueue_ip_packet(&packet, 1, 2));
        sink.set_allow_oversized_receive(true);
        assert!(sink.enqueue_ip_packet(&packet, 7, 8));
        let (m, bytes) = sink.peek_with_metadata().unwrap();
        assert_eq!(
            (m.interface, m.received_ns, bytes),
            (7, 8, packet.as_slice())
        );
        assert_eq!(sink.recv_queue(), packet.len());
        assert!(!sink.enqueue_ip_packet(&packet, 3, 4));
        assert_eq!(sink.recv_with_metadata().unwrap().1, packet);
        assert_eq!(sink.recv_queue(), 0);
        assert!(sink.enqueue_ip_packet(&packet, 3, 4));
        sink.resize_owned_buffer(true, 2, 0);
        assert_eq!(sink.recv_with_metadata().unwrap().1, packet);
        assert!(!sink.enqueue_ip_packet(&packet, 1, 2));
        sink.resize_owned_buffer(true, 0, 1);
        assert!(!sink.enqueue_ip_packet(&packet, 1, 2));
    }
}

#[test]
fn udp_headroom_is_not_charged_and_preloaded_records_still_work() {
    for (a, b) in pairs() {
        let mut queue = PacketQueue::new(3, 8);
        let mut meta = udp::UdpMetadata::from(b);
        meta.local_port = a.port();
        meta.meta.tcp_segment_size = 1200;
        queue.push(meta, b"old!").unwrap();
        let mut socket = udp::Socket::new(PacketQueue::new(1, 8), queue);
        socket.bind(a).unwrap();
        socket.send_slice(b"new!", b).unwrap();
        socket.send_slice(b"", b).unwrap();
        assert_eq!(socket.send_queue(), 8);
        assert_eq!(socket.send_slice(b"!", b), Err(udp::SendError::BufferFull));
        let mut src = SocketSet::new(vec![]);
        let mut dst = SocketSet::new(vec![]);
        let tx = src.add(socket);
        let rx = dst.add(udp(b));
        let mut link = Link {
            credit: 4,
            ..Link::default()
        };
        iface(a.ip()).poll(NOW, &mut link, &mut src);
        assert_eq!(src.get::<udp::Socket>(tx).send_queue(), 0);
        assert!(link.tx.iter().all(|(_, meta)| meta.tcp_segment_size == 0));
        link.rx.append(&mut link.tx);
        iface(b.ip()).poll(NOW, &mut link, &mut dst);
        for expected in [b"old!".as_slice(), b"new!", b""] {
            assert_eq!(dst.recv_udp(rx).unwrap().0, expected);
        }
        assert!(dst.recv_udp(rx).is_err());
    }
}

#[test]
fn udp_pressure_leaves_the_last_quarter_available_to_the_sender() {
    for (a, b) in pairs() {
        for (records, bytes, data) in [(4, 64, b"".as_slice()), (8, 16, b"data")] {
            let mut source = udp(a);
            source.send_slice(data, b).unwrap();
            let mut senders = SocketSet::new(vec![]);
            senders.add(source);
            let mut link = Link {
                credit: 1,
                ..Default::default()
            };
            iface(a.ip()).poll(NOW, &mut link, &mut senders);
            let packet = link.tx.pop_front().unwrap();
            let mut dest = udp(b);
            dest.resize_receive_buffer(records, bytes);
            let mut receivers = SocketSet::new(vec![]);
            let rx = receivers.add(dest);
            let mut server = iface(b.ip());
            for count in 1..=4 {
                link.rx.push_back(packet.clone());
                let progress = server.poll(NOW, &mut link, &mut receivers);
                assert_eq!(progress.udp_pressure, count >= 3);
            }
            link.rx.push_back(packet.clone());
            assert!(!server.poll(NOW, &mut link, &mut receivers).udp_pressure);
            for _ in 0..4 {
                assert_eq!(receivers.recv_udp(rx).unwrap().0, data);
            }
            assert!(receivers.recv_udp(rx).is_err());
        }
    }
}

#[test]
fn ipv6_extensions_before_and_after_fragment_reassemble_in_wire_order() {
    use trames_tcpip_core::{
        iface::fragment_ip,
        wire::{ip, transport::Udp},
    };
    let (a, b) = pairs()[1];
    for chain in [&[0, 60, 43, 60][..], &[0, 60], &[60], &[43], &[0]] {
        let n = 40 + 8 * chain.len();
        let mut whole = vec![0; n + 8 + 3000];
        let mut ip = ip::IpHeader::new(a.ip(), b.ip(), chain[0]);
        ip.flow_label = 0xabcde;
        ip.emit(&mut whole, n - 40 + 3008).unwrap();
        for (i, _) in chain.iter().enumerate() {
            whole[40 + i * 8] = chain.get(i + 1).copied().unwrap_or(ip::UDP);
        }
        Udp {
            src_port: a.port(),
            dst_port: b.port(),
            payload: &[11; 3000],
        }
        .emit(a.ip(), b.ip(), &mut whole[n..])
        .unwrap();
        let mut parts = fragment_ip(whole.clone(), 1280, 71).unwrap();
        let expected = 40
            + chain
                .iter()
                .rposition(|&p| p == 43 || p == 0)
                .map_or(0, |i| (i + 1) * 8);
        assert_eq!(parts.len(), 3);
        for p in &parts {
            let view = IpPacket::parse(p).unwrap();
            assert_eq!(view.prefix.len(), expected + 8);
            assert_eq!(view.fragment.unwrap().id, 71);
            assert!(p.len() <= 1280);
        }
        let mut rx = iface(b.ip());
        let mut sockets = SocketSet::new(vec![]);
        let u = sockets.add(udp(b));
        let r = sockets.add(raw::Socket::new(true, ip::UDP, 2, 10000));
        let mut link = Link::default();
        parts.reverse();
        link.rx
            .extend(parts.into_iter().map(|p| (p, PacketMeta::default())));
        rx.poll(NOW, &mut link, &mut sockets);
        assert_eq!(
            sockets.get_mut::<udp::Socket>(u).recv().unwrap().0,
            [11; 3000]
        );
        assert_eq!(
            sockets
                .get_mut::<raw::Socket>(r)
                .recv_with_metadata()
                .unwrap()
                .1,
            whole
        );
        assert_eq!(rx.poll_at(NOW, &mut sockets), None);
    }
}

#[path = "datagrams/fq_codel.rs"]
mod fq_codel;
#[path = "datagrams/offload.rs"]
mod offload;
#[test]
fn ipv6_mtu_changes_replan_only_unsent_bytes_and_preserve_ipv4() {
    struct Shrinking {
        link: Link,
        mtu6: usize,
    }
    impl Device for Shrinking {
        fn mtu(&self) -> usize {
            1500
        }
        fn ipv6_mtu(&self) -> usize {
            self.mtu6
        }
        fn transmit(&mut self, bytes: Vec<u8>, meta: PacketMeta) -> Result<(), Vec<u8>> {
            self.link.transmit(bytes, meta)
        }
        fn receive(&mut self) -> Option<(Vec<u8>, PacketMeta)> {
            self.link.receive()
        }
    }
    for (a, b) in pairs() {
        for (size, credit) in [(1400, 0), (2800, 1), (7000, 2)] {
            let mut tx = iface(a.ip());
            let mut rx = iface(b.ip());
            let mut source = SocketSet::new(vec![]);
            let mut sink = SocketSet::new(vec![]);
            let key = sink.add(udp(b));
            let bytes: Vec<_> = (0..size).map(|x| (x % 251) as u8).collect();
            let mut sender = udp(a);
            sender.send_slice(&bytes, b).unwrap();
            source.add(sender);
            let mut link = Shrinking {
                link: Link {
                    credit,
                    ..Default::default()
                },
                mtu6: 1500,
            };
            assert!(tx.poll(NOW, &mut link, &mut source).blocked);
            assert_eq!(link.link.tx.len(), credit);
            link.mtu6 = 1280;
            link.link.credit = 20;
            assert!(!tx.poll(NOW, &mut link, &mut source).blocked);
            let later = link.link.tx.iter().skip(credit);
            if a.is_ipv6() {
                assert!(later.clone().all(|(b, _)| b.len() <= 1280));
                assert!(later.count() > 1);
            } else {
                assert!(later.clone().any(|(b, _)| b.len() > 1280));
            }
            link.link.rx = std::mem::take(&mut link.link.tx);
            rx.poll(NOW, &mut link, &mut sink);
            let (got, meta) = sink.get_mut::<udp::Socket>(key).recv().unwrap();
            assert_eq!(got, bytes);
            assert_eq!(meta.endpoint, a);
        }
    }
}
#[test]
fn unbound_udp_errors_and_echo_have_independent_backpressure() {
    for (a, b) in pairs() {
        let mut tx = iface(a.ip());
        let mut rx = iface(b.ip());
        let mut source = SocketSet::new(vec![]);
        let mut sink = SocketSet::new(vec![]);
        let mut link = Link {
            credit: 128,
            ..Default::default()
        };
        let mut sender = udp(a);
        sender.send_slice(b"test", b).unwrap();
        source.add(sender);
        tx.poll(NOW, &mut link, &mut source);
        let datagram = link.tx.pop_front().unwrap();
        link.rx.resize(33, datagram.clone());
        rx.poll(NOW, &mut link, &mut sink);
        assert_eq!(link.tx.len(), 32);
        assert_eq!(rx.protection_stats().icmp_errors_limited, 1);
        link.tx.clear();
        let mut ping = icmp::Socket::new_owned(2, 128);
        ping.bind(9).unwrap();
        let kind = if a.is_ipv4() { 8 } else { 128 };
        ping.send(8, b.ip())
            .unwrap()
            .copy_from_slice(&[kind, 0, 0, 0, 0, 9, 0, 1]);
        source.add(ping);
        tx.poll(NOW, &mut link, &mut source);
        let echo = link.tx.pop_front().unwrap();
        link.rx.resize(33, echo.clone());
        rx.poll(NOW, &mut link, &mut sink);
        assert_eq!(link.tx.len(), 32);
        assert_eq!(rx.protection_stats().echo_replies_limited, 1);
        link.tx.clear();
        link.rx.extend([echo, datagram.clone()]);
        rx.poll(Instant::from_millis(10), &mut link, &mut sink);
        assert_eq!(link.tx.len(), 1);
        assert_eq!(rx.protection_stats().icmp_errors_limited, 2);
        link.rx.push_back(datagram);
        rx.poll(Instant::from_millis(100), &mut link, &mut sink);
        assert_eq!(link.tx.len(), 2);
        assert_eq!(rx.protection_stats().icmp_errors_limited, 2);
    }
}
