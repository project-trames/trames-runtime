// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux 64-bit sysinfo. Load values are unsigned SI_LOAD_SHIFT units,
//! so a freestanding caller does not need FP state or a math library.
use core::time::Duration;

pub const SIZE: usize = 112;
pub const UNIT: u64 = 1 << 16;

#[derive(Clone, Copy, Default)]
pub struct Snapshot {
    pub uptime: Duration,
    pub load: [u64; 3],
    pub total: u64,
    pub free: u64,
    pub shared: u64,
    pub buffers: u64,
    pub tasks: usize,
}
impl Snapshot {
    pub fn encode(&self) -> [u8; SIZE] {
        let mut out = [0; SIZE];
        let seconds = self
            .uptime
            .as_secs()
            .saturating_add(u64::from(self.uptime.subsec_nanos() != 0));
        for (dest, value) in out.chunks_exact_mut(8).zip([
            seconds,
            self.load[0],
            self.load[1],
            self.load[2],
            self.total,
            self.free,
            self.shared,
            self.buffers,
        ]) {
            dest.copy_from_slice(&value.to_le_bytes());
        }
        out[80..82].copy_from_slice(&(self.tasks as u16).to_le_bytes());
        out[104..108].copy_from_slice(&1u32.to_le_bytes());
        out
    }
}

// Q30 one-second decay factors, round(exp(-1 / seconds) * 2^30).
// Advance by squaring rather than replaying ticks after a long idle.
const DECAY: [u64; 3] = [1055994433, 1070168643, 1072549440];
const ONE: u64 = 1 << 30;
fn mul(a: u64, b: u64) -> u64 {
    (a * b + ONE / 2) >> 30
}
fn power(mut factor: u64, mut seconds: u64) -> u64 {
    let mut result = ONE;
    while seconds != 0 {
        if seconds & 1 != 0 {
            result = mul(result, factor);
        }
        seconds >>= 1;
        factor = mul(factor, factor);
    }
    result
}

/// Match Hosted's observation-driven five-second sampling gate. The
/// integer variant measures elapsed whole seconds from the boot epoch.
#[derive(Default, Clone, Copy)]
pub struct Load {
    at: u64,
    values: [u64; 3],
}
impl Load {
    pub fn sample(&mut self, seconds: u64, active: u16) -> [u64; 3] {
        let delta = seconds.saturating_sub(self.at);
        if delta >= 5 {
            let level = u64::from(active) * UNIT;
            for (value, decay) in self.values.iter_mut().zip(DECAY) {
                let weight = power(decay, delta);
                *value = (*value * weight + level * (ONE - weight) + ONE / 2) >> 30;
            }
            self.at = seconds;
        }
        self.values
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn abi_has_independent_shared_and_buffer_bytes_and_zero_swap() {
        let s = Snapshot {
            uptime: Duration::new(7, 1),
            load: [1, 2, 3],
            total: 0x1_0000_0000,
            free: 22,
            shared: 33,
            buffers: 44,
            tasks: 0x10003,
        };
        let b = s.encode();
        for (i, v) in [8u64, 1, 2, 3, 0x1_0000_0000, 22, 33, 44, 0, 0]
            .iter()
            .enumerate()
        {
            assert_eq!(&b[i * 8..i * 8 + 8], &v.to_le_bytes());
        }
        assert_eq!(&b[80..82], &3u16.to_le_bytes());
        assert_eq!(&b[82..104], &[0; 22]);
        assert_eq!(&b[104..], &1u64.to_le_bytes());
    }
    #[test]
    fn integer_load_tracks_elapsed_time_and_survives_long_gaps() {
        let mut load = Load::default();
        assert_eq!(load.sample(4, 16), [0; 3]);
        let first = load.sample(5, 4);
        assert_eq!(load.sample(3, 0), first);
        assert_eq!(load.sample(9, 0), first);
        let second = load.sample(20, 0);
        for (i, period) in [60.0f64, 300.0, 900.0].iter().enumerate() {
            let expected = 4.0 * (1.0 - (-5.0 / period).exp()) * UNIT as f64;
            assert!((first[i] as f64 - expected).abs() < 1.0);
            assert!((second[i] as f64 - expected * (-15.0 / period).exp()).abs() < 1.5);
        }
        assert_eq!(
            load.sample(u64::MAX - 5, u16::MAX),
            [u16::MAX as u64 * UNIT; 3]
        );
        assert_eq!(load.sample(u64::MAX, u16::MAX), [u16::MAX as u64 * UNIT; 3]);
    }
}
