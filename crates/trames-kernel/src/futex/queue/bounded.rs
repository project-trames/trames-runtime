// SPDX-License-Identifier: GPL-3.0-or-later
//! Allocation-free FIFO for a scheduler with N slots and one outstanding
//! single-word wait per slot. The caller serializes a shard. Removal is the
//! sole claim to completion, including a racing timeout.
use super::{super::WaitRequest, Key};

#[derive(Clone, Copy)]
struct Entry<T> {
    key: Key,
    bits: u32,
    owner: T,
}

pub struct Bucket<T, const N: usize> {
    entries: [Option<Entry<T>>; N],
    len: usize,
}

impl<T: Copy + Eq, const N: usize> Bucket<T, N> {
    pub const EMPTY: Self = Self {
        entries: [None; N],
        len: 0,
    };

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Preflight before locking. Only a resident word may be read here.
    pub fn register(
        &mut self,
        key: Key,
        request: &WaitRequest,
        owner: T,
        read: impl FnOnce() -> Result<u32, u32>,
    ) -> Result<(), u32> {
        request.compare(read()?.to_le_bytes())?;
        assert!(self.len < N);
        self.entries[self.len] = Some(Entry {
            key,
            bits: request.bits,
            owner,
        });
        self.len += 1;
        Ok(())
    }

    pub fn wake(&mut self, key: Key, limit: u32, bits: u32, out: &mut [T; N]) -> usize {
        let mut selected = 0;
        let mut kept = 0;
        for i in 0..self.len {
            let entry = self.entries[i].unwrap();
            if selected < limit as usize && entry.key == key && entry.bits & bits != 0 {
                out[selected] = entry.owner;
                selected += 1;
            } else {
                if kept != i {
                    self.entries[kept] = Some(entry);
                }
                kept += 1;
            }
        }
        self.len = kept;
        selected
    }

    pub fn cancel(&mut self, owner: T) -> bool {
        let live = &mut self.entries[..self.len];
        let Some(i) = live.iter().position(|e| e.unwrap().owner == owner) else {
            return false;
        };
        live.copy_within(i + 1.., i);
        self.len -= 1;
        true
    }
}

/// Keep the static SMP FIFO allocation-free. In a single-CPU guest a
/// shard can acquire additional resident storage *before* pinning the
/// futex word. Overflow always follows the inline prefix, including
/// when cancellation creates a hole in the prefix.
pub struct Resident<T, const N: usize> {
    prefix: Bucket<T, N>,
    tail: alloc::vec::Vec<Entry<T>>,
}
impl<T: Copy + Eq, const N: usize> Resident<T, N> {
    pub const EMPTY: Self = Self {
        prefix: Bucket::EMPTY,
        tail: alloc::vec::Vec::new(),
    };
    pub fn needs_room(&self) -> bool {
        (self.prefix.len == N || !self.tail.is_empty()) && self.tail.len() == self.tail.capacity()
    }
    pub fn prepare(&mut self) -> Result<(), u32> {
        if self.needs_room() {
            self.tail.try_reserve(1).map_err(|_| 12u32)?;
        }
        Ok(())
    }
    pub fn register(
        &mut self,
        key: Key,
        request: &WaitRequest,
        owner: T,
        read: impl FnOnce() -> Result<u32, u32>,
    ) -> Result<(), u32> {
        if self.tail.is_empty() && self.prefix.len < N {
            return self.prefix.register(key, request, owner, read);
        }
        request.compare(read()?.to_le_bytes())?;
        assert!(self.tail.len() < self.tail.capacity());
        self.tail.push(Entry {
            key,
            bits: request.bits,
            owner,
        });
        Ok(())
    }
    pub fn cancel(&mut self, owner: T) -> bool {
        if self.prefix.cancel(owner) {
            return true;
        }
        let Some(i) = self.tail.iter().position(|e| e.owner == owner) else {
            return false;
        };
        self.tail.remove(i);
        true
    }
    /// Return at most one stack-sized batch. A dynamic single-CPU caller
    /// may repeat without allowing a handoff in between.
    pub fn wake(&mut self, key: Key, limit: u32, bits: u32, out: &mut [T; N]) -> usize {
        let max = (limit as usize).min(N);
        let mut n = self.prefix.wake(key, max as u32, bits, out);
        if n < max {
            self.tail.retain(|e| {
                if n < max && e.key == key && e.bits & bits != 0 {
                    out[n] = e.owner;
                    n += 1;
                    false
                } else {
                    true
                }
            });
        }
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::futex::entry::legacy::wake_parameters;

    #[test]
    fn spill_preserves_fifo_masks_and_cancellation() {
        let mut b = Resident::<usize, 4>::EMPTY;
        let key = (1, 2, 3);
        let mut out = [0; 4];
        for i in 0..13 {
            b.prepare().unwrap();
            let req = WaitRequest::parse([0, 9, 3, 0, 0, 1 + (i % 2) as u64], |_| unreachable!())
                .unwrap();
            b.register(key, &req, i, || Ok(3)).unwrap();
            if i == 7 {
                assert!(b.cancel(0));
                assert!(b.cancel(6));
            }
        }
        assert_eq!(b.wake(key, 9, 1, &mut out), 4);
        assert_eq!(out, [2, 4, 8, 10]);
        assert_eq!(b.wake(key, 9, 1, &mut out), 1);
        assert_eq!(out[0], 12);
        assert_eq!(b.wake(key, 2, 3, &mut out), 2);
        assert_eq!(&out[..2], &[1, 3]);
        assert_eq!(b.wake(key, 9, 3, &mut out), 4);
        assert_eq!(out, [5, 7, 9, 11]);
        assert_eq!(b.wake(key, 9, 3, &mut out), 0);
    }
    #[test]
    fn collision_mask_fifo_and_recycled_slot() {
        let mut bucket = Bucket::<(u32, u32), 4>::EMPTY;
        let a = (0, 1, 0);
        let b = (0, 1, 256);
        assert_eq!(super::super::shard(a), super::super::shard(b));
        let wait = |bits| WaitRequest::parse([0, 9, 3, 0, 0, bits], |_| unreachable!()).unwrap();
        assert_eq!(bucket.register(a, &wait(1), (1, 1), || Ok(4)), Err(11));
        assert_eq!(bucket.register(a, &wait(1), (1, 1), || Err(14)), Err(14));
        for (slot, key, mask) in [(1, a, 2), (2, b, 1), (3, a, 3), (4, a, 1)] {
            bucket
                .register(key, &wait(mask), (slot, 1), || Ok(3))
                .unwrap();
        }
        let mut out = [(0, 0); 4];
        let (limit, bits) = wake_parameters([0, 138, 0, 0, 0, 1]).unwrap();
        assert_eq!(bucket.wake(a, limit, bits, &mut out), 1);
        assert_eq!(out[0], (3, 1));
        bucket.register(a, &wait(1), (3, 2), || Ok(3)).unwrap();
        assert!(!bucket.cancel((3, 1)));
        assert!(bucket.cancel((2, 1)));
        assert_eq!(bucket.wake(b, 4, 1, &mut out), 0);
        assert_eq!(bucket.wake(a, 4, 3, &mut out), 3);
        assert_eq!(out[..3], [(1, 1), (4, 1), (3, 2)]);
        assert!(bucket.is_empty());
        assert_eq!(wake_parameters([0, 10, 1, 0, 0, 0]), Err(22));
    }
}
