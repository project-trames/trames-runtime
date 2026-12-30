use super::*;
use trames_tcpip_core::{
    socket::tcp::{EcnMode, PacingMode},
    wire::transport::{CWR, ECE},
};

#[test]
fn metrics_distinguish_unsent_and_outstanding_payload_without_changing_deadlines() {
    use std::time::Duration;

    let initial = Socket::new(8192, 8192).transport_metrics();
    assert_eq!(initial.smoothed_rtt, None);
    assert_eq!(initial.rto, Duration::from_secs(1));
    for v6 in [false, true] {
        let (mut a, mut b) = connected(v6, 65536);
        b.socket().set_quick_ack(true);
        let m = a.set.get::<Socket>(a.h).transport_metrics();
        assert_eq!(m.smoothed_rtt, Some(Duration::from_millis(2)));
        assert_eq!(a.deadline(5), None);
        assert_eq!(
            a.socket().transport_info(),
            [
                m.rto.as_micros() as u32,
                2000,
                m.rtt_variance.as_micros() as u32,
                m.send_mss as u32,
                m.congestion_window_bytes as u32,
                m.receive_credit_bytes as u32,
            ]
        );
        a.socket().send_owned(vec![3; m.send_mss]).unwrap();
        let before = a.socket().transport_metrics();
        assert_eq!((before.unsent_bytes, before.unacked_bytes), (m.send_mss, 0));
        a.send(&mut b, 6);
        let timer = a.deadline(6).unwrap();
        let sent = a.set.get::<Socket>(a.h).transport_metrics();
        assert_eq!(a.deadline(6), Some(timer));
        assert_eq!((sent.unsent_bytes, sent.unacked_bytes), (0, m.send_mss));
        assert_eq!(sent.unacked_bytes, a.socket().send_queue());
        b.send(&mut a, 7);
        a.poll(8);
        let done = a.socket().transport_metrics();
        assert_eq!((done.unsent_bytes, done.unacked_bytes), (0, 0));
        assert_eq!(a.deadline(8), None);
    }
}

#[test]
fn automatic_pacing_keeps_short_writes_and_low_latency_bulk_off_the_timer() {
    use CongestionControl::{Cubic, Reno};
    for cc in [Cubic, Reno] {
        for (half_rtt, segments, paced) in [(1, 8, false), (40, 3, false), (40, 8, true)] {
            let (mut a, mut b) = pair(false, 65536);
            if cc == Reno {
                a.socket().set_congestion_control(cc);
            }
            assert_eq!(a.socket().congestion_control(), cc);
            assert_eq!(a.socket().pacing_mode(), PacingMode::Auto);
            a.send(&mut b, 0);
            b.send(&mut a, half_rtt);
            a.send(&mut b, 2 * half_rtt);
            b.poll(3 * half_rtt);
            b.socket().leave_accept_queue();
            assert_eq!(a.socket().pacing_rate(), None);
            a.link.gso = 65535;
            let mss = a.socket().send_mss();
            let data = vec![0x9d; segments * mss];
            assert_eq!(a.socket().send_slice(&data), Ok(data.len()));
            let now = 4 * half_rtt;
            a.poll(now);
            assert_eq!(a.socket().pacing_rate().is_some(), paced);
            assert_eq!(a.link.tx.len(), 1);
            let first = &a.link.tx[0];
            if paced {
                assert_eq!(segment(first).payload.len(), mss);
                assert_eq!(first.1.tcp_segment_size, 0);
                let due = a.deadline(now).unwrap();
                assert_eq!(due, now + 4);
                a.poll(due - 1);
                assert_eq!(a.link.tx.len(), 1);
                a.poll(due);
                assert_eq!(a.link.tx.len(), 2);
                a.socket().set_pacing(false);
                a.poll(due);
                assert_eq!(a.socket().pacing_mode(), PacingMode::Disabled);
                assert_eq!(a.socket().pacing_rate(), None);
                assert_eq!(
                    segment(a.link.tx.back().unwrap()).payload.len(),
                    (segments - 2) * mss
                );
            } else {
                assert_eq!(segment(first).payload, &data);
                assert_eq!(usize::from(first.1.tcp_segment_size), mss);
            }
        }
    }
}

