//! Model-based controller following the original BBR design, with an
//! additional loss/ECN limit on bytes in flight.
//! Gains use thousandths, bandwidth uses payload bytes/s, RTT uses µs.
//! RACK, PRR and ECN remain owned by this stack's recovery machinery.
//! See draft-cardwell-iccrg-bbr-congestion-control-00 and
//! draft-cheng-iccrg-delivery-rate-estimation-02.
mod aggregation;
mod reprobe;
mod sampler;
use super::{CongestionEvent, Instant, Socket, sack::Delivery};
use sampler::Sampler;
const HIGH: u64 = 2885;
const DRAIN: u64 = 347;
const CWND_GAIN: u64 = 2000;
const GAINS: [u64; 8] = [1250, 750, 1000, 1000, 1000, 1000, 1000, 1000];
const WINDOW: usize = 10;
const MIN_RTT_MS: u64 = 10_000;
const PROBE_MS: u64 = 200;
const MAX_CWND: usize = 1 << 30;

/// Current phase of the BBR controller.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BbrPhase {
    #[default]
    Startup,
    Drain,
    ProbeBw,
    ProbeRtt,
}
/// Read-only path estimates. Rates exclude IP and TCP headers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BbrInfo {
    pub phase: BbrPhase,
    pub bandwidth_bytes_per_second: u64,
    /// Minimum unambiguous RTT, rounded up to a whole millisecond.
    pub minimum_rtt_ms: Option<u64>,
    /// Same estimate at the native clock resolution.
    pub minimum_rtt_us: Option<u64>,
    pub rounds: u64,
}
impl Socket {
    pub fn bbr_info(&self) -> Option<BbrInfo> {
        self.path.bbr.as_ref().map(|b| b.info)
    }
    /// Extra payload bytes in the BBR ProbeBW window target for ACK
    /// aggregation, before congestion and receiver limits. Zero in other
    /// BBR phases, `None` when using a different controller.
    pub fn bbr_ack_allowance(&self) -> Option<usize> {
        self.path
            .bbr
            .as_ref()
            .map(|b| b.ack_allowance(self.send_mss()))
    }
}

