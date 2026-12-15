// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux 64-bit iovecs. Metadata can cross a page boundary. Keep each
//! completed fragment across storage waits, but never retain a user borrow.
use crate::Errno;
use alloc::vec::Vec;
pub const MAX_IOV: u64 = 1024;
pub const MAX_RW_COUNT: usize = 0x7ffff000;

pub type Input16 = Input<16>;
pub struct Input<const N: usize> {
    bytes: [u8; N],
    done: usize,
}
impl<const N: usize> Default for Input<N> {
    fn default() -> Self {
        Self {
            bytes: [0; N],
            done: 0,
        }
    }
}
impl<const N: usize> Input<N> {
    pub fn read<E: From<Errno>>(
        &mut self,
        base: u64,
        mut copy: impl FnMut(u64, &mut [u8]) -> Result<(), E>,
    ) -> Result<[u8; N], E> {
        while self.done < N {
            let at = base.checked_add(self.done as u64).ok_or(Errno(14))?;
            let end = (self.done + 4096 - (at as usize & 4095)).min(N);
            copy(at, &mut self.bytes[self.done..end])?;
            self.done = end;
        }
        Ok(self.bytes)
    }
}

#[derive(Default)]
pub struct Vector {
    pub parts: Vec<(u64, usize)>,
    pub total: usize,
    pub requested: u64,
}
#[derive(Default)]
pub struct Import {
    vector: Vector,
    index: u64,
    entry: Input16,
}
impl Import {
    /// The embedding validates the address and can restrict a transfer to
    /// its accessible prefix. Even after truncation, import all descriptors.
    pub fn read<E: From<Errno>>(
        &mut self,
        base: u64,
        count: u64,
        limit: usize,
        mut copy: impl FnMut(u64, &mut [u8]) -> Result<(), E>,
        mut admit: impl FnMut(u64, u64, usize) -> Result<usize, E>,
    ) -> Result<Vector, E> {
        if count > MAX_IOV {
            return Err(Errno(22).into());
        }
        let v = &mut self.vector;
        v.parts
            .try_reserve_exact((count - self.index) as usize)
            .map_err(|_| Errno(12))?;
        while self.index < count {
            let at = base.checked_add(self.index * 16).ok_or(Errno(14))?;
            let bytes = self.entry.read(at, &mut copy)?;
            let address = u64::from_le_bytes(bytes[..8].try_into().unwrap());
            let len = u64::from_le_bytes(bytes[8..].try_into().unwrap());
            let requested = v
                .requested
                .checked_add(len)
                .filter(|&n| n <= i64::MAX as u64)
                .ok_or(Errno(22))?;
            let take = (len as usize).min(limit - v.total);
            let n = admit(address, len, take)?.min(take);
            if n != 0 {
                v.parts.push((address, n));
                v.total += n;
            }
            v.requested = requested;
            self.index += 1;
            self.entry = Input16::default();
        }
        Ok(core::mem::take(self).vector)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn split_descriptor_keeps_first_fragment_and_validates_after_limit() {
        let mut input = Import::default();
        let mut table = [7u64, 12, 9, 10, 10, 1].map(u64::to_le_bytes).concat();
        let mut next = 0;
        let mut visited = 0;
        for retry in [false, true] {
            let result = input.read(
                4072,
                3,
                16,
                |at, bytes| {
                    assert_eq!(at, 4072 + next as u64);
                    if !retry && at == 4096 {
                        return Err(Errno(11));
                    }
                    bytes.copy_from_slice(&table[next..next + bytes.len()]);
                    next += bytes.len();
                    Ok(())
                },
                |_, _, take| {
                    visited += 1;
                    Ok(take)
                },
            );
            if !retry {
                assert!(matches!(result, Err(Errno(11))));
                table[..24].fill(0);
            } else {
                let v = result.unwrap();
                assert_eq!(v.parts, [(7, 12), (9, 4)]);
                assert_eq!((v.total, v.requested, visited), (16, 23, 3));
            }
        }
    }
    #[test]
    fn invalid_count_and_overflow_never_wrap() {
        for (base, count, code) in [(0, 1025, 22), (u64::MAX, 1, 14), (0, 2, 22)] {
            let result = Import::default().read(
                base,
                count,
                MAX_RW_COUNT,
                |_, b| {
                    if b.len() == 16 {
                        b[8..].copy_from_slice(&i64::MAX.to_le_bytes());
                    }
                    Ok::<_, Errno>(())
                },
                |_, _, n| Ok(n),
            );
            assert!(matches!(result,Err(Errno(e)) if e==code));
        }
    }
}
