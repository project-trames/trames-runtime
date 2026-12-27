//! Two independent IP links compete for a byte-limited FIFO. Time is simulated.
//! This is a reproducible comparison of our controllers, not a host benchmark.
use super::*;
use CongestionControl::{Bbr, Cubic};

const START: u64 = 500;
const MEASURE: u64 = 3_000;
const STOP: u64 = 15_000;
const LIMIT: usize = 2 * 1024 * 1024;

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
        sender.send(&mut receiver, 0);
        receiver.send(&mut sender, delay);
        sender.send(&mut receiver, 2 * delay);
        receiver.poll(3 * delay);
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

    fn advance(&mut self, now: u64, start: u64, delay: u64) {
        while self.replies.front().is_some_and(|&(at, _)| at <= now) {
            self.sender
                .link
                .rx
                .push_back(self.replies.pop_front().unwrap().1);
        }
        if (start..STOP).contains(&now) {
            let offset = self.sent % self.pattern.len();
            self.sent += self
                .sender
                .socket()
                .send_slice(&self.pattern[offset..])
                .unwrap();
        }
        self.sender.poll(now);
        self.receiver.poll(now);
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
}

fn compete(modes: [CongestionControl; 2], mbps: u64, rtt: u64, depth: u64) {
    let delay = rtt / 2;
    let bytes_per_ms = mbps * 125;
    let capacity = bytes_per_ms * rtt * depth;
    let mut flows = [Flow::new(modes[0], 0, delay), Flow::new(modes[1], 1, delay)];
    let mut pipe: VecDeque<(u64, usize, Frame)> = VecDeque::new();
    let mut free_at = 0;
    let mut measured = [0; 2];
    for now in START..STOP + 60_000 {
        while pipe.front().is_some_and(|&(at, _, _)| at <= now) {
            let (_, id, frame) = pipe.pop_front().unwrap();
            flows[id].receiver.link.rx.push_back(frame);
        }
        for (id, flow) in flows.iter_mut().enumerate() {
            flow.advance(now, START + 500 * id as u64, delay);
            if now == MEASURE {
                measured[id] = flow.received;
            } else if now == STOP {
                measured[id] = flow.received - measured[id];
            }
        }
        // Rotate the tie-break each tick. Charge complete IP packets, with
        // fractional serialization time carried over between packets.
        let ready = now * bytes_per_ms;
        free_at = free_at.max(ready);
        while flows.iter().any(|f| !f.sender.link.tx.is_empty()) {
            for id in [now as usize & 1, 1 - (now as usize & 1)] {
                let Some(frame) = flows[id].sender.link.tx.pop_front() else {
                    continue;
                };
                let end = free_at + frame.0.len() as u64;
                if end - ready > capacity {
                    flows[id].drops += 1;
                } else {
                    pipe.push_back((end.div_ceil(bytes_per_ms) + delay, id, frame));
                    free_at = end;
                }
            }
        }
        if now >= STOP
            && flows
                .iter_mut()
                .all(|f| f.sender.socket().send_queue() == 0)
        {
            break;
        }
    }
    for (f, bytes) in flows.iter_mut().zip(measured) {
        assert_eq!(f.received, f.sent, "{modes:?}");
        assert_eq!(f.sender.socket().send_queue(), 0);
        assert!(bytes != 0, "no goodput for {modes:?}");
    }
    let [a, b] = measured.map(|n| n as f64 * 8.0 / (STOP - MEASURE) as f64 / 1000.0);
    let jain = (a + b).powi(2) / (2.0 * (a * a + b * b));
    println!(
        "{mbps}Mbps {rtt}ms {depth}BDP {modes:?} Mbps={a:.3},{b:.3} J={jain:.3} drops={},{}",
        flows[0].drops, flows[1].drops
    );
}

#[test]
#[ignore = "paced senders sharing a simulated FIFO"]
fn competing_congestion_controllers() {
    for (mbps, rtt, depth) in [(12, 20, 1), (48, 80, 1), (48, 80, 2)] {
        for modes in [[Cubic, Cubic], [Bbr, Bbr], [Cubic, Bbr], [Bbr, Cubic]] {
            compete(modes, mbps, rtt, depth);
        }
    }
}