#[derive(Debug, Default)]
pub(super) struct Model {
    info: BbrInfo,
    sampler: Sampler,
    aggregation: aggregation::Aggregation,
    reprobe: reprobe::Reprobe,
    rates: [u64; WINDOW],
    slot: usize,
    pending_sample: bool,
    filled: bool,
    full_bw: u64,
    startup_rate: u64,
    stagnant: u8,
    cycle: usize,
    cycle_start: Instant,
    min_at: Instant,
    probe: Option<(Instant, u64)>,
    saved_cwnd: usize,
    idle_resume: bool,
    last_delivery: Option<Instant>,
    probe_limited: bool,
    inflight_limit: Option<usize>,
    round_min_us: Option<u64>,
    queued_rtt_us: Option<u64>,
}
fn scale(n: u64, gain: u64) -> u64 {
    (u128::from(n) * u128::from(gain) / 1000).min(u128::from(u64::MAX)) as u64
}
impl Model {
    pub fn trim(&mut self) {
        self.sampler.trim();
    }
    fn gain(&self) -> u64 {
        match self.info.phase {
            BbrPhase::Startup => HIGH,
            BbrPhase::Drain => DRAIN,
            BbrPhase::ProbeBw if !self.idle_resume => GAINS[self.cycle],
            _ => 1000,
        }
    }
    pub fn rate(&self, cwnd: usize, srtt_us: u64) -> u64 {
        let bw = self.info.bandwidth_bytes_per_second;
        let rate = if bw == 0 {
            let rtt = if srtt_us == 0 { 1000 } else { srtt_us };
            (cwnd as u64) * 1_000_000 / rtt
        } else {
            bw
        };
        let paced = scale(rate, self.gain()).max(1);
        if self.info.phase == BbrPhase::Startup {
            // A small initial request can be followed by a long response.
            // Never let a tiny application-limited sample pace the next MSS.
            paced.max(self.startup_rate)
        } else {
            paced
        }
    }
    pub fn transmitting(&mut self, rate: Option<u64>) {
        if !self.filled {
            self.startup_rate = self.startup_rate.max(rate.unwrap_or_default());
        }
    }
    fn ack_allowance(&self, mss: usize) -> usize {
        if self.info.phase == BbrPhase::ProbeBw {
            self.aggregation
                .allowance(self.info.bandwidth_bytes_per_second, mss)
        } else {
            0
        }
    }
    fn target(&self, gain: u64, mss: usize) -> usize {
        let bw = self.info.bandwidth_bytes_per_second;
        let Some(rtt) = self.info.minimum_rtt_us else {
            return MAX_CWND;
        };
        if bw == 0 {
            return MAX_CWND;
        }
        // A deep standing queue shared with a loss-based sender can
        // consume the entire two-BDP window. Leave room to probe at the
        // measured delivery rate for 1.5 queued RTTs, capped at four
        // base BDPs. Keep the pacing, drain and phase clocks unchanged.
        let rtt = if gain == CWND_GAIN
            && let Some(queued) = self.queued_rtt_us
        {
            (queued * 3 / 4).clamp(rtt, rtt * 2)
        } else {
            rtt
        };
        let bdp = (u128::from(bw) * u128::from(rtt) / 1_000_000).min(MAX_CWND as u128) as u64;
        // Include three scheduling quanta for send, wire and receive.
        let quantum = (scale(bw, self.gain()) / 1_000_000).clamp(mss as u64, 65536);
        scale(bdp, gain)
            .saturating_add(3 * quantum)
            .saturating_add(if gain == CWND_GAIN {
                self.ack_allowance(mss) as u64
            } else {
                0
            })
            .clamp((4 * mss) as u64, MAX_CWND as u64) as usize
    }
    // Called with no outstanding data, before computing the first pacing
    // budget. An idle interval drains the queue but supplies no RTT sample.
    pub fn restart(&mut self, now: Instant, ack: u32, cwnd: &mut usize) {
        let Some(at) = self.last_delivery else { return };
        let idle = now - at;
        if idle.as_micros() < u128::from(self.info.minimum_rtt_us.unwrap_or(1)) {
            return;
        }
        self.idle_resume = true;
        self.aggregation = Default::default();
        self.reprobe.cancel();
        self.round_min_us = None;
        self.queued_rtt_us = None;
        match self.info.phase {
            BbrPhase::ProbeRtt if idle >= core::time::Duration::from_millis(PROBE_MS) => {
                self.end_probe(now, ack, cwnd);
            }
            BbrPhase::Drain => self.probe_bw(now, ack),
            BbrPhase::ProbeBw => {
                self.cycle_start = now;
                self.probe_limited = false;
            }
            _ => {}
        }
    }
    pub fn send(&mut self, now: Instant, seq: u32, len: usize, pipe: usize, limited: bool) {
        if len == 0 {
            return;
        }
        self.sampler.send(
            now,
            seq,
            len,
            pipe,
            limited || self.info.phase == BbrPhase::ProbeRtt,
        );
    }
    pub fn reduce(
        &mut self,
        flight: usize,
        mss: usize,
        cwnd: usize,
        event: CongestionEvent,
    ) -> usize {
        self.probe_limited = true;
        self.reprobe.cancel();
        self.aggregation = Default::default();
        // The ten-round maximum can keep a sender at the old bottleneck
        // share long after another flow joins. After growth stalls, use a
        // congestion event to leave Startup early and limit the flight.
        // A single loss during initial growth still goes through PRR.
        let pressure = event == CongestionEvent::Ecn
            || self.queued_rtt_us.is_some() && (self.filled || self.stagnant != 0);
        if pressure
            && self.info.phase != BbrPhase::ProbeRtt
            && self.info.bandwidth_bytes_per_second != 0
        {
            if !self.filled {
                self.filled = true;
                self.info.phase = BbrPhase::Drain;
            }
            let reduced = scale(cwnd.min(flight) as u64, 700) as usize;
            self.inflight_limit = Some(reduced.max(4 * mss));
        }
        if event == CongestionEvent::Timeout {
            self.sampler = Sampler::default();
            return mss;
        }
        // Leave packet conservation during repair to PRR.
        self.bound(cwnd.min(flight).saturating_sub(mss).max(2 * mss))
    }
    fn bound(&self, window: usize) -> usize {
        window.min(self.inflight_limit.unwrap_or(MAX_CWND))
    }
    // A paced sender may reach a lower flight bound before it can put
    // 1.25 BDP on the wire. Still spend one minimum RTT probing.
    pub fn probe_limited(&mut self) {
        self.probe_limited = true;
    }
    fn probe_bw(&mut self, now: Instant, ack: u32) {
        self.info.phase = BbrPhase::ProbeBw;
        // Vary the entry point per flow, never start in the low-gain slot.
        self.cycle = (ack as usize % 7 + 2) % GAINS.len();
        self.cycle_start = now;
        self.probe_limited = false;
    }
    fn end_probe(&mut self, now: Instant, ack: u32, cwnd: &mut usize) {
        *cwnd = self.bound((*cwnd).max(self.saved_cwnd));
        self.probe = None;
        if self.filled {
            self.probe_bw(now, ack);
        } else {
            self.info.phase = BbrPhase::Startup;
        }
    }
    fn advance(&mut self, now: Instant, ack: u32, pipe: usize, prior: usize, mss: usize) {
        if self.info.phase == BbrPhase::Drain && pipe <= self.target(1000, mss) {
            self.probe_bw(now, ack);
        }
        if self.info.phase != BbrPhase::ProbeBw {
            return;
        }
        let elapsed = now
            .total_micros()
            .saturating_sub(self.cycle_start.total_micros());
        let full = elapsed >= self.info.minimum_rtt_us.unwrap_or(1);
        let due = match self.cycle {
            0 => full && (self.probe_limited || prior >= self.bound(self.target(GAINS[0], mss))),
            1 => full || pipe <= self.target(1000, mss),
            _ => full,
        };
        if due || full && self.reprobe.active() {
            self.cycle = self
                .reprobe
                .next(
                    self.info.rounds,
                    self.info.bandwidth_bytes_per_second,
                    self.queued_rtt_us.is_some(),
                    self.cycle,
                )
                .unwrap_or((self.cycle + 1) % GAINS.len());
            self.cycle_start = now;
            self.probe_limited = false;
        }
    }
}

