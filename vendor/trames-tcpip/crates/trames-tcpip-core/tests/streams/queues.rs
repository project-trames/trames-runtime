use super::*;
use trames_tcpip_core::iface::{SocketStorage, TcpQueue};

fn queue(side: &mut Side, capacity: usize) -> TcpQueue {
    let mut q = TcpQueue::new(&mut side.iface, &mut side.set, 1500, capacity);
    assert!(q.attach(&mut side.set, side.h));
    q
}

#[test]
fn private_queue_credits_cover_complete_descriptors_in_both_directions() {
    use trames_tcpip_core::iface::TcpIngress;
    for v6 in [false, true] {
        let (mut a, mut b) = connected(v6, 65536);
        let now = Instant::from_millis(10);
        let before = b.iface.transport_counters().in_segs;
        let mss = a.socket().send_mss();
        let mut tx = queue(&mut a, 16);
        let mut rx = queue(&mut b, 1);
        tx.set_tcp_offload(65512);
        let data: Vec<_> = (0..4 * mss + 23).map(|n| (n % 251) as u8).collect();
        tx.socket(a.h).unwrap().set_nagle_enabled(false);
        tx.socket(a.h).unwrap().send_slice(&data).unwrap();
        assert_eq!(tx.poll_with_credit(now, 0).transmitted, 0);
        assert_eq!(tx.poll_with_credit(now, 1).transmitted, 1);
        assert_eq!(tx.transmit_batch(&mut b.link.rx), 1);
        let (mut bytes, meta) = b.link.rx.pop_front().unwrap();
        assert_eq!(usize::from(meta.tcp_segment_size), mss);
        let record = || TcpIngress::parse(&bytes, meta).unwrap();
        assert_eq!(record().segments(), 5);
        assert_eq!(record().ip_bytes(), data.len() + (1500 - mss) * 5);
        assert!(!rx.receive_direct(now, record()));
        rx.set_tcp_offload(bytes.len() - 1);
        assert!(!rx.receive_direct(now, record()));
        rx.set_tcp_offload(bytes.len());
        let untagged = TcpIngress::parse(
            &bytes,
            PacketMeta {
                tcp_segment_size: 0,
                ..meta
            },
        )
        .unwrap();
        assert!(!rx.receive_direct(now, untagged));
        let too_wide = TcpIngress::parse(
            &bytes,
            PacketMeta {
                tcp_segment_size: mss as u16 + 1,
                ..meta
            },
        )
        .unwrap();
        assert!(!rx.receive_direct(now, too_wide));
        assert!(!rx.receive_checked(now, record()));
        assert!(rx.receive_direct(now, record()));
        assert!(!rx.receive_direct(now, record()));
        bytes.fill(0);
        assert_eq!(rx.socket(b.h).unwrap().peek(data.len()).unwrap(), data);
        assert_eq!(rx.poll_with_credit(now, 0).received, 0);
        assert!(rx.drain_ready().any(|id| id == b.h));
        rx.poll(now);
        rx.transmit_batch(&mut a.link.rx);
        assert!(rx.restore(&mut b.iface, &mut b.set));
        assert_eq!(b.iface.transport_counters().in_segs - before, 5);
        assert!(tx.restore(&mut a.iface, &mut a.set));
        a.poll(11);
        assert_eq!(a.socket().send_queue(), 0);
    }
}

#[test]
fn direct_and_queued_input_share_credit_and_preserve_order() {
    use trames_tcpip_core::iface::TcpIngress;
    let (mut a, mut b) = connected(false, 65536);
    let now = Instant::from_millis(10);
    let mss = a.socket().send_mss();
    let data = vec![0x91; 4 * mss];
    let mut rx = queue(&mut b, 2);
    a.socket().send_slice(&data).unwrap();
    a.send(&mut b, 10);
    let (bytes, meta) = &b.link.rx[0];
    assert!(rx.receive_slice(now, bytes, *meta));
    let input = |n: usize| {
        let (bytes, meta) = &b.link.rx[n];
        TcpIngress::parse(bytes, *meta).unwrap()
    };
    assert!(!rx.receive_direct(now, input(1)));
    assert_eq!(rx.poll(now).received, 1);
    assert!(rx.receive_direct(now, input(1)));
    assert!(rx.receive_checked(now, input(2)));
    assert!(!rx.receive_checked(now, input(3)));
    assert_eq!(rx.poll(now).received, 1);
    assert!(rx.receive_direct(now, input(3)));
    assert_eq!(rx.socket(b.h).unwrap().peek(data.len()).unwrap(), data);
    rx.poll(now);
    rx.transmit_batch(&mut a.link.rx);
    assert!(rx.restore(&mut b.iface, &mut b.set));
}

