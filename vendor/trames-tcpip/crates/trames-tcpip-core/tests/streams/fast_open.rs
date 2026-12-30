use super::*;
use trames_tcpip_core::{socket::tcp::FastOpenListener, wire::transport::FastOpen};

fn echo(_: SocketAddr, _: SocketAddr, request: &[u8], reply: &mut [u8]) -> Option<usize> {
    reply.get_mut(..request.len())?.copy_from_slice(request);
    Some(request.len())
}

fn reopen(a: &mut Side, b: &mut Side, listener: Option<&FastOpenListener>, data: &[u8]) {
    let mut local = a.socket().local_endpoint().unwrap();
    local.set_port(local.port() + 1);
    let remote = a.socket().remote_endpoint().unwrap();
    a.set.remove(a.h);
    b.set.remove(b.h);
    a.link = Link::default();
    b.link = Link::default();
    let mut client = Socket::new(256 * 1024, 256 * 1024);
    let mut server = Socket::new(256 * 1024, 256 * 1024);
    for t in [&mut client, &mut server] {
        t.enable_receive_timestamps(true);
        t.set_timestamps(true);
    }
    assert_eq!(
        client
            .connect_fast_open(a.iface.context(), remote, local, data)
            .unwrap(),
        data.len()
    );
    server.set_fast_open_listener(listener.cloned()).unwrap();
    server.listen_queued(remote, 10).unwrap();
    a.h = a.set.add(client);
    b.h = b.set.add(server);
    for s in [a, b] {
        let h = s.h;
        s.socket().observe_io(Some(h));
    }
}

fn warm(v6: bool, listener: &FastOpenListener) -> (Side, Side) {
    let (mut a, mut b) = pair(v6, 65536);
    reopen(&mut a, &mut b, Some(listener), b"initial");
    a.send(&mut b, 0);
    let syn = segment(&b.link.rx[0]);
    assert_eq!(syn.options.fast_open, Some(FastOpen::REQUEST));
    assert!(syn.payload.is_empty());
    b.send(&mut a, 1);
    let reply = segment(&a.link.rx[0]);
    assert!(!reply.options.fast_open.unwrap().is_request());
    assert!(reply.payload.is_empty());
    assert_eq!(listener.pending(), 0);
    a.send(&mut b, 2);
    b.send(&mut a, 3);
    assert!(b.socket().accept_ready());
    assert_eq!(b.socket().peek(99).unwrap(), b"initial");
    assert_eq!(b.socket().fast_open_info().received, 0);
    (a, b)
}

#[test]
fn second_open_can_answer_before_final_ack() {
    for v6 in [false, true] {
        let listener = FastOpenListener::new([5; 16], 2).with_responder(echo);
        let (mut a, mut b) = warm(v6, &listener);
        reopen(&mut a, &mut b, Some(&listener), b"early");
        assert_eq!(a.socket().transport_metrics().unsent_bytes, 5);
        a.send(&mut b, 8);
        let syn = segment(&b.link.rx[0]);
        assert!(!syn.options.fast_open.unwrap().is_request());
        assert_eq!(syn.payload, b"early");
        let request = a.socket().transport_metrics();
        assert_eq!((request.unacked_bytes, request.unsent_bytes), (5, 0));
        let want = syn.seq.wrapping_add(6);
        b.send(&mut a, 9);
        let reply = segment(&a.link.rx[0]);
        assert_eq!(reply.ack, want);
        assert_eq!(reply.payload, b"early");
        assert!(reply.options.fast_open.is_none());
        assert!(!b.socket().accept_ready());
        assert_eq!(b.socket().state(), State::SynReceived);
        let response = b.socket().transport_metrics();
        assert_eq!((response.unacked_bytes, response.unsent_bytes), (5, 0));
        assert_eq!(listener.pending(), 1);
        assert_eq!(b.socket().recv_queue(), 0);
        assert_eq!(b.socket().buffer_allocation(true), 0);
        a.send(&mut b, 10);
        assert_eq!(a.socket().peek(99).unwrap(), b"early");
        assert_eq!(a.socket().fast_open_info().acknowledged, 5);
        assert_eq!(a.socket().fast_open_info().received, 5);
        assert_eq!(a.socket().send_queue(), 0);
        b.poll(11);
        assert_eq!(listener.pending(), 0);
        assert_eq!(b.socket().send_queue(), 0);
        assert_eq!(b.socket().transport_metrics().unacked_bytes, 0);
        assert!(b.socket().accept_ready());
        assert_eq!(b.socket().fast_open_info(), a.socket().fast_open_info());
    }
}

