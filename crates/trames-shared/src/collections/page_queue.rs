// SPDX-License-Identifier: GPL-3.0-or-later
//! Page-sized FIFO segments. Splicing notifications transfers ownership
//! without allocating a second list or releasing tickets under a file guard.
use alloc::collections::{linked_list, LinkedList, VecDeque};

pub struct PageQueue<T>(LinkedList<VecDeque<T>>);

impl<T> Default for PageQueue<T> {
    fn default() -> Self {
        Self(LinkedList::new())
    }
}
impl<T> PageQueue<T> {
    const ITEMS: usize = match core::mem::size_of::<T>() {
        0 => usize::MAX,
        1..=4096 => 4096 / core::mem::size_of::<T>(),
        _ => 1,
    };
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.0.iter().flatten()
    }
    pub fn front_mut(&mut self) -> Option<&mut T> {
        self.0.front_mut()?.front_mut()
    }
    pub fn pop_front(&mut self) -> Option<T> {
        let first = self.0.front_mut()?;
        let item = first.pop_front();
        if first.is_empty() {
            self.0.pop_front();
        }
        item
    }
    pub fn push_back(&mut self, item: T) {
        if self.0.back().is_none_or(|last| last.len() == Self::ITEMS) {
            self.0.push_back(VecDeque::new());
        }
        let tail = self.0.back_mut().unwrap();
        if tail.len() == tail.capacity() {
            tail.reserve_exact(tail.len().max(4).min(Self::ITEMS - tail.len()));
        }
        tail.push_back(item);
    }
    pub fn append(&mut self, other: &mut Self) {
        self.0.append(&mut other.0);
    }
}
impl<T> FromIterator<T> for PageQueue<T> {
    fn from_iter<I: IntoIterator<Item = T>>(iter: I) -> Self {
        let mut q = Self::default();
        for item in iter {
            q.push_back(item);
        }
        q
    }
}
impl<T> IntoIterator for PageQueue<T> {
    type Item = T;
    type IntoIter = core::iter::Flatten<linked_list::IntoIter<VecDeque<T>>>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter().flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn segmented_work_survives_partial_completion_and_splicing() {
        let mut work: PageQueue<_> = (0..12000usize).map(|n| [n; 10]).collect();
        assert!(work
            .0
            .iter()
            .all(|s| s.capacity() * core::mem::size_of::<[usize; 10]>() <= 4096));
        let mut done = PageQueue::default();
        for i in 0..6413 {
            assert_eq!(work.front_mut().unwrap()[0], i);
            done.push_back(work.pop_front().unwrap());
        }
        done.append(&mut work);
        assert!(work.is_empty());
        assert!(done.iter().enumerate().all(|(n, v)| *v == [n; 10]));
        assert!(done.into_iter().map(|v| v[0]).eq(0..12000));
    }
}