#[test]
fn borrowed_ingress_coalesces_only_checked_segments_and_preserves_capacity() {
    for v6 in [false, true] {
        let (mut a, mut b) = connected(v6, 65536);
        let now = Instant::from_millis(10);
        let mss = a.socket().send_mss();
        let data: Vec<_> = (0..6 * mss + 37).map(|i| (i % 251) as u8).collect();
        let before = b.iface.transport_counters().in_segs;
        let mut rx = queue(&mut b, 4);
        a.socket().set_nagle_enabled(false);
        a.socket().send_slice(&data).unwrap();
        a.send(&mut b, 10);
        assert_eq!(b.link.rx.len(), 7);
        for (bytes, meta) in b.link.rx.iter_mut().take(4) {
            let last = bytes.len() - 1;
            bytes[last] ^= 1;
            assert!(!rx.receive_slice(now, bytes, *meta));
            bytes[last] ^= 1;
            if !v6 {
                bytes[10] ^= 1;
                assert!(!rx.receive_slice(now, bytes, *meta));
                bytes[10] ^= 1;
            }
            assert!(rx.receive_slice(now, bytes, *meta));
            bytes.fill(0);
        }
        let (next, meta) = &b.link.rx[4];
        assert!(!rx.receive_slice(now, next, *meta));
        assert_eq!(
            rx.receive(now, b.link.rx[4].clone()),
            Err(b.link.rx[4].clone())
        );
        assert!(!rx.restore(&mut b.iface, &mut b.set));
        assert_eq!(rx.poll_at(now), Some(now));
        assert_eq!(rx.poll_with_credit(now, 0).received, 1);
        assert_eq!(rx.socket(b.h).unwrap().recv_queue(), 4 * mss);
        for (bytes, meta) in b.link.rx.iter().skip(4) {
            assert!(rx.receive_slice(now, bytes, *meta));
        }
        assert_eq!(rx.poll(now).received, 1);
        rx.transmit_batch(&mut a.link.rx);
        assert!(rx.restore(&mut b.iface, &mut b.set));
        assert_eq!(b.iface.transport_counters().in_segs - before, 7);
        assert_eq!(b.socket().peek(data.len()).unwrap(), data);
        a.poll(11);
        assert_eq!(a.socket().send_queue(), 0);
    }
}

#[test]
fn borrowed_runs_end_at_owned_packets_or_different_metadata() {
    for v6 in [false, true] {
        let (mut a, mut b) = connected(v6, 65536);
        let now = Instant::from_millis(10);
        let mss = a.socket().send_mss();
        let mut rx = queue(&mut b, 8);
        let data = vec![0x5a; 7 * mss];
        a.socket().send_slice(&data).unwrap();
        a.send(&mut b, 10);
        for (i, (bytes, mut meta)) in b.link.rx.drain(..).enumerate() {
            if i == 2 {
                rx.receive(now, (bytes, meta)).unwrap();
                continue;
            }
            if i >= 5 {
                meta.mark = 1;
            }
            assert!(rx.receive_slice(now, &bytes, meta));
        }
        // Two segments, a single owned packet, then two pairs.
        assert_eq!(rx.poll(now).received, 4);
        assert_eq!(rx.socket(b.h).unwrap().peek(data.len()).unwrap(), data);
        rx.transmit_batch(&mut a.link.rx);
        assert!(rx.restore(&mut b.iface, &mut b.set));
    }
}

#[test]
fn borrowed_runs_respect_both_limits_and_recheck_new_filters() {
    use std::sync::{Arc, Mutex};
    use trames_tcpip_core::socket::ReceiveFilter;
    #[derive(Debug, Default)]
    struct Observe(Mutex<Vec<Vec<u8>>>);
    impl ReceiveFilter for Observe {
        fn keep(&self, bytes: &[u8]) -> usize {
            self.0.lock().unwrap().push(bytes.to_vec());
            bytes.len()
        }
    }
    for v6 in [false, true] {
        // Small packets hit the 64-segment limit. Full-size packets hit
        // the IP length limit first. Both must preserve the short tail.
        for (mss, observe) in [
            (Some(128), false),
            (Some(128), true),
            (None, false),
            (None, true),
        ] {
            let (mut a, mut b) = connected(v6, 256 * 1024);
            let now = Instant::from_millis(10);
            let mut rx = queue(&mut b, 65);
            a.socket().set_max_segment(mss);
            a.socket().set_nagle_enabled(false);
            a.socket().set_congestion_control(CongestionControl::None);
            let data: Vec<_> = (0..64 * a.socket().send_mss() + 37)
                .map(|i| (i % 251) as u8)
                .collect();
            assert_eq!(a.socket().send_slice(&data), Ok(data.len()));
            a.send(&mut b, 10);
            assert_eq!(b.link.rx.len(), 65);
            for (bytes, meta) in &b.link.rx {
                assert!(rx.receive_slice(now, bytes, *meta));
            }
            let filter = Arc::new(Observe::default());
            if observe {
                rx.socket(b.h)
                    .unwrap()
                    .set_receive_filter(Some(filter.clone()));
            }
            let progress = rx.poll(now);
            if observe {
                // Installing a filter after enqueue must restore the
                // original TCP headers, flags and checksums in order.
                let seen = filter.0.lock().unwrap();
                assert!(
                    seen.iter().map(Vec::as_slice).eq(b
                        .link
                        .rx
                        .iter()
                        .map(|(bytes, _)| IpPacket::parse(bytes).unwrap().payload))
                );
            } else {
                assert_eq!(progress.received, 2);
            }
            assert_eq!(rx.socket(b.h).unwrap().peek(data.len()).unwrap(), data);
            rx.transmit_batch(&mut a.link.rx);
            assert!(rx.restore(&mut b.iface, &mut b.set));
        }
    }
}

