//! Byte-counting slow start, Reno additive increase and fixed-point CUBIC.
//! Filter RTT samples in microseconds. Window units are bytes except when
//! evaluating the cubic curve in whole segments.
use crate::time::{Duration, Instant};
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CongestionControl {
    None,
    Reno,
    #[default]
    Cubic,
    /// Experimental model-based controller with mandatory pacing (BBRv1 design).
    Bbr,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum CongestionEvent {
    Loss,
    Timeout,
    Ecn,
}

#[derive(Debug)]
pub(super) struct Path {
    pub mode: CongestionControl,
    pub bbr: Option<alloc::boxed::Box<super::bbr::Model>>,
    pub cwnd: usize,
    pub mss: usize,
    threshold: usize,
    startup: super::hystart::HyStart,
    growth: usize,
    peak: usize,
    epoch: Option<Instant>,
    origin: usize,
    k: i64,
    pub floor_us: u64,
    pub srtt_us: u64,
    pub variance_us: u64,
    backoff: u8,
    sample: Option<(u32, Instant)>,
}
impl Default for Path {
    fn default() -> Self {
        Self {
            mode: CongestionControl::Cubic,
            bbr: None,
            cwnd: 14600,
            mss: 1460,
            threshold: usize::MAX,
            startup: Default::default(),
            growth: 0,
            peak: 0,
            epoch: None,
            origin: 0,
            k: 0,
            floor_us: 200_000,
            srtt_us: 0,
            variance_us: 0,
            backoff: 0,
            sample: None,
        }
    }
}
fn root(n: u64) -> i64 {
    let (mut l, mut r) = (0u64, 1u64 << 22);
    while r - l > 1 {
        let m = (l + r) / 2;
        if m.saturating_pow(3) <= n {
            l = m;
        } else {
            r = m;
        }
    }
    l as i64
}
impl Path {
    pub fn set_mode(&mut self, mode: CongestionControl) {
        if self.mode != mode {
            self.epoch = None;
            self.peak = 0;
            self.growth = 0;
            self.startup = Default::default();
            self.threshold = usize::MAX;
            self.mode = mode;
            self.bbr = (mode == CongestionControl::Bbr).then(Default::default);
        }
    }
    pub fn start(&mut self, mss: usize) {
        if let Some(model) = self.bbr.as_deref_mut() {
            *model = Default::default();
        }
        self.mss = mss.max(1);
        self.cwnd = self.initial_window();
    }
    pub fn initial_window(&self) -> usize {
        (10 * self.mss).min((2 * self.mss).max(14600))
    }
    pub fn slow_start(&self) -> bool {
        self.cwnd < self.threshold
    }
    pub fn window(&self) -> usize {
        if self.mode == CongestionControl::None {
            usize::MAX
        } else {
            self.cwnd
        }
    }
    pub fn rto(&self) -> Duration {
        let base = if self.srtt_us == 0 {
            1_000_000
        } else {
            self.srtt_us + (4 * self.variance_us).max(1000)
        };
        Duration::from_micros(
            (base.clamp(self.floor_us, 60_000_000) << self.backoff.min(17)).min(120_000_000),
        )
    }
    pub fn cancel_sample(&mut self) {
        self.sample = None;
    }
    pub fn sent(&mut self, end: u32, now: Instant) {
        if self.sample.is_none() {
            self.sample = Some((end, now));
        }
    }
    pub fn startup_sample(&mut self, ack: u32, next: u32, rtt_us: Option<u64>) {
        if matches!(
            self.mode,
            CongestionControl::Reno | CongestionControl::Cubic
        ) && self.threshold == usize::MAX
            && self.startup.observe(ack, next, rtt_us)
        {
            self.threshold = self.cwnd;
        }
    }
    pub fn ack(&mut self, ack: u32, bytes: usize, now: Instant) {
        self.backoff = 0;
        if let Some((end, start)) = self.sample
            && (ack.wrapping_sub(end) as i32) >= 0
        {
            let us = super::sample_us(now, start);
            if self.srtt_us == 0 {
                self.srtt_us = us;
                self.variance_us = us.div_ceil(2);
            } else {
                self.variance_us = (3 * self.variance_us + self.srtt_us.abs_diff(us) + 2) / 4;
                self.srtt_us = (7 * self.srtt_us + us + 4) / 8;
            }
            self.sample = None;
        }
        if bytes == 0 || matches!(self.mode, CongestionControl::None | CongestionControl::Bbr) {
            return;
        }
        if self.cwnd < self.threshold {
            self.cwnd = (self.cwnd + self.startup.growth(bytes.min(8 * self.mss))).min(1 << 30);
            return;
        }
        let mut increase = self.mss;
        if self.mode == CongestionControl::Cubic {
            let epoch = *self.epoch.get_or_insert_with(|| {
                self.origin = self.peak.max(self.cwnd);
                // K = cbrt((Wmax - Wstart) / 0.4), in milliseconds.
                self.k = root(((self.origin - self.cwnd) as u64 * 2_500_000_000) / self.mss as u64);
                now
            });
            let t = (now - epoch).as_millis().min(1_000_000) as i64 + (self.srtt_us / 1000) as i64
                - self.k;
            let target =
                self.origin as i128 + i128::from(t).pow(3) * self.mss as i128 / 2_500_000_000;
            let delta = (target - self.cwnd as i128).clamp(0, self.cwnd as i128 / 2) as usize;
            increase = increase.max(delta);
        }
        // A cumulative ACK can earn more than 32 bits of credit. Only the
        // remainder (less than one window) needs to fit in a usize.
        let window = self.cwnd as u64;
        let credit =
            (self.growth as u64).saturating_add((bytes as u64).saturating_mul(increase as u64));
        self.growth = (credit % window) as usize;
        self.cwnd = (window + credit / window).min(1 << 30) as usize;
    }
    // A delay budget can leave cwnd untested for many rounds. When that
    // budget is released, allow at most one doubling of the validated
    // flight. Do not mark a loss or let CUBIC race back to a stale peak.
    pub fn validate_window(&mut self, flight: usize) {
        let ceiling = flight.max(2 * self.mss).saturating_mul(2);
        if self.cwnd > ceiling
            && matches!(
                self.mode,
                CongestionControl::Cubic | CongestionControl::Reno
            )
        {
            self.cwnd = ceiling;
            self.threshold = self.threshold.min(ceiling);
            self.epoch = None;
            self.peak = 0;
            self.growth = 0;
        }
    }

    pub fn reduce(&mut self, flight: usize, event: CongestionEvent) {
        let timeout = event == CongestionEvent::Timeout;
        self.sample = None;
        if timeout {
            self.backoff = self.backoff.saturating_add(1);
        }
        if self.mode == CongestionControl::None {
            return;
        }
        self.startup = Default::default();
        if let Some(model) = &mut self.bbr {
            self.cwnd = model.reduce(flight, self.mss, self.cwnd, event);
            return;
        }
        // RFC 9438 §§4.7–4.8. A lower saturation point moves the next
        // plateau down by (1 + beta) / 2. After a timeout, start a new
        // curve at the end of slow start without chasing the old peak.
        self.peak = if timeout {
            0
        } else if self.mode == CongestionControl::Cubic && self.cwnd < self.peak {
            (self.cwnd as u64 * 85 / 100) as usize
        } else {
            self.cwnd
        };
        let reduced = if self.mode == CongestionControl::Reno {
            flight / 2
        } else {
            (flight as u64 * 7 / 10) as usize
        };
        self.threshold = reduced.max(2 * self.mss);
        self.cwnd = if timeout { self.mss } else { self.threshold };
        self.epoch = None;
        self.growth = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releasing_a_delay_limit_only_trims_stale_loss_based_windows() {
        for mode in [
            CongestionControl::Cubic,
            CongestionControl::Reno,
            CongestionControl::Bbr,
            CongestionControl::None,
        ] {
            let mut path = Path {
                mode,
                mss: 1000,
                cwnd: 500_000,
                peak: 550_000,
                growth: 400_000,
                epoch: Some(Instant::ZERO),
                ..Path::default()
            };
            path.validate_window(300_000);
            assert_eq!((path.cwnd, path.peak), (500_000, 550_000));
            path.validate_window(100_000);
            if matches!(mode, CongestionControl::Cubic | CongestionControl::Reno) {
                assert_eq!(path.cwnd, 200_000);
                assert!(!path.slow_start());
                assert_eq!((path.epoch, path.peak, path.growth), (None, 0, 0));
            } else {
                assert_eq!(path.cwnd, 500_000);
            }
        }
    }

    #[test]
    fn cubic_growth_keeps_fractional_credit_across_a_large_ack() {
        let mut path = Path {
            mss: 1000,
            cwnd: 1_000_000,
            threshold: 1_000_000,
            ..Path::default()
        };
        path.ack(1, 1, Instant::ZERO);
        // After four seconds the cubic target is 25,600 bytes above cwnd.
        // The product exceeds 32 bits even though the window is only 1 MB.
        path.ack(200_001, 200_000, Instant::from_millis(4000));
        assert_eq!(path.cwnd, 1_005_120);
        assert_eq!(path.growth, 1000);
    }

    #[test]
    fn reno_counts_all_delivered_bytes_in_a_large_ack() {
        let mut path = Path {
            mode: CongestionControl::Reno,
            cwnd: 4_000_000,
            threshold: 4_000_000,
            ..Path::default()
        };
        path.ack(3_700_000, 3_700_000, Instant::ZERO);
        assert_eq!(path.cwnd, 4_001_350);
        assert_eq!(path.growth, 2_000_000);
    }

    #[test]
    fn cubic_reduces_large_flights_before_rounding() {
        let mut path = Path::default();
        path.reduce(1_000_000_009, CongestionEvent::Loss);
        assert_eq!(path.threshold, 700_000_006);
        assert_eq!(path.cwnd, path.threshold);
    }

    #[test]
    fn cubic_lowers_a_receding_plateau_and_resets_it_after_timeout() {
        let mut path = Path {
            cwnd: 100_000,
            ..Path::default()
        };
        path.reduce(100_000, CongestionEvent::Loss);
        assert_eq!(path.peak, 100_000);
        path.cwnd = 80_000;
        path.reduce(80_000, CongestionEvent::Loss);
        assert_eq!((path.peak, path.cwnd), (68_000, 56_000));
        path.reduce(56_000, CongestionEvent::Timeout);
        path.cwnd = path.threshold;
        path.ack(1, 1, Instant::ZERO);
        assert_eq!((path.origin, path.k), (39_200, 0));
    }
}
