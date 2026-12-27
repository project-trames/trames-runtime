//! A second, delay-based bound for backlogged, paced streams. Like FAST TCP,
//! estimate the flight at propagation delay, add a queue allowance and
//! move halfway towards the result. Loss control still owns cwnd.
use super::Instant;

const QUEUE_SEGMENTS: usize = 16;

#[derive(Debug, Default)]
pub(super) struct Flight {
    base_us: u64,
    sampled: Instant,
    high_since: Option<Instant>,
    bytes: usize,
    received: u32,
    samples: u8,
    suspended: bool,
}

impl Flight {
    pub fn limit(&self) -> Option<usize> {
        (self.bytes != 0).then_some(self.bytes)
    }

    pub fn observe(
        &mut self,
        now: Instant,
        rtt: u64,
        initial: u64,
        flight: usize,
        mss: usize,
        receive_next: u32,
    ) {
        if self.base_us == 0 {
            self.base_us = if initial == 0 { rtt } else { initial.min(rtt) };
            self.sampled = now;
            self.received = receive_next;
        }
        let elapsed = now
            .total_micros()
            .saturating_sub(self.sampled.total_micros());
        if elapsed > 4 * rtt {
            // Discard the old path after a gap. Do not accumulate send
            // credit while the application or receiver limits the flow.
            *self = Self {
                base_us: rtt,
                sampled: now,
                received: receive_next,
                ..Self::default()
            };
            return;
        }
        self.base_us = self.base_us.min(rtt);
        self.samples = self.samples.saturating_add(1);
        let base = self.base_us;
        // Several independent ACKs and a time interval are both necessary.
        // A compressed train cannot force multiple updates in one tick.
        if self.samples < 3 || elapsed < (base / 4).max(1000) {
            return;
        }
        self.samples = 0;
        self.sampled = now;
        // Bulk data on the ACK path can account for the delay by
        // itself. Ignore that signal while the reverse stream advances
        // by at least two segments per interval. Small replies still
        // allow queue control, as do ACKs after reverse traffic stops.
        let received = receive_next.wrapping_sub(self.received) as usize;
        self.received = receive_next;
        if received >= 2 * mss {
            self.bytes = 0;
            self.high_since = None;
            return;
        }
        let delay = rtt - base;
        let slack = (base / 16).clamp(2000, 8000);
        if delay <= slack {
            self.suspended = false;
        }
        if self.bytes == 0
            && (self.suspended || delay <= slack || flight < 2 * QUEUE_SEGMENTS * mss)
        {
            self.high_since = None;
            return;
        }
        // A persistent queue despite backing off can belong to competing
        // loss-based traffic. Defer to the controller until the path clears.
        if delay > (base / 4).max(8000) {
            let since = *self.high_since.get_or_insert(now);
            if (now - since).as_micros() >= u128::from((3 * base).max(24_000)) {
                self.suspended = true;
                self.bytes = 0;
                return;
            }
        } else {
            self.high_since = None;
        }
        // The flight fits a scaled TCP window and sample_us caps the RTT
        // at 120 seconds. Widen the product before dividing on 32-bit hosts.
        let window = self.limit().unwrap_or(flight);
        let target = (window as u64 * base / rtt) + (QUEUE_SEGMENTS * mss) as u64;
        let next = ((window as u64 + target) / 2).min(1 << 30) as usize;
        self.bytes = next
            .min(window.max(2 * flight))
            .max(QUEUE_SEGMENTS / 2 * mss);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn interval(f: &mut Flight, end: u64, rtt: u64, bytes: usize) {
        for at in [end - 20, end - 10, end] {
            f.observe(Instant::from_millis(at), rtt, 80_000, bytes, 1000, 0);
        }
    }

    #[test]
    fn compressed_acks_and_small_flights_cannot_cut_the_window() {
        let mut f = Flight::default();
        interval(&mut f, 20, 120_000, 31_999);
        assert_eq!(f.limit(), None);
        for _ in 0..300 {
            f.observe(Instant::from_millis(21), 120_000, 80_000, 120_000, 1000, 0);
        }
        assert_eq!(f.limit(), None);
        f.observe(Instant::from_millis(40), 120_000, 80_000, 120_000, 1000, 0);
        assert_eq!(f.limit(), Some(108_000));
        interval(&mut f, 60, 80_000, 108_000);
        assert_eq!(f.limit(), Some(116_000));
    }

    #[test]
    fn bulk_reverse_traffic_releases_the_bound_even_across_sequence_wrap() {
        let mut f = Flight::default();
        let base = u32::MAX - 2500;
        for (end, advance, limited) in [
            (20, 1999, true),
            (40, 3999, false),
            (60, 7999, false),
            (80, 7999, true),
        ] {
            for at in [end - 20, end - 10, end] {
                let seq = if at == 0 {
                    base
                } else {
                    base.wrapping_add(advance)
                };
                f.observe(
                    Instant::from_millis(at),
                    120_000,
                    80_000,
                    120_000,
                    1000,
                    seq,
                );
            }
            assert_eq!(f.limit().is_some(), limited);
        }
    }

    #[test]
    fn persistent_cross_traffic_releases_the_limit_until_delay_clears() {
        let mut f = Flight::default();
        for t in (20..260).step_by(20) {
            interval(&mut f, t, 120_000, 120_000);
            assert!(f.limit().is_some());
        }
        for t in [260, 280, 300] {
            interval(&mut f, t, 120_000, 120_000);
            assert_eq!(f.limit(), None);
        }
        interval(&mut f, 320, 80_000, 120_000);
        interval(&mut f, 340, 120_000, 120_000);
        assert_eq!(f.limit(), Some(108_000));
        interval(&mut f, 2000, 120_000, 120_000);
        assert_eq!(f.limit(), None);
        assert_eq!(f.base_us, 120_000);
    }

    #[test]
    fn scaled_window_products_are_independent_of_pointer_width() {
        let mut f = Flight::default();
        interval(&mut f, 20, 120_000, 900_000_000);
        assert_eq!(f.limit(), Some(750_008_000));
    }
}