#[test]
fn bounded_prefix_and_read_before_accept() {
    for v6 in [false, true] {
        let listener = FastOpenListener::new([17; 16], 1);
        let (mut a, mut b) = warm(v6, &listener);
        let bytes = Vec::from_iter((0..4097).map(|n| n as u8));
        reopen(&mut a, &mut b, Some(&listener), &bytes);
        a.link.gso = 65535;
        a.send(&mut b, 6);
        assert_eq!(b.link.rx.len(), 1);
        let n = segment(&b.link.rx[0]).payload.len();
        assert!(n > 1200 && n < 1500);
        let snapshot = a.socket().transport_metrics();
        assert_eq!(snapshot.unacked_bytes, n);
        assert_eq!(snapshot.unsent_bytes, bytes.len() - n);
        assert_eq!(b.link.rx[0].0.len(), 1500);
        a.link.gso = 0;
        b.send(&mut a, 7);
        assert_eq!(b.socket().fast_open_info().received, n);
        assert_eq!(b.socket().receive_timestamp(n), Some(77));
        assert_eq!(b.socket().peek(bytes.len()).unwrap(), &bytes[..n]);
        b.socket().discard_received(100).unwrap();
        assert!(!b.socket().accept_ready());
        a.send(&mut b, 8);
        assert_eq!(a.socket().fast_open_info().acknowledged, n);
        b.poll(9);
        assert!(b.socket().accept_ready());
        b.send(&mut a, 30);
        a.send(&mut b, 31);
        b.poll(32);
        assert_eq!(b.socket().recv_queue(), bytes.len() - 100);
        assert_eq!(b.socket().peek(bytes.len()).unwrap(), &bytes[100..]);
    }
}
#[test]
fn no_support_or_new_key_resends_all_data_once() {
    let original = FastOpenListener::new([1; 16], 1);
    let other = FastOpenListener::new([2; 16], 1);
    for server in [None, Some(&other)] {
        let (mut a, mut b) = warm(false, &original);
        reopen(&mut a, &mut b, server, b"ordinary");
        a.send(&mut b, 4);
        assert_eq!(segment(&b.link.rx[0]).payload, b"ordinary");
        b.send(&mut a, 5);
        assert_eq!(
            segment(&a.link.rx[0]).options.fast_open.is_some(),
            server.is_some()
        );
        assert_eq!(b.socket().recv_queue(), 0);
        a.send(&mut b, 6);
        assert_eq!(a.socket().fast_open_info().acknowledged, 0);
        b.poll(7);
        assert_eq!(b.socket().peek(99).unwrap(), b"ordinary");
        reopen(&mut a, &mut b, server, b"again");
        a.send(&mut b, 8);
        let syn = segment(&b.link.rx[0]);
        assert!(syn.options.fast_open.is_none());
        assert!(syn.payload.is_empty());
        reopen(&mut a, &mut b, server, b"again");
        a.send(&mut b, 60_006);
        let syn = segment(&b.link.rx[0]);
        if server.is_none() {
            assert_eq!(
                segment(&b.link.rx[0]).options.fast_open,
                Some(FastOpen::REQUEST)
            );
        } else {
            assert_eq!(syn.payload, b"again");
            b.poll(60_007);
            assert_eq!(b.socket().fast_open_info().received, 5);
        }
    }
}

#[test]
fn retransmitted_syn_is_plain_and_does_not_duplicate_the_request() {
    for lost_first_syn in [true, false] {
        let listener = FastOpenListener::new([3; 16], 1).with_responder(echo);
        let (mut a, mut b) = warm(false, &listener);
        reopen(&mut a, &mut b, Some(&listener), b"message");
        a.send(&mut b, 10);
        let seq = segment(&b.link.rx[0]).seq;
        if lost_first_syn {
            b.link.rx.clear();
        } else {
            b.poll(11);
            assert_eq!(segment(&b.link.tx[0]).payload, b"message");
            b.link.tx.clear();
        }
        let retry = a.deadline(10).unwrap();
        a.send(&mut b, retry);
        let syn = segment(&b.link.rx[0]);
        assert!(syn.options.fast_open.is_none());
        assert!(syn.payload.is_empty());
        assert_eq!(syn.seq, seq);
        b.send(&mut a, retry + 1);
        let reply = segment(&a.link.rx[0]);
        assert!(reply.payload.is_empty());
        assert!(reply.options.fast_open.is_none());
        a.send(&mut b, retry + 2);
        let accepted = if lost_first_syn { 0 } else { 7 };
        assert_eq!(a.socket().fast_open_info().acknowledged, accepted);
        b.send(&mut a, retry + 3);
        assert_eq!(listener.pending(), 0);
        assert_eq!(b.socket().fast_open_info().received, accepted);
        if lost_first_syn {
            assert_eq!(b.socket().peek(99).unwrap(), b"message");
        } else {
            assert_eq!(b.socket().recv_queue(), 0);
            a.poll(retry + 4);
            assert_eq!(a.socket().peek(99).unwrap(), b"message");
        }
        reopen(&mut a, &mut b, Some(&listener), b"next");
        a.send(&mut b, retry + 5);
        let next = segment(&b.link.rx[0]);
        assert!(next.options.fast_open.is_none() && next.payload.is_empty());
    }
}

