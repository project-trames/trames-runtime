//! Delivery samples use the slower of the transmit clock and ACK clock.
//! Keep state only on BBR sockets and only until cumulative acknowledgement.
//! SACK reneging and ambiguous retransmission times can't create a new RTT.
use super::super::{Instant, input::after, sack::Delivery};
use alloc::collections::VecDeque;

#[derive(Debug, Clone, Copy)]
struct Marker {
    start: u32,
    end: u32,
    delivered: u64,
    sent: Instant,
    first: Instant,
    delivered_at: Instant,
    limited: bool,
}

#[derive(Debug, Default)]
pub(super) struct Sampler {
    sent: VecDeque<Marker>,
    first: Instant,
    delivered_at: Instant,
    delivered: u64,
    limited_until: Option<u64>,
    round_end: u64,
}
pub(super) struct Sample {
    pub rate: u64,
    pub interval_us: u64,
    pub limited: bool,
    pub round_start: bool,
}
impl Sampler {
    pub fn trim(&mut self) {
        self.sent.shrink_to_fit();
    }
    pub fn send(&mut self, now: Instant, start: u32, n: usize, pipe: usize, limited: bool) {
        if pipe == 0 {
            // Exclude an idle interval from the next measurement.
            self.first = now;
            self.delivered_at = now;
        }
        if limited {
            self.limited_until = Some(self.delivered.saturating_add((pipe + n) as u64));
        }
        self.sent.push_back(Marker {
            start,
            end: start.wrapping_add(n as u32),
            delivered: self.delivered,
            sent: now,
            first: self.first,
            delivered_at: self.delivered_at,
            limited: self.limited_until.is_some(),
        });
    }
    pub fn acknowledge(&mut self, now: Instant, ack: u32, d: &Delivery) -> Option<Sample> {
        let marker = d.latest.and_then(|(end, sent)| {
            let i = self.sent.partition_point(|m| after(end, m.end));
            self.sent
                .get(i)
                .copied()
                .filter(|m| after(end, m.start) && m.sent == sent)
        });
        while self.sent.front().is_some_and(|m| !after(m.end, ack)) {
            self.sent.pop_front();
        }
        if d.bytes == 0 {
            return None;
        }
        self.delivered = self.delivered.saturating_add(d.bytes as u64);
        self.delivered_at = now;
        if self.limited_until.is_some_and(|n| self.delivered >= n) {
            self.limited_until = None;
        }
        let m = marker?;
        self.first = self.first.max(m.sent);
        let elapsed = now
            .elapsed_since(m.delivered_at)
            .max(m.sent.elapsed_since(m.first));
        let interval_us = elapsed.as_micros().max(1) as u64;
        let rate = (self.delivered - m.delivered).saturating_mul(1_000_000) / interval_us;
        let round_start = m.delivered >= self.round_end;
        if round_start {
            self.round_end = self.delivered;
        }
        Some(Sample {
            rate,
            interval_us,
            limited: m.limited,
            round_start,
        })
    }
}
