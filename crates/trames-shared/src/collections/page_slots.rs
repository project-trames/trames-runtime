// SPDX-License-Identifier: GPL-3.0-or-later
//! Sparse file offsets. Snapshots share complete blocks. A page added to an
//! exclusively owned block needs neither a path copy nor a slot allocation.
use super::CatalogMap;
use alloc::sync::Arc;
use core::ops::{Range, RangeBounds};

/// A sparse file index. Offset zero is both the common first block and
/// the base of a growing reservation. Keep it in the owning root, so a
/// single-window file needs no tree. Other offsets remain fully ordered.
#[derive(Clone)]
pub struct FileIndex<T> {
    first: Option<T>,
    rest: CatalogMap<u64, T>,
}
impl<T> Default for FileIndex<T> {
    fn default() -> Self {
        Self {
            first: None,
            rest: Default::default(),
        }
    }
}
impl<T: Clone> FileIndex<T> {
    pub fn len(&self) -> usize {
        usize::from(self.first.is_some()) + self.rest.len()
    }
    pub fn is_empty(&self) -> bool {
        self.first.is_none() && self.rest.is_empty()
    }
    pub fn range(
        &self,
        keys: impl RangeBounds<u64>,
    ) -> impl DoubleEndedIterator<Item = (&u64, &T)> {
        let first = if keys.contains(&0) {
            self.first.as_ref()
        } else {
            None
        };
        first
            .into_iter()
            .map(|value| (&0, value))
            .chain(self.rest.range(keys))
    }
    pub fn before(&self, end: u64) -> Option<(&u64, &T)> {
        self.range(..end).next_back()
    }
    pub fn get(&self, key: &u64) -> Option<&T> {
        if *key == 0 {
            self.first.as_ref()
        } else {
            self.rest.get(key)
        }
    }
    pub fn get_mut(&mut self, key: &u64) -> Option<&mut T> {
        if *key == 0 {
            self.first.as_mut()
        } else {
            self.rest.get_mut(key)
        }
    }
    pub fn insert(&mut self, key: u64, value: T) {
        if key == 0 {
            self.first = Some(value)
        } else {
            self.rest.insert(key, value);
        }
    }
    pub fn remove(&mut self, key: &u64) -> Option<T> {
        if *key == 0 {
            self.first.take()
        } else {
            self.rest.remove(key)
        }
    }
    #[cfg(not(feature = "hosted"))]
    pub fn get_unique_mut(&mut self, key: &u64) -> Option<&mut T> {
        if *key == 0 {
            self.first.as_mut()
        } else {
            self.rest.get_unique_mut(key)
        }
    }
    #[cfg(not(feature = "hosted"))]
    pub fn insert_spare(&mut self, key: u64, make: impl FnOnce() -> T) -> Option<()> {
        if key != 0 {
            return self.rest.insert_spare(key, make);
        }
        if self.first.is_some() {
            return None;
        }
        self.first = Some(make());
        Some(())
    }
}

const SLOTS: u64 = 64;
// A lone page, including a single touch far from EOF, never needs a
// 64-element array. The second page promotes just this block.
#[derive(Clone)]
enum Block<T> {
    One(u64, Option<T>),
    Many(Arc<[Option<T>; SLOTS as usize]>),
}
impl<T: Clone> Block<T> {
    fn slots(&self) -> (u64, &[Option<T>]) {
        match self {
            Self::One(at, value) => (*at, core::slice::from_ref(value)),
            Self::Many(slots) => (0, slots.as_ref()),
        }
    }
    fn edit(&mut self, lo: u64, count: usize) -> &mut [Option<T>] {
        if let Self::One(at, value) = self {
            if *at != lo || count != 1 {
                let mut full = Arc::new([const { None }; SLOTS as usize]);
                Arc::get_mut(&mut full).unwrap()[*at as usize] = value.take();
                *self = Self::Many(full);
            }
        }
        match self {
            Self::One(_, value) => core::slice::from_mut(value),
            Self::Many(slots) => &mut Arc::make_mut(slots)[lo as usize..][..count],
        }
    }
}

#[derive(Clone)]
pub struct PageSlots<T>(FileIndex<Block<T>>);
impl<T> Default for PageSlots<T> {
    fn default() -> Self {
        Self(Default::default())
    }
}

impl<T: Clone> PageSlots<T> {
    pub fn get(&self, index: u64) -> Option<&T> {
        let (lo, slots) = self.0.get(&(index / SLOTS))?.slots();
        slots
            .get((index % SLOTS).checked_sub(lo)? as usize)?
            .as_ref()
    }

    /// Called under the short catalog gate. Never allocate or replace a
    /// winner while the gate is held. A failed edit has no side effects.
    #[cfg(not(feature = "hosted"))]
    pub fn insert_spare(&mut self, index: u64, make: impl FnOnce() -> T) -> Option<()> {
        let mut make = Some(make);
        self.insert_spares(index, 1, |_| make.take().unwrap()())
    }

    #[cfg(not(feature = "hosted"))]
    pub(crate) fn insert_spares(
        &mut self,
        index: u64,
        count: usize,
        mut make: impl FnMut(usize) -> T,
    ) -> Option<()> {
        let key = index / SLOTS;
        let lo = index % SLOTS;
        if count == 1 && self.0.get(&key).is_none() {
            return self.0.insert_spare(key, || Block::One(lo, Some(make(0))));
        }
        let Block::Many(block) = self.0.get_unique_mut(&key)? else {
            return None;
        };
        let slots = Arc::get_mut(block)?
            .get_mut(lo as usize..)?
            .get_mut(..count)?;
        if slots.iter().any(Option::is_some) {
            return None;
        }
        for (i, slot) in slots.iter_mut().enumerate() {
            *slot = Some(make(i));
        }
        Some(())
    }

