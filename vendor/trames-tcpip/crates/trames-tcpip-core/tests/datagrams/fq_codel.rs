use super::*;
use std::num::NonZeroUsize;
use trames_tcpip_core::{
    device::{
        Packet,
        fq_codel::{Config as QueueConfig, FqCodel, mark_ce},
    },
    iface::QueueMap,
    time::Duration,
    wire::{
        ip::{IpHeader, UDP},
        transport::{self, Udp},
    },
};

fn packet(v6: bool, port: u16, len: usize, id: u32, class: u8) -> Packet {
    let (a, b) = pairs()[usize::from(v6)];
    let mut h = IpHeader::new(a.ip(), b.ip(), UDP);
    h.id = id as u16;
    if v6 {
        h.flow_label = 0xabcde;
    }
    h.traffic_class = class;
    let mut ip = vec![0; len];
    h.emit(&mut ip, len - h.size()).unwrap();
    let data = vec![id as u8; len - h.size() - 8];
    Udp {
        src_port: port,
        dst_port: b.port(),
        payload: &data,
    }
    .emit(h.source, h.destination, &mut ip[h.size()..])
    .unwrap();
    (
        ip,
        PacketMeta {
            mark: id,
            traffic_class: class,
            ..Default::default()
        },
    )
}
fn item(port: u16, len: usize, id: u32) -> Packet {
    packet(false, port, len, id, 0)
}
fn two(cfg: QueueConfig) -> (u16, u16) {
    let map = QueueMap::new(NonZeroUsize::new(cfg.flows.into()).unwrap(), cfg.seed);
    let key = |port| map.packet(&item(port, 100, 0).0).unwrap();
    (3000, (3001..4000).find(|&n| key(n) != key(3000)).unwrap())
}
fn take(q: &mut FqCodel, ms: u64) -> u32 {
    q.dequeue(Instant::from_millis(ms)).unwrap().1.mark
}

#[test]
fn reject_unusable_clocks_and_budgets() {
    let cfg = QueueConfig::default();
    for bad in [
        QueueConfig { flows: 0, ..cfg },
        QueueConfig { quantum: 0, ..cfg },
        QueueConfig { mtu: 0, ..cfg },
        QueueConfig {
            packet_limit: 0,
            ..cfg
        },
        QueueConfig {
            byte_limit: 0,
            ..cfg
        },
        QueueConfig {
            target: Duration::ZERO,
            ..cfg
        },
        QueueConfig {
            interval: cfg.target,
            ..cfg
        },
        QueueConfig {
            interval: Duration::MAX,
            ..cfg
        },
    ] {
        assert!(FqCodel::<Packet>::new(bad).is_err());
    }
}

#[test]
fn sparse_traffic_wins_service_without_starving_a_backlog() {
    let cfg = QueueConfig {
        quantum: 200,
        ..Default::default()
    };
    let (a, b) = two(cfg);
    let mut q = FqCodel::new(cfg).unwrap();
    for i in 0..6 {
        q.enqueue(NOW, item(a, 200, i));
    }
    assert_eq!(take(&mut q, 0), 0);
    q.enqueue(NOW, item(b, 64, 80));
    assert_eq!(take(&mut q, 0), 80);
    assert_eq!(take(&mut q, 0), 1);
    // The empty new queue is still listed behind the bulk sender.
    q.enqueue(NOW, item(b, 64, 81));
    assert_eq!(take(&mut q, 0), 81);
    assert_eq!(take(&mut q, 0), 2);
    assert_eq!(take(&mut q, 0), 3);
    assert_eq!(take(&mut q, 0), 4);
    assert_eq!(take(&mut q, 0), 5);
    assert!(q.dequeue(NOW).is_none());
    assert_eq!((q.stats().transmitted, q.stats().bytes, q.len()), (8, 0, 0));
}

