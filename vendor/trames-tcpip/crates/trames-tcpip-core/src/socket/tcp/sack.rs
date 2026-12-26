//! Selective loss evidence for a single send queue. Offsets are relative to
//! SND.UNA, so sequence wrap and retransmission never change the sort order.
//! Selective ACKs are hints. Only cumulative ACKs actually release data.
use alloc::vec::Vec;

#[derive(Debug, Default)]
pub(super) struct Scoreboard {
    received: Vec<(usize, usize)>,
    /// End of the last repair, relative to the current cumulative ACK.
    pub repaired: usize,
}

impl Scoreboard {
    pub fn clear(&mut self) {
        self.received.clear();
        self.repaired = 0;
    }

    pub fn update(&mut self, advance: usize, ack: u32, flight: usize, sacks: &[(u32, u32)]) {
        if advance != 0 {
            self.repaired = self.repaired.saturating_sub(advance);
            // The receiver may renege. An ACK stopping inside a previously
            // SACKed interval supersedes that interval.
            self.received.retain_mut(|(start, end)| {
                if *start <= advance {
                    return false;
                }
                *start -= advance;
                *end -= advance;
                true
            });
        }
        for &(left, right) in sacks {
            let mut start = left.wrapping_sub(ack) as usize;
            let mut end = right.wrapping_sub(ack) as usize;
            if start == 0 || start >= end || end > flight {
                continue;
            }
            let i = self.received.partition_point(|&(_, right)| right < start);
            let mut j = i;
            while let Some(&(a, b)) = self.received.get(j) {
                if a > end {
                    break;
                }
                start = start.min(a);
                end = end.max(b);
                j += 1;
            }
            if i == j {
                // Keep the nearest hints on highly fragmented reports.
                // Forgotten hints can cause a redundant retransmission only.
                if self.received.len() == 128 {
                    if i == 128 {
                        continue;
                    }
                    self.received.pop();
                }
                self.received.insert(i, (start, end));
            } else {
                self.received[i] = (start, end);
                self.received.drain(i + 1..j);
            }
        }
    }

    /// Find the first hole after the last retransmission. Three disjoint
    /// blocks or more than two SMSS above it are evidence of loss (RFC 6675).
    pub fn hole(&self, flight: usize, mss: usize) -> (usize, usize, bool) {
        let mut at = self.repaired;
        let mut end = flight;
        let mut blocks = 0;
        let mut bytes = 0;
        for &(lo, hi) in &self.received {
            if lo <= at {
                at = at.max(hi);
                continue;
            }
            end = end.min(lo);
            blocks += 1;
            bytes += hi - lo;
            if blocks >= 3 || bytes > 2 * mss {
                return (at, end, true);
            }
        }
        (at, end, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_validate_wrap_and_reneging() {
        let mut s = Scoreboard::default();
        let a = u32::MAX - 12;
        let span = |l, r| (a.wrapping_add(l), a.wrapping_add(r));
        s.update(
            0,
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
        assert_eq!(s.hole(64, 7), (0, 10, false));
        s.update(0, a, 64, &[span(28, 32), span(38, 42)]);
        assert_eq!(s.hole(64, 12), (0, 10, true));
        s.repaired = 10;
        assert_eq!(s.hole(64, 12), (24, 28, false));
        s.update(18, a.wrapping_add(18), 46, &[]);
        assert_eq!(s.hole(46, 12), (0, 10, false));
        s.clear();
        assert_eq!(s.hole(46, 12), (0, 46, false));
    }
}
