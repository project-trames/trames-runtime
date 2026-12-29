use super::{link::Side, *};
use trames_tcpip_core::{
    iface::{SocketSet, SocketStorage},
    socket::{tcp, udp},
    storage::PacketQueue,
};

#[test]
fn tcp_retry_crosses_two_interfaces_with_a_split_prefix_and_a_large_body() {
    let (mut a, mut b) = (Side::new(2), Side::new(1));
    let mut r = resolver();
    let mut client = Sockets::open(&mut a.set, 0xabcd).unwrap();
    let key = r.lookup(t(0), name("info.example"), rr::TXT).unwrap();
    let mut udp = udp::Socket::new(PacketQueue::new(8, 4096), PacketQueue::new(8, 4096));
    udp.bind(server()).unwrap();
    let u = b.set.add(udp);
    let mut tcp = tcp::Socket::new(4096, 32768);
    tcp.set_nagle_enabled(false);
    tcp.listen(server()).unwrap();
    let s = b.set.add(tcp);
    let mut query = None;
    let mut input = Vec::new();
    let mut output = Vec::new();
    let txt = Data::Txt(vec![vec![0x42; 250]; 80]);
    let mut id = 0u16;
    for ms in 0..3000 {
        let now = t(ms);
        client
            .drive(now, &mut r, &mut a.iface, &mut a.set, || {
                id += 1;
                id
            })
            .unwrap();
        if r.ready(key) {
            break;
        }
        a.step(now, &mut b, false);
        b.step(now, &mut a, false);
        let udp = b.set.get_mut::<udp::Socket>(u);
        if let Ok((body, meta)) = udp.recv() {
            assert!(query.is_none());
            let mut q = Message::parse(&body).unwrap();
            query = Some(q.questions.clone());
            q.flags |= QR | TC;
            udp.send_slice(&q.encode().unwrap(), meta.endpoint).unwrap();
        }
        let tcp = b.set.get_mut::<tcp::Socket>(s);
        if !output.is_empty() {
            let n = tcp.send_slice(&output).unwrap();
            output.drain(..n);
        }
        while tcp.can_recv() {
            let mut buf = [0; 64];
            let n = tcp.recv_slice(&mut buf).unwrap();
            input.extend_from_slice(&buf[..n]);
            if let Some(body) = wire::stream_message(&input).unwrap() {
                let mut q = Message::parse(body).unwrap();
                assert_eq!(Some(&q.questions), query.as_ref());
                q.flags |= QR;
                q.answers
                    .push(Record::new(name("info.example"), 20, txt.clone()));
                let frame = wire::frame(&q.encode().unwrap()).unwrap();
                assert_eq!(tcp.send_slice(&frame[..1]).unwrap(), 1);
                output.extend_from_slice(&frame[1..]);
                input.clear();
            }
        }
    }
    let answer = r.take(key).expect("DNS over TCP stalled").unwrap();
    assert_eq!(answer.records[0].data, txt);
    assert!(client.poll_at(t(3000), &r).is_some());
    client
        .drive(t(9000), &mut r, &mut a.iface, &mut a.set, || unreachable!())
        .unwrap();
    assert_eq!(a.set.len(), 1);
    assert_eq!(client.poll_at(t(9000), &r), None);
    client.close(&mut a.set);
    assert!(a.set.is_empty());
}

fn race(r: &mut Resolver, timing: Timing) -> (Connect, Message, Message) {
    let conn = Connect::start(r, t(0), name("www.example"), 8080, timing).unwrap();
    let mut v6 = send(r, 0, 11).2;
    let mut v4 = send(r, 0, 12).2;
    assert_eq!(v6.questions[0].kind, rr::AAAA);
    assert_eq!(v4.questions[0].kind, rr::A);
    address(&mut v6, "fd00::1", 30);
    address(&mut v4, "192.0.2.1", 30);
    (conn, v6, v4)
}

#[test]
fn late_aaaa_preference_and_staggered_fallback_transfer_one_live_socket() {
    for drop_v6 in [false, true] {
        let (mut a, mut b) = (Side::new(2), Side::new(1));
        let mut r = resolver();
        let (mut conn, v6, v4) = race(&mut r, Timing::default());
        let mut listener = tcp::Socket::new(4096, 4096);
        listener.listen(8080).unwrap();
        let s = b.set.add(listener);
        reply(&mut r, 0, v4);
        assert_eq!(conn.poll(t(0), &mut r, &mut a.iface, &mut a.set, 123), None);
        assert!(a.set.is_empty());
        assert_eq!(conn.poll_at(t(0), &r), Some(t(50)));
        reply(&mut r, 20, v6);
        let mut winner = None;
        for ms in 20..600 {
            let now = t(ms);
            if let Some(result) = conn.poll(now, &mut r, &mut a.iface, &mut a.set, 123) {
                let h = result.unwrap();
                assert_eq!(a.set.len(), 1);
                let sock = a.set.get_mut::<tcp::Socket>(h);
                assert_eq!(sock.remote_endpoint().unwrap().is_ipv4(), drop_v6);
                sock.send_slice(b"hello").unwrap();
                winner = Some(h);
            }
            if ms == 20 {
                assert_eq!(conn.poll_at(now, &r), Some(t(270)));
            }
            if drop_v6 && ms == 269 {
                assert_eq!(a.set.len(), 1);
            }
            if drop_v6 && ms == 270 {
                assert_eq!(a.set.len(), 2);
            }
            a.step(now, &mut b, drop_v6);
            b.step(now, &mut a, false);
            if b.set.get::<tcp::Socket>(s).can_recv() {
                break;
            }
        }
        assert!(winner.is_some());
        let mut buf = [0; 5];
        assert_eq!(b.set.get_mut::<tcp::Socket>(s).recv_slice(&mut buf), Ok(5));
        assert_eq!(&buf, b"hello");
        assert_eq!(conn.poll_at(t(600), &r), None);
        assert_eq!(r.poll_at(t(600)), None);
    }
}

