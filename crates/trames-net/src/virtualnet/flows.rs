// SPDX-License-Identifier: GPL-3.0-or-later
//! Stable flow slots with constant-time tuple lookup and slot reclamation.
use super::*;
use std::collections::HashMap;

struct Entry<T> {
    key: (u64, Tuple),
    value: T,
}
pub(super) struct Flows<T> {
    slots: Vec<Option<Entry<T>>>,
    free: Vec<usize>,
    index: HashMap<(u64, Tuple), usize>,
}
impl<T> Default for Flows<T> {
    fn default() -> Self {
        Self {
            slots: Vec::new(),
            free: Vec::new(),
            index: HashMap::new(),
        }
    }
}
impl<T> Flows<T> {
    pub fn insert(&mut self, node: u64, tuple: Tuple, value: T) -> usize {
        let key = (node, tuple);
        debug_assert!(!self.index.contains_key(&key));
        let slot = self.free.pop().unwrap_or_else(|| {
            self.slots.push(None);
            self.slots.len() - 1
        });
        self.slots[slot] = Some(Entry { key, value });
        self.index.insert(key, slot);
        slot
    }
    pub fn find(&self, node: u64, tuple: Tuple) -> Option<usize> {
        self.index.get(&(node, tuple)).copied()
    }
    pub fn len(&self) -> usize {
        self.index.len()
    }
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }
    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.slots
            .iter()
            .filter_map(|e| e.as_ref().map(|e| &e.value))
    }
    pub fn entries_mut(&mut self) -> impl Iterator<Item = (usize, &mut T)> {
        self.slots
            .iter_mut()
            .enumerate()
            .filter_map(|(i, e)| e.as_mut().map(|e| (i, &mut e.value)))
    }
    pub fn remove(&mut self, slot: usize) -> T {
        let entry = self.slots[slot].take().unwrap();
        self.index.remove(&entry.key);
        self.free.push(slot);
        entry.value
    }
    pub fn retain_mut(&mut self, mut keep: impl FnMut(&mut T) -> bool) {
        for (i, entry) in self.slots.iter_mut().enumerate() {
            if entry.as_mut().is_some_and(|e| !keep(&mut e.value)) {
                let entry = entry.take().unwrap();
                self.index.remove(&entry.key);
                self.free.push(i);
            }
        }
    }
}
impl<T> core::ops::Index<usize> for Flows<T> {
    type Output = T;
    fn index(&self, i: usize) -> &T {
        &self.slots[i].as_ref().unwrap().value
    }
}
impl<T> core::ops::IndexMut<usize> for Flows<T> {
    fn index_mut(&mut self, i: usize) -> &mut T {
        &mut self.slots[i].as_mut().unwrap().value
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reclaiming_slots_keeps_other_handles_and_tuple_indexes_stable() {
        let mut table = Flows::default();
        let tuple = |port| Tuple {
            source: SocketAddr::from(([10, 0, 0, 2], port)),
            destination: SocketAddr::from(([198, 18, 0, 1], 80)),
        };
        for i in 0..4096 {
            assert_eq!(table.insert(2, tuple(i), i), usize::from(i));
        }
        for i in (0..4096).step_by(2) {
            assert_eq!(table.remove(i), i as u16);
        }
        for i in (1..4096).step_by(2) {
            assert_eq!(table.find(2, tuple(i)), Some(usize::from(i)));
        }
        for i in (0..4096).step_by(2) {
            table.insert(3, tuple(i), i);
        }
        assert_eq!(table.slots.len(), 4096);
        assert_eq!(table.len(), 4096);
        for i in 0..4096 {
            assert_eq!(
                table[table
                    .find(if i % 2 == 0 { 3 } else { 2 }, tuple(i))
                    .unwrap()],
                i
            );
        }
        table.retain_mut(|i| *i % 2 == 0);
        assert_eq!(table.len(), 2048);
        assert!(table.find(2, tuple(1)).is_none());
    }
}
