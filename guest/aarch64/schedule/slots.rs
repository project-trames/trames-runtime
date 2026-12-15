// SPDX-License-Identifier: GPL-3.0-or-later
//! Resident scheduler columns. The boot profile uses no allocator. Dynamic
//! growth happens with IRQs masked on the sole CPU, before publishing a TID.
//! Large entries grow in separate blocks so live frames never move.
#[cfg(test)]
extern crate alloc;
use alloc::vec::Vec;
use core::ops::{Index, IndexMut};

pub(crate) const BOOT: usize = 16;
pub(crate) struct Slots<T, const N: usize = BOOT> {
    boot: [T; N],
    blocks: Vec<Vec<T>>,
}
impl<T, const N: usize> From<[T; N]> for Slots<T, N> {
    fn from(initial: [T; N]) -> Self {
        Self::new(initial)
    }
}
impl<T, const N: usize> Slots<T, N> {
    pub(crate) const fn new(boot: [T; N]) -> Self {
        Self {
            boot,
            blocks: Vec::new(),
        }
    }
    pub(crate) fn len(&self) -> usize {
        N + self.blocks.len() * BOOT
    }
    pub(crate) fn iter(&self) -> impl Iterator<Item = &T> {
        self.boot.iter().chain(self.blocks.iter().flatten())
    }
    pub(crate) fn ensure(&mut self, index: usize, mut init: impl FnMut() -> T) -> Result<(), u32> {
        while index >= self.len() {
            self.blocks.try_reserve(1).map_err(|_| 12u32)?;
            let mut block = Vec::new();
            block.try_reserve_exact(BOOT).map_err(|_| 12u32)?;
            block.resize_with(BOOT, &mut init);
            self.blocks.push(block);
        }
        Ok(())
    }
}
impl<T, const N: usize> Index<usize> for Slots<T, N> {
    type Output = T;
    fn index(&self, i: usize) -> &T {
        if i < N {
            &self.boot[i]
        } else {
            &self.blocks[(i - N) / BOOT][(i - N) % BOOT]
        }
    }
}
impl<T, const N: usize> IndexMut<usize> for Slots<T, N> {
    fn index_mut(&mut self, i: usize) -> &mut T {
        if i < N {
            &mut self.boot[i]
        } else {
            &mut self.blocks[(i - N) / BOOT][(i - N) % BOOT]
        }
    }
}

// Object-local subscriptions. A descriptor with one high-numbered waiter
// needs one overflow word regardless of the largest task index in the VM.
#[derive(Default, Clone)]
pub(crate) struct TaskSet {
    low: u64,
    words: Vec<(usize, u64)>,
}
impl TaskSet {
    pub(crate) const fn new(low: u64) -> Self {
        Self {
            low,
            words: Vec::new(),
        }
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.low == 0 && self.words.is_empty()
    }
    pub(crate) fn len(&self) -> u32 {
        self.low.count_ones() + self.words.iter().map(|p| p.1.count_ones()).sum::<u32>()
    }
    pub(crate) fn contains(&self, slot: usize) -> bool {
        let bit = 1u64 << (slot % 64);
        if slot < 64 {
            return self.low & bit != 0;
        }
        self.words
            .binary_search_by_key(&(slot / 64), |p| p.0)
            .is_ok_and(|i| self.words[i].1 & bit != 0)
    }
    pub(crate) fn insert(&mut self, slot: usize) {
        let bit = 1u64 << (slot % 64);
        if slot < 64 {
            self.low |= bit;
            return;
        }
        let word = slot / 64;
        match self.words.binary_search_by_key(&word, |p| p.0) {
            Ok(i) => self.words[i].1 |= bit,
            Err(i) => self.words.insert(i, (word, bit)),
        }
    }
    pub(crate) fn remove(&mut self, slot: usize) {
        let keep = !(1u64 << (slot % 64));
        if slot < 64 {
            self.low &= keep;
            return;
        }
        if let Ok(i) = self.words.binary_search_by_key(&(slot / 64), |p| p.0) {
            self.words[i].1 &= keep;
            if self.words[i].1 == 0 {
                self.words.remove(i);
            }
        }
    }
    pub(crate) fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        core::iter::once((0, self.low))
            .chain(self.words.iter().copied())
            .flat_map(|(index, mut bits)| {
                core::iter::from_fn(move || {
                    if bits == 0 {
                        return None;
                    }
                    let i = bits.trailing_zeros();
                    bits &= bits - 1;
                    Some(index * 64 + i as usize)
                })
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeSet, rc::Rc};

    #[test]
    fn resident_columns_keep_addresses_and_drop_every_record() {
        let owner = Rc::new(());
        let mut table: Slots<_, 0> = Slots::new([]);
        table.ensure(0, || owner.clone()).unwrap();
        let first = &table[0] as *const _;
        for id in [15, 16, 127, 128, 511, 2049] {
            table.ensure(id, || owner.clone()).unwrap();
            assert_eq!(&table[0] as *const _, first);
            assert_eq!(table.iter().count(), table.len());
            assert!(Rc::ptr_eq(&table[id], &owner));
            assert_eq!(Rc::strong_count(&owner), table.len() + 1);
        }
        drop(table);
        assert_eq!(Rc::strong_count(&owner), 1);
    }

    #[test]
    fn sparse_subscriptions_match_ordered_set_through_reuse() {
        let mut set = TaskSet::new(1);
        let mut expected = BTreeSet::from([0]);
        for i in 0..8192 {
            let slot = match i % 7 {
                0 => 4194303,
                1 => 127,
                2 => 128,
                _ => (i * 991) % 1031,
            };
            if i % 3 == 0 {
                set.remove(slot);
                expected.remove(&slot);
            } else {
                set.insert(slot);
                expected.insert(slot);
            }
            assert_eq!(set.contains(slot), expected.contains(&slot));
            assert_eq!(set.len() as usize, expected.len());
            if i % 31 == 0 {
                assert!(set.iter().eq(expected.iter().copied()));
            }
        }
        assert!(set.words.len() <= 1031usize.div_ceil(64));
        for slot in expected {
            set.remove(slot);
        }
        assert!(set.is_empty() && set.words.is_empty());
    }
}
