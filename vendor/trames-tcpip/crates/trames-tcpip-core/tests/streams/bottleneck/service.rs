//! Service clock shared by the deterministic fixture and Linux TUN driver.
//! Count all IP bytes, retaining fractional microseconds across packets.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    Constant,
    Step,
    Loss,
}

pub struct Service<const N: usize = 2> {
    profile: Profile,
    rate: u64,
    capacity: u64,
    slow: u64,
    fast: u64,
    free: u64,
    pub packets: [u64; N],
    pub drops: [u64; N],
    pub injected: [u64; N],
}

impl<const N: usize> Service<N> {
    pub fn new(
        mbps: u64,
        rtt_ms: u64,
        depth: u64,
        profile: Profile,
        start: u64,
        stop: u64,
    ) -> Self {
        let rate = mbps * 125;
        let third = (stop - start) / 3;
        assert!(profile != Profile::Step || rate.is_multiple_of(4));
        Self {
            profile,
            rate,
            capacity: rate * rtt_ms * depth * 1000,
            slow: start + third,
            fast: start + 2 * third,
            free: 0,
            packets: [0; N],
            drops: [0; N],
            injected: [0; N],
        }
    }

    // Integrate the rate in bytes/ms over elapsed microseconds. Changing
    // the service clock affects packets already queued across each step.
    fn service(&self, us: u64) -> u64 {
        let low = if self.profile == Profile::Step {
            us.saturating_sub(self.slow).min(self.fast - self.slow)
        } else {
            0
        };
        us * self.rate - low * (self.rate / 4) * 3
    }

    fn time(&self, end: u64) -> u64 {
        if self.profile == Profile::Step {
            if end > self.service(self.fast) {
                return self.fast + (end - self.service(self.fast)).div_ceil(self.rate);
            }
            if end > self.service(self.slow) {
                return self.slow + (end - self.service(self.slow)).div_ceil(self.rate / 4);
            }
        }
        end.div_ceil(self.rate)
    }

    pub fn admit(&mut self, now: u64, id: usize, length: usize) -> Option<u64> {
        let ready = self.service(now);
        let end = self.free.max(ready) + length as u64 * 1000;
        if end - ready > self.capacity {
            self.drops[id] += 1;
            return None;
        }
        self.free = end;
        self.packets[id] += 1;
        // Lose after serialization, independently of FIFO overflow.
        if self.profile == Profile::Loss && self.packets[id].is_multiple_of(251) {
            self.injected[id] += 1;
            return None;
        }
        Some(self.time(end))
    }
}
