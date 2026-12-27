use super::*;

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
