//! RACK-TLP (RFC 8985) and byte-counting PRR (RFC 9937).
use super::input::after;
use super::*;

#[derive(Debug, Default)]
pub(super) struct TailProbe {
    pub at: Option<Instant>,
    end: Option<(u32, bool)>,
    delayed_until: Instant,
    pub sampled: bool,
    pub last_size: usize,
}
impl TailProbe {
    pub fn sent(&mut self, next: u32, retransmit: bool) {
        self.at = None;
        self.end = Some((next, retransmit));
        self.sampled = false;
    }
    /// A plain ACK of the retransmitted tail cannot distinguish a delayed
    /// original from a repaired loss. Wait for a DSACK, duplicate or progress
    /// beyond the probe before reacting to congestion.
    fn ack(&mut self, now: Instant, ack: u32, duplicate: bool, dsack: Option<u32>) -> bool {
        if let Some((end, retried)) = self.end
            && !after(end, ack)
        {
            if !retried {
                self.end = None;
            } else if dsack == Some(end) {
                // Direct evidence of a redundant tail retransmission.
                // Allow for short scheduling stalls on subsequent flights
                // without delaying the first probe on a new path.
                self.delayed_until = now + Duration::from_secs(1);
                self.end = None;
            } else if after(ack, end) {
                self.end = None;
                return true;
            } else if duplicate {
                self.end = None;
            }
        }
        false
    }
}

#[derive(Debug)]
pub(super) struct Prr {
    base: usize,
    delivered: usize,
    sent: usize,
    pub credit: usize,
}
impl Prr {
    fn new(base: usize, mss: usize) -> Self {
        Self {
            base: base.max(1),
            delivered: 0,
            sent: 0,
            credit: mss,
        }
    }
    fn update(&mut self, delivered: usize, pipe: usize, target: usize, safe: bool, mss: usize) {
        if delivered == 0 {
            return;
        }
        self.delivered = self.delivered.saturating_add(delivered);
        self.credit = if pipe > target {
            let out = (self.delivered as u128 * target as u128).div_ceil(self.base as u128);
            (out.min(usize::MAX as u128) as usize).saturating_sub(self.sent)
        } else {
            let extra = if safe { mss } else { 0 };
            self.delivered
                .saturating_sub(self.sent)
                .max(delivered)
                .saturating_add(extra)
                .min(target - pipe)
        };
        if self.sent == 0 && self.credit == 0 {
            self.credit = mss;
        }
    }
    pub fn spend(&mut self, count: usize) {
        self.sent = self.sent.saturating_add(count);
        self.credit = self.credit.saturating_sub(count);
    }
}

impl Socket {
    pub(super) fn congestion_event(&mut self, flight: usize, event: CongestionEvent) {
        self.queue_congestion();
        self.path.reduce(flight, event);
        self.ecn.reduced(self.tx.next());
    }

    pub(super) fn schedule_tail(&mut self, now: Instant) {
        let tx = &mut self.tx;
        let probe = &mut tx.tail;
        probe.at = None;
        if !self.sack
            || tx.flight == 0
            || tx.window < tx.flight
            || tx.recovery.is_some()
            || tx.scoreboard.timer.is_some()
            || !probe.sampled
            || probe.end.is_some()
        {
            return;
        }
        let mut wait = (2 * self.path.srtt_us).max(2_000);
        if tx.flight <= probe.last_size {
            wait += 40_000;
        } else if now < probe.delayed_until {
            wait = wait.max(8_000);
        }
        let at = now + Duration::from_micros(wait);
        if tx.rto.is_some_and(|rto| at < rto) {
            probe.at = Some(at);
        }
    }

    pub(super) fn restart_repairs(&mut self, now: Instant) {
        self.tx.recovery = Some(self.tx.next());
        self.tx.restart_window = self.send_mss();
        self.tx.resegment = false;
        self.tx.tail = TailProbe::default();
        self.tx.prr = None;
        self.tx.scoreboard.restart(self.tx.una, self.tx.flight, now);
        self.tx.resend = true;
        self.path.cancel_sample();
    }

