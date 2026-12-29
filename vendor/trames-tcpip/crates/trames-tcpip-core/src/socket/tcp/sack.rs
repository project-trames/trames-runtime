//! Transmission history and selective delivery (RFC 6675, RFC 8985).
//! Only a cumulative ACK releases payload. The common in-order path pushes
//! and pops a timestamp per send, including one per entire GSO write.
//! A partial ACK or retransmission splits a run at the actual wire boundary.
use super::input::after;
use super::*;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Status {
    Sent,
    Sacked,
    Lost,
}

#[derive(Clone, Copy, Debug)]
struct Run {
    start: u32,
    end: u32,
    sent: Instant,
    retried: bool,
    status: Status,
}
impl Run {
    fn len(self) -> usize {
        self.end.wrapping_sub(self.start) as usize
    }
    fn newer(self, old: Self) -> bool {
        self.sent > old.sent || self.sent == old.sent && after(self.end, old.end)
    }
}

#[derive(Debug, Default)]
pub(super) struct Delivery {
    pub bytes: usize,
    pub rtt_us: Option<u64>,
    pub latest: Option<(u32, Instant)>,
}

/// RACK reordering policy. Both switches default to false.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RackOptions {
    /// Keep the allowance at a quarter minimum RTT after DSACK.
    pub static_window: bool,
    /// Require time evidence even after three selective acknowledgments.
    /// Traditional duplicate ACK recovery remains available without SACK.
    pub time_only: bool,
}

impl Socket {
    pub fn set_rack_options(&mut self, options: RackOptions) {
        self.tx.scoreboard.options = options;
    }
    pub fn rack_options(&self) -> RackOptions {
        self.tx.scoreboard.options
    }
}

#[derive(Debug, Default)]
pub(super) struct Scoreboard {
    options: RackOptions,
    runs: VecDeque<Run>,
    // SACK ranges are compacted even when sent in different polls.
    blocks: usize,
    pub sacked: usize,
    pub lost: usize,
    recent: Option<Run>,
    rtt_us: u64,
    min_rtt_us: u64,
    reordered: bool,
    extra: u16,
    persist: u8,
    round: Option<u32>,
    pub timer: Option<Instant>,
}

impl Scoreboard {
    pub fn trim(&mut self) {
        self.runs.shrink_to_fit();
    }
    pub fn sent(&mut self, seq: u32, len: usize, now: Instant) {
        if len == 0 {
            return;
        }
        debug_assert!(self.runs.back().is_none_or(|r| r.end == seq));
        self.runs.push_back(Run {
            start: seq,
            end: seq.wrapping_add(len as u32),
            sent: now,
            status: Status::Sent,
            retried: false,
        });
    }
    // All live offsets are within one scaled TCP window (< 2^31).
    fn split(&mut self, seq: u32) -> usize {
        let i = self.runs.partition_point(|r| !after(r.end, seq));
        if let Some(mut r) = self.runs.get(i).copied()
            && after(seq, r.start)
        {
            self.runs[i].end = seq;
            r.start = seq;
            self.runs.insert(i + 1, r);
            if r.status == Status::Sacked {
                self.blocks += 1;
            }
            return i + 1;
        }
        i
    }

    pub fn retransmit(&mut self, seq: u32, len: usize, now: Instant) {
        if len == 0 {
            return;
        }
        let end = seq.wrapping_add(len as u32);
        let i = self.split(seq);
        let j = self.split(end);
        for r in self.runs.range_mut(i..j) {
            if r.status == Status::Lost {
                self.lost -= r.len();
            }
            if r.status != Status::Sacked {
                r.status = Status::Sent;
                r.sent = now;
                r.retried = true;
            }
        }
    }

    /// A smaller path MTU invalidates oversized in-flight packets. Preserve
    /// acknowledged ranges, fitting packets and any existing loss evidence.
    pub fn resegment(&mut self, mss: usize) -> bool {
        let old = self.lost;
        let entries = self.runs.make_contiguous();
        let mut keep = 0;
        let mut adjacent = false;
        for i in 0..entries.len() {
            let mut run = entries[i];
            if run.status == Status::Sent && run.len() > mss {
                run.status = Status::Lost;
                run.retried = true;
                self.lost += run.len();
                // Avoid one tiny fragment for each former MSS. A receiver
                // may already have seen a fitting packet between two gaps.
                if adjacent {
                    entries[keep - 1].end = run.end;
                    continue;
                }
                adjacent = true;
            } else {
                adjacent = false;
            }
            entries[keep] = run;
            keep += 1;
        }
        self.runs.truncate(keep);
        self.lost > old
    }

