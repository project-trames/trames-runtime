//! After a large loss of capacity, a ten-round maximum takes time to
//! fall. When a whole delivery round is near the base RTT again, probe
//! for the old share using the existing gain and drain slots. Never set
//! a rate from the historical peak itself.
use super::{GAINS, WINDOW};

#[derive(Debug, Default)]
pub(super) struct Reprobe {
    peak: u64,
    target: u64,
    until: u64,
    previous: u64,
}

impl Reprobe {
    pub fn active(&self) -> bool {
        self.previous != 0
    }

    pub fn cancel(&mut self) {
        *self = Self::default();
    }

    // Once per measured, non-application-limited delivery round.
    pub fn observe(&mut self, round: u64, old: u64, best: u64, queued: bool) {
        self.peak = self.peak.max(old);
        if queued && best < self.peak / 2 {
            self.target = self.peak;
            self.peak = best;
            self.previous = 0;
            // Forget a transient drop after one filter span of gain cycles.
            self.until = round.saturating_add((WINDOW * GAINS.len()) as u64);
        } else {
            self.peak -= self.peak / 64;
        }
    }

    pub fn begin(&mut self, round: u64, bw: u64) -> bool {
        if self.active() || round >= self.until || bw == 0 || bw >= self.target {
            return false;
        }
        self.previous = bw;
        self.until = round.saturating_add(12);
        true
    }

    pub fn next(&mut self, round: u64, bw: u64, queued: bool, cycle: usize) -> Option<usize> {
        if !self.active() {
            return None;
        }
        if round >= self.until || bw >= self.target || queued {
            self.cancel();
            return None;
        }
        let drain = cycle == 0 && bw <= self.previous;
        self.previous = bw;
        Some(usize::from(drain))
    }
}
