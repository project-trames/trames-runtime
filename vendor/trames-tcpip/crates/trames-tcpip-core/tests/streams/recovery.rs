use super::*;

#[test]
fn a_timeout_restarts_at_one_segment_then_grows_on_progress() {
    for v6 in [false, true] {
        for mode in [
            CongestionControl::Reno,
            CongestionControl::Cubic,
            CongestionControl::Bbr,
        ] {
            let (mut a, mut b) = connected(v6, 65536);
            a.socket().set_congestion_control(mode);
            let m = a.socket().send_mss();
            let payload: Vec<_> = (0..10 * m).map(|i| (i % 251) as u8).collect();
            a.socket().send_slice(&payload).unwrap();
            // Lose the entire initial window and its tail probe.
            for t in 10..100 {
                a.poll(t);
                a.link.tx.clear();
            }
            let rto = a.deadline(99).unwrap();
            assert!(rto >= 210);
            let mut now = rto;
            for (round, count) in [1, 2, 4, 3].into_iter().enumerate() {
                a.poll(now);
                // Drain pacing deadlines, retaining the whole round in the link.
                for _ in 0..10 {
                    let Some(due) = a.deadline(now) else { break };
                    if due >= rto + 100 {
                        break;
                    }
                    assert!(due > now);
                    now = due;
                    a.poll(now);
                }
                assert_eq!(a.link.tx.len(), count, "{mode:?} round {round}");
                b.link.rx.append(&mut a.link.tx);
                b.socket().set_ack_delay(None);
                b.send(&mut a, now + 1);
                now += 2;
            }
            a.poll(now);
            assert_eq!(a.socket().send_queue(), 0);
            assert_eq!(b.socket().peek(payload.len()).unwrap(), payload);
            assert_eq!(a.deadline(now), None);
        }
    }
}

#[test]
fn timeout_repairs_skip_buffered_data_and_resend_a_remaining_fin() {
    for fin in [false, true] {
        let (mut a, mut b) = pair(false, 65536);
        b.iface.set_tcp_sack(false);
        a.send(&mut b, 0);
        b.send(&mut a, 1);
        a.send(&mut b, 2);
        b.poll(3);
        b.socket().leave_accept_queue();
        b.socket().set_ack_delay(None);
        let m = a.socket().send_mss();
        let len = if fin { 3 * m } else { 6 * m };
        a.socket().send_slice(&vec![7; len]).unwrap();
        a.poll(10);
        if fin {
            a.socket().close();
            a.poll(11);
            assert!(segment(a.link.tx.back().unwrap()).has(FIN));
        }
        // Only the second and third segments arrive. Lose their ACKs.
        let seq = segment(&a.link.tx[0]).seq;
        b.link.rx.extend(a.link.tx.drain(1..3));
        a.link.tx.clear();
        b.poll(12);
        b.link.tx.clear();
        let at = a.deadline(12).unwrap();
        assert!(at >= 210);
        a.send(&mut b, at);
        assert_eq!(b.link.rx.len(), 1);
        b.send(&mut a, at + 1);
        a.send(&mut b, at + 2);
        assert_eq!(b.link.rx.len(), 1);
        let next = segment(&b.link.rx[0]);
        assert_eq!(next.seq, seq.wrapping_add((3 * m) as u32));
        assert_eq!(next.has(FIN), fin);
        assert_eq!(next.payload.len(), if fin { 0 } else { m });
        b.send(&mut a, at + 3);
        a.send(&mut b, at + 4);
        b.send(&mut a, at + 5);
        a.poll(at + 6);
        assert_eq!(a.socket().send_queue(), 0);
        assert_eq!(b.socket().recv_queue(), len);
        if fin {
            assert_eq!(a.socket().state(), State::FinWait2);
        }
    }
}

#[test]
fn one_sack_arms_a_reordering_timer_and_an_in_time_packet_cancels_it() {
    for reordered in [false, true] {
        let (mut a, mut b) = connected(false, 65536);
        let m = a.socket().send_mss();
        a.socket().send_slice(&vec![7; 2 * m]).unwrap();
        a.poll(10);
        let missing = a.link.tx.pop_front().unwrap();
        b.link.rx.append(&mut a.link.tx);
        b.send(&mut a, 11);
        a.poll(12);
        assert!(a.link.tx.is_empty());
        let at = a.deadline(12).unwrap();
        assert!(at > 12 && at < 20, "loss timer {at}");
        if reordered {
            b.link.rx.push_back(missing);
            b.send(&mut a, 12);
            a.poll(12);
            assert_eq!(a.deadline(12), None);
            assert!(a.link.tx.is_empty());
        } else {
            a.poll(at);
            assert_eq!(a.link.tx.len(), 1);
            assert_eq!(segment(&a.link.tx[0]).seq, segment(&missing).seq);
            b.link.rx.append(&mut a.link.tx);
            b.send(&mut a, at + 1);
            a.poll(at + 2);
            assert_eq!(a.socket().send_queue(), 0);
            assert_eq!(a.deadline(at + 2), None);
        }
    }
}

#[test]
fn probe_retransmits_only_the_last_short_segment_then_leaves_the_rto_armed() {
    for v6 in [false, true] {
        let (mut a, _b) = connected(v6, 65536);
        let m = a.socket().send_mss();
        a.socket().set_nagle_enabled(false);
        a.socket().send_slice(&vec![9; 2 * m + 73]).unwrap();
        a.poll(10);
        let burst = std::mem::take(&mut a.link.tx);
        let cwnd = a.socket().transport_info()[4];
        let at = a.deadline(10).unwrap();
        assert!(at > 10 && at < 100, "PTO {at}");
        a.poll(at);
        assert_eq!(a.link.tx.len(), 1);
        assert_eq!(
            segment(&a.link.tx[0]).seq,
            segment(burst.back().unwrap()).seq
        );
        assert_eq!(segment(&a.link.tx[0]).payload.len(), 73);
        assert_eq!(a.socket().transport_info()[4], cwnd);
        let rto = a.deadline(at).unwrap();
        assert!(rto >= 210);
        a.poll(rto);
        assert_eq!(segment(&a.link.tx[1]).seq, segment(&burst[0]).seq);
        assert_eq!(a.socket().transport_info()[4], m as u32);
    }
}

#[test]
fn loss_probe_prefers_new_data_and_obeys_the_receive_window() {
    for allowed in [false, true] {
        let m = 1460;
        let (mut a, _b) = connected(false, if allowed { 65536 } else { 10 * m });
        a.socket().send_slice(&vec![3; 12 * m]).unwrap();
        a.poll(10);
        assert_eq!(a.link.tx.len(), 10);
        let seq = segment(&a.link.tx[9]).seq;
        let at = a.deadline(10).unwrap();
        assert!(at < 100, "PTO {at}");
        a.poll(at);
        assert_eq!(a.link.tx.len(), 11);
        assert_eq!(
            segment(&a.link.tx[10]).seq,
            if allowed {
                seq.wrapping_add(m as u32)
            } else {
                seq
            }
        );
        assert!(a.deadline(at).unwrap() >= 210);
    }
}
