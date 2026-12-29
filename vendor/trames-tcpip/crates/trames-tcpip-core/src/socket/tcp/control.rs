//! ICMP handling for the quoted TCP sequence space.
use super::*;
use crate::wire::icmp::Report;

impl Socket {
    /// Effective packet size for this flow. Learned limits expire on use
    /// without scheduling a timer for an otherwise idle connection.
    pub fn path_mtu(&self, now: Instant) -> usize {
        self.search.effective(
            self.learned_path_mtu(now)
                .map_or(self.link_mtu, |mtu| mtu.min(self.link_mtu)),
        )
    }
    /// Return only a router-supplied limit, for callers owning the route.
    pub fn learned_path_mtu(&self, now: Instant) -> Option<usize> {
        self.learned_mtu
            .filter(|(_, until)| now < *until)
            .map(|(mtu, _)| mtu)
    }

    pub(super) fn update_mtu(&mut self, cx: &Context) {
        self.link_mtu = if self.peer.is_some_and(|peer| peer.is_ipv6()) {
            cx.ipv6_mtu
        } else {
            cx.mtu
        };
        let next = self.path_mtu(cx.now);
        if self.mtu != next {
            self.mtu = next;
            self.path.mss = self.send_mss();
        }
    }

    pub(crate) fn control(&mut self, cx: &mut Context, seq: u32, report: Report) {
        let syn = matches!(self.state, State::SynSent | State::SynReceived);
        if syn {
            if self.syn_count == 0 || seq.wrapping_add(1) != self.tx.una {
                return;
            }
        } else if matches!(self.state, State::Closed | State::TimeWait | State::Listen)
            || seq.wrapping_sub(self.tx.una) >= self.tx.next().wrapping_sub(self.tx.una)
        {
            return;
        }
        let v6 = self.peer.unwrap().is_ipv6();
        if let Some(mtu) = report.mtu(v6) {
            if !v6 && !self.df
                || mtu
                    >= self
                        .learned_path_mtu(cx.now)
                        .unwrap_or(self.link_mtu)
                        .min(self.link_mtu)
            {
                return;
            }
            self.search.icmp(mtu, cx.now);
            if syn {
                self.fast_negative(cx);
            }
            self.learned_mtu = Some((mtu, cx.now + super::super::PMTU_LIFETIME));
            self.update_mtu(cx);
            if !syn && self.tx.scoreboard.resegment(self.send_mss()) {
                // Replace invalidated bytes inside the existing flight
                // without waiting for an ACK between the resulting pieces.
                // Do not grant additional credit to ongoing loss recovery.
                if self.tx.recovery.is_none() {
                    self.tx.resegment = true;
                    self.tx.recovery = Some(self.tx.next());
                }
                self.tx.tail = Default::default();
                self.path.cancel_sample();
                self.queue_repair();
            }
            return;
        }
        let reason = match (v6, report.kind, report.code) {
            (false, 3, 3) | (true, 1, 4) => Failure::Refused,
            (false, 3, 0 | 6 | 9 | 11) | (true, 1, 0) => Failure::NetworkUnreachable,
            (true, 1, 1 | 5 | 6) => Failure::PermissionDenied,
            (false, 3, 2) | (true, 4, 1) => Failure::ProtocolUnreachable,
            (false, 12, _) | (true, 4, _) => Failure::ParameterProblem,
            _ => Failure::HostUnreachable,
        };
        if syn {
            self.fail(cx, reason);
        } else {
            // Established streams survive transient route errors. Preserve
            // the diagnosis until forward progress or final timeout.
            self.soft_error = Some(reason);
        }
    }
}
