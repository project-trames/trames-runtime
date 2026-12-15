// SPDX-License-Identifier: GPL-3.0-or-later
//! Two views of the same userfault subscriptions. A read consumes only
//! the fd record. A DONTWAKE fill withdraws unread records but retains
//! the page waiters. Cancellation erases both without scanning other pages.
use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use trames_shared::intervals::Index;

type Tickets<T> = Index<Weak<T>>;
pub(super) struct Pending<T> {
    next: u64,
    pages: Index<(u64, Tickets<T>)>,
    readable: Index<Tickets<T>>,
}
impl<T> Default for Pending<T> {
    fn default() -> Self {
        Self {
            next: 0,
            pages: Index::default(),
            readable: Index::default(),
        }
    }
}
impl<T> Clone for Pending<T> {
    fn clone(&self) -> Self {
        Self {
            next: self.next,
            pages: self.pages.clone(),
            readable: self.readable.clone(),
        }
    }
}
impl<T> Pending<T> {
    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.pages.is_empty() && self.readable.is_empty()
    }
    pub(super) fn submit(&mut self, page: u64, owner: u64, event: &Arc<T>) -> u64 {
        let sequence = self.next;
        self.next = self.next.wrapping_add(1);
        let (id, mut entries) = self
            .pages
            .remove(&page)
            .unwrap_or((owner, Tickets::default()));
        // Registration only changes after detaching all old waiters.
        assert_eq!(id, owner);
        entries.insert(sequence, Arc::downgrade(event));
        self.pages.insert(page, (owner, entries));
        let mut queue = self.readable.remove(&owner).unwrap_or_default();
        queue.insert(sequence, Arc::downgrade(event));
        self.readable.insert(owner, queue);
        sequence
    }
    pub(super) fn first(&self, page: u64) -> Option<Arc<T>> {
        self.pages
            .get(&page)?
            .1
            .iter()
            .find_map(|(_, event)| event.upgrade())
    }
    pub(super) fn ready(&self, owner: u64) -> bool {
        self.readable
            .get(&owner)
            .is_some_and(|queue| queue.iter().any(|(_, event)| event.strong_count() != 0))
    }
    // Return every retained handle to the caller. The final destructor may
    // re-enter cancellation and must never run under the hosted writer lock.
    pub(super) fn read(&mut self, owner: u64, count: usize) -> Vec<Arc<T>> {
        let mut selected = Vec::new();
        let Some(mut queue) = self.readable.remove(&owner) else {
            return selected;
        };
        while selected.len() < count {
            let Some((&key, _)) = queue.first_key_value() else {
                break;
            };
            if let Some(event) = queue.remove(&key).unwrap().upgrade() {
                selected.push(event);
            }
        }
        if !queue.is_empty() {
            self.readable.insert(owner, queue);
        }
        selected
    }
    pub(super) fn cancel(&mut self, page: u64, owner: u64, key: u64) {
        if let Some((id, mut entries)) = self.pages.remove(&page) {
            if id == owner {
                entries.remove(&key);
            }
            if !entries.is_empty() {
                self.pages.insert(page, (id, entries));
            }
        }
        if let Some(mut queue) = self.readable.remove(&owner) {
            queue.remove(&key);
            if !queue.is_empty() {
                self.readable.insert(owner, queue);
            }
        }
    }
    pub(super) fn resolve(
        &mut self,
        start: u64,
        end: u64,
        owner: Option<u64>,
        wake: bool,
    ) -> Vec<Weak<T>> {
        let mut taken = Vec::new();
        let pages: Vec<_> = self
            .pages
            .range(start..end)
            .filter_map(|(&page, (id, _))| owner.is_none_or(|key| key == *id).then_some(page))
            .collect();
        for page in pages {
            let (id, entries) = self.pages.remove(&page).unwrap();
            let mut queue = self.readable.remove(&id).unwrap_or_default();
            for (sequence, event) in &entries {
                queue.remove(sequence);
                if wake {
                    taken.push(event.clone());
                }
            }
            if !queue.is_empty() {
                self.readable.insert(id, queue);
            }
            if !wake {
                self.pages.insert(page, (id, entries));
            }
        }
        taken
    }
}
