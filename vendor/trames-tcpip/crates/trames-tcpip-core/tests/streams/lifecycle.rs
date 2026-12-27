use super::*;

fn advance(a: &mut Side, mut now: u64, end: u64) {
    while let Some(at) = a.deadline(now) {
        if at > end {
            break;
        }
        assert!(at >= now);
        now = at;
        a.poll(at);
        assert!(a.deadline(at).is_none_or(|next| next > at));
    }
}

#[test]
fn an_unresponsive_peer_eventually_releases_data_fin_and_keepalive() {
    for v6 in [false, true] {
        for kind in 0..3 {
            let (mut a, _b) = connected(v6, 65536);
            match kind {
                0 => {
                    a.socket().send_slice(b"unanswered").unwrap();
                }
                1 => a.socket().close(),
                _ => a.socket().set_keep_alive(Some(Duration::from_secs(30))),
            }
            a.poll(10);
            if kind < 2 {
                advance(&mut a, 10, 924609);
                assert!(a.socket().is_active());
            }
            advance(&mut a, 10, 3600010);
            assert_eq!(a.socket().failure(), Some(Failure::TimedOut), "{v6} {kind}");
            assert_eq!(a.socket().send_queue(), 0);
            assert_eq!(a.deadline(3600010), None);
        }
        let (mut idle, _b) = connected(v6, 1024);
        idle.poll(3600010);
        assert_eq!(idle.deadline(3600010), None);
        assert!(idle.socket().is_active());
    }
}

#[test]
fn zero_window_replies_keep_the_sender_alive_without_granting_credit() {
    let (mut a, mut b) = connected(true, 1024);
    a.socket().send_slice(&[42; 1025]).unwrap();
    a.send(&mut b, 10);
    b.send(&mut a, 11);
    a.poll(12);
    assert_eq!(a.socket().send_queue(), 1);
    let mut now = 12;
    while now < 1_200_000 {
        let at = a.deadline(now).unwrap();
        a.send(&mut b, at);
        b.send(&mut a, at + 1);
        a.poll(at + 2);
        now = at + 2;
        assert!(a.socket().is_active());
        assert_eq!(a.socket().send_queue(), 1);
    }
    advance(&mut a, now, now + 1800000);
    assert_eq!(a.socket().failure(), Some(Failure::TimedOut));
}

#[test]
fn keepalive_interval_count_live_updates_and_user_override() {
    use trames_tcpip_core::socket::tcp::KeepAlive;
    let policy = KeepAlive {
        idle: Duration::from_secs(10),
        interval: Duration::from_secs(2),
        probes: 3,
    };
    for user in [None, Some(1), Some(20)] {
        let (mut a, mut b) = connected(false, 65536);
        a.socket().set_keepalive(Some(policy));
        a.socket().set_user_timeout(user.map(Duration::from_secs));
        let first = a.deadline(10).unwrap();
        assert_eq!(first, 10002);
        a.send(&mut b, first);
        b.send(&mut a, first + 10);
        a.poll(first + 20);
        let t = first + 10020;
        assert_eq!(a.deadline(first + 20), Some(t));
        a.poll(t);
        assert_eq!(a.deadline(t), Some(t + 2000));
        let probes = match user {
            None => 3,
            Some(1) => 1,
            _ => 5,
        };
        let end = t + probes * 2000;
        advance(&mut a, t, end - 1);
        assert_eq!(a.socket().state(), State::Established);
        assert_eq!(a.link.tx.len(), probes as usize);
        a.poll(end);
        assert_eq!(a.socket().failure(), Some(Failure::TimedOut));
        assert!(segment(a.link.tx.back().unwrap()).has(RST));
        assert_eq!(a.deadline(end), None);
    }
    let (mut a, _b) = connected(true, 65536);
    a.socket().set_keepalive(Some(policy));
    a.poll(10002);
    a.socket().set_keepalive(Some(KeepAlive {
        interval: Duration::from_millis(100),
        probes: 1,
        ..policy
    }));
    assert_eq!(a.deadline(10002), Some(10102));
    a.poll(10102);
    assert_eq!(a.socket().failure(), Some(Failure::TimedOut));
}

