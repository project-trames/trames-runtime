//! Transport liveness, independent of the caller's poll frequency.
use super::*;

/// Idle time before the first probe, spacing of retries and maximum number
/// of unanswered probes. A zero field disables probing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeepAlive {
    pub idle: Duration,
    pub interval: Duration,
    pub probes: u8,
}

#[derive(Debug, Default)]
pub(super) struct Liveness {
    pub keep: Option<KeepAlive>,
    last_probe: Option<Instant>,
    unanswered: u8,
    pub persist_backoff: u8,
}

impl Liveness {
    pub fn clear_probes(&mut self) {
        self.last_probe = None;
        self.unanswered = 0;
    }

    pub fn probe(&mut self, now: Instant) {
        self.last_probe = Some(now);
        self.unanswered = self.unanswered.saturating_add(1);
    }
}

// Linux tcp_retries2=15 models sixteen consecutive RTOs starting at
// 200 ms and capped at 120 s. Expire at the first actual RTO beyond it.
// Local paths can use a shorter RTO without shortening connection life.
const RETRY_HORIZON: Duration = Duration::from_millis(924_600);

impl Socket {
    /// Use the same duration for idle time and retries, with nine attempts.
    pub fn set_keep_alive(&mut self, t: Option<Duration>) {
        self.set_keepalive(t.map(|idle| KeepAlive {
            idle,
            interval: idle,
            probes: 9,
        }));
    }

    /// A live policy update preserves the count of unanswered probes.
    pub fn set_keepalive(&mut self, policy: Option<KeepAlive>) {
        self.live.keep =
            policy.filter(|p| !p.idle.is_zero() && !p.interval.is_zero() && p.probes != 0);
        if self.live.keep.is_none() {
            self.live.clear_probes();
        }
    }

    pub fn keepalive(&self) -> Option<KeepAlive> {
        self.live.keep
    }

    // As in Linux tcp_probe0_base, a shorter per-path loss timer must not
    // turn a reader with a full buffer into a high-frequency probe source.
    pub(super) fn persist_interval(&self) -> Duration {
        let base = self.path.rto().max(Duration::from_millis(200));
        (base * (1 << self.live.persist_backoff)).min(Duration::from_secs(120))
    }

    pub(super) fn probe_at(&self) -> Option<Instant> {
        let policy = self.live.keep?;
        if self.tx.outstanding()
            || self.tx.pending() != 0
            || self.tx.blocked.is_some()
            || !matches!(
                self.state,
                State::Established | State::CloseWait | State::FinWait2
            )
        {
            return None;
        }
        Some(match self.live.last_probe {
            Some(t) => t + policy.interval,
            None => self.last_rx + policy.idle,
        })
    }

    pub(super) fn probe_expired(&self, now: Instant) -> bool {
        if self.live.unanswered == 0 || self.probe_at().is_none_or(|at| at > now) {
            return false;
        }
        // TCP_USER_TIMEOUT overrides KEEPCNT. As in Linux, evaluate the
        // elapsed idle period only at a retry, after at least one probe.
        if let Some(limit) = self.user_timeout {
            return now - self.last_rx >= limit;
        }
        self.live
            .keep
            .is_some_and(|p| self.live.unanswered >= p.probes)
    }

    pub(super) fn stalled(&self, now: Instant, rto: bool) -> bool {
        let Some(start) = self.tx.stall else {
            return false;
        };
        if let Some(limit) = self.user_timeout {
            return now - start >= limit;
        }
        // A peer advertising zero credit is alive as long as it responds
        // to persist probes. A user timeout above instead bounds the write.
        if self.tx.window == 0 {
            (rto || self.tx.blocked.is_some_and(|at| at <= now))
                && now - start.max(self.last_rx) >= RETRY_HORIZON
        } else {
            rto && now - start >= RETRY_HORIZON
        }
    }
}