    /// On RTO (possible reneging), walk the original bytes under the ACK clock.
    pub fn restart(&mut self, una: u32, flight: usize, now: Instant) {
        self.runs.clear();
        self.sacked = 0;
        self.blocks = 0;
        self.lost = flight;
        self.recent = None;
        self.timer = None;
        if flight != 0 {
            self.runs.push_back(Run {
                start: una,
                end: una.wrapping_add(flight as u32),
                sent: now,
                status: Status::Lost,
                retried: true,
            });
        }
    }
    pub fn repair(&self, una: u32) -> Option<(usize, usize)> {
        if self.lost == 0 {
            return None;
        }
        let r = self.runs.iter().find(|r| r.status == Status::Lost)?;
        Some((r.start.wrapping_sub(una) as usize, r.len()))
    }

    pub fn duplicate(&mut self, una: u32, next: u32) {
        self.reordered = true;
        if !self.options.static_window && self.round.is_none_or(|end| !after(end, una)) {
            self.extra = self.extra.saturating_add(1);
            self.persist = 16;
            self.round = Some(next);
        }
    }
    pub fn end_recovery(&mut self) {
        self.persist = self.persist.saturating_sub(1);
        if self.persist == 0 {
            self.extra = 0;
        }
    }
    fn delivered(&mut self, r: Run, now: Instant, previous: Option<u32>, d: &mut Delivery) {
        let len = r.len();
        if r.status == Status::Sacked {
            self.sacked -= len;
            self.blocks -= 1;
            return;
        }
        if r.status == Status::Lost {
            self.lost -= len;
        }
        d.bytes += len;
        let us = super::sample_us(now, r.sent);
        if !r.retried {
            if d.latest
                .is_none_or(|(end, sent)| r.sent > sent || r.sent == sent && after(r.end, end))
            {
                d.latest = Some((r.end, r.sent));
                d.rtt_us = Some(us);
            }
            if self.min_rtt_us == 0 || us < self.min_rtt_us {
                self.min_rtt_us = us;
            }
        } else if us < self.min_rtt_us {
            // An implausibly quick ACK may refer to the original transmission.
            return;
        }
        self.rtt_us = us;
        if self.recent.is_none_or(|old| r.newer(old)) {
            self.recent = Some(r);
        }
        if !r.retried && previous.is_some_and(|end| after(end, r.end)) {
            self.reordered = true;
            // A late original is direct reordering evidence. Give the
            // next holes three quarters of a minimum RTT, bounded by
            // SRTT below. DSACK can still extend this once per round.
            if !self.options.static_window {
                self.extra = self.extra.max(2);
                self.persist = 16;
            }
        }
    }

