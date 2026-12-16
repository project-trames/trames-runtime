// SPDX-License-Identifier: GPL-3.0-or-later
//! Recording-local membership, including A/B/A interleaving. Ordered structural
//! dependencies keep their original positions; only retain() deduplicates.
use super::Arc;
use alloc::{boxed::Box, vec::Vec};
const SMALL: usize = 8;
struct Index {
    words: Vec<usize>,
    occupied: Vec<usize>,
}
impl Index {
    fn hash(key: usize) -> usize {
        let mut x = key as u64;
        x ^= x >> 33;
        x = x.wrapping_mul(0xff51afd7ed558ccd);
        x ^= x >> 33;
        x = x.wrapping_mul(0xc4ceb9fe1a85ec53);
        (x ^ (x >> 33)) as usize
    }
    fn find(&self, key: usize) -> usize {
        let mut at = Self::hash(key) & (self.words.len() - 1);
        while self.words[at] != 0 && self.words[at] != key {
            at = (at + 1) & (self.words.len() - 1);
        }
        at
    }
    fn clear(&mut self) {
        for at in self.occupied.drain(..) {
            self.words[at] = 0;
        }
    }
    fn rebuild<T>(&mut self, items: &[Arc<T>]) {
        self.clear();
        let capacity = (items.len() * 2).max(32).next_power_of_two();
        if self.words.len() < capacity {
            self.words.resize(capacity, 0);
        }
        for object in items {
            let key = Arc::as_ptr(object) as usize;
            let at = self.find(key);
            if self.words[at] == 0 {
                self.words[at] = key;
                self.occupied.push(at);
            }
        }
    }
}
pub(super) struct Dependencies<T> {
    items: Vec<Arc<T>>,
    index: Option<Box<Index>>,
    enabled: bool,
}
impl<T> From<Vec<Arc<T>>> for Dependencies<T> {
    fn from(items: Vec<Arc<T>>) -> Self {
        let enabled = crate::acceleration::enabled();
        Self::new(items, enabled)
    }
}
impl<T> Dependencies<T> {
    fn new(items: Vec<Arc<T>>, enabled: bool) -> Self {
        Self {
            items,
            index: None,
            enabled,
        }
    }

    fn rebuild(&mut self) {
        let index = self.index.get_or_insert_with(|| {
            Box::new(Index {
                words: Vec::new(),
                occupied: Vec::new(),
            })
        });
        index.rebuild(&self.items);
    }
    pub(super) fn insert(&mut self, object: Arc<T>) -> bool {
        if !self.enabled || self.items.len() <= SMALL {
            if self.items.iter().any(|x| Arc::ptr_eq(x, &object)) {
                return false;
            }
            self.items.push(object);
            if self.enabled && self.items.len() == SMALL + 1 {
                self.rebuild();
            }
            return true;
        }
        if self.index.is_none() {
            self.rebuild();
        }
        let key = Arc::as_ptr(&object) as usize;
        let index = self.index.as_mut().unwrap();
        let mut at = index.find(key);
        if index.words[at] == key {
            return false;
        }
        if (index.occupied.len() + 1) * 2 > index.words.len() {
            self.rebuild();
            at = self.index.as_ref().unwrap().find(key);
        }
        let index = self.index.as_mut().unwrap();
        index.words[at] = key;
        index.occupied.push(at);
        self.items.push(object);
        true
    }
    pub(super) fn into_vec(self) -> Vec<Arc<T>> {
        self.items
    }
    pub(super) fn truncate(&mut self, len: usize) {
        if self.items.len() <= len {
            return;
        }
        self.items.truncate(len);
        if let Some(index) = &mut self.index {
            index.clear();
        }
        if self.enabled && self.items.len() > SMALL {
            self.rebuild();
        }
    }
}
impl<T> std::ops::Deref for Dependencies<T> {
    type Target = Vec<Arc<T>>;
    fn deref(&self) -> &Self::Target {
        &self.items
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn arbitrary_interleaving_reset_and_ordered_duplicates_keep_exact_owners() {
        for enabled in [false, true] {
            let parent = Arc::new(usize::MAX);
            let objects: Vec<_> = (0..513).map(Arc::new).collect();
            let mut a = Dependencies::new(vec![parent.clone()], enabled);
            let mut b = Dependencies::new(vec![parent.clone()], enabled);
            for _ in 0..4 {
                for object in &objects {
                    a.insert(object.clone());
                    b.insert(object.clone());
                    a.insert(object.clone());
                }
            }
            assert_eq!(a.len(), 514);
            assert_eq!(b.len(), 514);
            assert_eq!(Arc::strong_count(&objects[0]), 3);
            a.truncate(1);
            assert_eq!(Arc::strong_count(&objects[0]), 2);
            // Reuse retained capacity after a large recording, with a small one.
            for object in objects.iter().take(12) {
                assert!(a.insert(object.clone()));
                assert!(!a.insert(object.clone()));
            }
            a.truncate(1);
            b.truncate(1);
            assert_eq!(Arc::strong_count(&objects[0]), 1);
            let mut structural = Dependencies::new(vec![objects[0].clone(); 20], enabled);
            assert_eq!(structural.len(), 20);
            assert!(!structural.insert(objects[0].clone()));
            structural.truncate(1);
            assert!(!structural.insert(objects[0].clone()));
        }
    }
}
