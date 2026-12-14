// SPDX-License-Identifier: GPL-3.0-or-later
//! Frame ownership for independently granted physical ranges. The backing
//! owner serializes publication and withdrawal. Any CPU can take and
//! release frames without borrowing the owner's transport or page tables.
use core::sync::atomic::{
    AtomicU64,
    Ordering::{AcqRel, Acquire, Relaxed, Release},
};

pub const FRAMES: usize = u64::BITS as usize;

pub struct Extents<const N: usize> {
    live: AtomicU64,
    free: [AtomicU64; N],
}

impl<const N: usize> Default for Extents<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> Extents<N> {
    pub const fn new() -> Self {
        assert!(N > 0 && N <= 64);
        Self {
            live: AtomicU64::new(0),
            free: [const { AtomicU64::new(0) }; N],
        }
    }

    /// Owner's mask, separate from free bits because a full extent is live.
    pub fn live(&self) -> u64 {
        self.live.load(Relaxed)
    }

    /// Owner only, after verifying the grant and installing direct aliases.
    pub fn publish(&self, slot: usize) {
        assert!(slot < N);
        let old = self.live();
        assert_eq!(old & (1 << slot), 0);
        self.live.store(old | (1 << slot), Relaxed);
        self.free[slot].store(u64::MAX, Release);
    }

    pub fn available(&self) -> bool {
        self.free.iter().any(|word| word.load(Relaxed) != 0)
    }

    /// Lowest available frame first so partially used ranges tend to fill.
    pub fn take(&self) -> Option<usize> {
        for (slot, word) in self.free.iter().enumerate() {
            let mut bits = word.load(Relaxed);
            while bits != 0 {
                // A fresh publication can have the same bitmap. Acquire
                // the current grant on success, before touching its bytes.
                match word.compare_exchange(bits, bits & (bits - 1), Acquire, Relaxed) {
                    Ok(_) => return Some(slot * FRAMES + bits.trailing_zeros() as usize),
                    Err(current) => bits = current,
                }
            }
        }
        None
    }

    /// Return an unpublished candidate or a frame after the last user and
    /// any required translation invalidations have completed.
    pub fn release(&self, frame: usize) {
        let bit = 1 << (frame % FRAMES);
        assert_eq!(self.free[frame / FRAMES].fetch_or(bit, Release) & bit, 0);
    }

    /// Owner only. A successful transition closes allocation before alias
    /// invalidation. A concurrent claim or in-flight fill prevents withdrawal.
    pub fn withdraw(&self, slot: usize) -> bool {
        let word = &self.free[slot];
        if word.load(Relaxed) != u64::MAX
            || word.compare_exchange(u64::MAX, 0, AcqRel, Relaxed).is_err()
        {
            return false;
        }
        self.live.store(self.live() & !(1 << slot), Relaxed);
        true
    }

    /// Diagnostic sample. Never authorize withdrawal using this count.
    pub fn occupied(&self) -> u32 {
        self.occupied_in(u64::MAX)
    }

    /// Number of frames in use in the selected live ranges. Exclude
    /// permanent ranges when reporting obstacles to a provider recall.
    pub fn occupied_in(&self, ranges: u64) -> u32 {
        let live = self.live() & ranges;
        self.free
            .iter()
            .enumerate()
            .filter(|(i, _)| live & (1 << i) != 0)
            .map(|(_, word)| word.load(Relaxed).count_zeros())
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;

    #[test]
    fn full_range_remains_live_and_can_outlast_its_neighbours() {
        let pool = Extents::<4>::new();
        for slot in [2, 0, 3] {
            pool.publish(slot);
        }
        for i in 0..FRAMES {
            assert_eq!(pool.take(), Some(i));
        }
        assert_eq!(pool.take(), Some(2 * FRAMES));
        assert_eq!(pool.live(), 13);
        assert_eq!(pool.occupied(), 65);
        assert_eq!(pool.occupied_in(!1), 1);
        assert_eq!(pool.occupied_in(1), 64);
        assert!(!pool.withdraw(0) && !pool.withdraw(1) && !pool.withdraw(2));
        assert!(pool.withdraw(3));
        pool.release(2 * FRAMES);
        assert!(pool.withdraw(2));
        assert!(!pool.available());
        assert_eq!(pool.take(), None);
        assert_eq!(pool.live(), 1);
        pool.publish(2);
        assert_eq!(pool.take(), Some(2 * FRAMES));
    }

    #[test]
    fn claim_and_withdraw_are_mutually_exclusive() {
        let pool = Extents::<1>::new();
        let sync = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for _ in 0..1024 {
                    sync.wait();
                    let frame = pool.take();
                    sync.wait();
                    if let Some(f) = frame {
                        assert_eq!(pool.live(), 1);
                        pool.release(f);
                    } else {
                        assert_eq!(pool.live(), 0);
                    }
                    sync.wait();
                }
            });
            for _ in 0..1024 {
                pool.publish(0);
                sync.wait();
                let closed = pool.withdraw(0);
                sync.wait();
                sync.wait();
                assert_eq!(pool.occupied(), 0);
                assert_ne!(closed, pool.withdraw(0));
            }
        });
    }
}
