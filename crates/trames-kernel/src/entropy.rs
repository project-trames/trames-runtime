// SPDX-License-Identifier: GPL-3.0-or-later
//! Supplemental input for a VM with an already seeded random provider.
//! Caller input never substitutes for provider bytes or earns entropy credit.
use sha2::{Digest, Sha256};

pub const BITS: u32 = 256;
pub const BLOCK: usize = 32;

#[derive(Clone, Copy, Default)]
pub struct Supplement(Option<[u8; BLOCK]>);

impl Supplement {
    pub const EMPTY: Self = Self(None);
    pub fn absorb(&mut self, bytes: &[u8]) {
        if !bytes.is_empty() {
            self.0 = Some(
                Sha256::new()
                    .chain_update(self.0.unwrap_or_default())
                    .chain_update(bytes)
                    .finalize()
                    .into(),
            );
        }
    }
    pub fn active(self) -> bool {
        self.0.is_some()
    }
    /// Each block consumes a full, previously unused provider block.
    pub fn combine(self, fresh: &[u8; BLOCK]) -> [u8; BLOCK] {
        match self.0 {
            None => *fresh,
            Some(seed) => Sha256::new()
                .chain_update(fresh)
                .chain_update(seed)
                .finalize()
                .into(),
        }
    }
}

pub fn uuid(mut bytes: [u8; 16]) -> [u8; 37] {
    const HEX: &[u8] = b"0123456789abcdef";
    bytes[6] = (bytes[6] & 15) | 0x40;
    bytes[8] = (bytes[8] & 63) | 0x80;
    let mut line = [b'-'; 37];
    let mut pos = 0;
    for (i, byte) in bytes.into_iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            pos += 1;
        }
        line[pos] = HEX[usize::from(byte >> 4)];
        line[pos + 1] = HEX[usize::from(byte & 15)];
        pos += 2;
    }
    line[36] = b'\n';
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn version_and_variant_preserve_remaining_bits() {
        assert_eq!(&uuid([0xff; 16]), b"ffffffff-ffff-4fff-bfff-ffffffffffff\n");
        assert_eq!(&uuid([0; 16]), b"00000000-0000-4000-8000-000000000000\n");
    }

    #[test]
    fn user_seed_is_supplemental_and_cumulative() {
        let mut mix = Supplement::EMPTY;
        mix.absorb(&[]);
        assert!(!mix.active());
        assert_eq!(mix.combine(&[3; 32]), [3; 32]);
        mix.absorb(b"first");
        assert!(mix.active());
        let first = mix.combine(&[3; 32]);
        assert_ne!(first, mix.combine(&[4; 32]));
        mix.absorb(b"second");
        assert_ne!(first, mix.combine(&[3; 32]));
        let mut second = Supplement::EMPTY;
        second.absorb(b"second");
        assert_ne!(second.combine(&[3; 32]), mix.combine(&[3; 32]));
    }
}
