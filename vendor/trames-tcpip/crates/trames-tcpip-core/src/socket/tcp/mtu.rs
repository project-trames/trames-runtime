//! Packetization-layer MTU discovery (RFC 4821). The search uses real TCP
//! data and the ordinary ACK clock. An idle stream never sends test traffic.
use super::input::after;
use super::*;

/// Policy for probing beyond the confirmed packet size.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum MtuDiscovery {
    /// Use the link limit and explicit ICMP feedback only.
    Disabled,
    /// Start a search after repeated timeouts on large packets.
    #[default]
    OnLoss,
    /// Start conservatively and search upward from the first data flight.
    Always,
}

#[derive(Debug)]
struct Probe {
    seq: u32,
    end: u32,
    size: usize,
}

#[derive(Debug, Default)]
pub(super) struct Search {
    mode: MtuDiscovery,
    low: Option<usize>,
    high: usize,
    retry: Instant,
    at: Instant,
    failures: u8,
    pending: Option<Probe>,
}

impl Search {
    fn base(v6: bool) -> usize {
        if v6 { 1280 } else { 1200 }
    }
    pub fn effective(&self, limit: usize) -> usize {
        self.low.map_or(limit, |low| low.min(limit))
    }
    fn begin(&mut self, low: usize, high: usize, now: Instant) {
        self.low = Some(low);
        self.high = high;
        self.retry = now + super::super::PMTU_LIFETIME;
        self.at = now;
        self.pending = None;
        self.failures = 0;
    }
    pub fn confirm(&mut self, ack: u32, now: Instant, srtt_us: u64) -> bool {
        self.failures = 0;
        if let Some(p) = &self.pending
            && !after(p.end, ack)
        {
            self.low = Some(p.size);
            self.pending = None;
            self.at = now + Duration::from_micros(srtt_us.max(1000));
            return true;
        }
        false
    }
    fn reject(&mut self, now: Instant) {
        if let Some(p) = self.pending.take() {
            self.high = self.high.min(p.size - 1);
            self.retry = now + super::super::PMTU_LIFETIME;
            self.at = now + Duration::from_millis(10);
        }
    }

    pub fn retransmit(&mut self, seq: u32, len: usize, now: Instant) {
        if self
            .pending
            .as_ref()
            .is_some_and(|p| after(seq.wrapping_add(len as u32), p.seq) && after(p.end, seq))
        {
            self.reject(now);
        }
    }
    pub fn icmp(&mut self, mtu: usize, now: Instant) {
        self.reject(now);
        if let Some(low) = &mut self.low {
            *low = (*low).min(mtu);
            self.high = self.high.min(mtu);
            self.retry = now + super::super::PMTU_LIFETIME;
        }
        self.failures = 0;
    }
}

impl Socket {
    /// Configure before the handshake. A live change resets only the
    /// packetization search, preserving any valid router-supplied limit.
    pub fn set_mtu_discovery(&mut self, mode: MtuDiscovery) {
        self.search = Search {
            mode,
            ..Default::default()
        };
    }
    pub(super) fn start_search(&mut self, cx: &Context) {
        let v6 = self.peer.unwrap().is_ipv6();
        if self.search.mode == MtuDiscovery::Always && (v6 || self.df) {
            let low = Search::base(v6).min(self.mtu);
            self.search.begin(low, self.mtu, cx.now);
            self.update_mtu(cx);
        }
    }
    pub(super) fn mtu_timeout(&mut self, cx: &Context) {
        let v6 = self.peer.unwrap().is_ipv6();
        if self.search.mode == MtuDiscovery::Disabled
            || (!v6 && !self.df)
            || self.tx.window == 0
            || self.tx.flight == 0
        {
            return;
        }
        if self.search.pending.is_some() {
            self.search.reject(cx.now);
            return;
        }
        let head = if v6 { 60 } else { 40 } + usize::from(self.timestamp_enabled()) * 12;
        let size = self.tx.flight.min(self.send_mss()) + head;
        let floor = if v6 { 1280 } else { 68 };
        if size <= floor {
            return;
        }
        // Require stronger evidence before descending below an already
        // conservative size, especially on lossy paths without SACK.
        self.search.failures += 1;
        let base = Search::base(v6);
        let threshold = if size > base { 2 } else { 4 };
        if self.search.failures >= threshold {
            let low = if size > base {
                base
            } else if size > 576 {
                576
            } else {
                (size / 2).max(floor)
            };
            self.search.begin(low, size - 1, cx.now);
            self.update_mtu(cx);
        }
    }
    /// Try a single larger packet only when a normal-sized witness segment
    /// can follow it and the peer MSS, flow control and pacing all permit it.
    pub(super) fn probe_payload(
        &mut self,
        now: Instant,
        options: usize,
        available: usize,
    ) -> Option<usize> {
        let low = self.search.low?;
        if self.search.pending.is_some()
            || self.tx.recovery.is_some()
            || self.search.at > now
            || self.tx.urgent.is_some()
            || self.fin_needed()
            || !self.df && self.peer?.is_ipv4()
        {
            return None;
        }
        let headers = if self.peer?.is_ipv6() { 60 } else { 40 };
        let ceiling = self
            .link_mtu
            .min(self.learned_path_mtu(now).unwrap_or(usize::MAX))
            .min(
                headers
                    + self
                        .tx
                        .peer_mss
                        .min(usize::from(self.max_segment.unwrap_or(u16::MAX))),
            );
        if now >= self.search.retry {
            self.search.high = ceiling;
            self.search.retry = now + super::super::PMTU_LIFETIME;
        }
        let high = ceiling.min(self.search.high);
        if high <= low {
            return None;
        }
        let size = low + (high - low).div_ceil(2);
        let payload = size.checked_sub(headers + options)?;
        if payload == 0 || payload + self.send_mss() > available {
            return None;
        }
        let seq = self.tx.next();
        self.search.pending = Some(Probe {
            seq,
            end: seq.wrapping_add(payload as u32),
            size,
        });
        Some(payload)
    }

    pub(super) fn isolated_probe_loss(&mut self, ack: u32, now: Instant) -> bool {
        if let Some(p) = &self.search.pending
            && let Some((offset, len)) = self.tx.scoreboard.repair(ack)
            && ack.wrapping_add(offset as u32) == p.seq
            && p.end.wrapping_sub(p.seq) as usize == len
            && len == self.tx.scoreboard.lost
            && self.tx.scoreboard.sacked > 0
        {
            self.search.reject(now);
            return true;
        }
        false
    }
}