#[test]
fn transmit_credit_counts_real_segments_even_across_batch_and_handoff() {
    for v6 in [false, true] {
        let (mut a, mut b) = connected(v6, 65536);
        let now = Instant::from_millis(10);
        let mss = a.socket().send_mss();
        let payload: Vec<u8> = (0..9 * mss + 17).map(|n| (n % 251) as u8).collect();
        let mut tx = queue(&mut a, 64);
        let socket = tx.socket(a.h).unwrap();
        socket.set_nagle_enabled(false);
        assert_eq!(socket.send_slice(&payload), Ok(payload.len()));
        for credit in [0, 3, 1, 2, 0, 4] {
            let p = tx.poll_with_credit(now, credit);
            assert_eq!(p.transmitted, credit);
            assert_eq!(tx.transmit_batch(&mut b.link.rx), credit);
        }
        assert!(tx.restore(&mut a.iface, &mut a.set));
        let first = segment(&b.link.rx[0]).seq;
        for (i, f) in b.link.rx.iter().enumerate() {
            let t = segment(f);
            assert_eq!(f.1.tcp_segment_size, 0);
            assert!(f.0.len() <= 1500);
            assert_eq!(t.seq, first.wrapping_add((mss * i) as u32));
            assert_eq!(t.payload.len(), if i == 9 { 17 } else { mss });
            assert_eq!(t.has(trames_tcpip_core::wire::transport::PSH), i == 9);
        }
        b.socket().set_ack_delay(None);
        b.send(&mut a, 11);
        a.poll(12);
        assert_eq!(b.socket().peek(payload.len()).unwrap(), payload);
        assert_eq!(a.socket().send_queue(), 0);
        assert_eq!(a.deadline(12), None);
    }
}

#[test]
fn odd_turn_budget_reschedules_without_an_external_write_edge() {
    let peer: SocketAddr = "10.0.0.2:4000".parse().unwrap();
    let mut a = Side::with_config(
        "10.0.0.1:3000".parse().unwrap(),
        Some(peer),
        65536,
        Config {
            batch: 5,
            ..Default::default()
        },
    );
    let mut b = Side::new(peer, None, 65536);
    a.send(&mut b, 0);
    b.send(&mut a, 1);
    a.send(&mut b, 2);
    b.poll(3);
    b.socket().leave_accept_queue();
    let mss = a.socket().send_mss();
    let mut q = queue(&mut a, 8);
    let now = Instant::from_millis(10);
    q.socket(a.h)
        .unwrap()
        .send_slice(&vec![1; 4 * mss])
        .unwrap();
    let progress = q.poll_with_credit(now, 4);
    assert!(progress.budget_exhausted && !progress.blocked);
    assert_eq!(q.transmit_batch(&mut b.link.rx), 2);
    assert_eq!(q.poll_at(now), Some(now));
    assert!(!q.poll_with_credit(now, 2).blocked);
    assert_eq!(q.transmit_batch(&mut b.link.rx), 2);
    assert!(q.restore(&mut a.iface, &mut a.set));
    b.poll(11);
    assert_eq!(b.socket().recv_queue(), 4 * mss);
}

