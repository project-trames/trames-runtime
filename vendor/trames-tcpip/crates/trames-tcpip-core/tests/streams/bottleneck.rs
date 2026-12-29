//! Two independent IP links compete for a byte-limited FIFO. Time is simulated.
//! This is a reproducible comparison of our controllers, not a host benchmark.
use super::*;
use CongestionControl::{Bbr, Cubic};

#[path = "bottleneck/fifo.rs"]
mod fifo;
#[path = "bottleneck/fq_codel.rs"]
mod fq_codel;
use fifo::{Case, Endpoint, MS};

const LIMIT: usize = 2 * 1024 * 1024;
const PAIRS: [[CongestionControl; 2]; 4] = [[Cubic, Cubic], [Bbr, Bbr], [Cubic, Bbr], [Bbr, Cubic]];

// The unpaced baseline can emit more than one poll budget in a burst.
// Service immediate work without advancing either stream's clock.
fn drive(side: &mut Side, now: u64) {
    for _ in 0..64 {
        let poll = side
            .iface
            .poll(Instant::from_micros(now), &mut side.link, &mut side.set);
        if !poll.budget_exhausted {
            return;
        }
    }
    panic!("protocol work did not quiesce at {now}");
}

struct Flow {
    sender: Side,
    receiver: Side,
    sent: usize,
    received: usize,
    pattern: Vec<u8>,
    reply_delay: u64,
    ack_interval: u64,
    spread: bool,
    replies: VecDeque<(u64, Frame)>,
}

impl Flow {
    fn new(mode: CongestionControl, id: usize, delay: u64, reply_delay: u64) -> Self {
        Self::with_peers(mode, id, delay, reply_delay, pair(false, LIMIT))
    }

    fn with_peers(
        mode: CongestionControl,
        id: usize,
        delay: u64,
        reply_delay: u64,
        (mut sender, mut receiver): (Side, Side),
    ) -> Self {
        sender.socket().set_owned_buffer_budget(false, LIMIT);
        sender.socket().set_congestion_control(mode);
        sender.poll_at(Instant::ZERO);
        receiver.link.rx.append(&mut sender.link.tx);
        receiver.poll_at(Instant::from_micros(delay));
        sender.link.rx.append(&mut receiver.link.tx);
        sender.poll_at(Instant::from_micros(delay + reply_delay));
        receiver.link.rx.append(&mut sender.link.tx);
        receiver.poll_at(Instant::from_micros(2 * delay + reply_delay));
        receiver.socket().leave_accept_queue();
        Self {
            sender,
            receiver,
            sent: 0,
            received: 0,
            pattern: (0..65521).map(|n| ((n + id * 113) % 251) as u8).collect(),
            reply_delay,
            ack_interval: 0,
            spread: false,
            replies: VecDeque::new(),
        }
    }
}

impl Endpoint for Flow {
    fn receive(&mut self, packet: Vec<u8>) {
        self.receiver
            .link
            .rx
            .push_back((packet, PacketMeta::default()));
    }
    fn transmit(&mut self) -> Option<Vec<u8>> {
        self.sender.link.tx.pop_front().map(|(ip, meta)| {
            assert_eq!(meta.tcp_segment_size, 0);
            ip
        })
    }
    fn drained(&mut self) -> bool {
        self.sender.socket().send_queue() == 0
    }
    fn totals(&self) -> (usize, usize) {
        (self.sent, self.received)
    }
    fn advance(&mut self, now: u64, start: u64, stop: u64) {
        while self.replies.front().is_some_and(|&(at, _)| at <= now) {
            self.sender
                .link
                .rx
                .push_back(self.replies.pop_front().unwrap().1);
        }
        if (start..stop).contains(&now) && now.is_multiple_of(MS) {
            let offset = self.sent % self.pattern.len();
            self.sent += self
                .sender
                .socket()
                .send_slice(&self.pattern[offset..])
                .unwrap();
        }
        drive(&mut self.sender, now);
        drive(&mut self.receiver, now);
        assert_eq!(self.sender.socket().failure(), None, "at {now}");
        assert_eq!(self.receiver.socket().failure(), None, "at {now}");
        while self.receiver.socket().recv_queue() != 0 {
            let expected = &self.pattern[self.received % self.pattern.len()..];
            let bytes = self.receiver.socket().peek(expected.len()).unwrap();
            let count = bytes.len();
            assert!(
                count > 0 && bytes == &expected[..count],
                "at byte {}",
                self.received
            );
            self.receiver.socket().discard_received(count).unwrap();
            self.received += count;
        }
        let mut reply_at = now + self.reply_delay;
        // Establish base delay with a smooth reverse path. Starting at
        // second two, release in FIFO order at the slot boundary or over
        // the first sixteenth of the following slot.
        if self.ack_interval != 0 && now >= 2_000 * MS {
            let slot = self.ack_interval;
            let within = if self.spread {
                ((reply_at - 1) % slot) / 16
            } else {
                0
            };
            reply_at = reply_at.div_ceil(slot) * slot + within;
        }
        self.replies
            .extend(self.receiver.link.tx.drain(..).map(|f| (reply_at, f)));
    }

