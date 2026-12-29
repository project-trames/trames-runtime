use super::*;
use trames_tcpip_core::{iface::TcpIngress, socket::raw};

fn deliver(b: &mut Side, frame: &Frame, ms: u64) -> bool {
    b.iface.receive_tcp(
        Instant::from_millis(ms),
        &mut b.set,
        TcpIngress::parse(&frame.0, frame.1).unwrap(),
    )
}

#[test]
fn checked_ingress_preserves_sequence_ack_and_device_ownership() {
    for v6 in [false, true] {
        let (mut a, mut b) = connected(v6, 65536);
        let before = b.iface.transport_counters().in_segs;
        let mss = a.socket().send_mss();
        let data: Vec<_> = (0..3 * mss + 27).map(|n| (n % 251) as u8).collect();
        a.socket().set_nagle_enabled(false);
        a.socket().send_slice(&data).unwrap();
        a.send(&mut b, 10);
        let mut frames = std::mem::take(&mut b.link.rx);
        assert_eq!(frames.len(), 4);
        b.socket().set_bind_priority(7, 0, true);
        assert!(!deliver(&mut b, &frames[0], 11));
        for f in &mut frames {
            f.1.ingress_index = 7;
        }
        b.iface.drain_tcp_ready().for_each(drop);
        for i in [1, 1, 3, 0, 2] {
            assert!(deliver(&mut b, &frames[i], 11));
        }
        assert_eq!(b.iface.transport_counters().in_segs - before, 5);
        assert!(b.iface.drain_tcp_ready().any(|h| h == b.h));
        assert_eq!(b.deadline(11), Some(11));
        assert_eq!(b.socket().peek(data.len()).unwrap(), data);
        b.send(&mut a, 11);
        while let Some(f) = a.link.rx.pop_front() {
            assert!(deliver(&mut a, &f, 12));
        }
        assert_eq!(a.socket().send_queue(), 0);
        a.socket().close();
        a.send(&mut b, 13);
        let fin = b.link.rx.front().unwrap();
        assert!(segment(fin).has(FIN));
        assert!(TcpIngress::parse(&fin.0, fin.1).is_err());
    }
}

