// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux LP64 statfs for the common filesystem implementations. Capacity
//! is measured in bytes by the backing store, in whole blocks by Linux.
pub const TRAMES: u64 = 0x5452414d4553;
pub const PIPE: u64 = 0x50495045;
pub const SOCKET: u64 = 0x534f434b;
pub const ANON_INODE: u64 = 0x09041934;
pub const SIZE: usize = 120;
const BLOCK: u64 = 4096;

#[derive(Clone, Copy, Default)]
pub struct Capacity {
    pub bytes: u64,
    pub available: u64,
    pub nodes: u64,
    pub free_nodes: u64,
}
impl Capacity {
    pub fn encode(self, magic: u64, device: u64, flags: u64) -> [u8; SIZE] {
        let free = self.available / BLOCK;
        let mut out = [0; SIZE];
        for (dest, value) in out.chunks_exact_mut(8).zip([
            magic,
            BLOCK,
            self.bytes / BLOCK,
            free,
            free,
            self.nodes,
            self.free_nodes,
            device,
            255,
            BLOCK,
            flags,
        ]) {
            dest.copy_from_slice(&value.to_le_bytes());
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn capacity_keeps_lp64_offsets_and_clears_reserved_words() {
        let data = Capacity {
            bytes: 8193,
            available: 8191,
            nodes: 90,
            free_nodes: 51,
        }
        .encode(TRAMES, 19, 35);
        let words: [u64; 15] =
            core::array::from_fn(|i| u64::from_le_bytes(data[8 * i..][..8].try_into().unwrap()));
        assert_eq!(
            words,
            [TRAMES, 4096, 2, 1, 1, 90, 51, 19, 255, 4096, 35, 0, 0, 0, 0]
        );
    }
}