#[test]
fn queue_owns_the_original_generation_and_rejects_cross_table_returns() {
    let (mut a, mut b) = connected(false, 65536);
    let mut table = [SocketStorage::EMPTY];
    let mut fixed = SocketSet::new(&mut table[..]);
    let h = fixed.add(a.set.remove(a.h));
    assert_eq!(h, b.h);
    let mut q = TcpQueue::new(&mut a.iface, &mut fixed, 1500, 32);
    assert!(!q.attach(&mut b.set, b.h));
    assert!(q.attach(&mut fixed, h));
    assert!(!q.attach(&mut fixed, h));
    assert_eq!(fixed.len(), 1);
    assert!(!fixed.has_room());
    assert!(fixed.try_get::<Socket>(h).is_none());
    assert!(fixed.try_remove(h).is_none());
    assert!(fixed.try_add(Socket::new(8, 8)).is_err());
    assert!(fixed.iter().next().is_none());
    assert!(!q.restore(&mut a.iface, &mut b.set));
    assert!(!q.restore(&mut b.iface, &mut fixed));
    assert!(q.restore(&mut a.iface, &mut fixed));
    assert!(fixed.contains(h));
    assert_eq!(fixed.get::<Socket>(h).state(), State::Established);
    assert!(q.socket(h).is_none());
    fixed.remove(h);
    let next = fixed.add(Socket::new(0, 0));
    assert_eq!(h.slot(), next.slot());
    assert_ne!(h, next);
    assert!(!q.attach(&mut fixed, h));
    assert!(!q.attach(&mut fixed, next));
    assert!(fixed.contains(next));
}

#[test]
fn bounded_insert_returns_the_original_socket_and_stale_cleanup_is_harmless() {
    let mut slots = [SocketStorage::EMPTY];
    let mut set = SocketSet::new(&mut slots[..]);
    let first = set.try_add(Socket::new(8, 8)).unwrap();
    let mut listener = Socket::new(2048, 1024);
    listener.listen(4040).unwrap();
    let retry = set.try_add(listener).unwrap_err();
    assert!(retry.is_listening());
    assert_eq!(retry.listen_endpoint().port, 4040);
    assert_eq!(set.len(), 1);
    assert!(set.try_remove(first).is_some());
    assert!(set.try_remove(first).is_none());
    let next = set.try_add(retry).unwrap();
    assert_eq!(first.slot(), next.slot());
    assert_ne!(first, next);
    assert!(set.try_remove(first).is_none());
    assert!(set.get::<Socket>(next).is_listening());
    assert!(set.try_remove(next).is_some());
    assert!(set.is_empty());
}

#[test]
fn queue_preserves_unacknowledged_bytes_deadline_readiness_and_counters() {
    for v6 in [false, true] {
        let (mut a, mut b) = connected(v6, 65536);
        let now = Instant::from_millis(10);
        b.iface.drain_tcp_ready().for_each(drop);
        let before = a.iface.transport_counters();
        let mut tx = queue(&mut a, 1);
        let mut rx = queue(&mut b, 16);
        let mss = tx.socket(a.h).unwrap().send_mss();
        let data: Vec<_> = (0..3 * mss).map(|i| (i % 251) as u8).collect();
        assert_eq!(tx.socket(a.h).unwrap().send_slice(&data), Ok(data.len()));
        assert_eq!(tx.poll_at(now), Some(now));
        assert!(tx.poll(now).blocked);
        assert!(!tx.restore(&mut a.iface, &mut a.set));
        assert_eq!(tx.transmit_batch(&mut b.link.rx), 2);
        assert!(!tx.poll(now).blocked);
        assert_eq!(tx.transmit_batch(&mut b.link.rx), 1);
        let due = tx.poll_at(now).unwrap();
        assert!(due > now);
        assert!(a.deadline(10).is_none());
        for packet in b.link.rx.drain(..) {
            rx.receive(now, packet).unwrap();
        }
        assert!(!rx.restore(&mut b.iface, &mut b.set));
        assert_eq!(rx.poll_at(now), Some(now));
        rx.poll(now);
        // Lose the cumulative ACK. The original table must own the repair.
        let mut lost = VecDeque::new();
        assert!(rx.transmit_batch(&mut lost) > 0);
        assert!(tx.restore(&mut a.iface, &mut a.set));
        assert!(rx.restore(&mut b.iface, &mut b.set));
        assert_eq!(b.iface.drain_tcp_ready().collect::<Vec<_>>(), [b.h]);
        assert_eq!(b.socket().peek(data.len()).unwrap(), data);
        assert_eq!(b.socket().receive_timestamp(data.len()), Some(77));
        assert_eq!(a.deadline(10), Some(due.total_millis()));
        assert_eq!(
            a.iface.transport_counters().orig_data_sent - before.orig_data_sent,
            3
        );
        a.send(&mut b, due.total_millis());
        assert!(!b.link.rx.is_empty());
        b.send(&mut a, due.total_millis() + 1);
        a.poll(due.total_millis() + 2);
        assert_eq!(a.socket().send_queue(), 0);
        assert_eq!(b.socket().recv_queue(), data.len());
    }
}

