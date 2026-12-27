//! HyStart++ delay increase detection and conservative slow start
//! (RFC 9406). A round is measured by sequence space, not by a timer.
use super::input::after;
#[derive(Debug, Default)]
pub(super) struct HyStart {
    end: Option<u32>,
    last: Option<u64>,
    min: Option<u64>,
    samples: u8,
    baseline: Option<u64>,
    rounds: u8,
    remainder: usize,
}
impl HyStart {
    /// One usable RTT per ACK, never one per byte or per logical GSO segment.
    /// Returns true at the transition into congestion avoidance.
    pub fn observe(&mut self, ack: u32, next: u32, rtt_us: Option<u64>) -> bool {
        let end = *self.end.get_or_insert(next);
        if let Some(us) = rtt_us {
            self.samples = self.samples.saturating_add(1);
            let min = self.min.map_or(us, |old| old.min(us));
            self.min = Some(min);
            if self.samples >= 8 {
                if let Some(base) = self.baseline {
                    if min < base {
                        self.baseline = None;
                        self.rounds = 0;
                        self.remainder = 0;
                    }
                } else if let Some(prev) = self.last
                    && min >= prev + (prev / 8).clamp(4_000, 16_000)
                {
                    self.baseline = Some(min);
                }
            }
        }
        if !after(end, ack) {
            self.end = None;
            self.last = self.min.take();
            self.samples = 0;
            if self.baseline.is_some() {
                self.rounds += 1;
                return self.rounds >= 5;
            }
        }
        false
    }
    pub fn growth(&mut self, bytes: usize) -> usize {
        if self.baseline.is_none() {
            return bytes;
        }
        let n = self.remainder + bytes;
        self.remainder = n % 4;
        n / 4
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn round(h: &mut HyStart, seq: &mut u32, ms: u64, count: u32) -> bool {
        let next = seq.wrapping_add(count);
        for i in 0..count {
            *seq = seq.wrapping_add(1);
            if h.observe(*seq, next, Some(ms * 1000)) {
                assert_eq!(i, count - 1);
                return true;
            }
        }
        false
    }
    #[test]
    fn eight_samples_queue_growth_and_five_round_exit_across_wrap() {
        let mut h = HyStart::default();
        let mut seq = u32::MAX - 9;
        assert!(!round(&mut h, &mut seq, 20, 8));
        assert!(!round(&mut h, &mut seq, 24, 8));
        assert_eq!(h.growth(1460), 365);
        for _ in 0..3 {
            assert!(!round(&mut h, &mut seq, 25, 8));
        }
        assert!(round(&mut h, &mut seq, 25, 8));
    }
    #[test]
    fn short_rounds_do_not_trigger_and_transient_delay_resumes_startup() {
        let mut h = HyStart::default();
        let mut seq = 0;
        for (ms, n) in [(20, 8), (50, 7), (20, 8)] {
            assert!(!round(&mut h, &mut seq, ms, n));
            assert_eq!(h.growth(400), 400);
        }
        assert!(!round(&mut h, &mut seq, 26, 8));
        assert_eq!(h.growth(400), 100);
        assert!(!round(&mut h, &mut seq, 21, 8));
        assert_eq!(h.growth(400), 400);
    }
}
