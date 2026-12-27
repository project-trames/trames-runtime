//! Model-based controller following the original BBR design.
//! Gains use thousandths, bandwidth uses payload bytes/s, time uses ms.
//! RACK, PRR and ECN remain owned by this stack's recovery machinery.
//! See draft-cardwell-iccrg-bbr-congestion-control-00 and
//! draft-cheng-iccrg-delivery-rate-estimation-02.
mod sampler;
use super::{Instant, Socket, sack::Delivery};
use sampler::Sampler;
const HIGH: u64 = 2885;
const DRAIN: u64 = 347;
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
    pub minimum_rtt_ms: Option<u64>,
    pub rounds: u64,
}
impl Socket {
    pub fn bbr_info(&self) -> Option<BbrInfo> {
        self.path.bbr.as_ref().map(|b| b.info)
    }
}

#[derive(Debug, Default)]
pub(super) struct Model {
    info: BbrInfo,
    sampler: Sampler,
    rates: [u64; WINDOW],
    slot: usize,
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
    loss_in_cycle: bool,
}
fn scale(n: u64, gain: u64) -> u64 {
    (u128::from(n) * u128::from(gain) / 1000).min(u128::from(u64::MAX)) as u64
}
impl Model {
    fn gain(&self) -> u64 {
        match self.info.phase {
            BbrPhase::Startup => HIGH,
            BbrPhase::Drain => DRAIN,
            BbrPhase::ProbeBw if !self.idle_resume => GAINS[self.cycle],
            _ => 1000,
        }
    }
    pub fn rate(&self, cwnd: usize, srtt: u64) -> u64 {
        let bw = self.info.bandwidth_bytes_per_second;
        let rate = if bw == 0 {
            (cwnd as u64) * 1000 / srtt.max(1)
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
    fn target(&self, gain: u64, mss: usize) -> usize {
        let bw = self.info.bandwidth_bytes_per_second;
        let Some(rtt) = self.info.minimum_rtt_ms else {
            return MAX_CWND;
        };
        if bw == 0 {
            return MAX_CWND;
        }
        let bdp = scale(bw, rtt);
        // Include three scheduling quanta for send, wire and receive.
        let quantum = (scale(bw, self.gain()) / 1000).clamp(mss as u64, 65536);
        scale(bdp, gain)
            .saturating_add(3 * quantum)
            .clamp((4 * mss) as u64, MAX_CWND as u64) as usize
    }
    pub fn send(&mut self, now: Instant, seq: u32, len: usize, pipe: usize, limited: bool) {
        if len == 0 {
            return;
        }
        if pipe == 0
            && self.last_delivery.is_some_and(|at| {
                (now - at).as_millis() >= u128::from(self.info.minimum_rtt_ms.unwrap_or(1))
            })
        {
            self.idle_resume = true;
        }
        self.sampler.send(now, seq, len, pipe, limited);
    }
    pub fn loss(&mut self, flight: usize, mss: usize, cwnd: usize, timeout: bool) -> usize {
        self.loss_in_cycle = true;
        if timeout {
            self.sampler = Sampler::default();
            return mss;
        }
        // Leave packet conservation during repair to PRR.
        cwnd.min(flight).saturating_sub(mss).max(2 * mss)
    }
    fn probe_bw(&mut self, now: Instant, ack: u32) {
        self.info.phase = BbrPhase::ProbeBw;
        // Vary the entry point per flow, never start in the low-gain slot.
        self.cycle = (ack as usize % 7 + 2) % GAINS.len();
        self.cycle_start = now;
        self.loss_in_cycle = false;
    }
    fn advance(&mut self, now: Instant, ack: u32, pipe: usize, prior: usize, mss: usize) {
        if self.info.phase == BbrPhase::Drain && pipe <= self.target(1000, mss) {
            self.probe_bw(now, ack);
        }
        if self.info.phase != BbrPhase::ProbeBw {
            return;
        }
        let elapsed = now
            .total_millis()
            .saturating_sub(self.cycle_start.total_millis());
        let full = elapsed >= self.info.minimum_rtt_ms.unwrap_or(1);
        let due = match self.cycle {
            0 => full && (self.loss_in_cycle || prior >= self.target(GAINS[0], mss)),
            1 => full || pipe <= self.target(1000, mss),
            _ => full,
        };
        if due {
            self.cycle = (self.cycle + 1) % GAINS.len();
            self.cycle_start = now;
            self.loss_in_cycle = false;
        }
    }
}

impl Model {
    fn observe(&mut self, s: sampler::Sample) {
        if s.round_start {
            self.info.rounds = self.info.rounds.saturating_add(1);
        }
        let old = self.info.bandwidth_bytes_per_second;
        if s.interval_ms < self.info.minimum_rtt_ms.unwrap_or(1)
            || s.rate == 0
            || s.limited && s.rate < old
        {
            return;
        }
        // Don't expire a good estimate just because the application
        // offered less data for a while.
        if s.round_start && !s.limited {
            self.slot = (self.slot + 1) % WINDOW;
            self.rates[self.slot] = 0;
        }
        self.rates[self.slot] = self.rates[self.slot].max(s.rate);
        let best = self.rates.iter().copied().max().unwrap_or(0);
        self.info.bandwidth_bytes_per_second = best;
        if !self.filled && s.round_start && !s.limited {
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
        let expired = self.info.minimum_rtt_ms.is_some()
            && now
                .total_millis()
                .saturating_sub(self.min_at.total_millis())
                >= MIN_RTT_MS;
        if let Some(rtt) = d.rtt
            && (expired || self.info.minimum_rtt_ms.is_none_or(|old| rtt < old))
        {
            self.info.minimum_rtt_ms = Some(rtt);
            self.min_at = now;
        }
        if let Some(s) = sample {
            self.observe(s);
        }
        self.advance(now, ack, pipe, pipe.saturating_add(d.bytes), mss);
        if expired && d.rtt.is_some() && !self.idle_resume && self.info.phase != BbrPhase::ProbeRtt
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
                if now.total_millis().saturating_sub(start.total_millis()) >= PROBE_MS
                    && self.info.rounds > round
                {
                    self.min_at = now;
                    *cwnd = (*cwnd).max(self.saved_cwnd);
                    self.probe = None;
                    if self.filled {
                        self.probe_bw(now, ack);
                    } else {
                        self.info.phase = BbrPhase::Startup;
                    }
                }
            }
            return;
        }
        let target = self.target(if self.filled { 2000 } else { HIGH }, mss);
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