    pub fn update(
        &mut self,
        now: Instant,
        ack: u32,
        flight: usize,
        sacks: &[(u32, u32)],
    ) -> Delivery {
        let mut d = Delivery::default();
        // SACK blocks within one ACK need not be in sequence order. Only
        // delivery established by an earlier ACK can prove reordering.
        let previous = self.recent.map(|r| r.end);
        while let Some(mut r) = self.runs.front().copied() {
            if !after(ack, r.start) {
                break;
            }
            if after(r.end, ack) {
                self.runs[0].start = ack;
                if r.status == Status::Sacked {
                    self.blocks += 1;
                }
                r.end = ack;
            } else {
                self.runs.pop_front();
            }
            self.delivered(r, now, previous, &mut d);
        }
        if self.round.is_some_and(|r| !after(r, ack)) {
            self.round = None;
        }
        if flight == 0 {
            self.recent = None;
            self.timer = None;
            debug_assert!(self.runs.is_empty() && self.sacked == 0 && self.lost == 0);
            return d;
        }
        // If the cumulative ACK stops in or at a previously SACKed
        // interval, the receiver may have discarded those bytes.
        if let Some(r) = self.runs.front_mut()
            && r.status == Status::Sacked
        {
            self.sacked -= r.len();
            self.blocks -= 1;
            r.status = Status::Sent;
        }
        for &(left, right) in sacks {
            let a = left.wrapping_sub(ack) as usize;
            let b = right.wrapping_sub(ack) as usize;
            if a == 0 || a >= b || b > flight {
                continue;
            }
            let first = self.runs.partition_point(|r| !after(r.end, left));
            if self
                .runs
                .get(first)
                .is_some_and(|r| r.status == Status::Sacked && !after(right, r.end))
            {
                continue;
            }
            // Bound storage induced by arbitrary selective hints. Discarding
            // an excess hint leaves the underlying payload available.
            if self.blocks >= 128 {
                continue;
            }
            let mut i = self.split(left);
            let mut j = self.split(right);
            if i > 0 && self.runs[i - 1].status == Status::Sacked {
                i -= 1;
            }
            if self.runs.get(j).is_some_and(|r| r.status == Status::Sacked) {
                j += 1;
            }
            debug_assert!(i < j);
            let mut range = self.runs[i];
            for k in i..j {
                let r = self.runs[k];
                self.delivered(r, now, previous, &mut d);
                range.end = r.end;
                range.sent = range.sent.max(r.sent);
                range.retried |= r.retried;
            }
            self.runs.drain(i + 1..j);
            range.status = Status::Sacked;
            self.runs[i] = range;
            self.blocks += 1;
            self.sacked += range.len();
        }
        d
    }
    /// A retransmission can itself be lost. Only delivery of a later
    /// transmission can prove this, including when both share a clock tick.
    pub fn detect(&mut self, now: Instant, mss: usize, srtt_us: u64, recovery: bool) -> bool {
        self.timer = None;
        let Some(latest) = self.recent else {
            return false;
        };
        let extra = if self.options.static_window {
            0
        } else {
            self.extra
        };
        let fast = self.allow_dup_ack();
        let allowance = if (!self.reordered && recovery) || (fast && self.sacked >= 3 * mss) {
            0
        } else {
            (self.min_rtt_us * (1 + u64::from(extra)))
                .div_ceil(4)
                .clamp(1, srtt_us.max(1))
        };
        let mut changed = false;
        let mut bytes = 0;
        for r in self.runs.iter_mut().rev() {
            if r.status == Status::Sacked {
                bytes += r.len();
                continue;
            }
            if r.status != Status::Sent || !latest.newer(*r) {
                continue;
            }
            let at = r.sent + Duration::from_micros(self.rtt_us + allowance);
            if at <= now || fast && !r.retried && bytes > 2 * mss {
                r.status = Status::Lost;
                self.lost += r.len();
                changed = true;
            } else {
                self.timer = Some(self.timer.map_or(at, |old| old.max(at)));
            }
        }
        changed
    }
    pub fn mark_head(&mut self, mss: usize) -> bool {
        let Some(head) = self.runs.front() else {
            return false;
        };
        if head.status != Status::Sent {
            return false;
        }
        if head.len() > mss {
            self.split(head.start.wrapping_add(mss as u32));
        }
        self.runs[0].status = Status::Lost;
        self.lost += self.runs[0].len();
        true
    }
    // Multiple disjoint ranges can be the first sign of reordering.
    // Before counting a train of duplicate ACKs as loss, let RACK time
    // those holes. One contiguous train retains the fast path.
    pub fn allow_dup_ack(&self) -> bool {
        !self.options.time_only && !self.reordered && self.blocks <= 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mtu_change_keeps_fitting_and_sacked_runs_out_of_the_repair_queue() {
        let mut s = Scoreboard::default();
        let start = u32::MAX - 1000;
        let seq = |offset| start.wrapping_add(offset);
        s.sent(start, 1400, Instant::ZERO);
        s.sent(seq(1400), 1400, Instant::ZERO);
        s.sent(seq(2800), 300, Instant::ZERO);
        let now = Instant::from_millis(3);
        s.update(now, start, 3100, &[(seq(1400), seq(2800))]);
        assert!(s.resegment(1220));
        assert!(!s.resegment(1220));
        assert_eq!((s.sacked, s.lost), (1400, 1400));
        assert_eq!(s.repair(start), Some((0, 1400)));
        s.retransmit(start, 1220, now);
        assert_eq!(s.repair(start), Some((1220, 180)));
        s.retransmit(seq(1220), 180, now);
        assert_eq!(s.repair(start), None);
        assert_eq!((s.sacked, s.lost), (1400, 0));
        s.restart(start, 3100, now);
        assert_eq!(s.repair(start), Some((0, 3100)));
    }

    #[test]
    fn merge_validate_wrap_and_reneging() {
        let mut s = Scoreboard::default();
        let a = u32::MAX - 12;
        let span = |l, r| (a.wrapping_add(l), a.wrapping_add(r));
        let now = Instant::from_millis(20);
        s.sent(a, 64, Instant::ZERO);
        let d = s.update(
            now,
            a,
            64,
            &[
                span(16, 24),
                span(10, 18),
                span(28, 100),
                span(40, 24),
                span(0, 9),
            ],
        );
        assert_eq!((d.bytes, s.sacked, s.blocks), (14, 14, 1));
        assert!(!s.reordered);
        assert_eq!(s.extra, 0);
        assert_eq!(s.update(now, a, 64, &[span(10, 24)]).bytes, 0);
        s.update(now, a, 64, &[span(28, 32), span(38, 42)]);
        assert!(s.detect(Instant::from_millis(30), 12, 20_000, false));
        assert_eq!(s.repair(a), Some((0, 10)));
        s.retransmit(a, 10, Instant::from_millis(31));
        assert_eq!(s.repair(a), Some((24, 4)));
        let ack = a.wrapping_add(18);
        let d = s.update(Instant::from_millis(50), ack, 46, &[]);
        assert_eq!((d.bytes, s.sacked, s.blocks), (10, 8, 2));
        s.restart(ack, 46, now);
        assert_eq!(s.repair(ack), Some((0, 46)));
        assert_eq!(s.update(now, a.wrapping_add(64), 0, &[]).bytes, 46);
    }

    #[test]
    fn newer_repair_delivered_while_an_older_repair_is_lost() {
        let mut s = Scoreboard::default();
        let at = Instant::from_millis;
        for seq in [0, 1000, 2000] {
            s.sent(seq, 1000, at(0));
        }
        s.update(at(20), 0, 3000, &[(2000, 3000)]);
        assert!(!s.detect(at(20), 1000, 20_000, false));
        assert_eq!(s.timer, Some(at(25)));
        assert!(s.detect(at(25), 1000, 20_000, false));
        for seq in [0, 1000] {
            s.retransmit(seq, 1000, at(26));
        }
        assert_eq!(s.lost, 0);
        assert!(!s.detect(at(30), 1000, 20_000, true));
        s.update(at(46), 0, 3000, &[(1000, 3000)]);
        assert!(s.detect(at(46), 1000, 20_000, true));
        assert_eq!(s.repair(0), Some((0, 1000)));
    }

    #[test]
    fn disjoint_ranges_retain_a_timer_before_reordering_is_confirmed() {
        let at = Instant::from_millis;
        let mut s = Scoreboard::default();
        s.sent(0, 6000, at(0));
        s.update(at(20), 0, 6000, &[(1000, 3000), (4000, 6000)]);
        assert!(!s.reordered);
        assert!(!s.allow_dup_ack());
        assert!(!s.detect(at(20), 1000, 20_000, false));
        assert_eq!(s.timer, Some(at(25)));
        assert!(s.detect(at(25), 1000, 20_000, false));
        assert_eq!(s.lost, 2000);
    }

    #[test]
    fn only_a_late_original_expands_the_adaptive_allowance() {
        let at = Instant::from_millis;
        for (static_window, retried, delay) in
            [(false, false, 15), (true, false, 5), (false, true, 5)]
        {
            let mut s = Scoreboard::default();
            s.options.static_window = static_window;
            let base = u32::MAX - 1999;
            let seq = |n| base.wrapping_add(n);
            s.sent(base, 3000, at(0));
            if retried {
                s.retransmit(seq(1000), 1000, at(1));
            }
            s.update(at(20), base, 3000, &[(seq(2000), seq(3000))]);
            s.update(at(21), base, 3000, &[(seq(1000), seq(3000))]);
            assert!(!s.detect(at(21), 1000, 20_000, false));
            assert_eq!(s.timer, Some(at(if retried { 20 } else { 21 } + delay)));
            for _ in 0..16 {
                s.end_recovery();
            }
            assert_eq!(s.extra, 0);
        }
    }

    #[test]
    fn dsack_grows_reordering_allowance_once_per_round_and_expires() {
        let mut s = Scoreboard::default();
        s.sent(0, 2000, Instant::ZERO);
        let now = Instant::from_millis(20);
        s.update(now, 0, 2000, &[(1000, 2000)]);
        s.duplicate(0, 2000);
        s.duplicate(0, 2000);
        assert!(!s.detect(now, 1000, 20_000, false));
        assert_eq!(s.timer, Some(Instant::from_millis(30)));
        for _ in 0..16 {
            s.end_recovery();
        }
        assert!(!s.detect(now, 1000, 20_000, false));
        assert_eq!(s.timer, Some(Instant::from_millis(25)));
    }

    #[test]
    fn time_only_waits_for_the_static_allowance_even_after_a_full_sack_train() {
        let mut s = Scoreboard {
            options: RackOptions {
                static_window: true,
                time_only: true,
            },
            ..Scoreboard::default()
        };
        s.sent(0, 5000, Instant::ZERO);
        let now = Instant::from_millis(20);
        s.update(now, 0, 5000, &[(1000, 5000)]);
        assert!(!s.detect(now, 1000, 20_000, false));
        assert_eq!(s.timer, Some(Instant::from_millis(25)));
        s.duplicate(0, 5000);
        assert!(!s.detect(now, 1000, 20_000, false));
        assert_eq!(s.timer, Some(Instant::from_millis(25)));
        assert!(s.detect(Instant::from_millis(25), 1000, 20_000, false));
    }
}
