//! Reuse the same two interfaces and socket sets across waves of short flows.
//! Keep two streams open so that shrinking a table must preserve live handles.
use super::*;
use std::{
    io::{self, Write},
    time::Duration,
};

fn exchange(a: &mut Side, b: &mut Side, pairs: &[Pair], wave: u64, mut at: u64) -> u64 {
    for (batch, group) in pairs.chunks(BATCH).enumerate() {
        let payload = |i: usize| {
            let mut data = [0u8; 64];
            data[..8].copy_from_slice(&wave.to_be_bytes());
            data[8..16].copy_from_slice(&((batch * BATCH + i) as u64).to_be_bytes());
            data
        };
        for (i, &(c, s)) in group.iter().enumerate() {
            let mut data = payload(i);
            a.set
                .get_mut::<Socket>(c)
                .send_owned(data.to_vec())
                .unwrap();
            data[16] = 1;
            assert_eq!(
                b.set.get_mut::<Socket>(s).send_slice(&data).unwrap(),
                data.len()
            );
        }
        a.pass(b, Instant::from_millis(at));
        b.pass(a, Instant::from_millis(at + 1));
        a.pass(b, Instant::from_millis(at + 2));
        b.pass(a, Instant::from_millis(at + 3));
        for (i, &(c, s)) in group.iter().enumerate() {
            let mut data = payload(i);
            let server = b.set.get_mut::<Socket>(s);
            let client = a.set.get_mut::<Socket>(c);
            assert_eq!(client.send_queue(), 0);
            assert_eq!(server.send_queue(), 0);
            assert_eq!(server.recv_owned(BUFFER), data);
            data[16] = 1;
            client
                .recv_with(BUFFER, |first, last| {
                    assert_eq!(data.split_at(first.len()), (first, last));
                    (data.len(), ())
                })
                .unwrap();
        }
        at += 4;
    }
    at
}

fn retire(a: &mut Side, b: &mut Side, pairs: &[Pair], at: u64) -> u64 {
    let now = Instant::from_millis;
    for &(c, _) in pairs {
        a.set.get_mut::<Socket>(c).close();
    }
    a.pass(b, now(at));
    b.pass(a, now(at + 1));
    a.pass(b, now(at + 2));
    for &(_, s) in pairs {
        let server = b.set.get_mut::<Socket>(s);
        assert_eq!(server.state(), State::CloseWait);
        server.close();
    }
    b.pass(a, now(at + 3));
    a.pass(b, now(at + 4));
    b.pass(a, now(at + 5));
    for &(c, s) in pairs {
        assert_eq!(a.set.get::<Socket>(c).state(), State::TimeWait);
        assert_eq!(b.set.get::<Socket>(s).state(), State::Closed);
    }
    let expired = at + 60_005;
    a.pass(b, now(expired));
    b.pass(a, now(expired));
    for &(c, s) in pairs {
        assert_eq!(a.set.get::<Socket>(c).state(), State::Closed);
        assert!(a.set.try_remove(c).is_some());
        assert!(b.set.try_remove(s).is_some());
    }
    expired + 1
}

fn idle(side: &mut Side, at: u64, live: usize, shrink: bool) {
    let now = Instant::from_millis(at);
    assert!(side.link.input.is_empty() && side.link.output.is_empty());
    assert_eq!(side.set.len(), live);
    assert_eq!(side.iface.poll_at(now, &mut side.set), None);
    if shrink {
        side.set.trim_idle_tcp_buffers(now, Duration::from_secs(1));
        side.set.shrink_to_fit();
        assert_eq!(side.set.capacity(), live);
    }
}

fn exercise(count: usize, mut keep_going: impl FnMut(u64, u64, usize) -> bool) -> (u64, u64) {
    let mut a = Side::new("192.0.2.1", "2001:db8::1");
    let mut b = Side::new("192.0.2.2", "2001:db8::2");
    let mut pairs = Vec::with_capacity(count + 2);
    let mut at = establish(&mut a, &mut b, &mut pairs, 2, false, 0);
    let mut stale = None;
    let mut wave = 0u64;
    loop {
        let queued = wave % 2 == 0;
        wave += 1;
        at = establish(&mut a, &mut b, &mut pairs, count, queued, at);
        if let Some((c, s)) = stale {
            assert!(a.set.try_remove(c).is_none() && b.set.try_remove(s).is_none());
        }
        stale = Some(pairs[2]);
        at = exchange(&mut a, &mut b, &pairs, wave, at);
        at = retire(&mut a, &mut b, &pairs[2..], at);
        pairs.truncate(2);
        let shrink = wave % 32 == 1;
        for side in [&mut a, &mut b] {
            idle(side, at, 2, shrink);
        }
        if shrink {
            for &(c, s) in &pairs {
                for stream in [a.set.get::<Socket>(c), b.set.get::<Socket>(s)] {
                    assert_eq!(stream.state(), State::Established);
                    assert_eq!(stream.buffer_allocation(true), 0);
                    assert_eq!(stream.buffer_allocation(false), 0);
                }
            }
        }
        if !keep_going(wave, at, a.set.capacity()) {
            break;
        }
    }
    at = retire(&mut a, &mut b, &pairs, at);
    for side in [&mut a, &mut b] {
        idle(side, at, 0, true);
    }
    (wave, at)
}

pub(super) fn run(mut args: impl Iterator<Item = String>) {
    let count: usize = args.next().expect("pairs per wave").parse().unwrap();
    let seconds: u64 = args.next().expect("wall seconds").parse().unwrap();
    let pause: u64 = args.next().expect("pause in ms").parse().unwrap();
    assert!(args.next().is_none());
    assert!((BATCH..=MAX_PAIRS).contains(&count));
    assert!((1..=86_400).contains(&seconds) && pause <= 60_000);
    let start = Wall::now();
    let deadline = start + Duration::from_secs(seconds);
    let mut report = start;
    let (wave, at) = exercise(count, |wave, at, slots| {
        if Wall::now() >= report {
            println!(
                "elapsed_s={} waves={wave} short={} protocol_ms={at} slots={}",
                start.elapsed().as_secs(),
                wave * count as u64,
                slots
            );
            io::stdout().flush().unwrap();
            report = Wall::now() + Duration::from_secs(60);
        }
        std::thread::sleep(
            Duration::from_millis(pause).min(deadline.saturating_duration_since(Wall::now())),
        );
        Wall::now() < deadline
    });
    println!(
        "done elapsed_s={} waves={wave} short={} protocol_ms={at} streams=0 slots=0",
        start.elapsed().as_secs(),
        wave * count as u64
    );
}

#[test]
fn uneven_batches_survive_slot_reuse_and_final_drain() {
    // A short last batch in both the handshake and data phases. Run both
    // admission paths and reallocate the first generation of trimmed slots.
    let count = 2 * BATCH + 1;
    let (waves, at) = exercise(count, |wave, _, slots| {
        if wave == 1 {
            assert_eq!(slots, 2);
        } else {
            assert!(slots >= count + 2);
        }
        wave < 3
    });
    assert_eq!(waves, 3);
    // Two permanent streams, three open/exchange/close waves, final close.
    assert_eq!(at, 4 + waves * (12 + 12 + 60_006) + 60_006);
}
