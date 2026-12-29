//! A second, delay-based bound for backlogged, paced streams. Like FAST TCP,
//! estimate the flight at propagation delay, add a queue allowance and
//! move halfway towards the result. Loss control still owns cwnd.
use super::Instant;

const QUEUE_SEGMENTS: usize = 16;
const HISTORY_RTTS: u64 = 32;

#[derive(Debug, Default)]
pub(super) struct Flight {
    base_us: u64,
    sampled: Instant,
    last: Instant,
    clustered: bool,
    high: Option<(Instant, usize)>,
    clear_us: u64,
    bytes: usize,
    recent_peak: usize,
    received: u32,
    samples: u8,
    suspended: bool,
}

impl Flight {
    pub fn delivered(&mut self, bytes: usize) {
        if let Some((_, progress)) = &mut self.high {
            *progress = progress.saturating_add(bytes);
        }
    }

    pub fn congestion(&mut self) {
        self.clear_us = 0;
        self.recent_peak = 0;
        self.high = None;
    }

    pub fn limit(&self) -> Option<usize> {
        (self.bytes != 0).then_some(self.bytes)
    }

    fn suspend(&mut self) -> Option<usize> {
        let released = self.limit();
        self.bytes = 0;
        self.recent_peak = 0;
        self.high = None;
        self.suspended = true;
        released
    }