    fn enter_recovery(&mut self, base: usize, ack: u32, now: Instant) {
        if self.tx.recovery.is_some() {
            return;
        }
        self.tx.recovery = Some(self.tx.next());
        self.tx.tail = TailProbe::default();
        if self.isolated_probe_loss(ack, now) {
            self.path.cancel_sample();
            return;
        }
        // Extra data sent under Limited Transmit must not raise ssthresh.
        // PRR still accounts for every byte on the wire.
        let flight = if self.sack {
            self.tx.flight
        } else {
            self.tx.flight.min(self.path.window())
        };
        self.congestion_event(flight, CongestionEvent::Loss);
        self.tx.prr = Some(Prr::new(base, self.send_mss()));
    }
    pub(super) fn rack_expired(&mut self, now: Instant) {
        if self.tx.scoreboard.timer.is_some_and(|at| at <= now)
            && self.tx.scoreboard.detect(
                now,
                self.send_mss(),
                self.path.srtt_us,
                self.tx.recovery.is_some(),
            )
        {
            self.enter_recovery(
                self.tx.flight.saturating_sub(self.tx.scoreboard.sacked),
                self.tx.una,
                now,
            );
            self.queue_repair();
        }
    }
    pub(super) fn restart_room(&self, flight: usize) -> usize {
        let tx = &self.tx;
        if tx.restart_window == 0 {
            return usize::MAX;
        }
        // Unsent holes still occupy the retransmission buffer, but only
        // retransmitted bytes awaiting delivery consume the new window.
        let pipe = flight.saturating_sub(tx.scoreboard.sacked + tx.scoreboard.lost);
        tx.restart_window
            .min(self.path.window())
            .saturating_sub(pipe)
    }
    pub(super) fn queue_repair(&mut self) {
        self.tx.resend = self.restart_room(self.tx.flight) != 0
            && self.tx.prr.as_ref().is_none_or(|r| r.credit != 0)
            && self
                .tx
                .scoreboard
                .repair(self.tx.una)
                .is_some_and(|(start, _)| start < self.tx.window);
    }