#[test]
fn bounded_slots_release_permit_and_discard_timed_out_data() {
    let listener = FastOpenListener::new([12; 16], 1);
    let (mut c, mut d) = warm(true, &listener);
    let (mut a, mut b) = warm(true, &listener);
    reopen(&mut a, &mut b, Some(&listener), b"expire");
    b.socket().set_handshake_timeout(Duration::from_millis(25));
    a.send(&mut b, 5);
    let first = b.link.rx[0].clone();
    b.poll(6);
    assert_eq!(listener.pending(), 1);
    assert_eq!(b.socket().peek(99).unwrap(), b"expire");
    b.link.rx.push_back(first.clone());
    b.poll(7);
    assert_eq!(b.socket().peek(99).unwrap(), b"expire");
    reopen(&mut c, &mut d, Some(&listener), b"busy");
    c.send(&mut d, 8);
    d.send(&mut c, 9);
    assert_eq!(d.socket().recv_queue(), 0);
    assert!(segment(&c.link.rx[0]).options.fast_open.is_none());
    c.send(&mut d, 10);
    d.poll(11);
    assert_eq!(d.socket().peek(99).unwrap(), b"busy");
    b.poll(31);
    assert_eq!(listener.pending(), 0);
    assert_eq!(b.socket().state(), State::Listen);
    assert_eq!(b.socket().recv_queue(), 0);
    assert_eq!(b.socket().receive_timestamp(1), None);
    b.link.rx.push_back(first);
    b.poll(32);
    assert_eq!(b.socket().peek(99).unwrap(), b"expire");
    assert_eq!(listener.pending(), 1);
    drop(b.set.remove(b.h));
    assert_eq!(listener.pending(), 0);
}

fn change_ack(f: &Frame, delta: u32) -> Frame {
    let mut g = f.clone();
    let h = IpPacket::parse(&f.0).unwrap().header;
    let mut t = segment(f);
    t.ack = t.ack.wrapping_add(delta);
    t.emit(h.source, h.destination, &mut g.0[h.size()..])
        .unwrap();
    g
}

#[test]
fn only_acknowledged_bytes_can_leave_the_queue() {
    let listener = FastOpenListener::new([14; 16], 1);
    let (mut a, mut b) = warm(false, &listener);
    reopen(&mut a, &mut b, None, b"partial");
    a.send(&mut b, 5);
    b.send(&mut a, 6);
    let reply = a.link.rx.pop_front().unwrap();
    a.link.rx.push_back(change_ack(&reply, 8));
    a.link.rx.push_back(change_ack(&reply, u32::MAX));
    a.poll(7);
    assert_eq!(a.socket().state(), State::SynSent);
    assert_eq!(a.socket().send_queue(), 7);
    a.link.rx.push_back(change_ack(&reply, 4));
    a.send(&mut b, 8);
    assert_eq!(a.socket().state(), State::Established);
    assert_eq!(a.socket().fast_open_info().acknowledged, 4);
    assert_eq!(a.socket().send_queue(), 3);
    assert_eq!(a.socket().transport_metrics().unacked_bytes, 3);
    assert_eq!(segment(&b.link.rx[0]).payload, b"ial");
    assert_eq!(
        segment(&b.link.rx[0]).seq,
        segment(&reply).ack.wrapping_add(4)
    );
}