#[test]
fn byte_deficits_share_capacity_and_keep_fifo_on_collision() {
    let cfg = QueueConfig {
        quantum: 300,
        ..Default::default()
    };
    let (a, b) = two(cfg);
    for flows in [cfg.flows, 1] {
        let mut q = FqCodel::new(QueueConfig { flows, ..cfg }).unwrap();
        for i in 0..12 {
            q.enqueue(NOW, item(a, 100, i));
        }
        for i in 100..104 {
            q.enqueue(NOW, item(b, 300, i));
        }
        let order: Vec<_> = std::iter::from_fn(|| q.dequeue(NOW))
            .map(|(_, m)| m.mark)
            .collect();
        if flows == 1 {
            assert_eq!(order, (0..12).chain(100..104).collect::<Vec<_>>());
        } else {
            assert_eq!(
                order,
                [0, 1, 2, 100, 3, 4, 5, 101, 6, 7, 8, 102, 9, 10, 11, 103]
            );
        }
    }
}

#[test]
fn large_debts_are_paid_before_a_second_packet() {
    let cfg = QueueConfig {
        quantum: 1,
        ..Default::default()
    };
    let (a, b) = two(cfg);
    let mut q = FqCodel::new(cfg).unwrap();
    for i in 0..2 {
        q.enqueue(NOW, item(a, 65535, i));
    }
    for i in 11..14 {
        q.enqueue(NOW, item(b, 31000, i));
    }
    assert_eq!([(); 5].map(|_| take(&mut q, 0)), [0, 11, 12, 13, 1]);
}

#[test]
fn overlimit_drops_heads_from_the_largest_byte_queue() {
    let cfg = QueueConfig {
        packet_limit: 6,
        byte_limit: 1000,
        ..Default::default()
    };
    let (a, b) = two(cfg);
    let mut q = FqCodel::new(cfg).unwrap();
    for n in 0..4 {
        assert_eq!(q.enqueue(NOW, item(a, 240, n)), 0);
    }
    assert_eq!(q.enqueue(NOW, item(b, 60, 4)), 2);
    assert_eq!((q.len(), q.stats().bytes), (3, 540));
    for i in 5..8 {
        q.enqueue(NOW, item(b, 60, i));
    }
    assert_eq!(q.enqueue(NOW, item(b, 60, 8)), 1);
    assert_eq!(q.enqueue(NOW, item(b, 1200, 9)), 1);
    assert_eq!(
        (q.len(), q.stats().bytes, q.stats().dropped_limit),
        (6, 540, 4)
    );
    assert_eq!([(); 6].map(|_| take(&mut q, 0)), [3, 4, 5, 6, 7, 8]);
    assert!(q.is_empty());
}

#[test]
fn sustained_sojourn_triggers_codel_but_a_transient_or_last_mtu_does_not() {
    let mut q = FqCodel::new(QueueConfig {
        mtu: 100,
        ..Default::default()
    })
    .unwrap();
    for n in 0..10 {
        q.enqueue(NOW, item(123, 100, n));
    }
    assert_eq!(take(&mut q, 4), 0);
    assert_eq!(take(&mut q, 5), 1);
    assert_eq!(take(&mut q, 104), 2);
    assert_eq!(take(&mut q, 105), 4);
    assert_eq!(take(&mut q, 204), 5);
    assert_eq!(take(&mut q, 205), 7);
    assert_eq!(take(&mut q, 500), 8);
    assert_eq!(take(&mut q, 800), 9);
    assert_eq!(q.stats().dropped_codel, 2);
    assert_eq!(q.stats().transmitted, 8);
    assert_eq!(q.stats().bytes, 0);
    for n in 10..18 {
        q.enqueue(Instant::from_millis(900), item(123, 100, n));
    }
    assert_eq!(take(&mut q, 1200), 10);
    assert_eq!(take(&mut q, 1300), 12);
    // A late poll can require multiple signals, down to the last MTU.
    assert_eq!(take(&mut q, 1800), 16);
    assert_eq!(take(&mut q, 1800), 17);
    assert_eq!(q.stats().dropped_codel, 6);
}
#[test]
fn ce_marking_preserves_dscp_flow_label_checksums_and_not_ect() {
    for v6 in [false, true] {
        for ecn in 0..4 {
            let (mut bytes, _) = packet(v6, 123, 99, 1, 0xb0 | ecn);
            let before = bytes.clone();
            assert_eq!(mark_ce(&mut bytes), ecn != 0);
            if ecn == 0 {
                assert_eq!(bytes, before);
                continue;
            }
            let p = IpPacket::parse(&bytes).unwrap();
            assert!(p.valid_checksum());
            assert_eq!(p.header.traffic_class, 0xb3);
            assert_eq!(p.header.flow_label, if v6 { 0xabcde } else { 0 });
            assert_eq!(p.payload, IpPacket::parse(&before).unwrap().payload);
            assert!(transport::valid_checksum(
                p.header.source,
                p.header.destination,
                UDP,
                p.payload
            ));
        }
    }
    let (mut bad, _) = packet(false, 123, 100, 1, 2);
    bad[10] ^= 8;
    let saved = bad.clone();
    assert!(!mark_ce(&mut bad));
    assert_eq!(bad, saved);
    assert!(!mark_ce(&mut []));
}

