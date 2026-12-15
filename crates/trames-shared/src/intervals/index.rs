// SPDX-License-Identifier: GPL-3.0-or-later
//! Ordered address index with retained roots. Keys and values live together
//! in leaves. A branch stores the first key of each child. An edit copies
//! only shared nodes along its search path and, on underflow, one sibling.
//! All leaves have equal depth. Every non-root node holds 8..=16 entries,
//! so even the entire u64 key space needs at most 22 levels.
use alloc::{sync::Arc, vec, vec::Vec};
use core::{
    fmt,
    ops::{Bound, RangeBounds},
};

const MIN: usize = 8;
const MAX: usize = 2 * MIN;

#[derive(Clone)]
enum Node<V> {
    Leaf(Vec<(u64, V)>),
    Branch(Vec<(u64, Arc<Node<V>>)>),
}
#[derive(Clone)]
pub struct Index<V> {
    root: Option<Arc<Node<V>>>,
    len: usize,
}
impl<V> Default for Index<V> {
    fn default() -> Self {
        Self { root: None, len: 0 }
    }
}
impl<V> Node<V> {
    fn first(&self) -> u64 {
        match self {
            Self::Leaf(v) => v[0].0,
            Self::Branch(v) => v[0].0,
        }
    }
    fn len(&self) -> usize {
        match self {
            Self::Leaf(v) => v.len(),
            Self::Branch(v) => v.len(),
        }
    }
    fn child(branch: &[(u64, Arc<Self>)], key: u64) -> usize {
        if branch.last().unwrap().0 <= key {
            branch.len() - 1
        } else {
            branch.partition_point(|(k, _)| *k <= key).saturating_sub(1)
        }
    }
}
fn split<T>(items: &mut Vec<T>) -> Vec<T> {
    let mut right = Vec::with_capacity(MAX + 1);
    right.extend(items.drain(MIN..));
    right
}
fn redistribute<T>(left: &mut Vec<T>, right: &mut Vec<T>) {
    left.append(right);
    if left.len() > MAX {
        right.extend(left.drain(left.len() / 2..));
    }
}
impl<V: Clone> Node<V> {
    fn insert(&mut self, key: u64, value: V) -> (Option<V>, Option<Self>) {
        let sibling = match self {
            Self::Leaf(items) => {
                if key > items.last().unwrap().0 {
                    items.push((key, value));
                } else {
                    match items.binary_search_by_key(&key, |p| p.0) {
                        Ok(i) => return (Some(core::mem::replace(&mut items[i].1, value)), None),
                        Err(i) => items.insert(i, (key, value)),
                    }
                }
                (items.len() > MAX).then(|| Self::Leaf(split(items)))
            }
            Self::Branch(children) => {
                let i = Self::child(children, key);
                let child = Arc::make_mut(&mut children[i].1);
                let (old, right) = child.insert(key, value);
                if old.is_some() {
                    return (old, None);
                }
                children[i].0 = child.first();
                if let Some(right) = right {
                    children.insert(i + 1, (right.first(), Arc::new(right)));
                }
                (children.len() > MAX).then(|| Self::Branch(split(children)))
            }
        };
        (None, sibling)
    }
    fn remove(&mut self, key: u64) -> Option<V> {
        match self {
            Self::Leaf(items) => {
                let i = items.binary_search_by_key(&key, |p| p.0).ok()?;
                Some(items.remove(i).1)
            }
            Self::Branch(children) => {
                let i = Self::child(children, key);
                let child = Arc::make_mut(&mut children[i].1);
                let old = child.remove(key)?;
                let short = child.len() < MIN;
                children[i].0 = child.first();
                if short {
                    let left = i.saturating_sub(1);
                    let (a, b) = children.split_at_mut(left + 1);
                    let first = Arc::make_mut(&mut a[left].1);
                    let second = Arc::make_mut(&mut b[0].1);
                    match (first, &mut *second) {
                        (Self::Leaf(x), Self::Leaf(y)) => redistribute(x, y),
                        (Self::Branch(x), Self::Branch(y)) => redistribute(x, y),
                        _ => unreachable!("siblings have equal height"),
                    }
                    if second.len() == 0 {
                        children.remove(left + 1);
                    } else {
                        b[0].0 = second.first();
                    }
                }
                Some(old)
            }
        }
    }
}
impl<V: Clone> Index<V> {
    pub fn insert(&mut self, key: u64, value: V) -> Option<V> {
        let Some(root) = &mut self.root else {
            self.root = Some(Arc::new(Node::Leaf(vec![(key, value)])));
            self.len = 1;
            return None;
        };
        let (old, right) = Arc::make_mut(root).insert(key, value);
        if old.is_none() {
            self.len += 1;
        }
        if let Some(right) = right {
            let left = self.root.take().unwrap();
            self.root = Some(Arc::new(Node::Branch(vec![
                (left.first(), left),
                (right.first(), Arc::new(right)),
            ])));
        }
        old
    }
    pub fn remove(&mut self, key: &u64) -> Option<V> {
        let root = Arc::make_mut(self.root.as_mut()?);
        let old = root.remove(*key)?;
        self.len -= 1;
        match root {
            Node::Branch(children) if children.len() == 1 => {
                self.root = Some(children.pop().unwrap().1)
            }
            Node::Leaf(items) if items.is_empty() => self.root = None,
            _ => {}
        }
        Some(old)
    }
}
impl<V> Index<V> {
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    // A gap can lie beyond the last item of the selected leaf. In that
    // case the nearest right subtree contains the first possible successor.
    fn leaf(&self, key: u64, forward: bool) -> &[(u64, V)] {
        let Some(mut node) = self.root.as_deref() else {
            return &[];
        };
        let mut successor = None;
        loop {
            match node {
                Node::Leaf(items) => {
                    if forward && items.last().unwrap().0 < key {
                        let Some(next) = successor.take() else {
                            return &[];
                        };
                        node = next;
                    } else {
                        return items;
                    }
                }
                Node::Branch(children) => {
                    let i = Node::child(children, key);
                    if forward && i + 1 < children.len() {
                        successor = Some(&*children[i + 1].1);
                    }
                    node = &children[i].1;
                }
            }
        }
    }
    pub fn get(&self, key: &u64) -> Option<&V> {
        let items = self.leaf(*key, false);
        let i = items.binary_search_by_key(key, |p| p.0).ok()?;
        Some(&items[i].1)
    }
    pub fn contains_key(&self, key: &u64) -> bool {
        self.get(key).is_some()
    }
    pub fn first_key_value(&self) -> Option<(&u64, &V)> {
        self.iter().next()
    }
    pub fn last_key_value(&self) -> Option<(&u64, &V)> {
        let mut node = self.root.as_deref()?;
        loop {
            match node {
                Node::Leaf(items) => return items.last().map(|(k, v)| (k, v)),
                Node::Branch(children) => node = &children.last().unwrap().1,
            }
        }
    }
    pub fn iter(&self) -> Entries<'_, V> {
        self.range(..)
    }
    pub fn range(&self, bounds: impl RangeBounds<u64>) -> Entries<'_, V> {
        let lo = match bounds.start_bound() {
            Bound::Unbounded => Some(0),
            Bound::Included(k) => Some(*k),
            Bound::Excluded(k) => k.checked_add(1),
        };
        let hi = match bounds.end_bound() {
            Bound::Unbounded => Some(u64::MAX),
            Bound::Included(k) => Some(*k),
            Bound::Excluded(k) => k.checked_sub(1),
        };
        Entries {
            index: self,
            bounds: lo.zip(hi).filter(|(a, b)| a <= b),
            front: &[],
            back: &[],
        }
    }
}
pub struct Entries<'a, V> {
    index: &'a Index<V>,
    bounds: Option<(u64, u64)>,
    front: &'a [(u64, V)],
    back: &'a [(u64, V)],
}
impl<'a, V> Iterator for Entries<'a, V> {
    type Item = (&'a u64, &'a V);
    fn next(&mut self) -> Option<Self::Item> {
        let (lo, hi) = self.bounds.take()?;
        if self.front.is_empty() {
            let items = self.index.leaf(lo, true);
            self.front = &items[items.partition_point(|p| p.0 < lo)..];
        }
        let ((key, value), rest) = self.front.split_first()?;
        if *key > hi {
            return None;
        }
        self.front = rest;
        if *key < hi {
            self.bounds = Some((key + 1, hi));
        }
        Some((key, value))
    }
}
impl<V> DoubleEndedIterator for Entries<'_, V> {
    fn next_back(&mut self) -> Option<Self::Item> {
        let (lo, hi) = self.bounds.take()?;
        if self.back.is_empty() {
            let items = self.index.leaf(hi, false);
            self.back = &items[..items.partition_point(|p| p.0 <= hi)];
        }
        let ((key, value), rest) = self.back.split_last()?;
        if *key < lo {
            return None;
        }
        self.back = rest;
        if *key > lo {
            self.bounds = Some((lo, key - 1));
        }
        Some((key, value))
    }
}
impl<'a, V> IntoIterator for &'a Index<V> {
    type Item = (&'a u64, &'a V);
    type IntoIter = Entries<'a, V>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}
impl<V: PartialEq> PartialEq for Index<V> {
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len && self.iter().eq(other)
    }
}
impl<V: Eq> Eq for Index<V> {}
impl<V: fmt::Debug> fmt::Debug for Index<V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeMap;
    use core::ops::Bound::*;
    fn validate(node: &Node<u64>, root: bool) -> usize {
        assert!(node.len() <= MAX);
        assert!(
            node.len()
                >= if !root {
                    MIN
                } else if matches!(node, Node::Branch(_)) {
                    2
                } else {
                    1
                }
        );
        match node {
            Node::Leaf(items) => {
                assert!(items.windows(2).all(|w| w[0].0 < w[1].0));
                0
            }
            Node::Branch(children) => {
                assert!(children.windows(2).all(|w| w[0].0 < w[1].0));
                let mut height = None;
                for (base, child) in children {
                    assert_eq!(*base, child.first());
                    let h = validate(child, false);
                    assert_eq!(*height.get_or_insert(h), h);
                }
                height.unwrap() + 1
            }
        }
    }
    #[test]
    fn retained_roots_and_mixed_direction_scans_match_ordered_map() {
        let mut tree = Index::default();
        let mut oracle = BTreeMap::new();
        let mut x = 0x742ea35b936c475bu64;
        for i in 0..40000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let k = match i {
                0 => 0,
                1 => u64::MAX,
                _ if i % 7 == 0 => x,
                _ => x % 8192 * 3,
            };
            if i >= 2 && x & 1 == 0 {
                assert_eq!(tree.remove(&k), oracle.remove(&k));
            } else {
                assert_eq!(tree.insert(k, i), oracle.insert(k, i));
            }
            assert_eq!(tree.get(&k), oracle.get(&k));
            let lo = x % 24576;
            let hi = lo + (x >> 20) % 200;
            let mut expected = oracle.range(lo..=hi);
            let mut actual = tree.range(lo..=hi);
            for _ in 0..6 {
                assert_eq!(expected.next(), actual.next());
                assert_eq!(expected.next_back(), actual.next_back());
            }
            assert!(expected.eq(actual));
            if i % 503 == 1 {
                validate(tree.root.as_deref().unwrap(), true);
                assert!(tree.iter().eq(&oracle));
                assert!(tree.iter().rev().eq(oracle.iter().rev()));
                assert_eq!(tree.len(), oracle.len());
                assert_eq!(tree.range(..=x).next_back(), oracle.range(..=x).next_back());
                assert_eq!(tree.range(x..).next(), oracle.range(x..).next());
            }
        }
        assert!(tree.range((Excluded(u64::MAX), Unbounded)).next().is_none());
        assert!(tree.range(..0).next_back().is_none());
        let snapshot = tree.clone();
        let mut keys = oracle.keys();
        while !tree.is_empty() {
            let k = if tree.len() % 2 == 0 {
                keys.next()
            } else {
                keys.next_back()
            }
            .unwrap();
            assert_eq!(tree.remove(k), oracle.get(k).copied());
            if tree.len() % 211 == 1 {
                validate(tree.root.as_deref().unwrap(), true);
            }
        }
        assert!(tree.root.is_none());
        assert!(snapshot.iter().eq(&oracle));
    }
    #[test]
    fn one_edit_keeps_unrelated_leaf_values_in_place() {
        let mut tree = Index::default();
        for i in 0..65537 {
            tree.insert(i, i);
        }
        let before = tree.clone();
        tree.insert(19, 999);
        assert_eq!(before.get(&19), Some(&19));
        assert_eq!(tree.get(&19), Some(&999));
        assert!(core::ptr::eq(
            tree.get(&65536).unwrap(),
            before.get(&65536).unwrap()
        ));
        for i in (0..65537).step_by(2) {
            assert!(tree.remove(&i).is_some());
        }
        validate(tree.root.as_deref().unwrap(), true);
        assert!(tree.iter().map(|(&k, _)| k).eq((1..65537).step_by(2)));
    }
}
