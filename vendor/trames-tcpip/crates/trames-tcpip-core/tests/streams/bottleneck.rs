//! Two independent IP links compete for a byte-limited FIFO. Time is simulated.
//! This is a reproducible comparison of our controllers, not a host benchmark.
use super::*;
use CongestionControl::{Bbr, Cubic};

const MS: u64 = 1000;
const START: u64 = 500 * MS;
const MEASURE: u64 = 3_000 * MS;
const WINDOW: u64 = 12_000 * MS;
const LIMIT: usize = 2 * 1024 * 1024;
const PAIRS: [[CongestionControl; 2]; 4] = [[Cubic, Cubic], [Bbr, Bbr], [Cubic, Bbr], [Bbr, Cubic]];

struct Flow {
    sender: Side,
    receiver: Side,
    sent: usize,
    received: usize,
    pattern: Vec<u8>,
    replies: VecDeque<(u64, Frame)>,
    drops: usize,
}

impl Flow {
    fn new(mode: CongestionControl, id: usize, delay: u64) -> Self {
        let (mut sender, mut receiver) = pair(false, LIMIT);
        sender.socket().set_owned_buffer_budget(false, LIMIT);
        sender.socket().set_congestion_control(mode);
        sender.socket().set_pacing(true);
        sender.poll_at(Instant::ZERO);
        receiver.link.rx.append(&mut sender.link.tx);
        receiver.poll_at(Instant::from_micros(delay));
        sender.link.rx.append(&mut receiver.link.tx);
        sender.poll_at(Instant::from_micros(2 * delay));
        receiver.link.rx.append(&mut sender.link.tx);
        receiver.poll_at(Instant::from_micros(3 * delay));
        receiver.socket().leave_accept_queue();
        Self {
            sender,
            receiver,
            sent: 0,
            received: 0,
            pattern: (0..65521).map(|n| ((n + id * 113) % 251) as u8).collect(),
            replies: VecDeque::new(),
            drops: 0,
        }
    }

    fn advance(&mut self, now: u64, start: u64, stop: u64, delay: u64) {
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
        self.sender.poll_at(Instant::from_micros(now));
        self.receiver.poll_at(Instant::from_micros(now));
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
        self.replies
            .extend(self.receiver.link.tx.drain(..).map(|f| (now + delay, f)));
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

fn rates(bytes: [usize; 2], elapsed: u64) -> (f64, f64, f64) {
    let [a, b] = bytes.map(|n| n as f64 * 8.0 / elapsed as f64);
    let jain = (a + b).powi(2) / (2.0 * (a * a + b * b));
    (a, b, jain)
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
    let stop = MEASURE + windows * WINDOW;
    let delay = rtt * MS / 2;
    let bytes_per_ms = mbps * 125;
    let capacity = bytes_per_ms * rtt * depth * MS;
    let mut flows = [Flow::new(modes[0], 0, delay), Flow::new(modes[1], 1, delay)];
    let mut pipe: VecDeque<(u64, usize, Frame)> = VecDeque::new();
    let mut free_at = 0;
    let mut measured = [0; 2];
    let mut previous = [0; 2];
    let mut now = START;
    while now < stop + 60_000 * MS {
        while pipe.front().is_some_and(|&(at, _, _)| at <= now) {
            let (_, id, frame) = pipe.pop_front().unwrap();
            flows[id].receiver.link.rx.push_back(frame);
        }
        for (id, flow) in flows.iter_mut().enumerate() {
            flow.advance(now, START + stagger * MS * id as u64, stop, delay);
            if now == MEASURE {
                measured[id] = flow.received;
                previous[id] = flow.received;
            } else if now == stop {
                measured[id] = flow.received - measured[id];
            }
        }
        if windows > 1 && now > MEASURE && now <= stop && (now - MEASURE).is_multiple_of(WINDOW) {
            let bytes = core::array::from_fn(|i| {
                let received = flows[i].received;
                received - core::mem::replace(&mut previous[i], received)
            });
            let (a, b, jain) = rates(bytes, WINDOW);
            let end = now / 1_000_000;
            println!(
                "end={end}s {depth}BDP {modes:?} stagger={stagger}ms Mbps={a:.3},{b:.3} J={jain:.3}"
            );
            assert!(a > 0.0 && b > 0.0, "stalled during window ending at {end}s");
        }
        // Rotate the tie-break each tick. Charge complete IP packets, with
        // fractional serialization time carried over between packets.
        let ready = now * bytes_per_ms;
        free_at = free_at.max(ready);
        let first = (now / tick) as usize & 1;
        while flows.iter().any(|f| !f.sender.link.tx.is_empty()) {
            for id in [first, 1 - first] {
                let Some(frame) = flows[id].sender.link.tx.pop_front() else {
                    continue;
                };
                let end = free_at + frame.0.len() as u64 * MS;
                if end - ready > capacity {
                    flows[id].drops += 1;
                } else {
                    let due = end.div_ceil(bytes_per_ms * tick) * tick;
                    pipe.push_back((due + delay, id, frame));
                    free_at = end;
                }
            }
        }
        if now >= stop
            && flows
                .iter_mut()
                .all(|f| f.sender.socket().send_queue() == 0)
        {
            break;
        }
        // Refill once per ms in both modes. The fine loop also wakes for
        // each packet arrival and protocol deadline between refills.
        let mut next = (now / MS + 1) * MS;
        if tick == 1 {
            if let Some((at, _, _)) = pipe.front() {
                next = next.min(*at);
            }
            for f in &mut flows {
                next = f.next(now, next);
            }
        }
        assert!(next > now);
        now = next;
    }
    for (f, bytes) in flows.iter_mut().zip(measured) {
        assert_eq!(f.received, f.sent, "{modes:?}");
        assert_eq!(f.sender.socket().send_queue(), 0);
        assert!(bytes != 0, "no goodput for {modes:?}");
    }
    let (a, b, jain) = rates(measured, stop - MEASURE);
    println!(
        "{mbps}Mbps {rtt}ms {depth}BDP {modes:?} tick={tick}us stagger={stagger}ms Mbps={a:.3},{b:.3} J={jain:.3} drops={},{}",
        flows[0].drops, flows[1].drops
    );
    assert!((a + b) / mbps as f64 >= 0.90, "bottleneck underfilled");
    if tick == MS || rtt <= 20 {
        assert!(jain >= 0.90, "uneven goodput for {modes:?}");
    } else if windows > 1 {
        assert!(
            a.min(b) >= mbps as f64 * 0.10,
            "sustained starvation for {modes:?}"
        );
    } else {
        // A late arrival can still be disadvantaged in the long-RTT
        // drop-tail cases. Catch stalls even if both senders later drain.
        assert!(a.min(b) >= mbps as f64 * 0.01, "starvation for {modes:?}");
    }
}

#[test]
#[ignore = "paced senders sharing a simulated FIFO"]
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
