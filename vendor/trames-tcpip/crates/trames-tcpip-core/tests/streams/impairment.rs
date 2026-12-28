//! A reproducible event queue, advancing virtual time directly to the
//! next packet or protocol timer. No dependence on wall-clock scheduling.
use super::*;
use std::collections::BTreeMap;
use trames_tcpip_core::{
    device::segment_tcp,
    socket::tcp::{EcnMode, MtuDiscovery},
};

struct Network {
    sequence: u64,
    ticks_per_ms: u64,
    events: BTreeMap<u64, Vec<(bool, Frame)>>,
}
impl Network {
    fn random(&mut self) -> u64 {
        self.sequence = self
            .sequence
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.sequence >> 32
    }
    fn send(&mut self, now: u64, reverse: bool, link: &mut Link) {
        while let Some((p, meta)) = link.tx.pop_front() {
            let frames = if meta.tcp_segment_size == 0 {
                vec![p]
            } else {
                segment_tcp(&p, meta.tcp_segment_size).unwrap()
            };
            for frame in frames {
                if self.random() % 100 < 5 {
                    continue;
                }
                let jitter = if self.random().is_multiple_of(10) {
                    25
                } else {
                    3
                };
                let delay = self.random() % (jitter * self.ticks_per_ms);
                let time = now + 3 * self.ticks_per_ms + delay;
                let frame = (frame, PacketMeta::default());
                if self.random() % 25 == 0 {
                    self.events
                        .entry(time + 2 * self.ticks_per_ms)
                        .or_default()
                        .push((reverse, frame.clone()));
                }
                self.events.entry(time).or_default().push((reverse, frame));
            }
        }
    }
}

fn trial(seed: u64, size: usize, tick_us: u64, automatic: bool) -> (u64, u64) {
    let mut net = Network {
        sequence: seed,
        ticks_per_ms: 1000 / tick_us,
        events: BTreeMap::new(),
    };
    let (mut a, mut b) = pair(seed & 1 != 0, size * 2);
    b.iface.set_tcp_sack(seed & 2 != 0);
    for side in [&mut a, &mut b] {
        side.socket().set_timestamps(seed & 4 != 0);
        side.socket().set_nagle_enabled(seed & 8 != 0);
        side.socket().set_ecn(EcnMode::Active);
        if !automatic {
            side.socket().set_pacing(seed & 16 != 0);
        }
        if seed & 32 != 0 {
            side.link.gso = 65535;
        }
        if seed & 256 != 0 {
            side.socket().set_congestion_control(CongestionControl::Bbr);
        } else if seed & 64 != 0 {
            side.socket()
                .set_congestion_control(CongestionControl::Reno);
        }
        if seed & 128 != 0 {
            side.socket().set_mtu_discovery(MtuDiscovery::Always);
        }
    }
    a.send(&mut b, 0);
    b.send(&mut a, 3);
    a.send(&mut b, 6);
    b.poll(9);
    b.socket().leave_accept_queue();
    let request: Vec<_> = (0..size).map(|i| (i % 251) as u8).collect();
    let response: Vec<_> = (0..size / 3).map(|i| (i % 239) as u8).collect();
    assert_eq!(a.socket().send_slice(&request), Ok(size));
    assert_eq!(b.socket().send_slice(&response), Ok(response.len()));
    let start = 10 * net.ticks_per_ms;
    let mut now = start;
    let mut turns = 0;
    loop {
        if let Some(ready) = net.events.remove(&now) {
            for (reverse, p) in ready {
                let dst = if reverse { &mut a } else { &mut b };
                dst.link.rx.push_back(p);
            }
        }
        let time = Instant::from_micros(now * tick_us);
        for (reverse, side) in [(false, &mut a), (true, &mut b)] {
            side.poll_at(time);
            assert_eq!(side.socket().failure(), None, "seed={seed} time={now}");
            net.send(now, reverse, &mut side.link);
        }
        let timer = [&mut a, &mut b].into_iter().filter_map(|s| {
            s.iface
                .poll_at(time, &mut s.set)
                .map(|d| d.total_micros().div_ceil(tick_us))
        });
        let Some(next) = net
            .events
            .keys()
            .next()
            .copied()
            .into_iter()
            .chain(timer)
            .min()
        else {
            break;
        };
        turns += 1;
        assert!(
            next > now && turns < 5000 && now < 900_000 * net.ticks_per_ms,
            "seed={seed} now={now} next={next} turns={turns}"
        );
        now = next;
    }
    assert_eq!(a.socket().send_queue(), 0, "seed={seed}");
    assert_eq!(b.socket().send_queue(), 0, "seed={seed}");
    assert_eq!(
        b.socket().peek(request.len()).unwrap(),
        request,
        "seed={seed}"
    );
    assert_eq!(
        a.socket().peek(response.len()).unwrap(),
        response,
        "seed={seed}"
    );
    let retransmissions =
        a.iface.transport_counters().retrans_segs + b.iface.transport_counters().retrans_segs;
    (now - start, retransmissions)
}

#[test]
fn bidirectional_loss_jitter_duplication_ack_loss_and_gso() {
    for seed in [
        0, 1, 2, 15, 19, 33, 62, 75, 90, 106, 135, 182, 205, 225, 254, 255, 256, 271, 309, 384, 511,
    ] {
        for automatic in [false, true] {
            trial(seed, 65537, 1000, automatic);
            trial(seed, 65537, 1, automatic);
        }
    }
    // Repeated, unrelated losses used to ratchet an IPv4 flow without
    // SACK down to a 16-byte payload with no way to probe back up.
    trial(2300, 128 * 1024 + 17, 1000, false);
}

#[test]
#[ignore = "extended loss and reordering sweep"]
fn extended_recovery_sweep() {
    sweep(1000, false);
}

#[test]
#[ignore = "extended loss and reordering sweep with fractional arrivals"]
fn extended_recovery_sweep_microseconds() {
    sweep(1, false);
}

#[test]
#[ignore = "loss and reordering with the default pacing policy"]
fn extended_recovery_sweep_automatic() {
    sweep(1000, true);
}

#[test]
#[ignore = "fractional arrivals with the default pacing policy"]
fn extended_recovery_sweep_automatic_microseconds() {
    sweep(1, true);
}

fn sweep(tick_us: u64, automatic: bool) {
    let count = std::env::var("TRAMES_TCP_SWEEP")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1024);
    let start = std::env::var("TRAMES_TCP_SEED")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let mut results = [(Vec::new(), 0u64), (Vec::new(), 0u64)];
    for seed in start..start + count {
        let (elapsed, retransmitted) = trial(seed, 128 * 1024 + 17, tick_us, automatic);
        let (times, total) = &mut results[usize::from(seed & 2 != 0)];
        times.push(elapsed);
        *total += retransmitted;
    }
    for (sack, (mut times, total)) in results.into_iter().enumerate() {
        if times.is_empty() {
            continue;
        }
        times.sort_unstable();
        let n = times.len();
        let percentile = |p: usize| times[(n * p).div_ceil(100) - 1];
        println!(
            "sack={sack} cases={n} tick={tick_us}us ticks_to_idle p50={} p95={} p99={} max={} retrans={total} automatic={automatic}",
            percentile(50),
            percentile(95),
            percentile(99),
            percentile(100)
        );
    }
}