    fn edit(&mut self, index: u64, count: usize) -> &mut [Option<T>] {
        let key = index / SLOTS;
        let lo = index % SLOTS;
        if self.0.get(&key).is_none() {
            self.0.insert(key, Block::One(lo, None));
        }
        self.0.get_mut(&key).unwrap().edit(lo, count)
    }
    pub fn insert(&mut self, index: u64, value: T) {
        self.edit(index, 1)[0] = Some(value);
    }

    /// One path copy per block, including for a large scatter mapping.
    #[cfg(not(feature = "hosted"))]
    pub(crate) fn fill_vacant(&mut self, index: u64, count: usize, make: impl Fn(usize) -> T) {
        let mut done = 0;
        while done < count {
            let at = index + done as u64;
            let n = (count - done).min((SLOTS - at % SLOTS) as usize);
            for slot in self.edit(at, n) {
                slot.get_or_insert_with(|| make(done));
                done += 1;
            }
        }
    }

    pub fn range(&self, range: Range<u64>) -> impl Iterator<Item = (u64, &T)> {
        let first = range.start / SLOTS;
        let end = range.end.div_ceil(SLOTS).max(first);
        self.0.range(first..end).flat_map(move |(&key, block)| {
            let (offset, slots) = block.slots();
            let base = key * SLOTS + offset;
            let lo = range.start.saturating_sub(base) as usize;
            let hi = (range.end.saturating_sub(base) as usize).min(slots.len());
            slots[lo.min(hi)..hi]
                .iter()
                .enumerate()
                .filter_map(move |(i, slot)| Some((base + (lo + i) as u64, slot.as_ref()?)))
        })
    }

    pub fn remove(&mut self, index: u64) {
        let key = index / SLOTS;
        let Some(block) = self.0.get(&key) else {
            return;
        };
        let (offset, slots) = block.slots();
        let Some(at) = (index % SLOTS).checked_sub(offset) else {
            return;
        };
        if slots.get(at as usize).is_some_and(Option::is_some) {
            if slots.len() == 1 {
                self.0.remove(&key);
            } else {
                let slots = self.0.get_mut(&key).unwrap().edit(0, SLOTS as usize);
                slots[at as usize] = None;
                if slots.iter().all(Option::is_none) {
                    self.0.remove(&key);
                }
            }
        }
    }

    /// Remove whole interior segments without cloning their slots. A hole
    /// can bisect at most two shared blocks, even for a sparse multi-TiB file.
    pub fn remove_range(&mut self, range: Range<u64>) {
        if range.is_empty() {
            return;
        }
        let mut key = range.start / SLOTS;
        let stop = range.end.div_ceil(SLOTS);
        loop {
            let Some((&index, _)) = self.0.range(key..stop).next() else {
                break;
            };
            let (offset, slots) = self.0.get(&index).unwrap().slots();
            let base = index * SLOTS + offset;
            let lo = range.start.saturating_sub(base) as usize;
            let hi = (range.end.saturating_sub(base) as usize).min(slots.len());
            if lo == 0 && hi == slots.len() {
                self.0.remove(&index);
            } else if lo < hi {
                let Block::Many(block) = self.0.get_mut(&index).unwrap() else {
                    unreachable!()
                };
                let slots = Arc::make_mut(block);
                slots[lo..hi].fill(None);
                if slots.iter().all(Option::is_none) {
                    self.0.remove(&index);
                }
            }
            key = index + 1;
        }
    }
    pub fn truncate(&mut self, first: u64) {
        self.remove_range(first..u64::MAX)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn single_touch_and_promotion_respect_partial_ranges_and_old_snapshots() {
        let mut pages = PageSlots::default();
        let far = 1u64 << 40;
        for at in [0, 127, far + 31] {
            pages.insert(at, at);
        }
        assert!(matches!(pages.0.get(&0), Some(Block::One(0, _))));
        assert!(matches!(pages.0.get(&(far / 64)), Some(Block::One(31, _))));
        let old = pages.clone();
        pages.remove_range(64..127);
        pages.remove_range(far + 32..far + 64);
        assert_eq!(pages.range(64..127).count(), 0);
        assert_eq!(pages.range(far..far + 32).count(), 1);
        pages.insert(64, 3);
        pages.insert(far, 0);
        assert_eq!(pages.get(127), Some(&127));
        assert_eq!(pages.get(far + 31), Some(&(far + 31)));
        pages.remove_range(1..far + 1);
        assert_eq!(pages.range(0..far + 64).count(), 2);
        assert_eq!(old.range(0..far + 64).count(), 3);
        assert_eq!(old.get(64), None);
        pages.insert(u64::MAX, 1);
        pages.remove(u64::MAX);
        assert_eq!(pages.get(u64::MAX), None);
    }
    #[test]
    fn holes_and_truncation_preserve_pinned_segments() {
        let mut slots = PageSlots::default();
        for index in [0, 63, 64, 82, 128, 1 << 48] {
            slots.insert(index, index);
        }
        let snapshot = slots.clone();
        slots.remove(63);
        slots.truncate(82);
        assert_eq!(
            slots
                .range(0..u64::MAX)
                .map(|(i, _)| i)
                .collect::<alloc::vec::Vec<_>>(),
            [0, 64]
        );
        assert_eq!(slots.range(63..63).count(), 0);
        assert_eq!(snapshot.range(63..129).count(), 4);
        assert_eq!(snapshot.get(1 << 48), Some(&(1 << 48)));
        slots.truncate(64);
        slots.remove(0);
        assert!(slots.0.is_empty());
    }
}