#[test]
fn borrowed_aggregate_rechecks_observers_and_rejects_damaged_records() {
    use std::sync::Arc;
    #[derive(Debug)]
    struct DropData;
    impl trames_tcpip_core::socket::ReceiveFilter for DropData {
        fn keep(&self, _: &[u8]) -> usize {
            0
        }
    }
    for v6 in [false, true] {
        let (mut a, mut b) = connected(v6, 65536);
        let before = b.iface.transport_counters().in_segs;
        let mss = a.socket().send_mss();
        let data = vec![0x53; 4 * mss + 43];
        a.link.gso = 65535;
        a.socket().set_nagle_enabled(false);
        a.socket().send_slice(&data).unwrap();
        a.send(&mut b, 10);
        assert_eq!(b.link.rx.len(), 1);
        let mut f = b.link.rx.pop_front().unwrap();
        let record = TcpIngress::parse(&f.0, f.1).unwrap();
        assert_eq!(record.source(), a.socket().local_endpoint().unwrap());
        assert_eq!(record.destination(), b.socket().local_endpoint().unwrap());
        assert_eq!(record.segments(), 5);
        // Registration after validation must still force normal polling.
        let observer = b.set.add(raw::Socket::new(v6, 6, 16, 65535));
        assert!(
            !b.iface
                .receive_tcp(Instant::from_millis(11), &mut b.set, record)
        );
        b.set.remove(observer);
        b.socket().set_receive_filter(Some(Arc::new(DropData)));
        assert!(!deliver(&mut b, &f, 11));
        b.socket().set_receive_filter(None);
        assert_eq!(b.iface.transport_counters().in_segs, before);
        for i in [10, f.0.len() - 1] {
            f.0[i] ^= 1;
            assert!(TcpIngress::parse(&f.0, f.1).is_err());
            f.0[i] ^= 1;
        }
        for size in [1, u16::MAX] {
            assert!(
                TcpIngress::parse(
                    &f.0,
                    PacketMeta {
                        tcp_segment_size: size,
                        ..f.1
                    }
                )
                .is_err()
            );
        }
        assert!(
            TcpIngress::parse(
                &f.0,
                PacketMeta {
                    udp_segment_size: 17,
                    ..f.1
                }
            )
            .is_err()
        );
        f.0.push(0);
        assert!(TcpIngress::parse(&f.0, f.1).is_err());
        f.0.pop();
        assert!(deliver(&mut b, &f, 12));
        f.0.fill(0);
        assert_eq!(b.iface.transport_counters().in_segs - before, 5);
        assert_eq!(b.socket().peek(data.len()).unwrap(), data);
        assert_eq!(b.socket().receive_timestamp(data.len()), Some(77));
        assert_eq!(b.deadline(12), Some(12));
        b.send(&mut a, 12);
        a.poll(13);
        assert_eq!(a.socket().send_queue(), 0);
    }
}
#[test]
fn checked_borrow_cannot_skip_split_input_or_a_replaced_socket() {
    for v6 in [false, true] {
        let (mut a, mut b) = connected(v6, 65536);
        let local = b.socket().local_endpoint().unwrap();
        let mss = a.socket().send_mss();
        a.link.gso = 65535;
        a.socket().set_nagle_enabled(false);
        a.socket().send_slice(&vec![23; 4 * mss]).unwrap();
        a.send(&mut b, 10);
        a.socket().send_slice(&[42; 128]).unwrap();
        a.send(&mut b, 11);
        let later = b.link.rx.pop_back().unwrap();
        assert_eq!(b.link.rx.len(), 1);
        // Force the first aggregate to be materialized over several polls.
        b.iface = Side::with_config(
            local,
            None,
            65536,
            Config {
                batch: 1,
                ..Default::default()
            },
        )
        .iface;
        let raw = b.set.add(raw::Socket::new(v6, 6, 16, 65536));
        let now = Instant::from_millis(12);
        assert!(b.iface.poll(now, &mut b.link, &mut b.set).budget_exhausted);
        b.set.remove(raw);
        assert!(b.link.rx.is_empty());
        assert!(!deliver(&mut b, &later, 12));
        for _ in 0..16 {
            if !b.iface.poll(now, &mut b.link, &mut b.set).budget_exhausted {
                break;
            }
        }
        assert_eq!(b.socket().recv_queue(), 4 * mss);
        assert!(deliver(&mut b, &later, 13));
        assert_eq!(b.socket().recv_queue(), 4 * mss + 128);
        let record = TcpIngress::parse(&later.0, later.1).unwrap();
        b.set.remove(b.h);
        let replacement = b.set.add(Socket::new(4096, 4096));
        assert_ne!(replacement, b.h);
        assert!(
            !b.iface
                .receive_tcp(Instant::from_millis(14), &mut b.set, record)
        );
        assert_eq!(b.set.get::<Socket>(replacement).recv_queue(), 0);
    }
}
// Same borrowed driver buffer on both paths. Time receiver input and ACK
// production only. Send, application reads and byte checks are outside it.
#[test]
#[ignore = "wall-clock timing, run alone in release mode"]
fn borrowed_receive_cost() {
    use std::time::Instant as Clock;
    for v6 in [false, true] {
        for gso in [false, true] {
            for pass in 0..6 {
                for direct in [pass % 2 == 0, pass % 2 != 0] {
                    let (mut a, mut b) = connected(v6, 256 * 1024);
                    a.socket().set_congestion_control(CongestionControl::None);
                    a.socket().set_nagle_enabled(false);
                    b.socket().set_ack_delay(None);
                    let size = if gso {
                        a.link.gso = 65535;
                        60 * 1024
                    } else {
                        a.socket().send_mss()
                    };
                    let mut data: Vec<_> = (0..size).map(|i| (i % 251) as u8).collect();
                    let mut out = vec![0; size];
                    let mut elapsed = Duration::ZERO;
                    let iterations = if gso { 4096 } else { 65536 };
                    for i in 0..iterations + 32 {
                        data[0] = i as u8;
                        data[size - 1] = !(i as u8);
                        let ms = i as u64 + 10;
                        let now = Instant::from_millis(ms);
                        assert_eq!(a.socket().send_slice(&data).unwrap(), size);
                        a.poll(ms);
                        assert_eq!(a.link.tx.len(), 1);
                        let start = Clock::now();
                        for frame in &a.link.tx {
                            if direct {
                                assert!(deliver(&mut b, frame, ms));
                            } else {
                                b.link.rx.push_back(frame.clone());
                            }
                        }
                        b.poll_at(now);
                        let total = start.elapsed();
                        if i >= 32 {
                            elapsed += total;
                        }
                        a.link.tx.clear();
                        assert_eq!(b.socket().recv_slice(&mut out).unwrap(), size);
                        assert_eq!(out, data);
                        assert!(!b.link.tx.is_empty());
                        a.link.rx.append(&mut b.link.tx);
                        a.poll(ms);
                        assert_eq!(a.socket().send_queue(), 0);
                    }
                    println!(
                        "ingress,{v6},{size},{pass},{direct},{iterations},{}",
                        elapsed.as_nanos()
                    );
                }
            }
        }
    }
}
