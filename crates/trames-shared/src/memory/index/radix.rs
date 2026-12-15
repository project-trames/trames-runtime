// SPDX-License-Identifier: GPL-3.0-or-later
//! Ordered weak leaves for Guest. Split on the highest differing bit of
//! two keys. There is one branch per additional leaf, prepared before
//! admission. Paths strictly decrease in bit rank, even for sparse keys.
//! Traversal, removal and teardown never recurse on the kernel stack.
use super::Weak;
use alloc::boxed::Box;
use core::mem::{replace, take};

enum Node<T> {
    Empty,
    Leaf(u128, Weak<T>),
    Fork(Box<Fork<T>>),
}
impl<T> Default for Node<T> {
    fn default() -> Self {
        Self::Empty
    }
}

pub(super) struct Fork<T> {
    // Smallest possible key in the right child. Its lowest set bit
    // identifies the bit tested by this branch.
    pivot: u128,
    children: [Node<T>; 2],
}
impl<T> Fork<T> {
    fn side(&self, key: u128) -> usize {
        usize::from(key >= self.pivot)
    }
    fn bit(&self) -> u128 {
        self.pivot & self.pivot.wrapping_neg()
    }
}

pub(super) struct Store<T> {
    root: Node<T>,
    len: usize,
}
impl<T> Default for Store<T> {
    fn default() -> Self {
        Self {
            root: Node::Empty,
            len: 0,
        }
    }
}
pub(super) type Spare<T> = Option<Box<Fork<T>>>;
pub(super) fn prepare<T>() -> Spare<T> {
    Some(Box::new(Fork {
        pivot: 0,
        children: [Node::Empty, Node::Empty],
    }))
}
impl<T> Store<T> {
    pub(super) fn len(&self) -> usize {
        self.len
    }
    pub(super) fn get(&self, key: &u128) -> Option<&Weak<T>> {
        let mut node = &self.root;
        while let Node::Fork(fork) = node {
            node = &fork.children[fork.side(*key)];
        }
        match node {
            Node::Leaf(k, v) if k == key => Some(v),
            _ => None,
        }
    }
    pub(super) fn lower(&self, key: u128) -> Option<(u128, &Weak<T>)> {
        let mut node = &self.root;
        let mut next = None;
        while let Node::Fork(fork) = node {
            let side = fork.side(key);
            if side == 0 {
                next = Some(&fork.children[1]);
            }
            node = &fork.children[side];
        }
        if let Node::Leaf(k, v) = node {
            if *k >= key {
                return Some((*k, v));
            }
        }
        node = next?;
        while let Node::Fork(fork) = node {
            node = &fork.children[0];
        }
        match node {
            Node::Leaf(k, v) => Some((*k, v)),
            _ => None,
        }
    }
    // The old leaf and unused branch are returned for destruction outside
    // membership. The caller already owns one prepared branch.
    pub(super) fn put(
        &mut self,
        key: u128,
        value: Weak<T>,
        spare: &mut Spare<T>,
    ) -> Option<Weak<T>> {
        let mut node = &mut self.root;
        loop {
            let other = match &*node {
                Node::Empty => {
                    *node = Node::Leaf(key, value);
                    self.len += 1;
                    return None;
                }
                Node::Leaf(k, _) if *k == key => {
                    let Node::Leaf(_, old) = node else {
                        unreachable!()
                    };
                    return Some(replace(old, value));
                }
                Node::Leaf(k, _) => *k,
                Node::Fork(fork) => {
                    let bit = fork.bit();
                    // Higher prefix bits agree. The new leaf belongs below
                    // this fork, including when the tested bit itself differs.
                    if (key ^ fork.pivot) & !(bit | (bit - 1)) == 0 {
                        let side = fork.side(key);
                        let Node::Fork(fork) = node else {
                            unreachable!()
                        };
                        node = &mut fork.children[side];
                        continue;
                    }
                    fork.pivot
                }
            };
            let bit = 1u128 << (127 - (key ^ other).leading_zeros());
            let mut fork = spare.take().unwrap();
            fork.pivot = key.max(other) & !(bit - 1);
            let side = fork.side(key);
            fork.children[side] = Node::Leaf(key, value);
            fork.children[1 - side] = take(node);
            *node = Node::Fork(fork);
            self.len += 1;
            return None;
        }
    }
    // Only called for a key found under the same guard. Collapse its
    // parent into the surviving sibling. Do not drop either box or weak
    // reference until after releasing the guard.
    pub(super) fn remove(&mut self, key: u128) -> (Weak<T>, Spare<T>) {
        let mut node = &mut self.root;
        while let Node::Fork(fork) = &*node {
            let side = fork.side(key);
            if matches!(fork.children[side], Node::Leaf(..)) {
                break;
            }
            let Node::Fork(fork) = node else {
                unreachable!()
            };
            node = &mut fork.children[side];
        }
        self.len -= 1;
        match take(node) {
            Node::Leaf(k, v) => {
                debug_assert_eq!(k, key);
                (v, None)
            }
            Node::Fork(mut fork) => {
                let side = fork.side(key);
                *node = take(&mut fork.children[1 - side]);
                let Node::Leaf(k, v) = take(&mut fork.children[side]) else {
                    unreachable!()
                };
                debug_assert_eq!(k, key);
                (v, Some(fork))
            }
            Node::Empty => unreachable!(),
        }
    }
}
impl<T> Drop for Store<T> {
    fn drop(&mut self) {
        while let Some((key, _)) = self.lower(0) {
            drop(self.remove(key));
        }
    }
}
