//! Schedule payload at microsecond deadlines. Keep fractional transmission
//! time across packets, including GSO writes and late wakeups.
mod flight;
use super::*;

const TICK: u128 = 1_000;
const SECOND: u128 = 1_000_000_000;
const CATCH_UP: u128 = 1_000_000;
// A late wake can batch a millisecond of payload. Require room for at
// least four such batches per RTT before scheduling automatically.
const AUTO_RTT: u64 = (4 * CATCH_UP / TICK) as u64;

/// Window/RTT pacing policy. A fixed rate and BBR's model are independent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PacingMode {
    /// Pace bulk Reno and CUBIC transfers when the path has enough delay.
    #[default]
    Auto,
    /// Pace as soon as an RTT estimate is available.
    Enabled,
    /// Use only the congestion and receive windows unless a rate is set or BBR is active.
    Disabled,
}

#[derive(Default, Debug, PartialEq, Eq)]
enum Activity {
    #[default]
    Unpaced,
    AwaitingBulk(Instant),
    Paced,
}

#[derive(Default, Debug)]
pub(super) struct Pacer {
    flight: flight::Flight,
    limit: Option<u64>,
    mode: PacingMode,
    activity: Activity,
    backlogged: bool,
    next_ns: u128,
}
impl Pacer {
    fn automatic(&self, path: &Path) -> bool {
        self.mode == PacingMode::Auto
            && self.limit.is_none()
            && matches!(
                path.mode,
                CongestionControl::Cubic | CongestionControl::Reno
            )
    }
    pub fn reset(&mut self, path: &Path) {
        self.restart(if self.mode == PacingMode::Enabled {
            Activity::Paced
        } else if path.srtt_us >= AUTO_RTT && self.automatic(path) {
            Activity::AwaitingBulk(Instant::ZERO)
        } else {
            Activity::Unpaced
        });
    }
    fn restart(&mut self, activity: Activity) {
        self.activity = activity;
        self.flight = flight::Flight::default();
        self.next_ns = 0;
        self.backlogged = false;
    }
    pub fn prepare(&mut self, now: Instant, tx: &Transmit, mss: usize) {
        if matches!(self.activity, Activity::AwaitingBulk(at) if now >= at)
            && tx.pending() >= 4 * mss
        {
            self.activity = Activity::Paced;
        }
    }
    pub fn drained(&mut self) {
        // A window stall or a short write is not a new transfer.
        if self.activity == Activity::Paced && self.mode == PacingMode::Auto {
            self.restart(Activity::AwaitingBulk(Instant::ZERO));
        }
    }
    fn sample_path(&mut self, path: &Path, rtt: u64) {
        // Require both a long sample and a long smoothed RTT to switch up
        // after the handshake. A short, unambiguous sample can switch down.
        if self.activity == Activity::Unpaced {
            if rtt >= AUTO_RTT && path.srtt_us >= AUTO_RTT && self.automatic(path) {
                self.activity = Activity::AwaitingBulk(Instant::ZERO);
            }
        } else if rtt <= AUTO_RTT / 4 && self.mode == PacingMode::Auto {
            self.restart(Activity::Unpaced);
        }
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
    // Full segments arriving or being consumed can clock the responses.
    // Allow gaps during recovery before pacing a new backlog.
    // Incoming data must never erase the debt of an active sender.
    pub(super) fn receive_progress(&mut self, now: Instant, bytes: usize) {
        if let Activity::AwaitingBulk(at) = &mut self.pacer.activity
            && bytes >= self.path.mss
        {
            *at = now + Duration::from_micros(4 * self.path.srtt_us);
        }
    }

    /// Current delay-based limit on outstanding payload bytes, if active.
    /// The congestion and receiver windows can impose smaller limits.
    pub fn pacing_window(&self) -> Option<usize> {
        self.pacer.flight.limit()
    }
    pub(super) fn sample_queue(&mut self, now: Instant, d: &sack::Delivery, mss: usize) {
        if let Some(us) = d.rtt_us {
            self.pacer.sample_path(&self.path, us);
        }
        if (self.pacer.activity == Activity::Paced || self.path.bbr.is_some())
            && self.path.mode != CongestionControl::None
            && self.tx.recovery.is_none()
            && self.tx.pending() >= mss
        {
            self.pacer.flight.delivered(d.bytes);
            let Some(us) = d.rtt_us else { return };
            if let Some(released) = self.pacer.flight.observe(
                now,
                us,
                self.path.srtt_us,
                self.tx.flight,
                mss,
                self.rx.ack(),
            ) {
                self.path.validate_window(released.max(self.tx.flight));
            }
        }
    }

    pub(super) fn queue_congestion(&mut self) {
        self.pacer.flight.congestion();
    }

    /// Select an explicit policy. Use [`Self::set_pacing_mode`] to restore automatic selection.
    pub fn set_pacing(&mut self, enabled: bool) {
        self.set_pacing_mode(if enabled {
            PacingMode::Enabled
        } else {
            PacingMode::Disabled
        });
    }
    /// Configured policy. See [`Self::pacing_rate`] for the current effective rate.
    pub fn pacing_mode(&self) -> PacingMode {
        self.pacer.mode
    }
    /// Switch between automatic, explicitly enabled and disabled pacing.
    pub fn set_pacing_mode(&mut self, mode: PacingMode) {
        if self.pacer.mode != mode {
            self.pacer.mode = mode;
            self.pacer.reset(&self.path);
        }
    }
    /// Upper limit in payload bytes per second. A positive limit also
    /// enables fixed-rate pacing in automatic or disabled mode.
    pub fn set_max_pacing_rate(&mut self, rate: Option<u64>) {
        let rate = rate.filter(|n| *n != 0);
        if self.pacer.limit != rate {
            self.pacer.limit = rate;
            self.pacer.reset(&self.path);
        }
    }
    /// Current effective pacing rate in bytes per second.
    pub fn pacing_rate(&self) -> Option<u64> {
        if let Some(model) = &self.path.bbr {
            let rate = model.rate(self.path.cwnd, self.path.srtt_us);
            return Some(self.pacer.limit.map_or(rate, |cap| cap.min(rate)));
        }
        if self.pacer.activity != Activity::Paced || self.path.srtt_us == 0 {
            return self.pacer.limit;
        }
        let gain = if self.path.slow_start() {
            2_000_000
        } else {
            1_200_000
        };
        // Below the initial window, ACKs and recovery credit already
        // constrain progress. Bound the automatic inter-packet delay
        // without granting additional flight or changing explicit rates.
        let window = if self.pacer.mode == PacingMode::Auto {
            self.path.cwnd.max(self.path.initial_window())
        } else {
            self.path.cwnd
        };
        let rate = (window as u64 * gain / self.path.srtt_us).max(1);
        Some(self.pacer.limit.map_or(rate, |cap| cap.min(rate)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_selection_tracks_the_path_and_preserves_overrides() {
        let mut s = Socket::new(65_536, 65_536);
        let mss = s.send_mss();
        s.tx.data.resize(8 * mss, 0);
        let sample = |s: &mut Socket, us| {
            s.sample_queue(
                Instant::ZERO,
                &sack::Delivery {
                    rtt_us: Some(us),
                    ..Default::default()
                },
                mss,
            );
            s.pacer.prepare(Instant::ZERO, &s.tx, mss);
            s.pacing_rate()
        };
        s.path.srtt_us = 100;
        assert_eq!(sample(&mut s, 40_000), None);
        s.path.srtt_us = AUTO_RTT;
        assert_eq!(sample(&mut s, AUTO_RTT - 1), None);
        assert!(sample(&mut s, AUTO_RTT).is_some());
        s.pacer.charge(Instant::ZERO, mss, s.pacing_rate());
        assert!(sample(&mut s, 2_000).is_some());
        assert_eq!(sample(&mut s, 1_000), None);
        assert_eq!(s.pacer.at(Instant::ZERO), Instant::ZERO);
        assert!(sample(&mut s, AUTO_RTT).is_some());
        s.pacer.idle();
        assert!(s.pacing_rate().is_some());
        s.pacer.drained();
        assert_eq!(s.pacing_rate(), None);
        s.set_pacing(false);
        assert_eq!(sample(&mut s, 80_000), None);
        s.set_pacing_mode(PacingMode::Auto);
        assert!(sample(&mut s, 80_000).is_some());
        s.set_max_pacing_rate(Some(90_000_000));
        assert_eq!(sample(&mut s, 80_000), Some(90_000_000));
        s.set_pacing(true);
        assert!(sample(&mut s, 100).unwrap() < 90_000_000);
        s.set_max_pacing_rate(None);
        s.set_pacing_mode(PacingMode::Auto);
        s.set_congestion_control(CongestionControl::None);
        assert_eq!(sample(&mut s, 80_000), None);
        s.set_congestion_control(CongestionControl::Bbr);
        s.set_pacing(false);
        assert!(sample(&mut s, 100).is_some());
    }

    #[test]
    fn reverse_progress_temporarily_supplies_the_automatic_clock() {
        let mut s = Socket::new(65_536, 65_536);
        let mss = s.send_mss();
        s.path.start(mss);
        s.path.srtt_us = 10_000;
        s.pacer.reset(&s.path);
        s.tx.data.resize(8 * mss, 0);
        s.pacer.prepare(Instant::ZERO, &s.tx, mss);
        let rate = s.pacing_rate().unwrap();
        s.pacer.charge(Instant::ZERO, mss, Some(rate));
        s.receive_progress(Instant::ZERO, mss - 1);
        assert_eq!(s.pacing_rate(), Some(rate));
        assert!(s.pacer.at(Instant::ZERO) > Instant::ZERO);
        s.receive_progress(Instant::ZERO, mss);
        assert_eq!(s.pacing_rate(), Some(rate));
        assert!(s.pacer.at(Instant::ZERO) > Instant::ZERO);
        s.pacer.drained();
        s.receive_progress(Instant::ZERO, mss);
        s.pacer.prepare(Instant::ZERO, &s.tx, mss);
        assert_eq!(s.pacing_rate(), None);
        assert_eq!(s.pacer.at(Instant::ZERO), Instant::ZERO);
        s.receive_progress(Instant::from_millis(10), 3 * mss);
        s.receive_progress(Instant::from_millis(20), 0);
        s.pacer.prepare(Instant::from_millis(49), &s.tx, mss);
        assert_eq!(s.pacing_rate(), None);
        s.pacer.prepare(Instant::from_millis(50), &s.tx, mss);
        assert_eq!(s.pacing_rate(), Some(rate));
        s.set_pacing(true);
        s.receive_progress(Instant::from_millis(51), 2 * mss);
        assert_eq!(s.pacing_rate(), Some(rate));
        s.set_pacing_mode(PacingMode::Auto);
        s.set_max_pacing_rate(Some(1000));
        s.receive_progress(Instant::from_millis(52), 2 * mss);
        assert_eq!(s.pacing_rate(), Some(1000));
        s.set_max_pacing_rate(None);
        s.set_congestion_control(CongestionControl::Bbr);
        let bbr = s.pacing_rate().unwrap();
        s.receive_progress(Instant::from_millis(53), 2 * mss);
        assert_eq!(s.pacing_rate(), Some(bbr));
    }

    #[test]
    fn automatic_small_window_spacing_preserves_congestion_and_explicit_limits() {
        let mut s = Socket::new(65_536, 65_536);
        let mss = s.send_mss();
        s.path.start(mss);
        s.path.srtt_us = 80_000;
        s.pacer.reset(&s.path);
        s.tx.data.resize(8 * mss, 0);
        s.pacer.prepare(Instant::ZERO, &s.tx, mss);
        s.path.reduce(2 * mss, CongestionEvent::Loss);
        assert_eq!(s.pacing_rate(), Some(150 * mss as u64));
        assert_eq!(s.path.window(), 2 * mss);
        s.set_pacing(true);
        assert_eq!(s.pacing_rate(), Some(30 * mss as u64));
        s.set_max_pacing_rate(Some(100));
        assert_eq!(s.pacing_rate(), Some(100));
    }

    #[test]
    fn delay_limit_needs_adaptive_pacing_and_backlog_and_resets_on_mode_changes() {
        fn sample(s: &mut Socket) {
            for at in [0, 10, 20] {
                s.sample_queue(
                    Instant::from_millis(at),
                    &sack::Delivery {
                        rtt_us: Some(120_000),
                        ..Default::default()
                    },
                    1000,
                );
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