#[test]
fn no_transmit_credit_keeps_both_receivers_live_and_pending_data_unsent() {
    for v6 in [false, true] {
        let (mut a, mut b) = connected(v6, 65536);
        let now = Instant::from_millis(10);
        let mut left = queue(&mut a, 32);
        let mut right = queue(&mut b, 32);
        let data = vec![7; left.socket(a.h).unwrap().send_mss() * 4];
        let mut ab = VecDeque::new();
        let mut ba = VecDeque::new();
        for (q, h, tx) in [(&mut left, a.h, &mut ab), (&mut right, b.h, &mut ba)] {
            q.socket(h).unwrap().send_slice(&data).unwrap();
            assert!(q.poll_with_credit(now, 1).blocked);
            assert_eq!(q.transmit_batch(tx), 1);
        }
        for (q, h, rx) in [(&mut left, a.h, &mut ba), (&mut right, b.h, &mut ab)] {
            q.receive(now, rx.pop_front().unwrap()).unwrap();
            let p = q.poll_with_credit(now, 0);
            assert!(p.blocked);
            assert_eq!(p.received, 1);
            assert_eq!(p.transmitted, 0);
            assert_eq!(q.transmit_batch(rx), 0);
            assert_eq!(q.socket(h).unwrap().recv_queue(), data.len() / 4);
            assert_eq!(q.poll_at(now), Some(now));
            q.poll_with_credit(now, 2);
            assert_eq!(q.transmit_batch(rx), 2);
            assert_eq!(segment(&rx[0]).payload.len(), data.len() / 4);
        }
        assert!(left.restore(&mut a.iface, &mut a.set));
        assert!(right.restore(&mut b.iface, &mut b.set));
        for side in [&mut a, &mut b] {
            assert_eq!(side.iface.transport_counters().orig_data_sent, 3);
            side.poll(11);
            assert_eq!(side.iface.transport_counters().orig_data_sent, 4);
        }
    }
}

#[test]
fn queue_rejects_foreign_control_and_fragment_traffic_and_validates_input() {
    let (mut a, mut b) = connected(false, 65536);
    let now = Instant::from_millis(10);
    let mut rx = queue(&mut b, 8);
    a.socket().send_slice(&[4; 500]).unwrap();
    a.send(&mut b, 10);
    let packet = b.link.rx.pop_front().unwrap();
    let mut bad = packet.clone();
    bad.0[45] ^= 1;
    rx.receive(now, bad).unwrap();
    rx.poll(now);
    assert_eq!(rx.socket(b.h).unwrap().recv_queue(), 0);
    for byte in [6, 16, 22] {
        let mut other = packet.clone();
        other.0[byte] ^= 1;
        assert_eq!(rx.receive(now, other.clone()), Err(other));
    }
    rx.receive(now, packet).unwrap();
    rx.poll(now);
    rx.transmit_batch(&mut a.link.rx);
    a.socket().close();
    a.send(&mut b, 11);
    let fin = b.link.rx.pop_front().unwrap();
    assert!(segment(&fin).has(FIN));
    assert!(!rx.receive_slice(now, &fin.0, fin.1));
    assert_eq!(rx.receive(now, fin.clone()), Err(fin.clone()));
    assert!(rx.restore(&mut b.iface, &mut b.set));
    b.link.rx.push_back(fin);
    b.poll(12);
    assert_eq!(b.socket().state(), State::CloseWait);
    assert_eq!(b.socket().recv_queue(), 500);
}

fn two_streams() -> (Side, Side, Side, SocketHandle) {
    let (mut a, first) = connected(false, 65536);
    let peer = "10.0.0.2:4001".parse().unwrap();
    let mut b = Side::new(peer, None, 65536);
    let mut second = Socket::new(65536, 65536);
    second
        .connect(
            a.iface.context(),
            peer,
            "10.0.0.1:3001".parse::<SocketAddr>().unwrap(),
        )
        .unwrap();
    let h = a.set.add(second);
    a.send(&mut b, 6);
    b.send(&mut a, 7);
    a.send(&mut b, 8);
    b.poll(9);
    assert_eq!(a.set.get::<Socket>(h).state(), State::Established);
    b.socket().leave_accept_queue();
    (a, first, b, h)
}

