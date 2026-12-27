use super::*;
use trames_tcpip_core::wire::{icmp, ip};

fn feedback(packet: &[u8], kind: u8, code: u8, info: u32) -> Frame {
    let inner = IpPacket::parse(packet).unwrap();
    let v6 = inner.header.source.is_ipv6();
    let router = if v6 { "fd00::3" } else { "10.0.0.3" };
    let outer = ip::IpHeader::new(
        router.parse().unwrap(),
        inner.header.source,
        if v6 { ip::ICMPV6 } else { ip::ICMP },
    );
    let msg = icmp::Message {
        kind,
        code,
        parameter: info.to_be_bytes(),
        data: &packet[..inner.prefix.len() + 8],
    };
    let mut bytes = vec![0; outer.size() + 8 + msg.data.len()];
    outer.emit(&mut bytes, msg.data.len() + 8).unwrap();
    msg.emit(outer.source, outer.destination, &mut bytes[outer.size()..])
        .unwrap();
    (bytes, PacketMeta::default())
}

pub(super) fn too_big(packet: &[u8], mtu: u32) -> Frame {
    if packet[0] >> 4 == 6 {
        feedback(packet, 2, 0, mtu)
    } else {
        feedback(packet, 3, 4, mtu)
    }
}

#[test]
fn mtu_feedback_resegments_one_write_before_any_new_ack() {
    use trames_tcpip_core::wire::transport::PSH;
    for v6 in [false, true] {
        let (mut a, mut b) = connected(v6, 65536);
        let data = (0..1400).map(|n| (n % 251) as u8).collect::<Vec<_>>();
        a.socket().send_slice(&data).unwrap();
        a.poll(10);
        let original = a.link.tx.pop_front().unwrap();
        let seq = segment(&original).seq;
        assert!(segment(&original).has(PSH));
        let before = a.socket().transport_info()[4];
        a.link.rx.push_back(too_big(&original.0, 1280));
        a.poll(11);
        a.poll(12);
        assert_eq!(a.link.tx.len(), 2);
        let first = segment(&a.link.tx[0]);
        let tail = segment(&a.link.tx[1]);
        assert_eq!(a.link.tx[0].0.len(), 1280);
        assert_eq!(first.seq, seq);
        assert!(!first.has(PSH));
        assert_eq!(tail.seq, seq.wrapping_add(first.payload.len() as u32));
        assert!(tail.has(PSH));
        assert_eq!([first.payload, tail.payload].concat(), data);
        assert_eq!(a.socket().transport_info()[4], before);
        a.send(&mut b, 13);
        b.send(&mut a, 14);
        a.poll(15);
        assert_eq!(b.socket().peek(data.len()).unwrap(), data);
        assert_eq!(a.socket().send_queue(), 0);
        assert!(a.link.tx.is_empty());
    }
}

#[test]
fn path_change_repairs_flight_without_waiting_for_rto_or_reducing_cwnd() {
    for v6 in [false, true] {
        let (mut a, mut b) = connected(v6, 65536);
        let data = (0..8000).map(|n| (n % 251) as u8).collect::<Vec<_>>();
        a.socket().send_slice(&data).unwrap();
        a.poll(10);
        let original = a.link.tx.pop_front().unwrap().0;
        a.link.tx.clear();
        assert_eq!(original.len(), 1500);
        let before = a.socket().transport_info()[4];
        a.link.rx.push_back(too_big(&original, 1280));
        a.poll(14);
        assert_eq!(a.socket().transport_info()[4], before);
        assert_eq!(a.link.tx.front().map(|f| f.0.len()), Some(1280));
        for tick in 15..160 {
            assert!(a.link.tx.iter().all(|f| f.0.len() <= 1280));
            b.link.rx.append(&mut a.link.tx);
            b.send(&mut a, tick);
            a.poll(tick);
            if a.socket().send_queue() == 0 {
                break;
            }
        }
        assert_eq!(a.socket().send_queue(), 0);
        assert_eq!(b.socket().peek(data.len()).unwrap(), data);
        assert_eq!(a.deadline(160), None);
        a.socket().send_slice(&data).unwrap();
        a.poll(610000);
        assert_eq!(a.link.tx[0].0.len(), 1500);
    }
}

