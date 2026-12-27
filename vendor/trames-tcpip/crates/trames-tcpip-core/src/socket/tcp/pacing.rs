//! Schedule payload at microsecond deadlines. Keep fractional transmission
//! time across packets, including GSO writes and late wakeups.
mod flight;
use super::*;

const TICK: u128 = 1_000;
const SECOND: u128 = 1_000_000_000;
const CATCH_UP: u128 = 1_000_000;

#[derive(Default, Debug)]
pub(super) struct Pacer {
    flight: flight::Flight,
    limit: Option<u64>,
    adaptive: bool,
    backlogged: bool,
    next_ns: u128,
}
impl Pacer {
    pub fn reset(&mut self) {
        self.flight = flight::Flight::default();
        self.next_ns = 0;
        self.backlogged = false;
    }
    pub fn idle(&mut self) {
        self.backlogged = false;
    }
    pub fn at(&self, now: Instant) -> Instant {
        if self.next_ns == 0 {
            return now;
        }
        now.max(Instant::from_micros(
            self.next_ns.div_ceil(TICK).min(u128::from(u64::MAX)) as u64,
        ))
    }
    fn start(&self, now_ns: u128) -> u128 {
        // A millisecond driver can still send a tick's worth of payload.
        // An idle, window-limited or long-descheduled sender cannot bank
        // arbitrary credit. Preserve outstanding debt even across idle.
        let earliest = if self.backlogged {
            now_ns.saturating_sub(CATCH_UP)
        } else {
            now_ns
        };
        self.next_ns.max(earliest)
    }
    pub fn budget(&self, now: Instant, mss: usize, rate: Option<u64>) -> usize {
        let Some(rate) = rate else { return usize::MAX };
        let at = u128::from(now.total_micros()) * TICK;
        let late = at.saturating_sub(self.start(at));
        // The first segment is due. Batch only additional segments whose
        // start times have also arrived.
        let n = late * u128::from(rate) / (SECOND * mss as u128);
        ((1 + n) * mss as u128).min(usize::MAX as u128) as usize
    }
    pub fn charge(&mut self, now: Instant, bytes: usize, rate: Option<u64>) {
        if let Some(rate) = rate {
            let at = u128::from(now.total_micros()) * TICK;
            self.next_ns = self.start(at) + (bytes as u128 * SECOND).div_ceil(u128::from(rate));
            self.backlogged = true;
        }
    }
}
impl Socket {
    /// Current delay-based limit on outstanding payload bytes, if active.
    /// The congestion and receiver windows can impose smaller limits.
    pub fn pacing_window(&self) -> Option<usize> {
        self.pacer.flight.limit()
    }
    pub(super) fn sample_queue(&mut self, now: Instant, rtt_us: Option<u64>, mss: usize) {
        if (self.pacer.adaptive || self.path.bbr.is_some())
            && self.path.mode != CongestionControl::None
            && self.tx.recovery.is_none()
            && self.tx.pending() >= mss
            && let Some(us) = rtt_us
        {
            self.pacer.flight.observe(
                now,
                us,
                self.path.srtt_us,
                self.tx.flight,
                mss,
                self.rx.ack(),
            );
        }
    }

    /// Enable window/RTT pacing for Reno or CUBIC. No idle timer is armed.
    pub fn set_pacing(&mut self, enabled: bool) {
        if self.pacer.adaptive != enabled {
            self.pacer.adaptive = enabled;
            self.pacer.reset();
        }
    }
    /// Upper limit in payload bytes per second. A positive limit also
    /// enables fixed-rate pacing when adaptive pacing is disabled.
    pub fn set_max_pacing_rate(&mut self, rate: Option<u64>) {
        let rate = rate.filter(|n| *n != 0);
        if self.pacer.limit != rate {
            self.pacer.limit = rate;
            self.pacer.reset();
        }
    }
    /// Current effective pacing rate in bytes per second.
    pub fn pacing_rate(&self) -> Option<u64> {
        if let Some(model) = &self.path.bbr {
            let rate = model.rate(self.path.cwnd, self.path.srtt_us);
            return Some(self.pacer.limit.map_or(rate, |cap| cap.min(rate)));
        }
        if !self.pacer.adaptive || self.path.srtt_us == 0 {
            return self.pacer.limit;
        }
        let gain = if self.path.slow_start() {
            2_000_000
        } else {
            1_200_000
        };
        let rate = (self.path.cwnd as u64 * gain / self.path.srtt_us).max(1);
        Some(self.pacer.limit.map_or(rate, |cap| cap.min(rate)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delay_limit_needs_adaptive_pacing_and_backlog_and_resets_on_mode_changes() {
        fn sample(s: &mut Socket) {
            for at in [0, 10, 20] {
                s.sample_queue(Instant::from_millis(at), Some(120_000), 1000);
            }
        }

        let mut s = Socket::new(256_000, 256_000);
        s.path.srtt_us = 80_000;
        s.tx.flight = 120_000;
        s.tx.data.resize(125_000, 0);
        s.set_max_pacing_rate(Some(500_000));
        sample(&mut s);
        assert_eq!(s.pacing_window(), None);
        assert_eq!(s.pacing_rate(), Some(500_000));

        s.set_pacing(true);
        s.tx.data.truncate(s.tx.flight);
        sample(&mut s);
        assert_eq!(s.pacing_window(), None);
        s.tx.data.resize(125_000, 0);
        sample(&mut s);
        assert_eq!(s.pacing_window(), Some(108_000));
        s.set_pacing(false);
        assert_eq!(s.pacing_window(), None);

        s.set_congestion_control(CongestionControl::Bbr);
        sample(&mut s);
        assert_eq!(s.pacing_window(), Some(108_000));
        s.set_congestion_control(CongestionControl::Reno);
        assert_eq!(s.pacing_window(), None);
        s.set_pacing(true);
        sample(&mut s);
        assert_eq!(s.pacing_window(), Some(108_000));
        s.set_max_pacing_rate(None);
        assert_eq!(s.pacing_window(), None);
        s.set_congestion_control(CongestionControl::None);
        sample(&mut s);
        assert_eq!(s.pacing_window(), None);
    }

    #[test]
    fn late_wakeups_catch_up_one_millisecond_but_idle_never_banks_credit() {
        let rate = Some(10_000_000);
        let mut p = Pacer::default();
        p.charge(Instant::ZERO, 1000, rate);
        let late = Instant::from_millis(200);
        assert_eq!(p.budget(late, 1000, rate), 11_000);
        p.charge(late, 11_000, rate);
        p.idle();
        assert_eq!(p.at(late), Instant::from_micros(200_100));
        let later = Instant::from_millis(300);
        assert_eq!(p.budget(later, 1000, rate), 1000);
        p.charge(later, 1000, rate);
        assert_eq!(p.at(later), Instant::from_micros(300_100));
    }

    #[test]
    fn extreme_rates_and_deadlines_fit_both_word_sizes() {
        let mut p = Pacer::default();
        p.charge(Instant::ZERO, 1, Some(u64::MAX));
        let max = Instant::from_micros(u64::MAX);
        assert_eq!(p.at(Instant::ZERO), Instant::from_micros(1));
        assert!(p.budget(max, 1, Some(u64::MAX)) >= u32::MAX as usize);
        p.charge(max, 65535, Some(1));
        assert_eq!(p.at(max), max);
    }
}