#[test]
fn a_stalled_private_queue_never_spends_another_queues_credit() {
    use trames_tcpip_core::iface::TcpIngress;
    let (mut a, mut b, mut c, h) = two_streams();
    let mut left = queue(&mut a, 1);
    let mut right = TcpQueue::new(&mut a.iface, &mut a.set, 1500, 1);
    assert!(right.attach(&mut a.set, h));
    left.set_tcp_offload(65512);
    for (peer, byte) in [(&mut b, 5), (&mut c, 9)] {
        peer.link.gso = 65512;
        peer.socket().send_slice(&[byte; 8000]).unwrap();
        peer.poll(10);
        assert_eq!(peer.link.tx.len(), 1);
    }
    let now = Instant::from_millis(11);
    let (p, m) = b.link.tx.pop_front().unwrap();
    assert!(left.receive_direct(now, TcpIngress::parse(&p, m).unwrap()));
    assert!(left.poll_with_credit(now, 0).blocked);
    assert_eq!(left.transmit_batch(&mut b.link.rx), 0);
    let (p, m) = c.link.tx.pop_front().unwrap();
    let second = || TcpIngress::parse(&p, m).unwrap();
    assert!(!left.receive_direct(now, second()));
    assert!(!right.receive_direct(now, second()));
    right.set_tcp_offload(65512);
    assert!(right.receive_direct(now, second()));
    assert_eq!(right.poll_with_credit(now, 1).transmitted, 1);
    assert_eq!(right.transmit_batch(&mut c.link.rx), 1);
    c.poll(12);
    assert_eq!(c.socket().send_queue(), 0);
    assert_eq!(b.socket().send_queue(), 8000);
    assert!(right.restore(&mut a.iface, &mut a.set));
    assert_eq!(a.set.get_mut::<Socket>(h).peek(8000).unwrap(), [9; 8000]);
    assert_eq!(left.poll_with_credit(now, 1).transmitted, 1);
    assert_eq!(left.transmit_batch(&mut b.link.rx), 1);
    b.poll(12);
    assert_eq!(b.socket().send_queue(), 0);
    assert!(left.restore(&mut a.iface, &mut a.set));
    assert_eq!(a.socket().peek(8000).unwrap(), [5; 8000]);
}

#[test]
fn queues_share_ipv4_identifiers_and_keep_independent_deadlines() {
    let (mut a, _, _, h) = two_streams();
    let mut one = queue(&mut a, 8);
    let mut two = TcpQueue::new(&mut a.iface, &mut a.set, 1500, 8);
    assert!(two.attach(&mut a.set, h));
    let next = a.set.add(Socket::new(0, 0));
    assert_ne!(next.slot(), a.h.slot());
    assert_ne!(next.slot(), h.slot());
    let now = Instant::from_millis(10);
    let mut output = VecDeque::new();
    one.socket(a.h).unwrap().send_slice(b"one").unwrap();
    one.poll(now);
    assert_eq!(one.transmit_batch(&mut output), 1);
    assert!(one.poll_at(now).is_some());
    assert_eq!(two.poll_at(now), None);
    two.socket(h).unwrap().send_slice(b"two").unwrap();
    two.poll(now);
    assert_eq!(two.transmit_batch(&mut output), 1);
    assert!(two.restore(&mut a.iface, &mut a.set));
    assert!(!a.set.contains(a.h));
    a.set.get_mut::<Socket>(h).set_nagle_enabled(false);
    a.set.get_mut::<Socket>(h).send_slice(b"again").unwrap();
    a.poll(11);
    output.append(&mut a.link.tx);
    assert_eq!(output.len(), 3);
    let ids: Vec<_> = output
        .iter()
        .map(|p| IpPacket::parse(&p.0).unwrap().header.id)
        .collect();
    assert_eq!(ids[0].wrapping_add(1), ids[1]);
    assert_eq!(ids[1].wrapping_add(1), ids[2]);
    assert!(one.restore(&mut a.iface, &mut a.set));
}

