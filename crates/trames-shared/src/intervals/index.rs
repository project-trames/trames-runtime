// SPDX-License-Identifier: GPL-3.0-or-later
//! Ordered index with retained roots. Keys and values live together
//! in leaves. A branch stores the first key of each child. An edit copies
//! only shared nodes along its search path and, on underflow, one sibling.
//! All leaves have equal depth. Non-root nodes hold MIN..=MAX entries.
//! Splits and redistribution never need storage for an overfull node.
use alloc::{sync::Arc, vec, vec::Vec};
use core::{
    fmt,
    ops::{Bound, RangeBounds},
};

const MIN: usize = 16;
const MAX: usize = 2 * MIN;

#[derive(Clone)]
enum Node<K, V> {
    Leaf(Vec<(K, V)>),
    Branch(Vec<(K, Arc<Node<K, V>>)>),
}
pub type Index<V> = Ordered<u64, V>;

#[derive(Clone)]
pub struct Ordered<K, V> {
    root: Option<Arc<Node<K, V>>>,
    len: usize,
}
impl<K: Copy + Ord, V> Default for Ordered<K, V> {
    fn default() -> Self {
        Self { root: None, len: 0 }
    }
}
impl<K: Copy + Ord, V> Node<K, V> {
    fn first(&self) -> K {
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
    fn child(branch: &[(K, Arc<Self>)], key: K) -> usize {
        if branch.last().unwrap().0 <= key {
            branch.len() - 1
        } else {
            branch.partition_point(|(k, _)| *k <= key).saturating_sub(1)
        }
    }
}
// Cloning a retained path can leave any capacity between MIN and MAX.
// Ordinary geometric growth past MIN could allocate up to twice MAX.
fn reserve<T>(items: &mut Vec<T>, needed: usize) {
    debug_assert!(needed <= MAX);
    if items.capacity() < needed && items.capacity() > MIN {
        items.reserve_exact(MAX - items.len());
    }
}

fn insert<T>(items: &mut Vec<T>, at: usize, item: T) -> Option<Vec<T>> {
    if items.len() < MAX {
        let needed = items.len() + 1;
        reserve(items, needed);
        items.insert(at, item);
        return None;
    }
    // Split before inserting. No allocation of a 33rd entry, even briefly.
    let mut right = Vec::with_capacity(MAX);
    if at < MIN {
        right.extend(items.drain(MIN - 1..));
        items.insert(at, item);
    } else {
        right.extend(items.drain(MIN..));
        right.insert(at - MIN, item);
    }
    Some(right)
}

fn redistribute<T>(left: &mut Vec<T>, right: &mut Vec<T>) {
    let total = left.len() + right.len();
    if total <= MAX {
        reserve(left, total);
        left.append(right);
    } else {
        // Move just the imbalance. Never allocate the concatenated siblings.
        let target = total / 2;
        if left.len() < target {
            reserve(left, target);
            left.extend(right.drain(..target - left.len()));
        } else {
            let moved = left.len() - target;
            reserve(right, total - target);
            right.extend(left.drain(target..));
            right.rotate_right(moved);
        }
    }
}
impl<K: Copy + Ord, V: Clone> Node<K, V> {
    fn insert_spare(&mut self, key: K, value: impl FnOnce() -> V) -> Option<()> {
        match self {
            Self::Leaf(items) => {
                if items.len() == MAX || items.len() == items.capacity() {
                    return None;
                }
                let at = items.binary_search_by_key(&key, |p| p.0).err()?;
                items.insert(at, (key, value()));
            }
            Self::Branch(children) => {
                let i = Self::child(children, key);
                let child = Arc::get_mut(&mut children[i].1)?;
                child.insert_spare(key, value)?;
                children[i].0 = child.first();
            }
        }
        Some(())
    }
    fn insert(&mut self, key: K, value: V) -> (Option<V>, Option<Self>) {
        let sibling = match self {
            Self::Leaf(items) => {
                let at = if key > items.last().unwrap().0 {
                    items.len()
                } else {
                    match items.binary_search_by_key(&key, |p| p.0) {
                        Ok(i) => return (Some(core::mem::replace(&mut items[i].1, value)), None),
                        Err(i) => i,
                    }
                };
                insert(items, at, (key, value)).map(Self::Leaf)
            }
            Self::Branch(children) => {
                let i = Self::child(children, key);
                let child = Arc::make_mut(&mut children[i].1);
                let (old, right) = child.insert(key, value);
                if old.is_some() {
                    return (old, None);
                }
                children[i].0 = child.first();
                right.and_then(|right| {
                    insert(children, i + 1, (right.first(), Arc::new(right))).map(Self::Branch)
                })
            }
        };
        (None, sibling)
    }
    fn remove(&mut self, key: K) -> Option<V> {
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
impl<K: Copy + Ord, V: Clone> Ordered<K, V> {
    /// Insert only into existing, exclusively owned capacity. No path copy,
    /// split, allocation or retirement. Build the value only on success.
    pub fn insert_spare(&mut self, key: K, value: impl FnOnce() -> V) -> Option<()> {
        Arc::get_mut(self.root.as_mut()?)?.insert_spare(key, value)?;
        self.len += 1;
        Some(())
    }
    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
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
    /// A scalar update under a resident gate cannot copy a retained node.
    /// Check the entire search path, even if the index itself is unique.
    pub fn get_unique_mut(&mut self, key: &K) -> Option<&mut V> {
        self.lookup_mut(key, Arc::get_mut)
    }
    pub fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        self.lookup_mut(key, |node| Some(Arc::make_mut(node)))
    }
    fn lookup_mut(
        &mut self,
        key: &K,
        edit: impl Fn(&mut Arc<Node<K, V>>) -> Option<&mut Node<K, V>>,
    ) -> Option<&mut V> {
        let mut node = edit(self.root.as_mut()?)?;
        loop {
            match node {
                Node::Leaf(items) => {
                    let i = items.binary_search_by_key(key, |p| p.0).ok()?;
                    return Some(&mut items[i].1);
                }
                Node::Branch(children) => {
                    let i = Node::child(children, *key);
                    node = edit(&mut children[i].1)?;
                }
            }
        }
    }
    pub fn remove(&mut self, key: &K) -> Option<V> {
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
impl<K: Copy + Ord, V> Ordered<K, V> {
    /// Identity of an immutable publication, independent of key/value equality.
    /// A changed path gets a new root while the preceding root is retained.
    pub fn shares_root(&self, other: &Self) -> bool {
        match (&self.root, &other.root) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        }
    }
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn get(&self, key: &K) -> Option<&V> {
        let mut node = self.root.as_deref()?;
        loop {
            match node {
                Node::Leaf(items) => {
                    let i = items.binary_search_by_key(key, |p| p.0).ok()?;
                    return Some(&items[i].1);
                }
                Node::Branch(children) => node = &children[Node::child(children, *key)].1,
            }
        }
    }
    pub fn contains_key(&self, key: &K) -> bool {
        self.get(key).is_some()
    }
    pub fn first_key_value(&self) -> Option<(&K, &V)> {
        self.iter().next()
    }
    pub fn last_key_value(&self) -> Option<(&K, &V)> {
        self.iter().next_back()
    }
    pub fn iter(&self) -> Entries<'_, K, V> {
        self.range(..)
    }
    pub fn keys(&self) -> impl DoubleEndedIterator<Item = &K> {
        self.iter().map(|(key, _)| key)
    }
    pub fn values(&self) -> impl DoubleEndedIterator<Item = &V> {
        self.iter().map(|(_, value)| value)
    }
    pub fn range(&self, bounds: impl RangeBounds<K>) -> Entries<'_, K, V> {
        Entries {
            index: self,
            lo: bounds.start_bound().cloned(),
            hi: bounds.end_bound().cloned(),
            front: &[],
            back: &[],
            done: false,
        }
    }
    // Descend to the first (last) eligible child. A lower bound in a gap
    // can exhaust a leaf, in which case descend the next subtree once.
    fn seek(&self, bound: Bound<K>, forward: bool) -> &[(K, V)] {
        let Some(mut node) = self.root.as_deref() else {
            return &[];
        };
        let mut successor = None;
        loop {
            match node {
                Node::Branch(children) => {
                    let i = match bound {
                        Bound::Unbounded => {
                            if forward {
                                0
                            } else {
                                children.len() - 1
                            }
                        }
                        Bound::Excluded(k) if !forward => {
                            children.partition_point(|p| p.0 < k).saturating_sub(1)
                        }
                        Bound::Included(k) | Bound::Excluded(k) => Node::child(children, k),
                    };
                    if forward && i + 1 < children.len() {
                        successor = Some(&*children[i + 1].1);
                    }
                    node = &children[i].1;
                }
                Node::Leaf(items) => {
                    let cut = match bound {
                        Bound::Unbounded => return items,
                        Bound::Included(k) if forward => items.partition_point(|p| p.0 < k),
                        Bound::Excluded(k) if !forward => items.partition_point(|p| p.0 < k),
                        Bound::Included(k) | Bound::Excluded(k) => {
                            items.partition_point(|p| p.0 <= k)
                        }
                    };
                    if !forward {
                        return &items[..cut];
                    }
                    if cut < items.len() {
                        return &items[cut..];
                    }
                    let Some(next) = successor.take() else {
                        return &[];
                    };
                    node = next;
                }
            }
        }
    }
}
pub struct Entries<'a, K, V> {
    index: &'a Ordered<K, V>,
    lo: Bound<K>,
    hi: Bound<K>,
    front: &'a [(K, V)],
    back: &'a [(K, V)],
    done: bool,
}
impl<'a, K: Copy + Ord, V> Iterator for Entries<'a, K, V> {
    type Item = (&'a K, &'a V);
    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        self.done = true;
        if self.front.is_empty() {
            self.front = self.index.seek(self.lo, true);
        }
        let ((key, value), rest) = self.front.split_first()?;
        if !(Bound::Unbounded, self.hi).contains(key) {
            return None;
        }
        self.front = rest;
        self.lo = Bound::Excluded(*key);
        self.done = false;
        Some((key, value))
    }
}
impl<K: Copy + Ord, V> DoubleEndedIterator for Entries<'_, K, V> {
    fn next_back(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        self.done = true;
        if self.back.is_empty() {
            self.back = self.index.seek(self.hi, false);
        }
        let ((key, value), rest) = self.back.split_last()?;
        if !(self.lo, Bound::Unbounded).contains(key) {
            return None;
        }
        self.back = rest;
        self.hi = Bound::Excluded(*key);
        self.done = false;
        Some((key, value))
    }
}
impl<K: Copy + Ord, V> core::ops::Index<&K> for Ordered<K, V> {
    type Output = V;