    /// Apply selective evidence before releasing the cumulative bytes.
    /// Returns true if this ACK belongs to congestion recovery.
    pub(super) fn recovery_ack(
        &mut self,
        now: Instant,
        t: Tcp<'_>,
        old_window: usize,
        dsack: Option<u32>,
    ) -> bool {
        let n = t.ack.wrapping_sub(self.tx.una) as usize;
        let flight = self.tx.flight.saturating_sub(n);
        let mss = self.send_mss();
        let dup =
            n == 0 && t.payload.is_empty() && !t.has(SYN | FIN) && self.tx.window == old_window;
        let sacks: &[_] = if self.sack { &t.options.sack } else { &[] };
        let mut recovering = self.tx.recovery.is_some();
        let base = self.tx.flight.saturating_sub(self.tx.scoreboard.sacked);
        if dsack.is_some() {
            self.tx.scoreboard.duplicate(t.ack, self.tx.next());
        }
        let d = self.tx.scoreboard.update(now, t.ack, flight, sacks);
        self.sample_queue(now, &d, mss);
        let budget = self.pacing_window();
        if let Some(model) = &mut self.path.bbr {
            let pipe = flight.saturating_sub(self.tx.scoreboard.sacked + self.tx.scoreboard.lost);
            if budget.is_some_and(|limit| pipe.saturating_add(d.bytes) >= limit) {
                model.probe_limited();
            }
            model.ack(now, t.ack, pipe, mss, &d, &mut self.path.cwnd);
        }
        if n > 0 && !recovering && self.tx.flight != 0 {
            self.path.startup_sample(t.ack, self.tx.next(), d.rtt_us);
        }
        let mut delivered = d.bytes;
        self.tx.tail.sampled |= d.rtt_us.is_some();
        if self
            .tx
            .tail
            .ack(now, t.ack, dup && sacks.iter().all(|&(a, b)| a == b), dsack)
        {
            self.congestion_event(self.tx.flight.max(self.path.cwnd), CongestionEvent::Loss);
            recovering = true;
        }
        if let Some(end) = self.tx.recovery
            && !after(end, t.ack)
        {
            self.tx.recovery = None;
            self.tx.restart_window = 0;
            self.tx.resegment = false;
            self.tx.prr = None;
            self.tx.resend = false;
            self.tx.scoreboard.end_recovery();
        }
        let mut losses = flight != 0
            && self.sack
            && (self.tx.scoreboard.sacked != 0
                || self.tx.scoreboard.timer.is_some()
                || self.tx.prr.is_some())
            && self
                .tx
                .scoreboard
                .detect(now, mss, self.path.srtt_us, self.tx.recovery.is_some());
        if dup && flight != 0 && dsack.is_none() {
            self.tx.dup = self.tx.dup.saturating_add(1);
            if self.tx.dup == 3
                && self.tx.recovery.is_none()
                && (!self.sack || self.tx.scoreboard.allow_dup_ack())
            {
                losses |= self.tx.scoreboard.mark_head(mss);
            }
            if !self.sack {
                delivered = mss;
            }
        } else if n != 0 {
            if !self.sack && self.tx.prr.is_some() {
                delivered = delivered.saturating_sub(usize::from(self.tx.dup) * mss);
                if flight != 0 {
                    losses |= self.tx.scoreboard.mark_head(mss);
                }
            }
            self.tx.dup = 0;
        }
        if losses {
            self.enter_recovery(base, t.ack, now);
        }
        if let Some(r) = self.tx.prr.as_mut() {
            let mut pipe =
                flight.saturating_sub(self.tx.scoreboard.sacked + self.tx.scoreboard.lost);
            if !self.sack {
                delivered = delivered.min(r.base.saturating_sub(r.delivered));
                pipe = pipe.saturating_sub(usize::from(self.tx.dup) * mss);
            }
            r.update(delivered, pipe, self.path.cwnd, n != 0 && !losses, mss);
        }
        if self.tx.recovery.is_some()
            && (losses
                || self.tx.prr.is_some()
                || self.tx.restart_window != 0 && delivered != 0
                || n != 0
                || self.tx.window > old_window)
        {
            // The scoreboard has advanced to t.ack but tx.flight still
            // includes the cumulative bytes until the caller drains them.
            self.tx.resend = self.restart_room(flight) != 0
                && self.tx.prr.as_ref().is_none_or(|r| r.credit > 0)
                && (self
                    .tx
                    .scoreboard
                    .repair(t.ack)
                    .is_some_and(|(start, _)| start < self.tx.window)
                    || n != 0 && flight == 0 && self.tx.fin && after(self.tx.next(), t.ack));
        }
        if self.tx.scoreboard.timer.is_some() || self.tx.window < flight {
            self.tx.tail.at = None;
        }
        recovering || self.tx.prr.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_matching_dsack_temporarily_relaxes_the_short_probe_floor() {
        let mut s = Socket::new(65_536, 65_536);
        let now = Instant::from_millis(10);
        s.sack = true;
        s.path.srtt_us = 400;
        s.tx.flight = 4000;
        s.tx.window = 64000;
        s.tx.tail.last_size = 1000;
        s.tx.rto = Some(now + Duration::from_secs(2));
        for (retried, right, floor) in [(false, 1, 2), (true, 0, 2), (true, 1, 8)] {
            s.tx.tail.sent(1, retried);
            assert!(!s.tx.tail.ack(now, u32::MAX, false, None));
            assert!(!s.tx.tail.ack(now, 1, false, None));
            assert!(!s.tx.tail.ack(now, 1, true, Some(right)));
            s.tx.tail.sampled = true;
            s.schedule_tail(now);
            assert_eq!(s.tx.tail.at, Some(now + Duration::from_millis(floor)));
        }
        s.path.srtt_us = 25_000;
        s.schedule_tail(now);
        assert_eq!(s.tx.tail.at, Some(now + Duration::from_millis(50)));
        s.path.srtt_us = 400;
        s.tx.flight = 1000;
        s.schedule_tail(now);
        assert_eq!(s.tx.tail.at, Some(now + Duration::from_millis(42)));
        s.tx.flight = 4000;
        s.schedule_tail(now + Duration::from_secs(1));
        assert_eq!(s.tx.tail.at, Some(now + Duration::from_millis(1002)));
        s.tx.rto = Some(now + Duration::from_millis(6));
        s.schedule_tail(now);
        assert_eq!(s.tx.tail.at, None);
        s.tx.tail.sent(4, true);
        assert!(s.tx.tail.ack(now, 8, false, None));
    }

    #[test]
    fn limited_transmit_bytes_count_towards_prr_but_do_not_raise_ssthresh() {
        let mut s = Socket::new(65_536, 65_536);
        s.set_congestion_control(CongestionControl::Reno);
        let mss = s.send_mss();
        s.path.start(mss);
        s.path.cwnd = 4 * mss;
        s.sack = false;
        s.tx.flight = 6 * mss;
        s.enter_recovery(s.tx.flight, s.tx.una, Instant::ZERO);
        assert_eq!(s.path.cwnd, 2 * mss);
        assert_eq!(s.tx.prr.unwrap().base, 6 * mss);
    }

    #[test]
    fn proportional_credit_counts_repairs_new_data_and_duplicate_reports_once() {
        let mut p = Prr::new(10_000, 1000);
        p.update(1000, 8000, 7000, false, 1000);
        assert_eq!(p.credit, 700);
        p.spend(700);
        p.update(0, 8000, 7000, false, 1000);
        assert_eq!(p.credit, 0);
        p.update(1000, 7500, 7000, false, 1000);
        assert_eq!(p.credit, 700);
        p.spend(700);
        p.update(1000, 4500, 7000, true, 1000);
        assert_eq!(p.credit, 2500);
        p.spend(2500);
        p.update(1000, 4500, 7000, false, 1000);
        assert_eq!(p.credit, 1000);
    }
}
