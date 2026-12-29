use super::*;

#[derive(Debug)]
struct Reject;
impl trames_tcpip_core::socket::ReceiveFilter for Reject {
    fn keep(&self, _: &[u8]) -> usize {
        0
    }
}

#[test]
fn oldest_passive_slot_is_recycled_after_admission_only() {
    for v6 in [false, true] {
        let (mut first, mut server) = pair(v6, 8192);
        let remote = first.socket().remote_endpoint().unwrap();
        let peer = first.socket().local_endpoint().unwrap();
        let addr = |port| SocketAddr::new(peer.ip(), port);
        let mut second = Side::new(addr(3001), Some(remote), 8192);
        let mut third = Side::new(addr(3002), Some(remote), 8192);
        let mut slot = Socket::new(8192, 8192);
        slot.listen_queued(remote, 2).unwrap();
        server.set.add(slot);
        first.send(&mut server, 0);
        let original = server.link.rx[0].clone();
        server.poll(1);
        server.link.tx.clear();
        let old = server
            .set
            .tcp_flow(Instant::from_millis(1), remote, peer, 0)
            .unwrap();
        second.send(&mut server, 1);
        server.poll(1); // Same poll timestamp. Admission order breaks the tie.
        server.link.tx.clear();
        let other = server
            .set
            .tcp_flow(Instant::from_millis(1), remote, addr(3001), 0)
            .unwrap();
        assert_ne!(old, other);
        assert_eq!(server.iface.pop_filled_listener(), Some(remote));
        assert_eq!(server.iface.pop_filled_listener(), Some(remote));
        assert_eq!(server.iface.pop_filled_listener(), None);
        server.iface.drain_tcp_ready().for_each(drop);
        server.link.rx.push_back(original);
        server.poll(2);
        assert_eq!(server.iface.protection_stats().half_open_recycled, 0);
        server.link.tx.clear();
        server
            .set
            .get_mut::<Socket>(old)
            .set_receive_filter(Some(std::sync::Arc::new(Reject)));
        third.send(&mut server, 3);
        let request = server.link.rx[0].clone();
        server.poll(4);
        assert!(server.link.tx.is_empty());
        assert_eq!(server.set.get::<Socket>(old).remote_endpoint(), Some(peer));
        server.set.get_mut::<Socket>(old).set_receive_filter(None);
        server.link.rx.push_back(request);
        server.send(&mut third, 5);
        assert_eq!(server.iface.protection_stats().half_open_recycled, 1);
        assert_eq!(server.iface.pop_filled_listener(), None);
        assert_eq!(server.iface.drain_tcp_ready().next(), None);
        assert_eq!(
            server
                .set
                .tcp_flow(Instant::from_millis(5), remote, peer, 0),
            None
        );
        assert_eq!(
            server.set.get::<Socket>(other).remote_endpoint(),
            Some(addr(3001))
        );
        third.send(&mut server, 6);
        server.poll(7);
        assert!(server.set.get::<Socket>(old).accept_ready());
        assert_eq!(
            server.set.get::<Socket>(old).accept_endpoints(),
            Some((remote, addr(3002)))
        );
        first.poll(1000);
        server.link.rx.append(&mut first.link.tx);
        server.poll(1000);
        assert!(server.set.get::<Socket>(old).accept_ready());
        assert_eq!(
            server.set.get::<Socket>(other).remote_endpoint(),
            Some(peer)
        );
    }
}

#[test]
fn plain_listener_can_recycle_but_never_replaces_a_complete_connection() {
    let (mut first, mut server) = pair(false, 4096);
    server.set.remove(server.h);
    let local = first.socket().remote_endpoint().unwrap();
    let mut slot = Socket::new(4096, 4096);
    slot.listen(local).unwrap();
    server.h = server.set.add(slot);
    first.send(&mut server, 0);
    let request = server.link.rx[0].clone();
    server.poll(0);
    server.link.tx.clear();
    let mut client = Side::new("10.0.0.1:3002".parse().unwrap(), Some(local), 4096);
    client.send(&mut server, 1);
    server.send(&mut client, 2);
    client.send(&mut server, 3);
    server.poll(4);
    assert_eq!(server.socket().state(), State::Established);
    server.link.rx.push_back(request);
    server.poll(5);
    assert_eq!(server.iface.protection_stats().half_open_recycled, 1);
    assert_eq!(
        server.socket().remote_endpoint(),
        client.socket().local_endpoint()
    );
}

#[test]
fn challenges_follow_the_socket_and_do_not_delay_data() {
    for v6 in [false, true] {
        let (mut client, mut server) = connected(v6, 8192);
        let (mut original, _) = pair(v6, 8192);
        original.poll(0);
        let open = original.link.tx.pop_front().unwrap();
        for (ms, expected) in [(10, 1), (10, 1), (10, 0), (509, 0), (510, 1)] {
            if expected == 0 {
                let mut owner = trames_tcpip_core::iface::TcpQueue::new(
                    &mut server.iface,
                    &mut server.set,
                    1500,
                    2,
                );
                assert!(owner.attach(&mut server.set, server.h));
                assert!(owner.restore(&mut server.iface, &mut server.set));
            }
            server.link.rx.push_back(open.clone());
            server.poll(ms);
            assert_eq!(server.link.tx.len(), expected);
            if let Some(reply) = server.link.tx.pop_front() {
                assert_eq!(segment(&reply).flags, ACK);
            }
        }
        assert_eq!(server.iface.protection_stats().challenges_limited, 2);
        client.socket().send_slice(b"ok").unwrap();
        client.send(&mut server, 511);
        server.poll(512);
        server.send(&mut client, 522);
        client.poll(523);
        assert_eq!(client.socket().send_queue(), 0);
        assert_eq!(server.socket().peek(2).unwrap(), b"ok");
    }
}

#[test]
fn closed_port_bucket_recovers_without_a_timer() {
    for v6 in [false, true] {
        let (mut client, mut server) = pair(v6, 4096);
        server.set.remove(server.h);
        client.send(&mut server, 0);
        let request = server.link.rx[0].clone();
        server.link.rx.resize(65, request.clone());
        server.poll(0);
        assert_eq!(server.link.tx.len(), 64);
        assert_eq!(server.iface.protection_stats().resets_limited, 1);
        assert_eq!(server.iface.transport_counters().out_rsts, 64);
        assert_eq!(server.deadline(0), None);
        server.link.rx.push_back(request);
        server.poll(10);
        assert_eq!(server.iface.transport_counters().out_rsts, 65);
    }
}