#[test]
#[cfg(not(target_family = "wasm"))]
fn workers_drain_original_read_edges_and_emit_distinct_ids_concurrently() {
    let (mut a, mut b, mut c, h) = two_streams();
    a.set.get_mut::<Socket>(h).observe_io(Some(h));
    a.iface.drain_tcp_ready().for_each(drop);
    let mut left = queue(&mut a, 32);
    let mut right = TcpQueue::new(&mut a.iface, &mut a.set, 1500, 32);
    assert!(right.attach(&mut a.set, h));
    let barrier = std::sync::Barrier::new(2);
    let run = |q: &mut TcpQueue, id, side: &mut Side, byte| {
        let data = vec![byte; 6 * side.socket().send_mss()];
        barrier.wait();
        side.socket().send_slice(&data).unwrap();
        side.poll(10);
        let now = Instant::from_millis(11);
        for frame in side.link.tx.drain(..) {
            q.receive(now, frame).unwrap();
        }
        q.poll(now);
        assert_eq!(q.drain_ready().collect::<Vec<_>>(), [id]);
        let s = q.socket(id).unwrap();
        assert_eq!(s.recv_queue(), data.len());
        assert!(s.peek(data.len()).unwrap() == data);
        assert_eq!(s.send_slice(&data), Ok(data.len()));
        q.poll(now);
        let mut frames = VecDeque::new();
        assert!(q.transmit_batch(&mut frames) > 1);
        frames
    };
    let (mut x, y) = std::thread::scope(|scope| {
        let worker = scope.spawn(|| run(&mut left, a.h, &mut b, 1));
        let y = run(&mut right, h, &mut c, 2);
        (worker.join().unwrap(), y)
    });
    x.extend(y);
    let ids: std::collections::BTreeSet<_> = x
        .iter()
        .map(|p| IpPacket::parse(&p.0).unwrap().header.id)
        .collect();
    assert_eq!(ids.len(), x.len());
    assert!(right.restore(&mut a.iface, &mut a.set));
    assert!(left.restore(&mut a.iface, &mut a.set));
    assert_eq!(a.socket().peek(1).unwrap(), [1]);
    assert_eq!(a.set.get_mut::<Socket>(h).peek(1).unwrap(), [2]);
}
#[test]
fn compaction_retains_loaned_slots_and_rejects_all_retired_handles() {
    let (mut a, mut b) = connected(false, 65536);
    let mut q = queue(&mut a, 4);
    let old = (0..384)
        .map(|_| a.set.add(Socket::new(8, 8)))
        .collect::<Vec<_>>();
    let keep = old[11];
    for &h in &old {
        if h != keep {
            assert!(a.set.try_remove(h).is_some());
        }
    }
    a.set.shrink_to_fit();
    assert_eq!(a.set.len(), 2);
    assert!(a.set.try_remove(*old.last().unwrap()).is_none());
    assert!(a.set.capacity() > keep.slot() && a.set.capacity() < old.len());
    assert!(a.set.contains(keep));
    a.set.remove(keep);
    a.set.shrink_to_fit();
    assert_eq!(a.set.len(), 1);
    assert!(q.restore(&mut a.iface, &mut a.set));
    a.socket().send_slice(b"active").unwrap();
    a.send(&mut b, 8);
    b.poll(9);
    assert_eq!(b.socket().peek(9).unwrap(), b"active");
    for &retired in &old {
        let current = a.set.add(Socket::new(8, 8));
        assert_eq!(retired.slot(), current.slot());
        assert!(a.set.try_get_mut::<Socket>(retired).is_none());
    }
    let handles = a.set.iter().map(|(h, _)| h).collect::<Vec<_>>();
    for h in handles {
        a.set.remove(h);
    }
    a.set.shrink_to_fit();
    assert_eq!(a.set.capacity(), 0);
    let next = a.set.add(Socket::new(8, 8));
    assert_eq!(a.h.slot(), next.slot());
    assert!(!a.set.contains(a.h));
}

#[test]
fn borrowed_storage_keeps_its_capacity_and_generation_history() {
    let mut slots = [const { SocketStorage::EMPTY }; 3];
    let first;
    {
        let mut set = SocketSet::new(&mut slots[..]);
        first = set.add(Socket::new(1, 1));
        set.remove(first);
        set.shrink_to_fit();
        assert_eq!(set.capacity(), 3);
    }
    let mut set = SocketSet::new(&mut slots[..]);
    for _ in 0..3 {
        set.add(Socket::new(1, 1));
    }
    assert!(!set.contains(first));
    assert!(!set.has_room());
}

#[test]
fn limits_count_loans_and_snapshots_follow_the_owner() {
    use trames_tcpip_core::iface::QueueError;
    let (mut a, mut b) = connected(false, 4096);
    let mut q = TcpQueue::new(&mut a.iface, &mut a.set, 1500, 2);
    let other = a.set.add(Socket::new(32, 16));
    a.set.set_socket_limit(Some(2));
    a.socket().send_slice(b"123").unwrap();
    let usage = a.set.resources();
    assert_eq!(
        (usage.resident, usage.tcp_sockets, usage.reserved),
        (2, 2, 0)
    );
    assert_eq!(usage.tcp_receive.limit_bytes, 4096 + 32);
    assert_eq!(usage.tcp_send.queued_bytes, 3);
    assert!(usage.tcp_send.allocated_bytes >= 3);
    assert_eq!(q.try_attach(&mut b.set, b.h), Err(QueueError::WrongTable));
    assert_eq!(q.try_attach(&mut a.set, other), Err(QueueError::Ineligible));
    q.try_attach(&mut a.set, a.h).unwrap();
    assert_eq!(q.try_attach(&mut a.set, a.h), Err(QueueError::Unavailable));
    assert_eq!(q.len(), 1);
    let parent = a.set.resources();
    assert_eq!((parent.resident, parent.reserved), (1, 1));
    assert_eq!(parent.tcp_send.limit_bytes, 16);
    assert_eq!(parent.tcp_send.queued_bytes, 0);
    assert_eq!(q.resources().tcp_send.queued_bytes, 3);
    assert_eq!(
        q.resources().tcp_send.allocated_bytes,
        usage.tcp_send.allocated_bytes
    );
    assert!(!a.set.has_room());
    a.set.set_socket_limit(Some(0));
    assert_eq!(
        q.try_restore(&mut b.iface, &mut a.set),
        Err(QueueError::WrongInterface)
    );
    assert_eq!(
        q.try_restore(&mut a.iface, &mut b.set),
        Err(QueueError::WrongTable)
    );
    q.try_restore(&mut a.iface, &mut a.set).unwrap();
    assert!(q.is_empty());
    assert_eq!(a.set.resources(), usage);
    assert!(!a.set.has_room());
    assert_eq!(a.socket().send_queue(), 3);
    a.set.remove(other);
    a.set.set_socket_limit(Some(2));
    assert!(a.set.try_add(Socket::new(4, 4)).is_ok());
}

