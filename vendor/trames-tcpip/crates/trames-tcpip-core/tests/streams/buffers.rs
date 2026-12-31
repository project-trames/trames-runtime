use super::*;
use trames_tcpip_core::wire::Error;

#[test]
fn wrapped_borrow_commits_only_the_reported_prefix() {
    let (mut a, mut b) = connected(false, 4096);
    a.socket().set_nagle_enabled(false);
    b.socket().set_ack_delay(None);
    a.socket().send_slice(b"12345678").unwrap();
    a.send(&mut b, 10);
    b.send(&mut a, 11);
    a.poll(12);
    let cap = b.socket().buffer_allocation(true);
    assert!(cap >= 8);
    b.socket().discard_received(6).unwrap();
    let suffix = vec![b'x'; cap - 2];
    a.socket().send_owned(suffix).unwrap();
    a.send(&mut b, 13);
    b.poll(14);
    let s = b.socket();
    let (first, second) = s.peek_slices(usize::MAX);
    assert!(first.starts_with(b"78") && !second.is_empty());
    let ptrs = (first.as_ptr(), second.as_ptr());
    let n = first.len();
    assert_eq!(s.recv_with(1, |_, _| (2, ())), Err(Error::Invalid));
    assert_eq!(s.recv_with(0, |_, _| (0, ())), Err(Error::Exhausted));
    #[cfg(panic = "unwind")]
    {
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            s.recv_with::<()>(cap, |_, _| panic!("stop reading"))
        }));
        assert!(res.is_err());
    }
    assert_eq!(
        s.recv_with(cap, |a, b| (0, (a.as_ptr(), b.as_ptr()))),
        Ok(ptrs)
    );
    assert_eq!(s.recv_queue(), cap);
    let seen = s.recv_with(n + 2, |a, b| {
        assert_eq!(a.len(), n);
        assert_eq!(b, b"xx");
        (n + 1, a.len() + b.len())
    });
    assert_eq!(seen, Ok(n + 2));
    assert_eq!(s.recv_owned(usize::MAX), vec![b'x'; cap - n - 1]);
    assert_eq!(s.recv_queue(), 0);
    assert_eq!(s.receive_timestamp(1), None);
    assert_eq!(
        s.recv_with(1, |_, _| panic!()),
        Err::<(), _>(Error::Exhausted)
    );
}

#[test]
fn owned_io_retains_order_urgent_marks_and_timestamps() {
    for v6 in [false, true] {
        let (mut a, mut b) = connected(v6, 4096);
        a.socket().resize_owned_buffer(false, 16);
        a.socket().send_owned(b"first".to_vec()).unwrap();
        a.socket().mark_last_sent_urgent();
        a.socket().send_owned(b"second".to_vec()).unwrap();
        let excess = vec![42; 6];
        let ptr = excess.as_ptr();
        let rejected = a.socket().send_owned(excess).unwrap_err();
        assert_eq!(rejected.as_ptr(), ptr);
        assert_eq!(a.socket().send_queue(), 11);
        a.send(&mut b, 6);
        b.poll(7);
        let s = b.socket();
        assert_eq!(s.urgent_offset(), Some(4));
        assert_eq!(s.recv_owned(0), b"");
        assert_eq!(s.recv_owned(3), b"fir");
        assert_eq!(s.urgent_offset(), Some(1));
        assert_eq!(s.urgent_byte(true), Some(b't'));
        assert_eq!(s.receive_timestamp(8), Some(77));
        assert_eq!(s.recv_owned(10), b"stsecond");
        assert_eq!(s.urgent_offset(), None);
        assert_eq!(s.receive_timestamp(1), None);
        assert_eq!(s.buffer_allocation(true), 0);
        a.socket().close();
        assert_eq!(a.socket().send_owned(vec![3]).unwrap_err(), [3]);
    }
}

