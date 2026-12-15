// SPDX-License-Identifier: GPL-3.0-or-later
//! Integer Linux load averages. Keep the scheduler's 11 fractional bits
//! through sampling. Only the sysinfo boundary uses SI_LOAD_SHIFT (16).
use alloc::{format, string::String};
use core::time::Duration;

const ONE: u64 = 1 << 11;
const SHIFT: u32 = 16 - 11;
pub const UNIT: u64 = ONE << SHIFT;
const LOAD: [u64; 3] = [1884, 2014, 2037];
const PRESSURE: [u64; 3] = [1677, 1981, 2034];

// Linux fixed_power_int rounds each intermediate product. Long idle
// stretches take logarithmic time and require no periodic timer.
fn power(mut factor: u64, mut count: u64) -> u64 {
    let product = |a, b| (a * b + ONE / 2) / ONE;
    let mut result = ONE;
    while count != 0 {
        if count & 1 != 0 {
            result = product(result, factor);
        }
        count >>= 1;
        factor = product(factor, factor);
    }
    result
}

fn advance(values: &mut [u64; 3], factors: [u64; 3], level: u64, periods: u64) {
    for (value, factor) in values.iter_mut().zip(factors) {
        if *value == level {
            continue;
        }
        let weight = if periods == 1 {
            factor
        } else {
            power(factor, periods)
        };
        // calc_load rounds towards the incoming level in both directions.
        // A wider intermediate keeps the full representable task range.
        let delta = ((u128::from(value.abs_diff(level)) * u128::from(weight)) >> 11) as u64;
        *value = if *value < level {
            level - delta
        } else {
            level + delta
        };
    }
}

#[derive(Default, Clone, Copy)]
pub struct Load {
    periods: u64,
    values: [u64; 3],
}

impl Load {
    pub fn sample(&mut self, seconds: u64, active: usize) -> [u64; 3] {
        let periods = seconds / 5;
        if periods > self.periods {
            let level = (active as u64).min(u64::MAX / UNIT) * ONE;
            advance(&mut self.values, LOAD, level, periods - self.periods);
            self.periods = periods;
        }
        self.values()
    }
    pub fn values(&self) -> [u64; 3] {
        self.values.map(|n| n << SHIFT)
    }
}

pub fn loadavg(load: [u64; 3], running: usize, tasks: usize, latest: u32) -> String {
    // /proc/loadavg adds FIXED_1/200 before extracting decimal digits.
    let [a, b, c] = load.map(|n| ((n >> SHIFT) + ONE / 200) * 100 / ONE);
    format!(
        "{}.{:02} {}.{:02} {}.{:02} {running}/{tasks} {latest}\n",
        a / 100,
        a % 100,
        b / 100,
        b % 100,
        c / 100,
        c % 100
    )
}

pub fn uptime(now: Duration, idle: Duration) -> String {
    format!(
        "{}.{:02} {}.{:02}\n",
        now.as_secs(),
        now.subsec_millis() / 10,
        idle.as_secs(),
        idle.subsec_millis() / 10
    )
}

// Per-CPU normalized stall time. The common case (all or none) needs no
// division. Keep exact counts for fractional CPU shares in monitor windows.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Activity {
    pub stalled: [usize; 2],
    pub busy: usize,
}
impl Activity {
    pub fn weighted(self, nanos: u64, kind: usize) -> u64 {
        match self.stalled[kind] {
            0 => 0,
            n if n == self.busy => nanos,
            n => ((u128::from(nanos) * n as u128) / self.busy as u128) as u64,
        }
    }
}

