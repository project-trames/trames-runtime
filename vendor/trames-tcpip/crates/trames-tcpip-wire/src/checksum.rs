//! Internet checksum over arbitrary scatter/gather boundaries.
use crate::{Error, Result};
use core::net::IpAddr;
#[derive(Default)]
pub struct Sum {
    acc: u64,
    odd: bool,
}
impl Sum {
    #[inline]
    pub fn add(&mut self, mut data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if self.odd {
            self.acc += u64::from(u16::from_ne_bytes([0, data[0]]));
            data = &data[1..]
        }
        // Keep the accumulator in native byte order, including partial
        // words. Swapping both bytes of every word commutes with one's
        // complement addition, so only the final result needs conversion.
        // Four bytes at a time. Folding the high bits of the sum at
        // 32 and 16 bits is equivalent to summing the original words.
        // Even with overflow checks enabled the bounded inner reduction
        // can be vectorized. A group contributes strictly less than 2^48.
        let (words, tail) = data.as_chunks::<4>();
        for group in words.chunks(1 << 16) {
            let mut total = 0u64;
            for &w in group {
                total = total.wrapping_add(u64::from(u32::from_ne_bytes(w)));
            }
            self.acc += total;
            self.acc = (self.acc & 0xffff_ffff) + (self.acc >> 32);
        }
        if tail.len() >= 2 {
            self.acc += u64::from(u16::from_ne_bytes([tail[0], tail[1]]));
        }
        self.odd = tail.len() % 2 == 1;
        if self.odd {
            self.acc += u64::from(u16::from_ne_bytes([tail[tail.len() - 1], 0]));
        }
        self.acc = (self.acc & 0xffff_ffff) + (self.acc >> 32);
    }
    pub fn finish(self) -> u16 {
        u16::from_be(fold(self.acc))
    }
}
fn fold(mut acc: u64) -> u16 {
    while acc > 65535 {
        acc = (acc & 65535) + (acc >> 16);
    }
    !(acc as u16)
}
pub fn internet(b: &[u8]) -> u16 {
    let mut s = Sum::default();
    s.add(b);
    s.finish()
}
/// RFC 1624 equation 3. All words are represented in host order.
pub fn replace(check: u16, old: u16, new: u16) -> u16 {
    fold((!check as u64) + (!old as u64) + (new as u64))
}
pub fn transport(src: IpAddr, dst: IpAddr, proto: u8, b: &[u8]) -> Result<u16> {
    let mut s = Sum::default();
    match (src, dst) {
        (IpAddr::V4(a), IpAddr::V4(z)) => {
            let len = u16::try_from(b.len()).map_err(|_| Error::TooLarge)?;
            s.add(&a.octets());
            s.add(&z.octets());
            s.add(&[0, proto]);
            s.add(&len.to_be_bytes());
        }
        (IpAddr::V6(a), IpAddr::V6(z)) => {
            let len = u32::try_from(b.len()).map_err(|_| Error::TooLarge)?;
            s.add(&a.octets());
            s.add(&z.octets());
            s.add(&len.to_be_bytes());
            s.add(&[0, 0, 0, proto]);
        }
        _ => return Err(Error::Invalid),
    }
    s.add(b);
    Ok(s.finish())
}