#[test]
fn a_recent_full_request_clocks_the_response_but_a_duplicate_does_not() {
    for (size_delta, wait, paced) in [(1, 0, true), (0, 319, false), (0, 320, true)] {
        let (mut a, mut b) = pair(true, 65536);
        a.send(&mut b, 0);
        b.send(&mut a, 40);
        a.send(&mut b, 80);
        b.poll(120);
        b.socket().leave_accept_queue();
        let mss = a.socket().send_mss();
        let request = vec![7; mss - size_delta];
        b.socket().send_slice(&request).unwrap();
        b.send(&mut a, 120);
        let duplicate = a.link.rx.front().unwrap().clone();
        a.poll(160);
        assert_eq!(a.socket().recv_queue(), request.len());
        if wait != 0 {
            a.link.rx.push_back(duplicate);
            a.poll(320);
            assert_eq!(a.socket().recv_queue(), request.len());
        }
        a.socket().send_slice(&vec![1; 8 * mss]).unwrap();
        a.poll(160 + wait);
        assert_eq!(a.socket().pacing_rate().is_some(), paced);
    }
}

#[test]
fn reading_a_backlogged_request_keeps_clocking_replies_until_reads_stop() {
    for (consume, now, paced) in [(false, 480, true), (true, 639, false), (true, 640, true)] {
        let (mut a, mut b) = pair(false, 65536);
        a.send(&mut b, 0);
        b.send(&mut a, 40);
        a.send(&mut b, 80);
        b.poll(120);
        b.socket().leave_accept_queue();
        let mss = a.socket().send_mss();
        b.socket().send_slice(&vec![7; mss]).unwrap();
        b.send(&mut a, 120);
        a.poll(160);
        a.send(&mut b, 200);
        b.poll(240);
        // A single extra byte advances the packet clock, but cannot on
        // its own defer activation past the original four RTTs.
        b.socket().send_slice(&[9]).unwrap();
        b.send(&mut a, 280);
        a.poll(320);
        assert_eq!(a.socket().recv_queue(), mss + 1);
        if consume {
            assert_eq!(a.socket().discard_received(mss), Ok(mss));
        } else {
            assert_eq!(a.socket().peek(mss).unwrap().len(), mss);
            assert_eq!(a.socket().discard_received(mss - 1), Ok(mss - 1));
        }
        a.socket().send_slice(&vec![1; 8 * mss]).unwrap();
        a.poll(now);
        assert_eq!(a.socket().pacing_rate().is_some(), paced);
    }
}

fn ecn_pair(v6: bool, mode: EcnMode) -> (Side, Side) {
    let (mut a, mut b) = pair(v6, 65536);
    a.socket().set_ecn(EcnMode::Active);
    b.socket().set_ecn(mode);
    a.socket().set_traffic_class(v6, 0xbb);
    a.send(&mut b, 0);
    assert_eq!(segment(&b.link.rx[0]).flags, SYN | ECE | CWR);
    assert_eq!(class(&b.link.rx[0]), 0xb8);
    b.send(&mut a, 1);
    let accepted = mode != EcnMode::Disabled;
    assert_eq!(
        segment(&a.link.rx[0]).flags,
        SYN | ACK | if accepted { ECE } else { 0 }
    );
    a.send(&mut b, 2);
    assert_eq!(segment(&b.link.rx[0]).flags, ACK);
    b.poll(3);
    b.socket().leave_accept_queue();
    assert_eq!(a.socket().ecn_negotiated(), accepted);
    assert_eq!(b.socket().ecn_negotiated(), accepted);
    (a, b)
}
fn class(packet: &Frame) -> u8 {
    IpPacket::parse(&packet.0).unwrap().header.traffic_class
}
fn mark_ce(packet: &mut Frame) {
    let ip = IpPacket::parse(&packet.0).unwrap();
    let (mut h, n) = (ip.header, ip.payload.len());
    h.traffic_class |= 3;
    h.emit(&mut packet.0, n).unwrap();
}

