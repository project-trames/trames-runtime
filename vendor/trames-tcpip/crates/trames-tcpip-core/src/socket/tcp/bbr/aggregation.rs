//! Estimate how much delivery an ACK train reports in excess of the
//! bottleneck rate. See draft-ietf-ccwg-bbr-07 section 5.5.9. This only affects
//! the steady-state window. It never raises the pacing rate.
use super::{Instant, MAX_CWND, WINDOW};

#[derive(Debug, Default)]
pub(super) struct Aggregation {
    start: Instant,
    delivered: u64,
    history: [u32; WINDOW],
    peak: u32,
}

impl Aggregation {
    pub fn rotate(&mut self, slot: usize) {
        self.history[slot] = 0;
        self.peak = self.history.iter().copied().max().unwrap_or(0);
    }
    pub fn update(&mut self, now: Instant, bw: u64, bytes: usize, cwnd: usize, slot: usize) {
        let elapsed = now.total_micros().saturating_sub(self.start.total_micros());
        let mut expected =
            (u128::from(bw) * u128::from(elapsed) / 1_000_000).min(u64::MAX as u128) as u64;
        if self.delivered <= expected {
            self.start = now;
            self.delivered = 0;
            expected = 0;
        }
        self.delivered = self.delivered.saturating_add(bytes as u64);
        // Require a delivery burst at least four times the estimated
        // rate. Ordinary probe gains and a gradually faster path should
        // affect the rate filter alone. Count newly delivered bytes,
        // including SACK progress, only once.
        if self.delivered / 4 < expected {
            return;
        }
        let extra = (self.delivered - expected).min(cwnd.min(MAX_CWND) as u64) as u32;
        self.history[slot] = self.history[slot].max(extra);
        self.peak = self.peak.max(extra);
    }
    pub fn allowance(&self, bw: u64, mss: usize) -> usize {
        // Cap at 100 ms of the *current* bandwidth, even after a rate
        // drop. Ignore normal delayed ACKs and one scheduling quantum.
        let extra = u64::from(self.peak).min(bw / 10);
        if extra > (4 * mss as u64).max(bw / 1000) {
            extra as usize
        } else {
            0
        }
    }
}