#[test]
fn ecn_and_delay_are_per_bucket_with_a_drop_fallback() {
    for ecn in [false, true] {
        let cfg = QueueConfig {
            mtu: 100,
            ecn,
            quantum: 100,
            ..Default::default()
        };
        let (a, b) = two(cfg);
        let mut q = FqCodel::new(cfg).unwrap();
        for n in 0..8 {
            q.enqueue(NOW, packet(false, a, 100, n, 2));
        }
        assert_eq!(take(&mut q, 7), 0);
        q.enqueue(NOW, packet(false, b, 100, 100, 2));
        assert_eq!(take(&mut q, 107), 100);
        let (ip, meta) = q.dequeue(Instant::from_millis(107)).unwrap();
        assert_eq!(meta.mark, if ecn { 1 } else { 2 });
        assert_eq!(meta.traffic_class, if ecn { 3 } else { 2 });
        assert_eq!(
            IpPacket::parse(&ip).unwrap().header.traffic_class,
            meta.traffic_class
        );
        assert_eq!(
            (q.stats().marked, q.stats().dropped_codel),
            if ecn { (1, 0) } else { (0, 1) }
        );
    }
}

#[test]
fn blocked_head_retains_its_mark_priority_and_charge_across_pressure() {
    let cfg = QueueConfig {
        mtu: 100,
        quantum: 100,
        packet_limit: 6,
        ..Default::default()
    };
    let (a, b) = two(cfg);
    let mut q = FqCodel::new(cfg).unwrap();
    for n in 0..6 {
        q.enqueue(NOW, packet(false, a, 100, n, 2));
    }
    let mut link = Link {
        credit: 1,
        ..Default::default()
    };
    assert_eq!(q.drain(NOW, &mut link, 0).sent, 0);
    assert_eq!(q.drain(Instant::from_millis(10), &mut link, 1).sent, 1);
    assert!(q.drain(Instant::from_millis(110), &mut link, 5).blocked);
    assert!(q.drain(Instant::from_millis(500), &mut link, 5).blocked);
    assert_eq!((q.stats().marked, q.stats().bytes, q.len()), (1, 500, 5));
    q.enqueue(Instant::from_millis(510), item(b, 100, 10));
    assert_eq!(q.enqueue(Instant::from_millis(511), item(b, 100, 11)), 2);
    link.credit = 2;
    let out = q.drain(Instant::from_millis(512), &mut link, 2);
    assert!(!out.blocked);
    assert_eq!(out.sent, 2);
    assert_eq!(
        link.tx.iter().map(|p| p.1.mark).collect::<Vec<_>>(),
        [0, 1, 10]
    );
    assert_eq!(link.tx[1].1.traffic_class, 3);
    assert_eq!((q.stats().marked, q.stats().bytes, q.len()), (1, 300, 3));
}

