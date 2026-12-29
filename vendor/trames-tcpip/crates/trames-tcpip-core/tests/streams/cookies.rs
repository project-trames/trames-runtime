use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use trames_tcpip_core::socket::{ReceiveFilter, tcp::EcnMode};

fn keyed(v6: bool) -> (Side, Side, Side) {
    let (mut first, mut server) = pair(v6, 256 * 1024);
    let local = first.socket().remote_endpoint().unwrap();
    let addr = SocketAddr::new(first.socket().local_endpoint().unwrap().ip(), 3001);
    let mut client = Side::new(addr, Some(local), 256 * 1024);
    let cidr = server.iface.ip_addrs()[0];
    server.iface = Interface::new_with_isn_key(
        Config {
            receive_clock: || 77,
            ..Default::default()
        },
        Instant::ZERO,
        [9; 16],
    );
    server.iface.update_ip_addrs(|a| a.push(cidr));
    for s in [&mut first, &mut server, &mut client] {
        s.socket().set_timestamps(true);
        s.socket().set_ecn(EcnMode::Active);
    }
    (first, server, client)
}

fn fill(first: &mut Side, server: &mut Side, ms: u64) {
    first.send(server, ms);
    server.send(first, ms);
    let reply = segment(&first.link.rx[0]);
    assert!(reply.options.timestamp.is_some());
    assert!(reply.options.scale.is_some());
    assert!(server.socket().ecn_negotiated());
    assert_eq!(server.iface.protection_stats().syn_cookies_sent, 0);
    assert_eq!(
        server.iface.pop_filled_listener(),
        first.socket().remote_endpoint()
    );
    server.iface.drain_tcp_ready().for_each(drop);
}

#[test]
fn overflow_preserves_original_until_verified_then_transfers_data() {
    for v6 in [false, true] {
        let (mut first, mut server, mut client) = keyed(v6);
        server.socket().set_mark(71);
        server.socket().set_hop_limit(Some(39));
        server.socket().set_max_segment(Some(1280));
        client.socket().set_max_segment(Some(1000));
        fill(&mut first, &mut server, 0);
        let deadline = server.deadline(0);
        let peer = first.socket().local_endpoint();
        client.send(&mut server, 1);
        let request = server.link.rx[0].clone();
        server.send(&mut client, 2);
        let f = &client.link.rx[0];
        assert_eq!(f.1.mark, 71);
        assert_eq!(IpPacket::parse(&f.0).unwrap().header.hop_limit, 39);
        let reply = segment(f);
        assert_eq!(
            reply.flags,
            SYN | ACK | trames_tcpip_core::wire::transport::ECE
        );
        assert_eq!(reply.ack, segment(&request).seq.wrapping_add(1));
        assert_eq!(reply.window, 65535);
        assert_eq!(reply.options.mss, Some(1280));
        assert!(reply.options.sack_permitted);
        assert_eq!(reply.options.timestamp.unwrap().1, 1);
        assert_eq!(reply.options.scale, Some(3));
        assert_eq!(server.socket().remote_endpoint(), peer);
        assert_eq!(server.deadline(2), deadline);
        server.link.rx.push_back(request);
        server.poll(3);
        assert_eq!(segment(&server.link.tx.pop_front().unwrap()).seq, reply.seq);
        assert_eq!(server.iface.transport_counters().passive_opens, 1);
        assert_eq!(server.iface.pop_filled_listener(), None);
        assert_eq!(server.iface.drain_tcp_ready().next(), None);
        assert_eq!(server.iface.protection_stats().half_open_recycled, 0);
        client.send(&mut server, 4);
        let ack = server.link.rx[0].clone();
        server.poll(5);
        assert_eq!(server.iface.protection_stats().syn_cookies_accepted, 1);
        assert_eq!(server.iface.protection_stats().half_open_recycled, 1);
        assert_eq!(server.iface.transport_counters().passive_opens, 2);
        assert_eq!(server.iface.pop_filled_listener(), None);
        assert_eq!(
            server.iface.drain_tcp_ready().collect::<Vec<_>>(),
            [server.h]
        );
        assert_eq!(
            server.socket().remote_endpoint(),
            client.socket().local_endpoint()
        );
        assert!(server.socket().accept_ready());
        assert_eq!(server.socket().send_mss(), 524);
        assert_eq!(server.socket().transport_info()[1], 0);
        assert!(server.socket().sack_negotiated());
        assert!(server.socket().timestamp_enabled());
        assert!(server.socket().ecn_negotiated());
        server.link.rx.push_back(ack);
        server.poll(6);
        assert_eq!(server.iface.protection_stats().syn_cookies_accepted, 1);
        server.socket().leave_accept_queue();
        client.socket().send_slice(b"question").unwrap();
        client.send(&mut server, 7);
        server.poll(8);
        assert_eq!(server.socket().peek(8).unwrap(), b"question");
        server.socket().send_slice(b"answer").unwrap();
        server.send(&mut client, 9);
        client.poll(10);
        assert_eq!(client.socket().peek(6).unwrap(), b"answer");
    }
}

