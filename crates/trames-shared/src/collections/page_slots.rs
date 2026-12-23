// SPDX-License-Identifier: GPL-3.0-or-later
//! Sparse file offsets. Snapshots share complete blocks. A page added to an
//! exclusively owned block needs neither a path copy nor a slot allocation.
use super::CatalogMap;
use alloc::sync::Arc;
use core::ops::Range;

const SLOTS: u64 = 64;
type Block<T> = [Option<T>; SLOTS as usize];

#[derive(Clone)]
pub struct PageSlots<T>(CatalogMap<u64, Arc<Block<T>>>);
impl<T> Default for PageSlots<T> {
    fn default() -> Self {
        Self(Default::default())
    }
}

impl<T: Clone> PageSlots<T> {
    pub fn get(&self, index: u64) -> Option<&T> {
        self.0.get(&(index / SLOTS))?[(index % SLOTS) as usize].as_ref()
    }

    /// Caller holds the catalog's short publication gate. Never replace a
    /// winner or drop a value while the gate is held.
    #[cfg(not(feature = "hosted"))]
    pub fn insert_spare(&mut self, index: u64, make: impl FnOnce() -> T) -> Option<()> {
        let block = Arc::get_mut(self.0.get_unique_mut(&(index / SLOTS))?)?;
        let slot = &mut block[(index % SLOTS) as usize];
        if slot.is_some() {
            return None;
        }
        *slot = Some(make());
        Some(())
    }

    pub fn insert(&mut self, index: u64, value: T) {
        let key = index / SLOTS;
        let offset = (index % SLOTS) as usize;
        if let Some(block) = self.0.get_mut(&key) {
            Arc::make_mut(block)[offset] = Some(value);
        } else {
            let mut block = Arc::new([const { None }; SLOTS as usize]);
            Arc::get_mut(&mut block).unwrap()[offset] = Some(value);
            self.0.insert(key, block);
        }
    }

    pub fn range(&self, range: Range<u64>) -> impl Iterator<Item = (u64, &T)> {
        let first = range.start / SLOTS;
        let end = range.end.div_ceil(SLOTS).max(first);
        self.0.range(first..end).flat_map(move |(&key, block)| {
            let base = key * SLOTS;
            let lo = range.start.saturating_sub(base) as usize;
            let hi = (range.end - base).min(SLOTS) as usize;
            block[lo.min(hi)..hi]
                .iter()
                .enumerate()
                .filter_map(move |(i, slot)| Some((base + (lo + i) as u64, slot.as_ref()?)))
        })
    }

    pub fn remove(&mut self, index: u64) {
        let key = index / SLOTS;
        if let Some(block) = self.0.get_mut(&key) {
            let slots = Arc::make_mut(block);
            slots[(index % SLOTS) as usize] = None;
            if slots.iter().all(Option::is_none) {
                self.0.remove(&key);
            }
        }
    }

    pub fn truncate(&mut self, first: u64) {
        let key = first / SLOTS;
        while let Some((&last, _)) = self.0.last_key_value() {
            if last < first.div_ceil(SLOTS) {
                break;
            }
            self.0.remove(&last);
        }
        if let Some(block) = self.0.get_mut(&key) {
            let slots = Arc::make_mut(block);
            slots[(first % SLOTS) as usize..].fill(None);
            if slots.iter().all(Option::is_none) {
                self.0.remove(&key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