impl Model {
    fn observe(&mut self, s: sampler::Sample, mss: usize) -> bool {
        if s.round_start {
            self.info.rounds = self.info.rounds.saturating_add(1);
            self.pending_sample = !s.limited;
        }
        let old = self.info.bandwidth_bytes_per_second;
        if s.interval_us < self.info.minimum_rtt_us.unwrap_or(1)
            || s.rate == 0
            || s.limited && s.rate < old
        {
            return false;
        }
        // If a compressed ACK starts a round, the first usable sample
        // still ages the filter. Never rotate twice or age a good estimate
        // merely because the application offered less data.
        let measured = self.pending_sample && !s.limited;
        if measured {
            self.pending_sample = false;
            // Reopen once per measured round, independent of ACK splitting.
            // The fractional term lets large windows recover on high BDP paths.
            if let Some(limit) = self.inflight_limit.as_mut() {
                *limit = limit.saturating_add(mss.max(*limit / 64)).min(MAX_CWND);
            }
            self.slot = (self.slot + 1) % WINDOW;
            self.rates[self.slot] = 0;
            self.aggregation.rotate(self.slot);
        }
        self.rates[self.slot] = self.rates[self.slot].max(s.rate);
        let best = self.rates.iter().copied().max().unwrap_or(0);
        self.info.bandwidth_bytes_per_second = best;
        if self.info.phase == BbrPhase::ProbeBw && measured {
            self.reprobe
                .observe(self.info.rounds, old, best, self.queued_rtt_us.is_some());
        }
        if !self.filled && measured {
            if self.full_bw == 0 || best >= self.full_bw.saturating_add(self.full_bw.div_ceil(4)) {
                self.full_bw = best;
                self.stagnant = 0;
            } else {
                self.stagnant += 1;
                if self.stagnant >= 3 {
                    self.filled = true;
                    if self.info.phase != BbrPhase::ProbeRtt {
                        self.info.phase = BbrPhase::Drain;
                    }
                }
            }
        }
        measured
    }
    pub fn ack(
        &mut self,
        now: Instant,
        ack: u32,
        pipe: usize,
        mss: usize,
        d: &Delivery,
        cwnd: &mut usize,
    ) {
        let sample = self.sampler.acknowledge(now, ack, d);
        if d.bytes == 0 {
            return;
        }
        self.last_delivery = Some(now);
        // Require a whole round above the base RTT + 25% before treating
        // loss as sustained queueing. An explicit ECN signal needs no delay
        // evidence. Keep the round separate from the ten-second minimum.
        let mut clear = false;
        if sample.as_ref().is_some_and(|s| s.round_start) {
            clear = self
                .round_min_us
                .zip(self.info.minimum_rtt_us)
                .is_some_and(|(min, base)| min <= base + base / 16);
            self.queued_rtt_us = self.round_min_us.take().filter(|&min| {
                self.info
                    .minimum_rtt_us
                    .is_some_and(|base| min > base + base / 4)
            });
        }
        if let Some(rtt) = d.rtt_us {
            self.round_min_us = Some(self.round_min_us.map_or(rtt, |min| min.min(rtt)));
        }
        // Postpone the periodic four-segment flight while reprobes are
        // active. Leave the clock running, so expiry is still serviced.
        let expired = !self.reprobe.active()
            && self.info.minimum_rtt_us.is_some()
            && now - self.min_at >= core::time::Duration::from_millis(MIN_RTT_MS);
        if let Some(rtt) = d.rtt_us
            && (expired || self.info.minimum_rtt_us.is_none_or(|old| rtt < old))
        {
            self.info.minimum_rtt_us = Some(rtt);
            self.info.minimum_rtt_ms = Some(rtt.div_ceil(1000));
            self.min_at = now;
        }
        let aggregate = sample.as_ref().is_some_and(|s| !s.limited) && !self.idle_resume;
        if let Some(s) = sample
            && self.observe(s, mss)
            && clear
            && !expired
            && self.info.phase == BbrPhase::ProbeBw
            && self
                .reprobe
                .begin(self.info.rounds, self.info.bandwidth_bytes_per_second)
        {
            self.cycle = 0;
            self.cycle_start = now;
            self.probe_limited = false;
        }
        if aggregate && self.info.phase == BbrPhase::ProbeBw {
            self.aggregation.update(
                now,
                self.info.bandwidth_bytes_per_second,
                d.bytes,
                *cwnd,
                self.slot,
            );
        }
        self.advance(now, ack, pipe, pipe.saturating_add(d.bytes), mss);
        if expired
            && d.rtt_us.is_some()
            && !self.idle_resume
            && self.info.phase != BbrPhase::ProbeRtt
        {
            self.info.phase = BbrPhase::ProbeRtt;
            self.saved_cwnd = *cwnd;
            self.probe = None;
        }
        self.idle_resume = false;
        let floor = 4 * mss;
        if self.info.phase == BbrPhase::ProbeRtt {
            *cwnd = (*cwnd).min(floor);
            if pipe <= floor {
                let (start, round) = *self.probe.get_or_insert((now, self.info.rounds));
                if now - start >= core::time::Duration::from_millis(PROBE_MS)
                    && self.info.rounds > round
                {
                    self.min_at = now;
                    self.end_probe(now, ack, cwnd);
                }
            }
            return;
        }
        let target = self.bound(self.target(if self.filled { CWND_GAIN } else { HIGH }, mss));
        if self.filled || *cwnd < target {
            let increased = cwnd.saturating_add(d.bytes);
            *cwnd = if self.filled {
                increased.min(target)
            } else {
                increased
            };
        }
        *cwnd = (*cwnd).clamp(floor, MAX_CWND);
    }
}

#[cfg(test)]
mod tests;