    // Return the last budget when yielding control to the congestion
    // controller. It may have a stale, much larger congestion window.
    pub fn observe(
        &mut self,
        now: Instant,
        rtt: u64,
        initial: u64,
        flight: usize,
        mss: usize,
        receive_next: u32,
    ) -> Option<usize> {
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
            return None;
        }
        self.base_us = self.base_us.min(rtt);
        self.samples = self.samples.saturating_add(1);
        let base = self.base_us;
        let gap = now.total_micros().saturating_sub(self.last.total_micros());
        self.last = now;
        // Several independent ACKs and a time interval are both necessary.
        // A compressed train cannot force multiple updates in one tick.
        if self.samples < 3 || elapsed < (base / 4).max(1000) {
            return None;
        }
        // A train contains at least four RTT samples followed by an
        // ACK after a long silence. Require the gap to occupy 7/8 of
        // this observation interval twice in a row. A single scheduling
        // stall or one delayed ACK must not relax the queue bound.
        let clustered =
            self.samples >= 5 && gap >= (base / 3).max(2000) && gap >= elapsed - elapsed / 8;
        let batched = clustered && self.clustered;
        self.clustered = clustered;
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
            self.congestion();
            return None;
        }
        // The first ACK in a train also waited for the return link.
        // Only discount this gap in the secondary delay bound. Retain
        // the measured RTT for timers, pacing and congestion control.
        let silence = if batched { gap.min(2 * base) } else { 0 };
        let delay = (rtt - base).saturating_sub(silence);
        let slack = (base / 16).clamp(2000, 8000);
        let high = delay > (base / 4).max(8000);
        // A competing loss-based sender can fill every byte we yield
        // without ever building a large queue. If repeated reductions
        // cost a third of the recent budget and the queue persists, let
        // loss control take over. Age the reference slowly (at most four
        // samples per base RTT). An abrupt rate change uses the separate
        // high-delay delivery test below.
        if !high && self.bytes != 0 && self.clear_us >= HISTORY_RTTS * base {
            self.recent_peak = self.bytes.max(self.recent_peak - self.recent_peak / 512);
            if delay > slack && self.bytes < self.recent_peak - self.recent_peak / 3 {
                return self.suspend();
            }
        } else {
            self.recent_peak = 0;
        }
        if !high {
            self.clear_us = self.clear_us.saturating_add(elapsed);
        }
        if delay <= slack {
            self.suspended = false;
        }
        if self.bytes == 0
            && (self.suspended || delay <= slack || flight < 2 * QUEUE_SEGMENTS * mss)
        {
            self.high = None;
            return None;
        }
        // A newcomer to a standing queue must not yield indefinitely.
        // An established stream on a suddenly slower link, however, can
        // still deliver the queue allowance each round. Keep its budget
        // while it does so, rechecking every three base RTTs. Count newly
        // delivered bytes once, including SACK progress, not ACK packets.
        if high {
            let (since, delivered) = *self.high.get_or_insert((now, 0));
            if (now - since).as_micros() >= u128::from((3 * base).max(24_000)) {
                self.high = None;
                if self.clear_us < HISTORY_RTTS * base || delivered < 3 * QUEUE_SEGMENTS * mss {
                    return self.suspend();
                }
            }
        } else {
            self.high = None;
        }
        // The flight fits a scaled TCP window and sample_us caps the RTT
        // at 120 seconds. Widen the product before dividing on 32-bit hosts.
        let window = self.limit().unwrap_or(flight);
        // Keep enough flight for propagation and the measured ACK gap.
        // Compensate for missed quarter-RTT updates, capped at one RTT
        // of growth. As before, cwnd and receiver credit apply separately.
        let periods = (4 * silence / base).clamp(1, 4);
        let target =
            window as u64 * (base + silence) / rtt + periods * (QUEUE_SEGMENTS * mss) as u64;
        let next = ((window as u64 + target) / 2).min(1 << 30) as usize;
        self.bytes = next
            .min(window.max(2 * flight))
            .max(QUEUE_SEGMENTS / 2 * mss);
        None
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
    fn repeated_ack_silences_discount_only_the_return_gap() {
        let mut f = Flight::default();
        let burst = |f: &mut Flight, at, rtt| {
            for _ in 0..5 {
                f.observe(Instant::from_millis(at), rtt, 40_000, 120_000, 1000, 0);
            }
        };
        burst(&mut f, 0, 40_000);
        burst(&mut f, 40, 80_000);
        // One late ACK after a burst still looks like a forward queue.
        assert_eq!(f.limit(), Some(98_000));
        burst(&mut f, 80, 80_000);
        assert_eq!(f.limit(), Some(130_000));
        // Genuine extra queuing still shrinks the window.
        burst(&mut f, 120, 200_000);
        assert_eq!(f.limit(), Some(123_000));
        // Prompt, distributed samples restore ordinary queue control.
        for at in [123, 126, 130] {
            f.observe(Instant::from_millis(at), 80_000, 40_000, 120_000, 1000, 0);
        }
        assert_eq!(f.limit(), Some(100_250));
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
    fn a_slower_link_keeps_the_limit_only_with_sustained_delivery() {
        for (delivered, event, active) in [
            (48_000, false, true),
            (47_999, false, false),
            (48_000, true, false),
        ] {
            let mut f = Flight::default();
            for t in (20..=2560).step_by(20) {
                interval(&mut f, t, 80_000, 120_000);
            }
            if event {
                f.congestion();
            }
            interval(&mut f, 2580, 120_000, 120_000);
            f.delivered(delivered);
            for t in (2600..=2820).step_by(20) {
                interval(&mut f, t, 120_000, 80_000);
            }
            assert_eq!(f.limit().is_some(), active);
            // Earlier delivery never counts towards a second high interval.
            for t in (2840..=3080).step_by(20) {
                interval(&mut f, t, 120_000, 80_000);
            }
            assert_eq!(f.limit(), None);
        }
    }

    #[test]
    fn gradual_queue_growth_cannot_drive_the_budget_to_the_floor() {
        let mut f = Flight::default();
        for t in (20..=2560).step_by(20) {
            interval(&mut f, t, 80_000, 500_000);
        }
        // Delay stays below the high-queue threshold throughout. Sending
        // less provides no relief as the other stream expands.
        interval(&mut f, 2580, 86_000, 500_000);
        let peak = f.limit().unwrap();
        let mut released = None;
        for i in 1..=24 {
            let budget = f.limit().unwrap();
            for dt in [0, 10, 20] {
                released = f.observe(
                    Instant::from_millis(2560 + 20 * i + dt),
                    (86_000 + i * 1000).min(99_000),
                    80_000,
                    budget,
                    1000,
                    0,
                );
            }
            if released.is_some() {
                assert_eq!(released, Some(budget));
                assert!((peak / 2..2 * peak / 3).contains(&budget));
                break;
            }
        }
        assert!(released.is_some());
        interval(&mut f, 3100, 99_000, 300_000);
        assert_eq!(f.limit(), None);
        interval(&mut f, 3120, 80_000, 300_000);
        interval(&mut f, 3140, 86_000, 300_000);
        assert!(f.limit().is_some());
    }

    #[test]
    fn scaled_window_products_are_independent_of_pointer_width() {
        let mut f = Flight::default();
        interval(&mut f, 20, 120_000, 900_000_000);
        assert_eq!(f.limit(), Some(750_008_000));
    }
}