#[test]
fn stale_quotes_invalid_limits_and_other_flows_do_not_reduce_mss() {
    for v6 in [false, true] {
        let (mut a, mut b) = connected(v6, 65536);
        let mss = a.socket().send_mss();
        a.socket().send_slice(&vec![42; mss]).unwrap();
        a.send(&mut b, 10);
        let packet = b.link.rx[0].0.clone();
        b.send(&mut a, 11);
        b.send(&mut a, 22);
        a.poll(23);
        assert_eq!(a.socket().send_queue(), 0);
        a.socket().send_slice(&vec![5; mss]).unwrap();
        a.poll(24);
        let new = a.link.tx.pop_front().unwrap().0;
        let mut wrong = new.clone();
        wrong[if v6 { 40 } else { 20 }] ^= 1;
        for report in [
            too_big(&packet, 1280),
            too_big(&wrong, 1280),
            too_big(&new, if v6 { 1279 } else { 67 }),
            too_big(&new, 1500),
        ] {
            a.link.rx.push_back(report);
        }
        a.poll(25);
        assert_eq!(a.socket().send_mss(), mss);
        assert!(a.link.tx.is_empty());
    }
}

#[test]
fn icmp_port_unreachable_applies_to_the_quoted_active_open_only() {
    for v6 in [true, false] {
        let (mut a, _b) = pair(v6, 65536);
        a.poll(0);
        let p = a.link.tx[0].0.clone();
        let mut stale = p.clone();
        stale[if v6 { 44 } else { 24 }] ^= 1;
        let (kind, code) = if v6 { (1, 4) } else { (3, 3) };
        a.link.rx.push_back(feedback(&stale, kind, code, 0));
        a.poll(2);
        assert_eq!(a.socket().state(), State::SynSent);
        a.link.rx.push_back(feedback(&p, kind, code, 0));
        a.poll(3);
        assert_eq!(a.socket().failure(), Some(Failure::Refused));
        assert_eq!(a.deadline(3), None);
    }
}

#[test]
fn udp_feedback_preserves_mtu_wakes_errors_and_guides_the_next_datagram() {
    use std::sync::{Arc, Mutex};
    use trames_tcpip_core::{socket::udp, storage::PacketQueue};
    #[derive(Debug, Default)]
    struct Reports(Mutex<Vec<icmp::Report>>);
    impl udp::ErrorReceiver for Reports {
        fn report(
            &self,
            connected: bool,
            _: std::net::IpAddr,
            _: SocketAddr,
            error: icmp::Report,
            _: &[u8],
        ) -> bool {
            assert!(connected);
            self.0.lock().unwrap().push(error);
            true
        }
        fn unreachable(
            &self,
            _: bool,
            _: std::net::IpAddr,
            _: SocketAddr,
            _: u8,
            _: &[u8],
        ) -> bool {
            panic!()
        }
    }
    for v6 in [false, true] {
        let (mut a, _b) = connected(v6, 65536);
        let addr = a.socket().local_endpoint().unwrap();
        let peer = a.socket().remote_endpoint().unwrap();
        let mut u = udp::Socket::new(PacketQueue::new(4, 8192), PacketQueue::new(4, 8192));
        u.bind(addr).unwrap();
        u.set_receive_peer(Some(peer));
        let reports = Arc::new(Reports::default());
        u.observe_errors(reports.clone());
        u.observe_readable(123);
        let mut meta = udp::UdpMetadata::from(peer);
        meta.meta.dont_fragment = true;
        u.send_slice(&[0; 1400], meta).unwrap();
        let h = a.set.add(u);
        a.poll(10);
        let packet = a.link.tx.pop_front().unwrap().0;
        a.link.rx.push_back(too_big(&packet, 1280));
        a.poll(11);
        assert_eq!(a.iface.drain_udp_readable().collect::<Vec<_>>(), [123]);
        assert_eq!(reports.0.lock().unwrap()[0].mtu(v6), Some(1280));
        let u = a.set.get_mut::<udp::Socket>(h);
        assert_eq!(
            u.send_slice_at(&[0; 1400], meta, Instant::from_millis(12), 1500),
            Err(udp::SendError::TooLarge)
        );
        assert_eq!(u.send_queue(), 0);
        assert_eq!(u.path_mtu(peer.ip(), Instant::from_millis(600011)), None);
        u.send_slice(&[1; 1400], peer).unwrap();
        a.poll(12);
        assert_eq!(a.link.tx.len(), 2);
        assert!(a.link.tx.iter().all(|(p, _)| p.len() <= 1280));
    }
}

#[test]
fn old_router_plateau_and_established_soft_error() {
    let (mut a, mut b) = connected(false, 65536);
    a.socket().send_slice(&[42; 1460]).unwrap();
    a.poll(10);
    let p = a.link.tx.pop_front().unwrap().0;
    a.link.rx.push_back(too_big(&p, 0));
    a.poll(11);
    assert_eq!(a.link.tx[0].0.len(), 1492);
    // Lose the repacketized tail so there is still outstanding data
    // when the user timeout is armed.
    assert_eq!(a.link.tx.len(), 2);
    a.link.tx.pop_back();
    a.link.rx.push_back(feedback(&a.link.tx[0].0, 11, 0, 0));
    a.poll(12);
    assert_eq!(a.socket().state(), State::Established);
    a.send(&mut b, 13);
    b.send(&mut a, 14);
    b.send(&mut a, 25);
    a.poll(26);
    assert!((1..1460).contains(&a.socket().send_queue()));
    a.socket().set_user_timeout(Some(Duration::from_millis(10)));
    a.poll(37);
    assert_eq!(a.socket().failure(), Some(Failure::TimedOut));
}