/// Fold constant-rate intervals into two-second PSI buckets without waking
/// idle CPUs. Sub-period changes only update the in-progress sample.
#[derive(Clone, Default)]
pub struct Pressure {
    elapsed: u64,
    partial: [u64; 2],
    values: [[u64; 3]; 2],
}
const PERIOD: u64 = 2_000_000_000;
impl Pressure {
    pub fn account(&mut self, mut nanos: u64, rate: Activity) {
        if self.elapsed != 0 {
            let part = nanos.min(PERIOD - self.elapsed);
            for (kind, total) in self.partial.iter_mut().enumerate() {
                *total += rate.weighted(part, kind);
            }
            self.elapsed += part;
            if self.elapsed < PERIOD {
                return;
            }
            for kind in 0..2 {
                let percent = self.partial[kind] * 100 / PERIOD;
                advance(&mut self.values[kind], PRESSURE, percent * ONE, 1);
            }
            nanos -= part;
        }
        let periods = nanos / PERIOD;
        self.elapsed = nanos % PERIOD;
        for kind in 0..2 {
            if periods != 0 {
                let percent = rate.weighted(100, kind);
                advance(&mut self.values[kind], PRESSURE, percent * ONE, periods);
            }
            self.partial[kind] = rate.weighted(self.elapsed, kind);
        }
    }
    pub fn hundredths(&self, kind: usize) -> [u64; 3] {
        self.values[kind].map(|n| n * 100 / ONE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_text_keeps_kernel_rounding_and_centisecond_truncation() {
        assert_eq!(
            loadavg([0, 1 << SHIFT, 2 * UNIT - (1 << SHIFT)], 2, 123456, 32),
            "0.00 0.00 2.00 2/123456 32\n"
        );
        assert_eq!(
            uptime(Duration::from_millis(1999), Duration::from_millis(12345)),
            "1.99 12.34\n"
        );
        let mut load = Load::default();
        assert_eq!(
            loadavg(load.sample(5, 4), 4, 5, 7),
            "0.32 0.07 0.02 4/5 7\n"
        );
        let saved = load.values();
        assert_eq!(load.sample(9, usize::MAX), saved);
        assert_eq!(
            load.sample(u64::MAX, usize::MAX),
            [u64::MAX / UNIT * UNIT; 3]
        );
    }

    #[test]
    fn rising_and_falling_load_match_the_linux_weighted_sum() {
        let mut sample = Load::default();
        let mut reference = [0u64; 3];
        for (index, running) in [4, 0, 37, 1, 1, 65537, 0, 9].into_iter().enumerate() {
            let level = running as u64 * ONE;
            for (old, factor) in reference.iter_mut().zip(LOAD) {
                let sum = *old * factor + level * (ONE - factor);
                *old = if level >= *old {
                    sum.div_ceil(ONE)
                } else {
                    sum / ONE
                };
            }
            assert_eq!(
                sample.sample((index as u64 + 1) * 5, running),
                reference.map(|n| n << SHIFT)
            );
        }
    }

    #[test]
    fn pressure_folds_partial_intervals_on_the_sample_boundary() {
        let mut avg = Pressure::default();
        let running = Activity {
            stalled: [2, 1],
            busy: 2,
        };
        avg.account(PERIOD / 2, running);
        avg.account(PERIOD / 2 - 1, Activity::default());
        assert_eq!(avg.hundredths(0), [0; 3]);
        avg.account(1, Activity::default());
        assert_eq!(avg.hundredths(0), [905, 163, 34]);
        assert_eq!(avg.hundredths(1), [452, 81, 17]);
        avg.account(u64::MAX, Activity::default());
        assert_eq!(avg.hundredths(0), [0; 3]);
        assert_eq!(avg.hundredths(1), [0; 3]);
        avg.account(u64::MAX, running);
        assert_eq!(avg.hundredths(0), [10000; 3]);
        assert_eq!(avg.hundredths(1), [5000; 3]);
    }

    #[test]
    fn fractional_cpu_shares_survive_wide_intervals() {
        let rate = Activity {
            stalled: [2, 1],
            busy: 3,
        };
        assert_eq!(rate.weighted(u64::MAX, 0), u64::MAX / 3 * 2);
        assert_eq!(rate.weighted(u64::MAX, 1), u64::MAX / 3);
        let mut avg = Pressure::default();
        avg.account(PERIOD, rate);
        assert_eq!(avg.hundredths(0), [1195, 215, 45]);
        assert_eq!(avg.hundredths(1), [597, 107, 22]);
    }
}
