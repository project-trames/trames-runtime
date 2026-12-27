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
                let delay = if self.random() % 10 == 0 {
                    self.random() % 25
                } else {
                    self.random() % 3
                };
                let time = now + 3 + delay;
                let frame = (frame, PacketMeta::default());
                if self.random() % 25 == 0 {
                    self.events
                        .entry(time + 2)
                        .or_default()
                        .push((reverse, frame.clone()));
                }
                self.events.entry(time).or_default().push((reverse, frame));
            }
        }
    }
}

fn trial(seed: u64, size: usize) {
    let mut net = Network {
        sequence: seed,
        events: BTreeMap::new(),
    };
    let (mut a, mut b) = pair(seed & 1 != 0, size * 2);
    b.iface.set_tcp_sack(seed & 2 != 0);
    for side in [&mut a, &mut b] {
        side.socket().set_timestamps(seed & 4 != 0);
        side.socket().set_nagle_enabled(seed & 8 != 0);
        side.socket().set_ecn(EcnMode::Active);
        side.socket().set_pacing(seed & 16 != 0);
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
    let mut now = 10;
    let mut turns = 0;
    loop {
        if let Some(ready) = net.events.remove(&now) {
            for (reverse, p) in ready {
                let dst = if reverse { &mut a } else { &mut b };
                dst.link.rx.push_back(p);
            }
        }
        for (reverse, side) in [(false, &mut a), (true, &mut b)] {
            side.poll(now);
            assert_eq!(side.socket().failure(), None, "seed={seed} time={now}");
            net.send(now, reverse, &mut side.link);
        }
        let Some(next) = net
            .events
            .first_key_value()
            .map(|(&t, _)| t)
            .into_iter()
            .chain(a.deadline(now))
            .chain(b.deadline(now))
            .min()
        else {
            break;
        };
        turns += 1;
        assert!(
            next > now && turns < 5000 && now < 900000,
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
}

#[test]
fn bidirectional_loss_jitter_duplication_ack_loss_and_gso() {
    for seed in [
        0, 1, 2, 15, 19, 33, 62, 75, 90, 106, 135, 182, 205, 225, 254, 255, 256, 271, 309, 384, 511,
    ] {
        trial(seed, 65537);
    }
    // Repeated, unrelated losses used to ratchet an IPv4 flow without
    // SACK down to a 16-byte payload with no way to probe back up.
    trial(2300, 128 * 1024 + 17);
}

#[test]
#[ignore = "extended loss and reordering sweep"]
fn extended_recovery_sweep() {
    let count = std::env::var("TRAMES_TCP_SWEEP")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1024);
    let start = std::env::var("TRAMES_TCP_SEED")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    for seed in start..start + count {
        trial(seed, 128 * 1024 + 17);
    }
}
