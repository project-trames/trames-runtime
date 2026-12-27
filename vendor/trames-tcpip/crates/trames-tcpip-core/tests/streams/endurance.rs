//! Byte-exact, bounded-memory transfers. A virtual clock advances only after
//! the two peers have consumed an entire batch of packets.
use super::*;

const BLOCK: usize = 65_539;

struct Sender {
    side: Side,
    data: Vec<u8>,
    first: u32,
    salt: u64,
    sent: u64,
}

impl Sender {
    fn new(side: Side, first: u32, salt: u64) -> Self {
        Self {
            side,
            data: vec![0; BLOCK],
            first,
            salt,
            sent: 0,
        }
    }

    fn enqueue(&mut self, offset: u64, count: usize) {
        // Distinguish adjacent blocks, both directions and every byte offset.
        for (index, word) in self.data[..count].chunks_mut(8).enumerate() {
            let value = (offset + 8 * index as u64).wrapping_mul(0x9e3779b97f4a7c15) ^ self.salt;
            word.copy_from_slice(&value.to_le_bytes()[..word.len()]);
        }
        assert_eq!(
            self.side.socket().send_slice(&self.data[..count]),
            Ok(count)
        );
    }

    fn transmit(&mut self, other: &mut Self, now: u64) {
        self.side.poll(now);
        assert_eq!(self.side.socket().failure(), None, "at {now}");
        for frame in &self.side.link.tx {
            let seg = segment(frame);
            if !seg.payload.is_empty() {
                assert_eq!(seg.seq, self.final_seq(self.sent));
                self.sent += seg.payload.len() as u64;
            }
        }
        other.side.link.rx.append(&mut self.side.link.tx);
    }

    fn verify(&mut self, peer: &mut Self, offset: u64, count: usize) {
        assert_eq!(self.side.socket().send_queue(), 0, "at {offset}");
        let socket = peer.side.socket();
        assert_eq!(socket.recv_queue(), count, "at {offset}");
        assert!(
            socket.peek(count).unwrap() == &self.data[..count],
            "at {offset}"
        );
        assert_eq!(socket.discard_received(count), Ok(count));
    }

    fn final_seq(&self, total: u64) -> u32 {
        self.first.wrapping_add(total as u32)
    }
}

fn exchange(v6: bool, algo: CongestionControl, gso: usize, bytes: u64) {
    let (mut a, mut b) = pair(v6, 256 * 1024);
    for side in [&mut a, &mut b] {
        side.socket().set_timestamps(true);
        side.socket().set_congestion_control(algo);
        side.link.gso = gso;
    }
    a.send(&mut b, 0);
    let a_first = segment(&b.link.rx[0]).seq.wrapping_add(1);
    b.send(&mut a, 1);
    let b_first = segment(&a.link.rx[0]).seq.wrapping_add(1);
    a.send(&mut b, 2);
    b.poll(3);
    b.socket().leave_accept_queue();
    assert!(a.socket().timestamp_enabled() && b.socket().timestamp_enabled());
    let mut left = Sender::new(a, a_first, 0xfeed);
    let mut right = Sender::new(b, b_first, 0xbeef);
    let mut offset = 0;
    let mut now = 4;
    while offset < bytes {
        if offset == BLOCK as u64 {
            // Resume after more than the PAWS idle interval and cross the
            // millisecond timestamp boundary while data is in flight.
            now = u64::from(u32::MAX) - 1;
        }
        let n = (bytes - offset).min(BLOCK as u64) as usize;
        left.enqueue(offset, n);
        right.enqueue(offset, n);
        for tick in 0..1024 {
            left.transmit(&mut right, now);
            right.transmit(&mut left, now + 1);
            now += 2;
            if left.side.socket().send_queue() == 0 && right.side.socket().send_queue() == 0 {
                break;
            }
            assert!(tick < 1023, "stalled at {offset} time={now}");
        }
        left.verify(&mut right, offset, n);
        right.verify(&mut left, offset, n);
        offset += n as u64;
    }
    for side in [&mut left, &mut right] {
        assert_eq!(side.side.iface.transport_counters().retrans_segs, 0);
        assert_eq!(side.sent, bytes);
    }
    left.side.socket().close();
    left.side.send(&mut right.side, now);
    let fin = segment(right.side.link.rx.back().unwrap());
    assert!(fin.has(FIN));
    assert_eq!(fin.seq, left.final_seq(bytes));
    assert_eq!(fin.ack, right.final_seq(bytes));
    right.side.send(&mut left.side, now + 1);
    right.side.socket().close();
    right.side.send(&mut left.side, now + 2);
    left.side.send(&mut right.side, now + 3);
    right.side.poll(now + 4);
    assert_eq!(right.side.socket().state(), State::Closed);
    assert_eq!(left.side.socket().state(), State::TimeWait);
    left.side.poll(now + 60_004);
    assert_eq!(left.side.socket().state(), State::Closed);
    assert_eq!(left.side.deadline(now + 60_004), None);
    assert_eq!(right.side.deadline(now + 60_004), None);
}

#[test]
fn resume_after_suspension_and_wrap_timestamps_in_both_directions() {
    for v6 in [false, true] {
        for algo in [
            CongestionControl::Cubic,
            CongestionControl::Reno,
            CongestionControl::Bbr,
        ] {
            for gso in [0, 65535] {
                exchange(v6, algo, gso, 3 * BLOCK as u64 + 19);
            }
        }
    }
}

#[test]
#[ignore = "exchanges over four GiB in each direction per flow"]
fn sequence_space_wrap_and_orderly_teardown() {
    for (v6, algo, gso) in [
        (false, CongestionControl::Cubic, 0),
        (true, CongestionControl::Bbr, 65535),
    ] {
        exchange(v6, algo, gso, (1u64 << 32) + 3 * BLOCK as u64 + 19);
    }
}
