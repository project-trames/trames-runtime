//! NSEC type windows. Keep dense bitmaps compact on input.
use super::*;

#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd)]
pub struct Nsec {
    pub next: Name,
    pub(super) bitmap: Vec<u8>,
}
impl Nsec {
    /// Build the sorted type windows for an owner. In mDNS the next
    /// domain is the owner itself and synthesized NSEC omits its own type.
    pub fn new(next: Name, types: &[u16]) -> Result<Self> {
        if types.is_empty() {
            return Err(Error::Invalid);
        }
        let mut types = types.to_vec();
        types.sort_unstable();
        let mut bitmap = Vec::new();
        for block in types.chunk_by(|a, b| a >> 8 == b >> 8) {
            let n = usize::from(block.last().unwrap().to_be_bytes()[1]) / 8 + 1;
            bitmap.extend_from_slice(&[(block[0] >> 8) as u8, n as u8]);
            let start = bitmap.len();
            bitmap.resize(start + n, 0);
            for &kind in block {
                let bit = usize::from(kind & 255);
                bitmap[start + bit / 8] |= 0x80 >> (bit % 8);
            }
        }
        Ok(Self { next, bitmap })
    }
    pub fn contains(&self, kind: u16) -> bool {
        let [block, lo] = kind.to_be_bytes();
        let mut rest = &self.bitmap[..];
        while !rest.is_empty() {
            let len = usize::from(rest[1]);
            if rest[0] >= block {
                return rest[0] == block
                    && rest[2..2 + len]
                        .get(usize::from(lo / 8))
                        .is_some_and(|v| v & (0x80 >> (lo % 8)) != 0);
            }
            rest = &rest[2 + len..];
        }
        false
    }
    pub(super) fn read(packet: &[u8], mut i: usize) -> Result<Self> {
        let next = Name::read(packet, &mut i)?;
        let start = i;
        let mut previous = None;
        if i == packet.len() {
            return Err(Error::Invalid);
        }
        while i < packet.len() {
            let fields = take(packet, &mut i, 2)?;
            let len = usize::from(fields[1]);
            if !(1..=32).contains(&len)
                || previous.is_some_and(|b| b >= fields[0])
                || take(packet, &mut i, len)?[len - 1] == 0
            {
                return Err(Error::Invalid);
            }
            previous = Some(fields[0]);
        }
        Ok(Self {
            next,
            bitmap: packet[start..].to_vec(),
        })
    }
}