#[test]
fn device_view_forces_wire_mtu_and_leaves_rx_live() {
    for (a, b) in pairs() {
        let mut q = FqCodel::new(QueueConfig::default()).unwrap();
        let mut link = Link {
            gso: 65535,
            credit: 8,
            ..Default::default()
        };
        link.rx.push_back(item(200, 100, 11));
        let mut set = SocketSet::new(vec![]);
        let mut tx = iface(a.ip());
        let mut sender = udp(a);
        sender
            .send_segmented_at(&vec![7; 2417], b, 1200, NOW, 1280)
            .unwrap();
        set.add(sender);
        {
            let mut port = q.egress(NOW, &mut link);
            assert_eq!(port.receive().unwrap().1.mark, 11);
            assert_eq!(port.udp_gso_max_size(a, b), 0);
            assert_eq!(tx.poll(NOW, &mut port, &mut set).transmitted, 3);
        }
        assert!(link.tx.is_empty());
        assert_eq!(q.drain(NOW, &mut link, 4).sent, 3);
        assert_eq!(
            link.tx
                .iter()
                .map(|(p, m)| {
                    assert_eq!(m.udp_segment_size, 0);
                    IpPacket::parse(p).unwrap().payload.len() - 8
                })
                .collect::<Vec<_>>(),
            [1200, 1200, 17]
        );
    }
}

#[test]
fn tagged_records_pay_for_every_header_and_bad_metadata_is_consumed() {
    let mut q = FqCodel::new(QueueConfig {
        byte_limit: 188,
        ..Default::default()
    })
    .unwrap();
    let mut group = item(123, 128, 0);
    group.1.udp_segment_size = 40;
    assert_eq!(q.enqueue(NOW, group.clone()), 0);
    assert_eq!(q.stats().bytes, 184);
    assert_eq!(q.dequeue(NOW).unwrap(), group);
    assert_eq!(q.stats().transmitted, 3);
    group.1.tcp_segment_size = 40;
    assert_eq!(q.enqueue(NOW, group), 1);
    assert_eq!(q.stats().dropped_invalid, 1);
    let mut too_big = item(123, 128, 1);
    too_big.1.udp_segment_size = 20;
    assert_eq!(q.enqueue(NOW, too_big), 5);
    assert_eq!(q.stats().dropped_limit, 5);
    assert!(q.is_empty());
}
#[test]
fn repeated_credit_changes_conserve_packets_across_collisions_and_evictions() {
    // Use a reproducible, uneven workload. Every dequeue is FIFO within
    // a flow, including after a marked retry or an overflow elsewhere.
    let mut state = 439u32;
    let mut draw = || {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        state
    };
    for buckets in [1, 7, 61] {
        let cfg = QueueConfig {
            flows: buckets,
            quantum: 317,
            packet_limit: 43,
            byte_limit: 16_000,
            mtu: 1280,
            ..Default::default()
        };
        let mut q = FqCodel::new(cfg).unwrap();
        let mut link = Link::default();
        let mut last = [0u32; 13];
        let mut time = 0;
        for seq in 1..=4000 {
            time += u64::from(draw() % 8000);
            let now = Instant::from_micros(time);
            let key = draw() % 13;
            let len = 64 + (draw() % 1417) as usize;
            q.enqueue(
                now,
                packet(key % 2 == 0, 4000 + key as u16, len, seq, (key % 3) as u8),
            );
            link.credit = (draw() % 3) as usize;
            q.drain(now, &mut link, (draw() % 4) as usize);
            let s = q.stats();
            assert!(s.queued <= cfg.packet_limit && s.bytes <= u64::from(cfg.byte_limit));
            assert_eq!(
                s.transmitted + s.dropped() + u64::from(s.queued),
                u64::from(seq)
            );
        }
        link.credit = 100;
        q.drain(Instant::from_micros(time), &mut link, 100);
        for (bytes, m) in link.tx {
            let p = IpPacket::parse(&bytes).unwrap();
            assert!(p.valid_checksum());
            let udp = Udp::parse(p.payload).unwrap();
            let i = usize::from(udp.src_port - 4000);
            assert!(m.mark > last[i]);
            assert!(udp.payload.iter().all(|&b| b == m.mark as u8));
            last[i] = m.mark;
        }
        assert!(q.is_empty());
        assert_eq!(q.stats().bytes, 0);
        assert_eq!(q.stats().dropped() + q.stats().transmitted, 4000);
    }
}
