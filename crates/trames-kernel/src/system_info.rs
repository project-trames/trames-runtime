// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux 64-bit sysinfo. Load values are unsigned SI_LOAD_SHIFT units,
//! so a freestanding caller does not need FP state or a math library.
use core::time::Duration;

pub const SIZE: usize = 112;
pub use trames_shared::load::{loadavg, uptime, Load, UNIT};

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
        assert_eq!(first, [656, 136, 44].map(|n| n << 5));
        assert_eq!(second, [510, 129, 43].map(|n| n << 5));
        let many = 1usize << 22;
        assert_eq!(load.sample(u64::MAX - 5, many), [many as u64 * UNIT; 3]);
        assert_eq!(load.sample(u64::MAX, many), [many as u64 * UNIT; 3]);
    }
}