#[test]
fn cache_scope_expiry_and_administrative_controls() {
    let listener = FastOpenListener::new([4; 16], 1);
    let (mut a, mut b) = warm(false, &listener);
    for (ms, mark, expected) in [
        (10, 1, Some(true)),
        (11, 0, Some(false)),
        (3_600_002, 0, Some(true)),
    ] {
        reopen(&mut a, &mut b, Some(&listener), b"x");
        a.socket().set_mark(mark);
        a.send(&mut b, ms);
        assert_eq!(
            segment(&b.link.rx[0])
                .options
                .fast_open
                .map(|f| f.is_request()),
            expected
        );
    }
    a.iface.set_fast_open_cache_limit(0);
    reopen(&mut a, &mut b, Some(&listener), b"plain");
    a.send(&mut b, 3_600_004);
    assert!(segment(&b.link.rx[0]).options.fast_open.is_none());
    b.send(&mut a, 3_600_005);
    a.send(&mut b, 3_600_006);
    b.poll(3_600_007);
    assert_eq!(b.socket().peek(99).unwrap(), b"plain");
}
#[test]
fn cookie_overflow_never_consumes_early_data_and_cleans_the_displaced_child() {
    for v6 in [false, true] {
        let listener = FastOpenListener::new([21; 16], 2).with_responder(echo);
        let (mut a, mut b) = warm(v6, &listener);
        let (mut c, mut d) = warm(v6, &listener);
        let cidr = b.iface.ip_addrs()[0];
        b.iface = Interface::new_with_isn_key(Config::default(), Instant::ZERO, [13; 16]);
        b.iface.update_ip_addrs(|ips| ips.push(cidr));
        reopen(&mut a, &mut b, Some(&listener), b"previous");
        a.send(&mut b, 10);
        b.send(&mut a, 11);
        assert_eq!(segment(&a.link.rx[0]).payload, b"previous");
        assert_eq!(listener.pending(), 1);
        reopen(&mut c, &mut d, None, b"");
        reopen(&mut c, &mut d, None, b"current");
        c.send(&mut b, 12);
        let syn = segment(&b.link.rx[0]);
        assert_eq!(syn.payload, b"current");
        let expected = syn.seq.wrapping_add(1);
        b.send(&mut c, 13);
        assert_eq!(b.iface.protection_stats().syn_cookies_sent, 1);
        assert_eq!(listener.pending(), 1);
        let reply = segment(&c.link.rx[0]);
        assert_eq!(reply.ack, expected);
        assert!(reply.options.fast_open.is_none());
        assert!(reply.payload.is_empty());
        c.send(&mut b, 14);
        b.poll(15);
        assert_eq!(b.iface.protection_stats().syn_cookies_accepted, 1);
        assert_eq!(b.socket().remote_endpoint(), c.socket().local_endpoint());
        assert_eq!(b.socket().peek(99).unwrap(), b"current");
        assert_eq!(b.socket().send_queue(), 0);
        assert_eq!(b.socket().fast_open_info(), Default::default());
        assert_eq!(listener.pending(), 0);
    }
}

#[test]
fn shortened_request_and_excessive_reply_use_ordinary_reads() {
    use trames_tcpip_core::socket::ReceiveFilter;
    #[derive(Debug)]
    struct Short;
    impl ReceiveFilter for Short {
        fn keep(&self, wire: &[u8]) -> usize {
            wire.len() - 1
        }
    }
    let listener =
        FastOpenListener::new([23; 16], 1).with_responder(|_, _, _, reply| Some(reply.len() + 1));
    let (mut a, mut b) = warm(false, &listener);
    reopen(&mut a, &mut b, Some(&listener), b"valid");
    a.send(&mut b, 6);
    b.send(&mut a, 7);
    assert_eq!(b.socket().peek(99).unwrap(), b"valid");
    assert!(segment(&a.link.rx[0]).payload.is_empty());
    a.send(&mut b, 8);
    b.poll(9);
    assert_eq!(listener.pending(), 0);
    reopen(&mut a, &mut b, Some(&listener), b"truncated");
    b.socket()
        .set_receive_filter(Some(std::sync::Arc::new(Short)));
    a.send(&mut b, 10);
    b.send(&mut a, 11);
    assert_eq!(b.socket().recv_queue(), 0);
    assert_eq!(listener.pending(), 0);
    b.socket().set_receive_filter(None);
    a.send(&mut b, 12);
    b.poll(13);
    assert_eq!(b.socket().peek(99).unwrap(), b"truncated");
}

#[test]
fn cold_cache_and_bounded_send_do_not_advance_sequence_space_early() {
    let listener = FastOpenListener::new([31; 16], 1);
    let (mut a, mut b) = warm(true, &listener);
    let mut small = Socket::new(65536, 3);
    let remote = a.socket().remote_endpoint().unwrap();
    let local = SocketAddr::new(a.socket().local_endpoint().unwrap().ip(), 5000);
    a.iface.clear_fast_open_cache();
    reopen(&mut a, &mut b, Some(&listener), b"");
    a.set.remove(a.h);
    assert_eq!(
        small
            .connect_fast_open(a.iface.context(), remote, local, b"payload")
            .unwrap(),
        3
    );
    assert!(
        small
            .connect_fast_open(a.iface.context(), remote, local, b"failed")
            .is_err()
    );
    assert!(small.set_fast_open_listener(None).is_err());
    assert_eq!(small.send_queue(), 3);
    a.h = a.set.add(small);
    a.send(&mut b, 10);
    let syn = segment(&b.link.rx[0]);
    assert_eq!(syn.options.fast_open, Some(FastOpen::REQUEST));
    assert!(syn.payload.is_empty());
    b.send(&mut a, 11);
    a.send(&mut b, 12);
    b.poll(13);
    assert_eq!(b.socket().peek(99).unwrap(), b"pay");
}