#[test]
fn newly_available_slot_and_ack_with_data_and_fin() {
    for v6 in [false, true] {
        let (mut first, mut server, mut client) = keyed(v6);
        let local = first.socket().remote_endpoint().unwrap();
        fill(&mut first, &mut server, 31_995);
        client.send(&mut server, 31_996);
        server.send(&mut client, 31_997);
        client.poll(31_998);
        // Lost pure ACK. First data cumulatively acknowledges the SYN-ACK.
        client.link.tx.clear();
        let mut idle = Socket::new(8192, 8192);
        idle.listen_queued(local, 10).unwrap();
        idle.set_defer_accept(10);
        let h = server.set.add(idle);
        client.socket().send_slice(b"early").unwrap();
        client.socket().close();
        client.send(&mut server, 32_001);
        assert!(segment(&server.link.rx[0]).has(FIN));
        server.poll(32_002);
        let accepted = server.set.get_mut::<Socket>(h);
        assert_eq!(accepted.state(), State::CloseWait);
        assert_eq!(accepted.peek(5).unwrap(), b"early");
        assert!(accepted.accept_ready());
        assert_eq!(
            server.socket().remote_endpoint(),
            first.socket().local_endpoint()
        );
        assert_eq!(server.iface.pop_filled_listener(), Some(local));
        assert_eq!(server.iface.pop_filled_listener(), None);
        assert_eq!(server.iface.protection_stats().half_open_recycled, 0);
        assert_eq!(server.iface.protection_stats().syn_cookies_accepted, 1);
    }
}

#[test]
fn completed_child_cannot_be_displaced_by_a_cookie() {
    let (mut first, mut server, mut client) = keyed(false);
    fill(&mut first, &mut server, 0);
    client.send(&mut server, 1);
    server.send(&mut client, 2);
    first.send(&mut server, 3);
    server.poll(4);
    assert!(server.socket().accept_ready());
    client.send(&mut server, 5);
    server.poll(6);
    assert_eq!(
        server.socket().remote_endpoint(),
        first.socket().local_endpoint()
    );
    assert!(server.socket().timestamp_enabled());
    assert_eq!(server.iface.protection_stats().syn_cookies_accepted, 0);
    assert_eq!(server.iface.protection_stats().half_open_recycled, 0);
}

#[derive(Debug)]
struct Gate(AtomicBool);
impl ReceiveFilter for Gate {
    fn keep(&self, wire: &[u8]) -> usize {
        if self.0.load(Ordering::Relaxed) {
            wire.len()
        } else {
            0
        }
    }
}