#[test]
fn discarding_pending_io_retires_only_the_correct_queues_handles() {
    use trames_tcpip_core::iface::QueueError;
    let (mut a, mut b, _, h) = two_streams();
    a.set.set_socket_limit(Some(2));
    let mut left = queue(&mut a, 1);
    let mut right = TcpQueue::new(&mut a.iface, &mut a.set, 1500, 8);
    right.try_attach(&mut a.set, h).unwrap();
    left.socket(a.h).unwrap().send_slice(b"pending").unwrap();
    left.poll(Instant::from_millis(10));
    assert_eq!(
        left.try_restore(&mut a.iface, &mut a.set),
        Err(QueueError::PendingOutput)
    );
    let left = left.discard(&mut b.set).err().unwrap();
    assert_eq!(left.resources().tcp_send.queued_bytes, 7);
    assert!(b.set.contains(b.h));
    assert_eq!(a.set.resources().reserved, 2);
    assert_eq!(left.discard(&mut a.set).ok(), Some(1));
    a.set.shrink_to_fit();
    let replacement = a.set.try_add(Socket::new(32, 32)).unwrap();
    assert_eq!(replacement.slot(), a.h.slot());
    assert_ne!(replacement, a.h);
    assert!(a.set.try_remove(a.h).is_none());
    assert!(!a.set.has_room());
    assert_eq!(a.set.resources().reserved, 1);
    right.try_restore(&mut a.iface, &mut a.set).unwrap();
    assert!(a.set.contains(h));
    assert_eq!(a.set.resources().reserved, 0);
}

#[test]
fn failed_handoff_preserves_pending_input_and_receive_allocations() {
    use trames_tcpip_core::iface::QueueError;
    let (mut a, mut b) = connected(true, 65536);
    let now = Instant::from_millis(11);
    let mut q = queue(&mut b, 4);
    let mss = a.socket().send_mss();
    a.socket().send_slice(&vec![1; 2 * mss]).unwrap();
    a.send(&mut b, 10);
    q.receive(now, b.link.rx.pop_back().unwrap()).unwrap();
    assert_eq!(
        q.try_restore(&mut b.iface, &mut b.set),
        Err(QueueError::PendingInput)
    );
    assert_eq!(q.poll(now).received, 1);
    let gap = q.resources().tcp_receive;
    assert_eq!(gap.queued_bytes, 0);
    assert!(gap.allocated_bytes >= mss);
    q.receive(now, b.link.rx.pop_front().unwrap()).unwrap();
    q.poll(now);
    q.transmit_batch(&mut a.link.rx);
    let before = q.resources();
    assert_eq!(before.tcp_receive.queued_bytes, 2 * mss);
    q.try_restore(&mut b.iface, &mut b.set).unwrap();
    assert_eq!(before, b.set.resources());
    assert_eq!(b.socket().peek(2 * mss).unwrap(), vec![1; 2 * mss]);
}

#[test]
fn abandoned_slots_require_the_last_queue_to_be_gone() {
    let (mut a, _) = connected(false, 4096);
    let old = a.h;
    let live = a.set.add(Socket::new(1024, 1024));
    let spare = a.set.add(Socket::new(16, 16));
    a.set.remove(spare);
    let queue = queue(&mut a, 2);
    let empty = TcpQueue::new(&mut a.iface, &mut a.set, 1500, 2);
    assert_eq!(a.set.reclaim_abandoned_tcp(), None);
    drop(queue);
    assert_eq!(a.set.reclaim_abandoned_tcp(), None);
    drop(empty);
    assert_eq!(a.set.reclaim_abandoned_tcp(), Some(1));
    assert_eq!(a.set.reclaim_abandoned_tcp(), Some(0));
    assert_eq!(a.set.len(), 1);
    assert!(a.set.contains(live));
    let replacement = a.set.add(Socket::new(64, 64));
    assert_eq!(old.slot(), replacement.slot());
    assert!(!a.set.contains(old));
}