#[test]
fn trim_preserves_unread_bytes_in_flight_payload_and_sack_gaps() {
    for v6 in [false, true] {
        let (mut a, mut b) = connected(v6, 65536);
        let mss = a.socket().send_mss();
        let mut payload = Vec::with_capacity(32 * 1024);
        payload.extend((0..3 * mss).map(|i| (i % 251) as u8));
        let expected = payload.clone();
        a.socket().send_owned(payload).unwrap();
        a.send(&mut b, 10);
        assert_eq!(b.link.rx.len(), 3);
        let missing = b.link.rx.remove(1).unwrap();
        b.poll(11);
        assert_eq!(b.socket().recv_queue(), mss);
        assert!(b.socket().buffer_allocation(true) >= 2 * mss);
        let old = a.socket().buffer_allocation(false);
        let saved = a.socket().trim_buffers();
        assert_eq!(old - saved, 3 * mss);
        b.socket().trim_buffers();
        assert!(
            b.link
                .tx
                .iter()
                .any(|f| segment(f).options.sack[0] != (0, 0))
        );
        b.link.rx.push_back(missing);
        b.send(&mut a, 12);
        a.poll(13);
        assert_eq!(a.socket().send_queue(), 0);
        assert_eq!(b.socket().receive_timestamp(3 * mss), Some(77));
        assert_eq!(b.socket().recv_owned(usize::MAX), expected);
        assert_eq!(b.socket().buffer_limit(true), 65536);
    }
}

#[test]
fn idle_reclamation_keeps_credit_limits_handles_and_no_deadline() {
    let (mut a, mut b) = connected(false, 65536);
    let timeout = Duration::from_secs(1);
    a.socket().set_nagle_enabled(false);
    b.socket().set_ack_delay(None);
    a.socket().send_owned(vec![7; 4096]).unwrap();
    a.send(&mut b, 10);
    b.send(&mut a, 11);
    a.poll(12);
    assert_eq!(
        a.set
            .trim_idle_tcp_buffers(Instant::from_millis(1011), timeout),
        0
    );
    assert_eq!(
        b.set
            .trim_idle_tcp_buffers(Instant::from_millis(1011), timeout),
        0
    );
    b.socket().discard_received(4096).unwrap();
    b.send(&mut a, 13);
    a.poll(14);
    for (side, rx) in [(&mut a, false), (&mut b, true)] {
        let old = side.socket().buffer_allocation(rx);
        let limit = side.socket().buffer_limit(rx);
        assert!(old >= 4096);
        assert_eq!(side.deadline(15), None);
        assert_eq!(
            side.set
                .trim_idle_tcp_buffers(Instant::from_millis(1100), timeout),
            old
        );
        assert!(side.set.contains(side.h));
        assert_eq!(side.deadline(1100), None);
        assert_eq!(side.socket().buffer_allocation(rx), 0);
        assert_eq!(side.socket().buffer_limit(rx), limit);
    }
    a.socket().send_slice(b"again").unwrap();
    a.send(&mut b, 1110);
    b.poll(1111);
    let ptr = b.socket().peek_slices(99).0.as_ptr();
    let bytes = b.socket().recv_owned(99);
    assert_eq!(ptr, bytes.as_ptr());
    assert_eq!(bytes, b"again");
}

#[test]
fn shrinking_a_live_budget_preserves_old_data_then_reclaims_it() {
    let (mut a, mut b) = connected(true, 65536);
    a.socket().set_nagle_enabled(false);
    b.socket().set_ack_delay(None);
    a.socket().send_slice(&[17; 4096]).unwrap();
    a.send(&mut b, 7);
    b.send(&mut a, 8);
    a.socket().resize_owned_buffer(false, 128);
    b.socket().set_owned_buffer_budget(true, 128);
    assert_eq!(a.socket().send_queue(), 4096);
    assert_eq!(b.socket().recv_queue(), 4096);
    let mut copy = [0; 4096];
    b.socket().recv_slice(&mut copy).unwrap();
    assert_eq!(copy, [17; 4096]);
    assert_eq!(b.socket().buffer_allocation(true), 0);
    a.poll(9);
    assert_eq!(a.socket().buffer_allocation(false), 0);
    assert_eq!(a.socket().send_slice(&[0; 256]), Ok(128));
}
#[test]
fn a_burst_of_owned_writes_leaves_no_payload_allocated_after_reclamation() {
    const N: usize = 8192;
    let mut idle = Vec::new();
    for i in 0..128u8 {
        let (mut a, mut b) = connected(i % 2 == 1, 65536);
        a.socket().resize_owned_buffer(false, 65536);
        a.socket().set_nagle_enabled(false);
        b.socket().set_ack_delay(None);
        a.socket().send_owned(vec![i; N]).unwrap();
        a.send(&mut b, 10);
        b.send(&mut a, 11);
        a.poll(12);
        assert_eq!(a.socket().send_queue(), 0);
        assert_eq!(a.socket().buffer_allocation(false), N);
        let ptr = b.socket().peek_slices(N).0.as_ptr();
        let bytes = b.socket().recv_owned(N);
        assert_eq!(bytes.as_ptr(), ptr);
        assert_eq!(bytes, [i; N]);
        assert_eq!(b.socket().buffer_allocation(true), 0);
        idle.push(a);
    }
    let released: usize = idle
        .iter_mut()
        .map(|a| {
            a.set
                .trim_idle_tcp_buffers(Instant::from_millis(1012), Duration::from_secs(1))
        })
        .sum();
    assert_eq!(released, 128 * N);
    for a in &mut idle {
        assert_eq!(a.socket().buffer_allocation(false), 0);
        assert_eq!(a.socket().buffer_limit(false), 65536);
    }
}