    fn index(&self, key: &K) -> &Self::Output {
        self.get(key).expect("missing ordered index entry")
    }
}
impl<'a, K: Copy + Ord, V> IntoIterator for &'a Ordered<K, V> {
    type Item = (&'a K, &'a V);
    type IntoIter = Entries<'a, K, V>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}
impl<K: Copy + Ord, V: PartialEq> PartialEq for Ordered<K, V> {
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len && self.iter().eq(other)
    }
}
impl<K: Copy + Ord, V: Eq> Eq for Ordered<K, V> {}
impl<K: Copy + Ord + fmt::Debug, V: fmt::Debug> fmt::Debug for Ordered<K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeMap;
    use core::ops::Bound::*;
    fn validate(node: &Node<u64, u64>, root: bool) -> usize {
        assert!(node.len() <= MAX);
        let capacity = match node {
            Node::Leaf(items) => items.capacity(),
            Node::Branch(children) => children.capacity(),
        };
        assert!(
            capacity <= MAX,
            "node of {} has capacity {capacity}",
            node.len()
        );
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
    fn spare_capacity_never_edits_a_shared_path_or_replaces_an_entry() {
        let mut map = Index::<u64>::default();
        assert_eq!(map.insert_spare(1, || panic!()), None);
        for key in 1..=MAX as u64 {
            map.insert(key, key);
        }
        assert_eq!(map.insert_spare(0, || panic!()), None);
        map.insert(33, 33);
        let old = map.clone();
        assert_eq!(map.insert_spare(0, || panic!()), None);
        map.insert(34, 34); // Only the first child remains shared.
        assert_eq!(map.insert_spare(0, || panic!()), None);
        assert_eq!(old.first_key_value(), Some((&1, &1)));
        assert!(map.get_unique_mut(&1).is_none());
        assert_eq!(map.get_unique_mut(&34).as_deref(), Some(&34));
        drop(old);
        assert_eq!(map.get_unique_mut(&1).as_deref(), Some(&1));
        assert_eq!(map.insert_spare(0, || 7), Some(()));
        assert_eq!(map.insert_spare(0, || panic!()), None);
        assert_eq!(map.len(), 35);
        assert_eq!(map.first_key_value(), Some((&0, &7)));
        validate(map.root.as_deref().unwrap(), true);
    }
    #[test]
    fn ascending_edits_bound_each_nodes_allocation_even_with_retained_roots() {
        let mut index = Index::default();
        for i in 0..4096 {
            let before = index.clone();
            index.insert(i, i);
            assert!(!before.contains_key(&i));
            if i % 63 == 0 {
                validate(index.root.as_deref().unwrap(), true);
            }
        }
        let full = index.clone();
        for i in 0..4096 {
            let key = if i % 2 == 0 { i / 2 } else { 4095 - i / 2 };
            assert_eq!(index.remove(&key), Some(key));
            assert_eq!(full[&key], key);
            if i % 64 == 0 {
                validate(index.root.as_deref().unwrap(), true);
            }
        }
        assert!(index.is_empty());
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
        assert!(snapshot.keys().eq(oracle.keys()));
        assert!(snapshot.keys().rev().eq(oracle.keys().rev()));
        assert!(snapshot.values().eq(oracle.values()));
        assert!(snapshot.values().rev().eq(oracle.values().rev()));
    }
    #[test]
    fn composite_keys_cross_leaf_boundaries_without_arithmetic_successors() {
        let mut tree = Ordered::default();
        let mut oracle = BTreeMap::new();
        for i in 0..4096u32 {
            let key = (i / 64, (i % 64) * 2);
            tree.insert(key, i);
            oracle.insert(key, i);
        }
        let retained = tree.clone();
        *tree.get_mut(&(3, 10)).unwrap() = 1;
        assert_eq!(retained.get(&(3, 10)), oracle.get(&(3, 10)));
        assert_eq!(tree.get(&(3, 10)), Some(&1));
        for i in 0..4096u32 {
            let key = (i / 64, (i % 64) * 2);
            let mut range = retained.range((Excluded(key), Unbounded));
            let mut other = oracle.range((Excluded(key), Unbounded));
            assert_eq!(range.next(), other.next());
            let mut range = retained.range((Unbounded, Excluded(key)));
            let mut other = oracle.range((Unbounded, Excluded(key)));
            assert_eq!(range.next_back(), other.next_back());
        }
        assert!(retained.iter().rev().eq(oracle.iter().rev()));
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