#[test]
fn filter_applies_to_both_legs_and_defer_accept_waits_for_data() {
    let (mut first, mut server, mut client) = keyed(false);
    let gate = Arc::new(Gate(AtomicBool::new(true)));
    server.socket().set_receive_filter(Some(gate.clone()));
    server.socket().set_defer_accept(10);
    fill(&mut first, &mut server, 0);
    client.send(&mut server, 1);
    let request = server.link.rx[0].clone();
    gate.0.store(false, Ordering::Relaxed);
    server.poll(2);
    assert!(server.link.tx.is_empty());
    gate.0.store(true, Ordering::Relaxed);
    server.link.rx.push_back(request);
    server.send(&mut client, 3);
    client.send(&mut server, 4);
    let ack = server.link.rx[0].clone();
    gate.0.store(false, Ordering::Relaxed);
    server.poll(5);
    assert_eq!(
        server.socket().remote_endpoint(),
        first.socket().local_endpoint()
    );
    gate.0.store(true, Ordering::Relaxed);
    server.link.rx.push_back(ack);
    server.poll(6);
    assert_eq!(server.socket().state(), State::Established);
    assert!(!server.socket().accept_ready());
    client.socket().send_slice(b"x").unwrap();
    client.send(&mut server, 7);
    server.poll(8);
    assert!(server.socket().accept_ready());
    assert_eq!(server.iface.protection_stats().syn_cookies_sent, 1);
}
#[test]
fn only_the_expected_ack_can_complete_the_cookie() {
    for v6 in [false, true] {
        let (mut first, mut server, mut client) = keyed(v6);
        fill(&mut first, &mut server, 0);
        client.send(&mut server, 1);
        server.send(&mut client, 2);
        client.send(&mut server, 3);
        let original = server.link.rx.pop_front().unwrap();
        let p = IpPacket::parse(&original.0).unwrap();
        let h = p.header;
        let ack = segment(&original);
        let mut moved = original.clone();
        moved.1.ingress_index = 7;
        server.link.rx.push_back(moved);
        for other in [
            Tcp {
                seq: ack.seq.wrapping_add(1),
                ..ack
            },
            Tcp {
                src_port: 3002,
                ..ack
            },
            Tcp {
                ack: (ack.ack.wrapping_sub(1) ^ 8).wrapping_add(1),
                ..ack
            },
            Tcp {
                ack: ack.ack.wrapping_add(16),
                ..ack
            },
        ] {
            let mut f = original.clone();
            other
                .emit(h.source, h.destination, &mut f.0[h.size()..])
                .unwrap();
            server.link.rx.push_back(f);
        }
        server.poll(4);
        assert_eq!(server.iface.protection_stats().syn_cookies_invalid, 5);
        assert_eq!(
            server.socket().remote_endpoint(),
            first.socket().local_endpoint()
        );
        assert!(server.link.tx.is_empty());
        server.link.rx.push_back(original);
        server.poll(5);
        assert!(server.socket().accept_ready());
    }
}

#[test]
fn stale_cookie_expires_even_during_ongoing_overflow() {
    let (mut first, mut server, mut client) = keyed(true);
    server
        .socket()
        .set_handshake_timeout(Duration::from_secs(120));
    fill(&mut first, &mut server, 0);
    client.send(&mut server, 1);
    let request = server.link.rx[0].clone();
    server.send(&mut client, 2);
    client.send(&mut server, 3);
    let ack = server.link.rx.pop_front().unwrap();
    server.link.rx.push_back(request);
    server.poll(64_000);
    assert_eq!(server.iface.protection_stats().syn_cookies_sent, 2);
    server.link.rx.push_back(ack);
    server.poll(64_001);
    assert_eq!(server.iface.protection_stats().syn_cookies_invalid, 1);
    assert_eq!(
        server.socket().remote_endpoint(),
        first.socket().local_endpoint()
    );
}

#[test]
fn listener_replacement_retires_outstanding_cookies() {
    let (mut first, mut server, mut client) = keyed(false);
    let local = first.socket().remote_endpoint().unwrap();
    fill(&mut first, &mut server, 0);
    client.send(&mut server, 1);
    let request = server.link.rx[0].clone();
    server.send(&mut client, 2);
    client.send(&mut server, 3);
    let ack = server.link.rx.pop_front().unwrap();
    server.set.remove(server.h);
    let mut replacement = Socket::new(8192, 8192);
    replacement.listen_queued(local, 10).unwrap();
    server.h = server.set.add(replacement);
    let mut peer = Side::new("10.0.0.1:3003".parse().unwrap(), Some(local), 8192);
    peer.send(&mut server, 4);
    server.poll(5);
    server.link.rx.push_back(request);
    server.poll(6);
    server.link.rx.push_back(ack);
    server.poll(7);
    assert_eq!(server.iface.protection_stats().syn_cookies_invalid, 1);
    assert_eq!(
        server.socket().remote_endpoint(),
        peer.socket().local_endpoint()
    );
}

#[test]
fn parallel_cookies_survive_accepting_the_first_child() {
    let (mut first, mut server, mut client) = keyed(false);
    let local = first.socket().remote_endpoint().unwrap();
    let peer = |port| {
        Side::new(
            SocketAddr::new("10.0.0.1".parse().unwrap(), port),
            Some(local),
            8192,
        )
    };
    fill(&mut first, &mut server, 0);
    let mut second = peer(3002);
    let mut extra = Socket::new(8192, 8192);
    extra.listen_queued(local, 10).unwrap();
    let second_slot = server.set.add(extra);
    second.send(&mut server, 1);
    server.poll(2);
    server.link.tx.clear();
    let mut next = peer(3003);
    client.send(&mut server, 3);
    server.send(&mut client, 4);
    next.send(&mut server, 5);
    server.send(&mut next, 6);
    client.send(&mut server, 7);
    server.poll(8);
    assert!(server.socket().accept_ready());
    server.socket().leave_accept_queue();
    next.send(&mut server, 9);
    server.poll(10);
    assert!(server.set.get::<Socket>(second_slot).accept_ready());
    assert_eq!(server.iface.protection_stats().syn_cookies_accepted, 2);
}