#[test]
fn classic_ecn_preserves_dscp_reduces_once_and_signals_on_fresh_data() {
    for v6 in [false, true] {
        let (mut a, mut b) = ecn_pair(v6, EcnMode::Passive);
        let m = a.socket().send_mss();
        let old = a.socket().transport_info()[4];
        a.socket().send_slice(&vec![1; 2 * m]).unwrap();
        a.send(&mut b, 10);
        assert_eq!(b.link.rx.len(), 2);
        for frame in &mut b.link.rx {
            assert_eq!(class(frame), 0xba);
            mark_ce(frame);
        }
        b.send(&mut a, 11);
        assert_eq!(a.link.rx.len(), 2);
        for frame in &a.link.rx {
            assert!(segment(frame).has(ECE));
            assert_eq!(class(frame) & 3, 0);
        }
        a.poll(12);
        assert_eq!(a.socket().transport_info()[4], old * 7 / 10);
        a.link.gso = 65535;
        a.socket().send_slice(&vec![2; 2 * m]).unwrap();
        a.send(&mut b, 13);
        assert!(segment(&b.link.rx[0]).has(CWR));
        assert_eq!(b.link.rx[0].1.tcp_segment_size, 0);
        assert!(!segment(&b.link.rx[1]).has(CWR));
        b.send(&mut a, 14);
        assert!(!a.link.rx.is_empty());
        assert!(!segment(&a.link.rx[0]).has(ECE));
        a.poll(15);
        assert_eq!(a.deadline(15), None);
    }
}

#[test]
fn ecn_fallback_and_retransmissions_are_not_ect() {
    for v6 in [false, true] {
        for mode in [EcnMode::Disabled, EcnMode::Passive] {
            let (mut a, _b) = ecn_pair(v6, mode);
            a.socket().send_slice(b"a").unwrap();
            a.poll(10);
            assert_eq!(
                class(&a.link.tx[0]),
                if mode == EcnMode::Disabled {
                    0xb8
                } else {
                    0xba
                }
            );
            let at = a.deadline(10).unwrap();
            a.poll(at);
            assert_eq!(class(&a.link.tx[1]), 0xb8);
        }
        let (mut a, _b) = pair(v6, 4096);
        a.socket().set_ecn(EcnMode::Active);
        a.poll(0);
        a.poll(1000);
        assert_eq!(segment(&a.link.tx[1]).flags, SYN);
    }
}

#[test]
fn pacing_delays_payload_only_and_leaves_no_idle_timer() {
    let (mut a, mut b) = connected(false, 65536);
    let m = a.socket().send_mss();
    a.link.gso = 65535;
    a.socket().set_max_pacing_rate(Some(m as u64 * 100));
    a.socket().send_slice(&vec![4; m * 3]).unwrap();
    a.send(&mut b, 10);
    assert_eq!(b.link.rx.len(), 1);
    assert_eq!(segment(&b.link.rx[0]).payload.len(), m);
    assert_eq!(a.deadline(10), Some(20));
    a.socket().set_quick_ack(true);
    b.socket().send_slice(b"hi").unwrap();
    b.send(&mut a, 11);
    a.send(&mut b, 12);
    assert_eq!(b.link.rx.len(), 1);
    assert!(segment(&b.link.rx[0]).payload.is_empty());
    assert_eq!(a.deadline(12), Some(20));
    b.poll(13);
    for t in [20, 30] {
        b.socket().set_quick_ack(true);
        a.send(&mut b, t);
        assert_eq!(b.link.rx.len(), 1);
        b.send(&mut a, t + 1);
        a.poll(t + 2);
    }
    assert_eq!(a.socket().send_queue(), 0);
    assert_eq!(a.deadline(32), None);
    a.socket().set_pacing(true);
    assert_eq!(a.socket().pacing_rate(), Some(m as u64 * 100));
    a.socket().set_max_pacing_rate(None);
    assert!(a.socket().pacing_rate().unwrap() > m as u64 * 100);
}

