//! Per-flow CoDel state. The control law only runs on a congestion signal.
//! All times, including interval / sqrt(count), use the stack's µs clock.
use super::{Config, Duration, Instant};

#[derive(Default)]
pub(super) struct Controller {
    above_until: Option<Instant>,
    signaling: bool,
    next: Instant,
    count: u32,
    start_count: u32,
}

impl Controller {
    pub(super) fn reset(&mut self) {
        self.above_until = None;
        self.signaling = false;
    }

    /// The head is still in the caller's hands. Use the bytes remaining
    /// behind it in this bucket to protect a nearly drained flow.
    pub(super) fn signal(
        &mut self,
        cfg: &Config,
        now: Instant,
        queued_at: Instant,
        remaining: u64,
    ) -> bool {
        if now - queued_at < cfg.target || remaining <= u64::from(cfg.mtu) {
            self.reset();
            return false;
        }
        let Some(deadline) = self.above_until else {
            self.above_until = Some(now + cfg.interval);
            return false;
        };
        if now < deadline {
            return false;
        }
        if self.signaling {
            if now < self.next {
                return false;
            }
            self.count = self.count.saturating_add(1);
            // Keep the schedule anchored. On a late poll additional
            // non-ECT packets may be due in the same dequeue operation.
            self.next = self.next + spacing(cfg.interval, self.count);
        } else {
            let recent = now - self.next < cfg.interval.saturating_mul(16);
            let delta = self.count.saturating_sub(self.start_count);
            self.count = if recent && delta > 1 { delta } else { 1 };
            self.start_count = self.count;
            self.next = now + spacing(cfg.interval, self.count);
            self.signaling = true;
        }
        true
    }
}

fn spacing(interval: Duration, count: u32) -> Duration {
    // Config validation bounds interval to a u64 number of microseconds.
    // Taking the root after the division retains the fractional part of
    // sqrt(count) for small counts without requiring floating point.
    let us = interval.as_micros();
    let step = ((us * us) / u128::from(count)).isqrt();
    Duration::from_micros((step as u64).max(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn inverse_root_keeps_precision_and_never_stalls() {
        let i = Duration::from_millis(100);
        assert_eq!(spacing(i, 1), i);
        assert_eq!(spacing(i, 2).as_micros(), 70710);
        assert_eq!(spacing(i, 4).as_micros(), 50000);
        assert_eq!(spacing(Duration::from_micros(1), u32::MAX).as_micros(), 1);
        let max = Duration::from_micros(u64::MAX);
        assert_eq!(spacing(max, 1), max);
    }

    #[test]
    fn serial_congestion_reuses_recent_rate_but_not_after_idle() {
        let mut c = Controller::default();
        let cfg = Config::default();
        let at = Instant::from_millis;
        let mut sample = |ms, bytes| c.signal(&cfg, at(ms), Instant::ZERO, bytes);
        assert!(!sample(5, 9000));
        assert!(sample(105, 9000));
        assert!(sample(205, 9000));
        assert!(sample(276, 9000));
        assert!(sample(334, 9000));
        assert!(!sample(335, 0));
        assert!(!sample(336, 9000));
        assert!(sample(436, 9000));
        assert_eq!(c.count, 3);
        c.reset();
        assert!(!c.signal(&cfg, at(3000), at(2980), 9000));
        assert!(c.signal(&cfg, at(3100), at(2990), 9000));
        assert_eq!(c.count, 1);
    }
}
