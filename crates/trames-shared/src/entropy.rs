// SPDX-License-Identifier: GPL-3.0-or-later
//! Deployment entropy. An unavailable source never falls back to a clock,
//! an identifier or a deterministic seed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unavailable;

#[inline]
pub fn fill(bytes: &mut [u8]) -> Result<(), Unavailable> {
    #[cfg(feature = "hosted")]
    {
        getrandom::fill(bytes).map_err(|_| Unavailable)
    }
    #[cfg(not(feature = "hosted"))]
    {
        // Private image ABI. The caller owns the entire destination for the
        // duration of this synchronous call. No provider borrow can escape.
        unsafe extern "Rust" {
            safe fn trames_guest_entropy(bytes: &mut [u8]) -> Result<(), Unavailable>;
        }
        trames_guest_entropy(bytes)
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
}