#[test]
fn silent_mtu_drop_recovers_without_icmp_and_revalidates_one_probe_at_a_time() {
    for v6 in [false, true] {
        let (mut a, mut b) = connected(v6, 256 * 1024);
        let data: Vec<u8> = (0..100000).map(|n| (n % 197) as u8).collect();
        a.socket().send_slice(&data).unwrap();
        let mut now = 10;
        let mut dropped = 0;
        let mut saw_small = false;
        let mut saw_search = false;
        for _ in 0..1500 {
            a.poll(now);
            let mut probes = 0;
            while let Some(p) = a.link.tx.pop_front() {
                if p.0.len() > 1320 {
                    dropped += 1;
                    if saw_small {
                        probes += 1;
                        saw_search = true;
                    }
                } else {
                    saw_small |= p.0.len() >= 1200;
                    b.link.rx.push_back(p);
                }
            }
            assert!(probes <= 1, "more than one speculative size in flight");
            b.send(&mut a, now + 1);
            if a.socket().send_queue() == 0 {
                break;
            }
            now = if a.link.rx.is_empty() {
                a.deadline(now + 1)
                    .into_iter()
                    .chain(b.deadline(now + 1))
                    .min()
                    .unwrap()
                    .max(now + 2)
            } else {
                now + 2
            };
            assert!(
                now < 15000,
                "no progress after silent MTU change, v6={v6}, {now}"
            );
        }
        assert!(saw_search && dropped >= 2);
        assert_eq!(a.socket().send_queue(), 0);
        assert_eq!(b.socket().peek(data.len()).unwrap(), data);
        assert!(a.socket().path_mtu(Instant::from_millis(now)) <= 1320);
        assert_eq!(a.deadline(now), None);
    }
}

#[test]
fn a_paced_mtu_probe_charges_its_full_size_before_the_witness() {
    use trames_tcpip_core::socket::tcp::MtuDiscovery;
    for v6 in [false, true] {
        let (mut a, mut b) = pair(v6, 65536);
        a.socket().set_mtu_discovery(MtuDiscovery::Always);
        a.socket().set_max_pacing_rate(Some(2_000_000));
        a.send(&mut b, 0);
        b.send(&mut a, 1);
        a.send(&mut b, 2);
        b.poll(3);
        b.socket().leave_accept_queue();
        let mss = a.socket().send_mss();
        a.socket().send_slice(&[7; 4096]).unwrap();
        let now = Instant::from_micros(10_001);
        a.poll_at(now);
        assert_eq!(a.link.tx.len(), 1);
        let probe = segment(&a.link.tx[0]).payload.len();
        assert!(probe > mss);
        let due = now + Duration::from_micros((probe as u64).div_ceil(2));
        assert_eq!(a.iface.poll_at(now, &mut a.set), Some(due));
        a.poll_at(due);
        assert_eq!(a.link.tx.len(), 2);
        assert_eq!(segment(&a.link.tx[1]).payload.len(), mss);
        b.link.rx.append(&mut a.link.tx);
        b.send(&mut a, 12);
        a.poll(13);
        assert_eq!(a.socket().send_mss(), probe);
    }
}

#[test]
fn upward_search_without_sack_respects_the_peer_mss_and_finishes_idle() {
    use trames_tcpip_core::socket::tcp::MtuDiscovery;
    let (mut a, mut b) = pair(false, 256 * 1024);
    b.iface.set_tcp_sack(false);
    b.socket().set_max_segment(Some(1300));
    a.socket().set_mtu_discovery(MtuDiscovery::Always);
    a.send(&mut b, 0);
    b.send(&mut a, 1);
    a.send(&mut b, 2);
    b.poll(3);
    b.socket().leave_accept_queue();
    assert!(!a.socket().sack_negotiated());
    assert_eq!(a.socket().send_mss(), 1160);
    for tick in 0..12 {
        let at = 10 + tick * 5;
        a.socket().send_slice(&vec![4; 4096]).unwrap();
        a.socket().set_nagle_enabled(false);
        a.send(&mut b, at);
        assert!(b.link.rx.iter().all(|f| f.0.len() <= 1340));
        b.send(&mut a, at + 1);
        a.poll(at + 2);
        b.socket().discard_received(4096).unwrap();
    }
    b.send(&mut a, 69);
    a.poll(70);
    assert_eq!(a.socket().send_mss(), 1300);
    assert_eq!(a.deadline(70), None);
}