fn timestamps() -> (Side, Side) {
    let (mut a, mut b) = pair(true, 65536);
    a.socket().set_tsval_generator(Some(|| u32::MAX - 10));
    b.socket().set_tsval_generator(Some(|| 7));
    a.send(&mut b, 0);
    b.send(&mut a, 1);
    a.send(&mut b, 2);
    b.poll(3);
    b.socket().leave_accept_queue();
    assert!(a.socket().timestamp_enabled() && b.socket().timestamp_enabled());
    (a, b)
}

#[test]
fn paws_rejects_old_data_accepts_wrap_and_expires_recent_timestamp() {
    for (clock, at, accept) in [
        ((|| u32::MAX - 11) as fn() -> u32, 10, false),
        (|| 2, 10, true),
        (|| u32::MAX - 11, 24 * 86400000 + 10, true),
    ] {
        let (mut a, mut b) = timestamps();
        a.socket().set_tsval_generator(Some(clock));
        a.socket().send_slice(b"data").unwrap();
        a.send(&mut b, at);
        b.poll(at + 1);
        assert_eq!(b.socket().recv_queue(), if accept { 4 } else { 0 });
        b.poll(at + 11);
        assert_eq!(
            segment(&b.link.tx[0]).options.timestamp.unwrap().1,
            if accept { clock() } else { u32::MAX - 10 }
        );
        if !accept {
            // Use a fresh stream so the reset sequence equals RCV.NXT.
            let (mut a, mut b) = timestamps();
            a.socket().abort();
            a.send(&mut b, at + 12);
            b.poll(at + 13);
            assert_eq!(b.socket().failure(), Some(Failure::Reset));
        }
    }
}

#[test]
fn delayed_ack_echoes_the_first_unacknowledged_timestamp() {
    let (mut a, mut b) = timestamps();
    a.socket().set_nagle_enabled(false);
    a.socket().set_tsval_generator(Some(|| 3));
    a.socket().send_slice(b"A").unwrap();
    a.send(&mut b, 5);
    b.poll(6);
    a.socket().set_tsval_generator(Some(|| 4));
    a.socket().send_slice(b"B").unwrap();
    a.send(&mut b, 7);
    b.poll(8);
    assert_eq!(b.socket().recv_queue(), 2);
    assert_eq!(segment(&b.link.tx[0]).options.timestamp, Some((7, 3)));
}

#[test]
fn zero_window_probe_interval_is_independent_of_a_short_local_rto() {
    for (floor, expected) in [(20, 200), (200, 200), (350, 350)] {
        let local = "10.0.0.1:3000".parse().unwrap();
        let remote = "10.0.0.2:4000".parse().unwrap();
        let mut a = Side::with_config(
            local,
            Some(remote),
            1024,
            Config {
                tcp_min_rto: Duration::from_millis(floor),
                ..Default::default()
            },
        );
        let mut b = Side::new(remote, None, 1024);
        a.send(&mut b, 0);
        b.send(&mut a, 1);
        a.send(&mut b, 2);
        b.poll(3);
        b.socket().leave_accept_queue();
        a.socket().send_slice(&[9; 1025]).unwrap();
        a.send(&mut b, 10);
        b.send(&mut a, 11);
        a.poll(12);
        assert_eq!(a.socket().transport_info()[0], (floor * 1000) as u32);
        assert_eq!(a.socket().send_queue(), 1);
        assert_eq!(a.deadline(12), Some(12 + expected));
        a.poll(12 + expected - 1);
        assert!(a.link.tx.is_empty());
        a.send(&mut b, 12 + expected);
        assert_eq!(b.link.rx.len(), 1);
        assert!(segment(&b.link.rx[0]).payload.is_empty());
        b.send(&mut a, 13 + expected);
        a.poll(14 + expected);
        assert_eq!(a.deadline(14 + expected), Some(12 + 3 * expected));
        b.socket().discard_received(1024).unwrap();
        b.send(&mut a, 15 + expected);
        a.send(&mut b, 16 + expected);
        b.poll(17 + expected);
        assert_eq!(b.socket().peek(1).unwrap(), &[9]);
    }
}