#[test]
fn fractional_pacing_debt_limits_gso_per_tick() {
    let (mut a, _b) = connected(true, 65536);
    let m = a.socket().send_mss();
    a.link.gso = 65535;
    a.socket().set_max_pacing_rate(Some(m as u64 * 2500));
    a.socket().send_slice(&vec![0; 10 * m]).unwrap();
    // The coarse driver wakes every ms. A 400 us spacing admits one
    // segment immediately, then all starts through the current tick.
    for (i, n) in [1, 2, 3, 2, 2].into_iter().enumerate() {
        a.poll(10 + i as u64);
        assert_eq!(a.link.tx.len(), i + 1);
        assert_eq!(segment(&a.link.tx[i]).payload.len(), n * m);
    }
}

#[test]
fn paced_microsecond_deadlines_carry_fractional_debt_and_preserve_tcp_time() {
    for gso in [0, 65535] {
        let (mut a, mut b) = pair(false, 65536);
        a.socket().set_timestamps(true);
        b.socket().set_timestamps(true);
        a.send(&mut b, 0);
        b.send(&mut a, 1);
        a.send(&mut b, 2);
        b.poll(3);
        a.link.gso = gso;
        let m = a.socket().send_mss();
        // 312.5 us per segment. Rounding every interval independently
        // would put the last send several microseconds behind schedule.
        a.socket().set_max_pacing_rate(Some(m as u64 * 3200));
        a.socket().send_slice(&vec![4; 10 * m]).unwrap();
        let mut now = Instant::from_micros(10_111);
        for i in 0u64..10 {
            let at = Instant::from_micros(10_111 + (625 * i).div_ceil(2));
            assert_eq!(a.iface.poll_at(now, &mut a.set), Some(at));
            if i != 0 {
                a.poll_at(Instant::from_micros(at.total_micros() - 1));
                assert!(a.link.tx.is_empty());
            }
            a.poll_at(at);
            assert_eq!(a.link.tx.len(), 1);
            let f = a.link.tx.pop_front().unwrap();
            let packet = segment(&f);
            assert_eq!(packet.payload.len(), m);
            assert_eq!(
                packet.options.timestamp.unwrap().0,
                at.total_millis() as u32
            );
            now = at;
        }
    }
}

#[test]
fn submillisecond_rtt_reaches_transport_info_pacing_and_bbr() {
    for mode in [CongestionControl::Cubic, CongestionControl::Bbr] {
        let (mut a, mut b) = pair(true, 65536);
        a.socket().set_congestion_control(mode);
        a.socket().set_pacing(true);
        for us in [0, 125, 250, 375] {
            let (from, to) = if us % 250 == 0 {
                (&mut a, &mut b)
            } else {
                (&mut b, &mut a)
            };
            from.poll_at(Instant::from_micros(us));
            to.link.rx.append(&mut from.link.tx);
        }
        b.socket().leave_accept_queue();
        b.socket().set_quick_ack(true);
        assert_eq!(a.socket().transport_info()[1], 250);
        assert_eq!(
            a.socket().transport_metrics().smoothed_rtt,
            Some(std::time::Duration::from_micros(250))
        );
        let m = a.socket().send_mss();
        if mode == CongestionControl::Cubic {
            assert_eq!(a.socket().pacing_rate(), Some(10 * m as u64 * 8000));
        }
        a.socket().send_slice(&vec![5; m]).unwrap();
        a.poll_at(Instant::from_micros(500));
        b.link.rx.append(&mut a.link.tx);
        b.poll_at(Instant::from_micros(625));
        a.link.rx.append(&mut b.link.tx);
        a.poll_at(Instant::from_micros(750));
        assert_eq!(a.socket().send_queue(), 0);
        assert_eq!(a.socket().transport_info()[1], 250);
        if mode == CongestionControl::Bbr {
            let info = a.socket().bbr_info().unwrap();
            assert_eq!(info.minimum_rtt_us, Some(250));
            assert_eq!(info.minimum_rtt_ms, Some(1));
            assert_eq!(info.bandwidth_bytes_per_second, m as u64 * 4000);
        }
    }
}