    fn next(&mut self, now: u64, mut until: u64) -> u64 {
        for side in [&mut self.sender, &mut self.receiver] {
            if let Some(at) = side.iface.poll_at(Instant::from_micros(now), &mut side.set) {
                until = until.min(at.total_micros().max(now + 1));
            }
        }
        if let Some((t, _)) = self.replies.front() {
            until = until.min(*t);
        }
        until
    }
}

fn compete(
    modes: [CongestionControl; 2],
    mbps: u64,
    rtt: u64,
    depth: u64,
    tick: u64,
    stagger: u64,
    windows: u64,
) {
    let case = Case {
        modes,
        mbps,
        rtt,
        depth,
        tick,
        stagger,
        windows,
    };
    let delay = case.delay();
    let mut a = Flow::new(modes[0], 0, delay, delay);
    let mut b = Flow::new(modes[1], 1, delay, delay);
    let (a, b, jain) = case.run([&mut a, &mut b], |end, index| {
        assert!(index >= 0.90, "uneven window ending at {end}s");
    });
    assert!((a + b) / mbps as f64 >= 0.90, "bottleneck underfilled");
    let minimum = if windows > 1 { 0.98 } else { 0.90 };
    assert!(jain >= minimum, "uneven goodput for {modes:?}");
}

#[test]
#[ignore = "default senders sharing a simulated FIFO"]
fn competing_congestion_controllers() {
    for (mbps, rtt, depth) in [(12, 20, 1), (48, 80, 1), (48, 80, 2)] {
        for modes in PAIRS {
            compete(modes, mbps, rtt, depth, MS, 500, 1);
        }
    }
}

#[test]
#[ignore = "event-driven senders sharing a simulated FIFO"]
fn microsecond_bottlenecks() {
    for (mbps, rtt, depth) in [(12, 20, 1), (48, 80, 1), (48, 80, 2), (96, 5, 1)] {
        for modes in PAIRS {
            compete(modes, mbps, rtt, depth, 1, 500, 1);
        }
    }
}

#[test]
#[ignore = "sensitivity to when a competing flow joins a long-RTT FIFO"]
fn staggered_high_bdp() {
    for depth in [1, 2] {
        for modes in PAIRS {
            // The reference 500 ms offset is covered above.
            for stagger in [0, 80, 240, 400, 480, 560, 720, 900, 1200, 1800] {
                compete(modes, 48, 80, depth, 1, stagger, 1);
            }
        }
    }
}

#[test]
#[ignore = "additional rates, propagation delays and offsets outside the reference matrix"]
fn varied_high_bdp() {
    for (mbps, rtt, depth) in [
        (16, 40, 1),
        (20, 100, 2),
        (64, 60, 1),
        (32, 120, 2),
        (96, 100, 1),
        (160, 30, 1),
        (12, 150, 1),
    ] {
        for modes in PAIRS {
            for stagger in [0, 510, 1650] {
                compete(modes, mbps, rtt, depth, 1, stagger, 1);
            }
        }
    }
}

#[test]
#[ignore = "two minutes of contention, reported in twelve-second windows"]
fn sustained_high_bdp() {
    for depth in [1, 2] {
        for modes in PAIRS {
            for stagger in [0, 480, 500, 1800] {
                compete(modes, 48, 80, depth, 1, stagger, 10);
            }
        }
    }
}

