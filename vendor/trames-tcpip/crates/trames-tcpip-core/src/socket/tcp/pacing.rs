//! Byte pacing on a millisecond event loop. Carry sub-tick debt across
//! packets so high rates can batch and fractional intervals do not drift.
use super::*;

const TICK: u128 = 1_000_000;
const SECOND: u128 = 1_000_000_000;

#[derive(Default, Debug)]
pub(super) struct Pacer {
    limit: Option<u64>,
    adaptive: bool,
    next_ns: u128,
}
impl Pacer {
    pub fn reset(&mut self) {
        self.next_ns = 0;
    }
    pub fn at(&self, now: Instant) -> Instant {
        now.max(Instant::from_millis(
            (self.next_ns / TICK).min(u128::from(u64::MAX)) as u64,
        ))
    }
    fn start(&self, now: Instant) -> u128 {
        self.next_ns.max(u128::from(now.total_millis()) * TICK)
    }
    pub fn budget(&self, now: Instant, mss: usize, rate: Option<u64>) -> usize {
        let Some(rate) = rate else { return usize::MAX };
        let end = (u128::from(now.total_millis()) + 1) * TICK;
        let left = end.saturating_sub(self.start(now));
        // Only the final packet may cross a tick boundary.
        let n = (left * u128::from(rate)).div_ceil(SECOND);
        (n.div_ceil(mss as u128) * mss as u128).min(usize::MAX as u128) as usize
    }
    pub fn charge(&mut self, now: Instant, bytes: usize, rate: Option<u64>) {
        if let Some(rate) = rate {
            self.next_ns = self.start(now) + (bytes as u128 * SECOND).div_ceil(u128::from(rate));
        }
    }
}
impl Socket {
    /// Enable window/RTT pacing for Reno or CUBIC. No idle timer is armed.
    pub fn set_pacing(&mut self, enabled: bool) {
        if self.pacer.adaptive != enabled {
            self.pacer.adaptive = enabled;
            self.pacer.next_ns = 0;
        }
    }
    /// Upper limit in payload bytes per second. A positive limit also
    /// enables fixed-rate pacing when adaptive pacing is disabled.
    pub fn set_max_pacing_rate(&mut self, rate: Option<u64>) {
        let rate = rate.filter(|n| *n != 0);
        if self.pacer.limit != rate {
            self.pacer.limit = rate;
            self.pacer.next_ns = 0;
        }
    }
    /// Current effective pacing rate in bytes per second.
    pub fn pacing_rate(&self) -> Option<u64> {
        if let Some(model) = &self.path.bbr {
            let rate = model.rate(self.path.cwnd, self.path.srtt);
            return Some(self.pacer.limit.map_or(rate, |cap| cap.min(rate)));
        }
        if !self.pacer.adaptive || self.path.srtt == 0 {
            return self.pacer.limit;
        }
        let gain = if self.path.slow_start() { 2000 } else { 1200 };
        let rate = (self.path.cwnd as u64 * gain / self.path.srtt).max(1);
        Some(self.pacer.limit.map_or(rate, |cap| cap.min(rate)))
    }
}