#[test]
fn queue_growth_needs_consumption_and_respects_explicit_buffer_locks() {
    let (mut a, mut b) = pair(false, 4096);
    a.socket().resize_owned_buffer(false, 4096);
    a.socket().set_nagle_enabled(false);
    a.socket().set_buffer_autotune(false, Some(16384));
    b.socket().set_buffer_autotune(true, Some(262144));
    a.send(&mut b, 0);
    b.send(&mut a, 1);
    assert!(segment(&a.link.rx[0]).options.scale.unwrap() >= 2);
    a.send(&mut b, 2);
    b.poll(3);
    b.socket().leave_accept_queue();
    a.socket().send_slice(&vec![42; 4096]).unwrap();
    a.send(&mut b, 4);
    b.send(&mut a, 5);
    a.poll(6);
    assert_eq!(a.socket().buffer_limit(false), 16384);
    assert_eq!(b.socket().buffer_limit(true), 4096);
    b.socket().discard_received(4096).unwrap();
    b.send(&mut a, 7);
    assert_eq!(b.socket().buffer_limit(true), 8192);
    a.poll(8);
    a.socket().resize_owned_buffer(false, 4096);
    b.socket().set_owned_buffer_budget(true, 4096);
    a.socket().send_slice(&vec![42; 4096]).unwrap();
    a.send(&mut b, 9);
    b.send(&mut a, 10);
    a.poll(11);
    b.socket().discard_received(4096).unwrap();
    b.poll(12);
    assert_eq!(a.socket().buffer_limit(false), 4096);
    assert_eq!(b.socket().buffer_limit(true), 4096);
}