#[test]
#[ignore = "48→12→48 Mbps steps and independent post-serialization loss"]
fn changing_high_bdp() {
    use fifo::Profile;
    for (profile, windows) in [(Profile::Step, 1), (Profile::Step, 10), (Profile::Loss, 1)] {
        for depth in [1, 2] {
            for modes in PAIRS {
                for stagger in [0, 480, 500, 1800] {
                    let case = Case {
                        modes,
                        mbps: 48,
                        rtt: 80,
                        depth,
                        tick: 1,
                        stagger,
                        windows,
                    };
                    let delay = case.delay();
                    let mut a = Flow::new(modes[0], 0, delay, delay);
                    let mut b = Flow::new(modes[1], 1, delay, delay);
                    let (a, b, jain) = case.run_profile(
                        [&mut a, &mut b],
                        profile,
                        |_, _| {},
                        |phase, a, b, index| {
                            assert!(a > 0.0 && b > 0.0, "stalled in phase {phase}");
                            if profile == Profile::Step && phase == 3 {
                                assert!(index >= 0.90, "uneven after restoring capacity");
                                assert!(a + b >= 0.75 * 48.0, "slow to regain capacity");
                            }
                        },
                    );
                    if profile == Profile::Step {
                        assert!(jain >= if windows == 1 { 0.90 } else { 0.98 });
                        assert!(a + b >= 0.85 * 36.0);
                    } else if modes[0] == modes[1] {
                        assert!(jain >= 0.90);
                        if modes[0] == Bbr {
                            assert!(a + b >= 0.80 * 48.0);
                        }
                    }
                }
            }
        }
    }
}
fn with_ack_trains(case: Case, interval: u64, spread: bool, asymmetric: bool) -> (f64, f64, f64) {
    let delay = case.delay();
    let mut a = Flow::new(case.modes[0], 0, delay, delay);
    let mut b = Flow::new(case.modes[1], 1, delay, delay);
    a.ack_interval = interval * MS;
    b.ack_interval = if asymmetric { 0 } else { a.ack_interval };
    a.spread = spread;
    b.spread = spread;
    println!("interval_ms={interval} spread={spread} asymmetric={asymmetric}");
    let result = case.run([&mut a, &mut b], |_, _| {});
    assert!(result.0 > 0.0 && result.1 > 0.0);
    result
}

#[test]
fn ack_silence_does_not_collapse_a_shared_bottleneck() {
    let case = Case {
        modes: [Bbr, Bbr],
        mbps: 96,
        rtt: 32,
        depth: 2,
        tick: 1,
        stagger: 0,
        windows: 1,
    };
    let (a, b, j) = with_ack_trains(case, 64, false, false);
    assert!(a + b >= 0.90 * 96.0 && j >= 0.90);
}

#[test]
#[ignore = "paired senders with slotted ACK delivery"]
fn high_bdp_ack_trains() {
    let pairs = [[Bbr, Bbr], [Bbr, Cubic]];
    for (mbps, rtt) in [(48, 8), (96, 16), (48, 20), (96, 32), (48, 40), (96, 80)] {
        for slots in 0..=4 {
            for modes in pairs {
                for stagger in [0, 480] {
                    let case = Case {
                        modes,
                        mbps,
                        rtt,
                        depth: 2,
                        tick: 1,
                        stagger,
                        windows: 1,
                    };
                    with_ack_trains(case, slots * rtt / 2, false, false);
                }
            }
        }
    }
    // Vary service, queue depth and return-link symmetry independently
    // of the reference cases, and spread each train out in time.
    for (mbps, rtt) in [(24, 12), (64, 28), (128, 60)] {
        for depth in [1, 3] {
            for asymmetric in [false, true] {
                for slots in 1..=4 {
                    for modes in pairs {
                        let case = Case {
                            modes,
                            mbps,
                            rtt,
                            depth,
                            tick: 1,
                            stagger: 375,
                            windows: 1,
                        };
                        with_ack_trains(case, slots * rtt / 2, true, asymmetric);
                    }
                }
            }
        }
    }
}