#[test]
fn plain_listener_recovers_after_original_half_open_times_out() {
    let (mut first, mut server, mut client) = keyed(true);
    server.set.remove(server.h);
    let mut plain = Socket::new(4096, 4096);
    plain
        .listen(first.socket().remote_endpoint().unwrap())
        .unwrap();
    plain.set_handshake_timeout(Duration::from_millis(20));
    server.h = server.set.add(plain);
    first.send(&mut server, 0);
    server.send(&mut first, 0);
    client.send(&mut server, 1);
    server.send(&mut client, 2);
    server.poll(20);
    assert!(server.socket().is_listening());
    client.send(&mut server, 22);
    server.poll(23);
    assert_eq!(server.socket().state(), State::Established);
    assert_eq!(server.iface.protection_stats().half_open_recycled, 0);
    assert_eq!(server.iface.protection_stats().syn_cookies_accepted, 1);
    assert_eq!(server.iface.pop_filled_listener(), None);
}

#[test]
fn cookie_reply_budget_is_lazy_and_does_not_gate_completion() {
    let (mut first, mut server, mut client) = keyed(false);
    fill(&mut first, &mut server, 0);
    client.send(&mut server, 1);
    let request = server.link.rx[0].clone();
    server.send(&mut client, 2);
    for _ in 0..256 {
        server.link.rx.push_back(request.clone());
        server.poll(2);
        server.link.tx.clear();
    }
    let stats = server.iface.protection_stats();
    assert_eq!(
        (stats.syn_cookies_sent, stats.syn_cookies_limited),
        (256, 1)
    );
    assert_eq!(server.set.len(), 1);
    assert_eq!(server.deadline(2), Some(1000));
    server.link.rx.push_back(request);
    server.poll(3);
    assert_eq!(server.iface.protection_stats().syn_cookies_sent, 257);
    client.send(&mut server, 3);
    server.poll(3);
    assert!(server.socket().accept_ready());
}
#[test]
fn overflow_uses_conservative_options_without_a_shared_timestamp_clock() {
    for custom in [false, true] {
        let (mut first, mut server, mut client) = keyed(custom);
        if custom {
            server.socket().set_tsval_generator(Some(|| 42));
        } else {
            client.socket().set_timestamps(false);
        }
        fill(&mut first, &mut server, 0);
        client.send(&mut server, 1);
        server.send(&mut client, 2);
        let reply = segment(&client.link.rx[0]);
        assert_eq!(reply.flags, SYN | ACK);
        assert!(reply.options.sack_permitted);
        assert_eq!(reply.options.timestamp, None);
        assert_eq!(reply.options.scale, None);
        client.send(&mut server, 3);
        server.poll(4);
        assert!(server.socket().accept_ready());
        assert!(!server.socket().timestamp_enabled());
        assert!(!server.socket().ecn_negotiated());
        assert_eq!(server.socket().transport_info()[5], 65535);
    }
}

#[test]
fn timestamp_echo_is_bound_to_the_cookie_across_clock_wrap() {
    for v6 in [false, true] {
        let (mut first, mut server, mut client) = keyed(v6);
        let base = u64::from(u32::MAX) - 3;
        fill(&mut first, &mut server, base);
        client.send(&mut server, base + 1);
        server.send(&mut client, base + 2);
        client.send(&mut server, base + 4);
        let good = server.link.rx.pop_front().unwrap();
        let ip = IpPacket::parse(&good.0).unwrap().header;
        for mask in [1, 16, 256, 512] {
            let mut t = segment(&good);
            t.options.timestamp.as_mut().unwrap().1 ^= mask;
            let mut f = good.clone();
            t.emit(ip.source, ip.destination, &mut f.0[ip.size()..])
                .unwrap();
            server.link.rx.push_back(f);
        }
        server.poll(base + 5);
        assert_eq!(server.iface.protection_stats().syn_cookies_invalid, 4);
        assert!(!server.socket().accept_ready());
        server.link.rx.push_back(good);
        server.poll(base + 6);
        assert!(server.socket().accept_ready());
        assert_eq!(server.socket().transport_info()[5], 256 * 1024);
        server.socket().send_slice(b"after wrap").unwrap();
        server.send(&mut client, base + 7);
        client.poll(base + 8);
        assert_eq!(client.socket().peek(20).unwrap(), b"after wrap");
    }
}