#[test]
fn a_scaled_autotune_ceiling_cannot_strand_the_last_bytes_of_an_advertised_window() {
    for gso in [0, 65535] {
        let (mut a, mut b) = pair(false, 65536);
        for e in [&mut a, &mut b] {
            e.socket().set_buffer_autotune(true, Some(4 * 1024 * 1024));
            e.socket().set_timestamps(true);
            e.socket().set_quick_ack(true);
        }
        a.socket().resize_owned_buffer(false, 65536);
        a.socket().set_buffer_autotune(false, Some(4 * 1024 * 1024));
        a.socket().set_nagle_enabled(false);
        a.link.gso = gso;
        a.send(&mut b, 0);
        b.send(&mut a, 1);
        a.send(&mut b, 2);
        b.send(&mut a, 3);
        b.socket().leave_accept_queue();
        a.socket().send_slice(&vec![42; 65536]).unwrap();
        for i in 0..30 {
            a.send(&mut b, 10 + i * 2);
            b.send(&mut a, 11 + i * 2);
        }
        assert_eq!(
            b.socket().recv_queue(),
            65536,
            "gso={gso} sender info={:?} receiver info={:?}",
            a.socket().transport_info(),
            b.socket().transport_info()
        );
        assert!(
            a.socket().buffer_limit(false) > 65536,
            "gso={gso}, sender={:?}",
            a.socket().transport_info()
        );
        a.socket().send_slice(b"end").unwrap();
        a.send(&mut b, 81);
        assert!(b.link.rx.is_empty());
        b.socket().discard_received(65536).unwrap();
        b.send(&mut a, 82);
        a.send(&mut b, 83);
        b.poll(84);
        assert_eq!(b.socket().peek(3).unwrap(), b"end");
    }
}
#[test]
fn ecn_feedback_during_mtu_repair_reduces_once_and_signals_before_the_gap_closes() {
    for v6 in [false, true] {
        let (mut a, mut b) = ecn_pair(v6, EcnMode::Passive);
        let m = a.socket().send_mss();
        a.socket().set_nagle_enabled(false);
        a.socket().send_slice(&vec![0; 4 * m]).unwrap();
        a.poll(10);
        let error = super::control::too_big(&a.link.tx[0].0, 1280);
        a.link.tx.clear();
        a.link.rx.push_back(error);
        let old = a.socket().transport_info()[4];
        a.poll(11);
        assert_eq!(a.socket().transport_info()[4], old);
        let smaller = a.socket().send_mss();
        // Withhold the complete resized flight to leave a gap. Only the
        // following fresh data may carry ECN and receive a CE mark.
        assert_eq!(a.link.tx.len(), (4 * m).div_ceil(smaller));
        assert_eq!(
            a.link
                .tx
                .iter()
                .map(|f| segment(f).payload.len())
                .sum::<usize>(),
            4 * m
        );
        for repair in a.link.tx.drain(..) {
            assert_eq!(class(&repair) & 3, 0);
            assert!(repair.0.len() <= 1280);
        }
        a.socket().send_slice(&vec![1; 2 * smaller]).unwrap();
        a.send(&mut b, 12);
        assert_eq!(b.link.rx.len(), 2);
        for f in &mut b.link.rx {
            mark_ce(f);
        }
        b.send(&mut a, 13);
        assert!(a.link.rx.iter().any(|f| segment(f).has(ECE)));
        a.poll(14);
        assert_eq!(a.socket().transport_info()[4], old * 7 / 10);
        a.socket().send_slice(&vec![2; smaller]).unwrap();
        a.poll(15);
        assert!(a.link.tx.iter().any(|f| segment(f).has(CWR)));
    }
}
#[test]
fn bbr_does_not_mistake_a_small_receiver_window_for_a_full_pipe() {
    use trames_tcpip_core::socket::tcp::BbrPhase;
    let (mut a, mut b) = pair(false, 256 * 1024);
    b.socket().set_receive_window_limit(512);
    a.socket().set_congestion_control(CongestionControl::Bbr);
    a.send(&mut b, 0);
    b.send(&mut a, 10);
    a.send(&mut b, 20);
    b.poll(30);
    b.socket().leave_accept_queue();
    let data = vec![8; 256 * 1024];
    a.socket().send_slice(&data).unwrap();
    for round in 0..16 {
        let now = 40 + round * 20;
        a.send(&mut b, now);
        b.poll(now + 10);
        assert_eq!(b.socket().recv_queue(), 512);
        b.socket().discard_received(512).unwrap();
        if round == 15 {
            b.socket().set_receive_window_limit(data.len());
        }
        b.send(&mut a, now + 10);
    }
    let info = a.socket().bbr_info().unwrap();
    assert!(info.rounds >= 14);
    assert_ne!(info.bandwidth_bytes_per_second, 0);
    // Inspect the first paced flight after the receiver reopens.
    for now in 360..380 {
        a.send(&mut b, now);
        b.poll(now + 10);
    }
    let resumed = b.socket().recv_queue();
    eprintln!(
        "post-stall first flight {resumed} bytes  phase {:?}",
        info.phase
    );
    assert!(resumed >= 8 * a.socket().send_mss());
    assert_eq!(info.phase, BbrPhase::Startup);
    assert_eq!(a.socket().bbr_ack_allowance(), Some(0));
    assert!(a.socket().send_queue() > 0);
}