#[test]
fn missing_aaaa_timeout_cancellation_and_capacity_release_all_state() {
    let mut a = Side::new(2);
    let mut r = resolver();
    let (mut conn, _, v4) = race(
        &mut r,
        Timing {
            timeout: Duration::from_secs(1),
            ..Default::default()
        },
    );
    reply(&mut r, 0, v4);
    for ms in [0, 49, 50] {
        assert_eq!(conn.poll(t(ms), &mut r, &mut a.iface, &mut a.set, 0), None);
        assert_eq!(a.set.len(), usize::from(ms == 50));
    }
    assert_eq!(
        conn.poll(t(1000), &mut r, &mut a.iface, &mut a.set, 0),
        Some(Err(ConnectError::Timeout))
    );
    assert!(a.set.is_empty());
    assert_eq!(r.poll_at(t(1000)), None);
    r.clear_cache();
    let (mut conn, v6, v4) = race(&mut r, Timing::default());
    reply(&mut r, 0, v6);
    let mut empty = SocketSet::new(&mut [][..]);
    assert_eq!(
        conn.poll(t(0), &mut r, &mut a.iface, &mut empty, 0),
        Some(Err(ConnectError::NoSocket))
    );
    assert!(!r.receive(t(1), server(), Transport::Udp, &v4.encode().unwrap()));
    r.clear_cache();
    let (mut conn, v6, _) = race(&mut r, Timing::default());
    reply(&mut r, 0, v6);
    let mut slots = [SocketStorage::EMPTY];
    let mut fixed = SocketSet::new(&mut slots[..]);
    assert_eq!(conn.poll(t(0), &mut r, &mut a.iface, &mut fixed, 0), None);
    assert!(!fixed.has_room());
    conn.cancel(&mut r, &mut fixed);
    assert!(fixed.is_empty());
    assert_eq!(r.poll_at(t(0)), None);
}
#[test]
fn fixed_set_sleeps_while_full_and_network_change_invalidates_prior_addresses() {
    let mut a = Side::new(2);
    let mut r = resolver();
    let (mut conn, v6, v4) = race(&mut r, Timing::default());
    reply(&mut r, 0, v6);
    reply(&mut r, 0, v4);
    let mut slots = [SocketStorage::EMPTY];
    let mut fixed = SocketSet::new(&mut slots[..]);
    for ms in [0, 250] {
        assert_eq!(conn.poll(t(ms), &mut r, &mut a.iface, &mut fixed, 0), None);
        assert_eq!(fixed.len(), 1);
    }
    assert_eq!(conn.poll_at(t(250), &r), Some(t(30000)));
    r.reset(r.config().clone()).unwrap();
    assert_eq!(conn.poll_at(t(251), &r), Some(t(251)));
    assert_eq!(
        conn.poll(t(251), &mut r, &mut a.iface, &mut fixed, 0),
        Some(Err(ConnectError::Dns(Error::NetworkChanged)))
    );
    assert!(fixed.is_empty());
}
#[test]
fn silent_peers_cannot_starve_the_third_address() {
    let (mut a, mut b) = (Side::new(2), Side::new(1));
    let mut listener = tcp::Socket::new(4096, 4096);
    listener.listen(8080).unwrap();
    b.set.add(listener);
    let mut r = resolver();
    let (mut conn, mut v6, mut v4) = race(
        &mut r,
        Timing {
            attempt_timeout: Duration::from_millis(800),
            ..Default::default()
        },
    );
    v6.answers[0].data = ip("fd00::3").into();
    v4.answers[0].data = ip("192.0.2.3").into();
    address(&mut v6, "fd00::1", 24);
    reply(&mut r, 0, v6);
    reply(&mut r, 0, v4);
    let mut connected = false;
    for ms in (0..1600).step_by(5) {
        let now = t(ms);
        if let Some(result) = conn.poll(now, &mut r, &mut a.iface, &mut a.set, 0) {
            let winner = a.set.get::<tcp::Socket>(result.unwrap());
            assert_eq!(winner.remote_endpoint().unwrap().ip(), ip("fd00::1"));
            assert_eq!(a.set.len(), 1);
            assert!(ms >= 800);
            connected = true;
            break;
        }
        assert!(a.set.len() <= 2);
        a.step(now, &mut b, false);
        b.step(now, &mut a, false);
    }
    assert!(connected);
}