#[test]
fn older_sequence_ack_cannot_slide_the_send_window() {
    for v6 in [false, true] {
        let (mut a, mut b) = connected(v6, 1024);
        b.socket().set_nagle_enabled(false);
        b.socket().send_slice(b"x").unwrap();
        b.poll(10);
        b.link.tx.clear();
        b.socket().send_slice(b"y").unwrap();
        b.send(&mut a, 11);

        // The second byte sets the window update ordering point. Lose
        // the standalone ACK, then receive the ACK on an older repair.
        a.socket().send_slice(&[7; 2048]).unwrap();
        a.send(&mut b, 12);
        b.poll(13);
        assert_eq!(b.socket().recv_queue(), 1024);
        b.link.tx.clear();
        b.send(&mut a, 1500);
        assert_eq!(segment(&a.link.rx[0]).payload[0], b'x');
        a.poll(1501);
        assert_eq!(a.socket().send_queue(), 1024);
        assert_eq!(a.socket().transport_metrics().unacked_bytes, 0);
        assert_eq!(a.socket().peek(2).unwrap(), b"xy");
        b.socket().discard_received(1024).unwrap();
        b.send(&mut a, 1502);
        a.send(&mut b, 1503);
        b.send(&mut a, 1504);
        a.poll(1505);
        assert_eq!(a.socket().send_queue(), 0);
        assert_eq!(b.socket().peek(1024).unwrap(), &[7; 1024]);
    }
}

#[test]
fn zero_window_ack_of_reverse_retransmit_uses_peer_receive_next() {
    for v6 in [false, true] {
        let (mut a, mut b) = connected(v6, 512);
        // Simulate a peer retracting half its initial receive window.
        b.socket().send_slice(b"w").unwrap();
        b.poll(10);
        let initial = b.link.tx.pop_front().unwrap();
        let mut advert = initial.clone();
        let h = IpPacket::parse(&initial.0).unwrap().header;
        let mut t = segment(&initial);
        t.window = 1024;
        t.emit(h.source, h.destination, &mut advert.0[h.size()..])
            .unwrap();
        a.link.rx.push_back(advert);
        a.socket().send_slice(&[9; 1024]).unwrap();
        a.poll(11);
        let first = segment(&a.link.tx[0]).seq;
        assert_eq!(a.socket().transport_metrics().unacked_bytes, 1024);
        // Cross the forward data with a reverse write. Lose the first
        // ACK of the reverse write while the receiver closes its window.
        b.socket().set_nagle_enabled(false);
        b.socket().send_slice(b"echo").unwrap();
        b.send(&mut a, 12);
        b.link.rx.append(&mut a.link.tx);
        b.send(&mut a, 13);
        a.poll(14);
        assert_eq!(a.socket().transport_metrics().unacked_bytes, 512);
        assert_eq!(a.socket().peek(5).unwrap(), b"wecho");
        a.link.tx.clear();

        // Let the forward probe expire separately so the response to
        // the reverse retransmission is a pure ACK.
        a.poll(1499);
        assert_eq!(segment(&a.link.tx[0]).payload.len(), 1);
        a.link.tx.clear();
        b.send(&mut a, 1500);
        assert_eq!(segment(&a.link.rx[0]).payload, b"echo");
        a.poll(1501);
        let reply = segment(&a.link.tx[0]);
        assert!(reply.payload.is_empty());
        assert_eq!(reply.seq, first.wrapping_add(512));
        assert_eq!(a.socket().transport_metrics().unacked_bytes, 512);
        b.link.rx.append(&mut a.link.tx);
        b.poll(1502);
        assert_eq!(b.socket().send_queue(), 0);
        assert_eq!(b.socket().recv_owned(512), vec![9; 512]);
        b.send(&mut a, 1503);
        a.send(&mut b, 1504);
        a.send(&mut b, 4000);
        b.send(&mut a, 4001);
        a.poll(4002);
        assert_eq!(b.socket().recv_owned(512), vec![9; 512]);
        assert_eq!(a.socket().send_queue(), 0);
    }
}
