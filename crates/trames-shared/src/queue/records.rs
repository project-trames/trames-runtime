// SPDX-License-Identifier: GPL-3.0-or-later
//! Preallocated packet and completion records. Serialize each list under
//! its owning object's gate. Retain removals until after leaving that gate.
use super::{List, Resident, Ticket};
use alloc::sync::Arc;

pub type Record<T> = Ticket<Resident, T>;

/// A detached queue can be retired outside the original object in constant
/// stack space, even when a large socket buffer holds many tiny records.
pub struct Records<T>(List<Resident, T>);
impl<T> Default for Records<T> {
    fn default() -> Self {
        Self(List::default())
    }
}
impl<T> Records<T> {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn front(&self) -> Option<&Arc<Record<T>>> {
        self.0.front.as_ref()
    }
    /// Transfer a fresh, unlinked record. Never reinsert a retired node.
    pub fn push(&mut self, node: Arc<Record<T>>) {
        self.0.push(&node);
    }
    pub fn pop(&mut self) -> Option<Arc<Record<T>>> {
        self.0.pop().map(|(item, _)| item)
    }
    /// A completion can win only against the original list it was linked to.
    /// The caller must retain that owner, not look it up again by a numeric ID.
    pub fn unlink(&mut self, node: &Arc<Record<T>>) -> bool {
        self.0.unlink(node).is_some()
    }
}
impl<T> Drop for Records<T> {
    fn drop(&mut self) {
        while self.pop().is_some() {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn remove_out_of_order_and_retire_a_large_queue_on_a_kernel_stack() {
        let mut list = Records::default();
        let first = Record::new(1);
        let second = Record::new(2);
        let last = Record::new(3);
        list.push(first.clone());
        list.push(second.clone());
        list.push(last.clone());
        assert!(list.unlink(&second));
        assert!(!list.unlink(&second));
        assert!(Arc::ptr_eq(list.front().unwrap(), &first));
        assert_eq!(list.pop().unwrap().target, 1);
        assert!(!list.unlink(&first));
        assert!(list.unlink(&last));
        assert!(list.is_empty());
        for n in 0..32768 {
            list.push(Record::new(n));
        }
        let retired = core::mem::take(&mut list);
        assert!(list.is_empty());
        drop(retired);
    }
}
