// SPDX-License-Identifier: GPL-3.0-or-later
//! A parent holds weak links to natural children. A debugger retains its
//! independent exit records until acknowledgment, even after a thread exits.
//! The caller serializes changes with consumption of this parent's events.
use alloc::{
    collections::{
        btree_map::{Entry, Range},
        BTreeMap,
    },
    sync::{Arc, Weak},
};

enum Link<T> {
    Natural(Weak<T>),
    Observed(Arc<T>),
}

pub struct Members<T> {
    links: BTreeMap<(u32, bool), Link<T>>,
    sweep_at: usize,
}

impl<T> Default for Members<T> {
    fn default() -> Self {
        Self {
            links: BTreeMap::new(),
            sweep_at: 32,
        }
    }
}

impl<T> Members<T> {
    pub fn attach(&mut self, id: u32, child: &Arc<T>) {
        // Automatic reaping may leave weak links without a waiter. Sweep
        // on growth, never on every wait or while polling a specific PID.
        if self.links.len() >= self.sweep_at {
            self.prune();
        }
        self.links
            .insert((id, false), Link::Natural(Arc::downgrade(child)));
    }

    /// A delayed detach cannot withdraw a newer incarnation of this PID.
    pub fn detach(&mut self, id: u32, child: &Arc<T>) {
        self.remove_original(id, child);
    }

    fn remove_original(&mut self, id: u32, child: &Arc<T>) -> Option<Link<T>> {
        let Entry::Occupied(entry) = self.links.entry((id, false)) else {
            return None;
        };
        let Link::Natural(weak) = entry.get() else {
            unreachable!()
        };
        core::ptr::eq(weak.as_ptr(), Arc::as_ptr(child)).then(|| entry.remove())
    }

    pub fn rekey(&mut self, previous: u32, id: u32, child: &Arc<T>) {
        if let Some(original) = self.remove_original(previous, child) {
            self.links.insert((id, false), original);
        }
    }

    pub fn observed(&self, id: u32) -> bool {
        self.links.contains_key(&(id, true))
    }

    /// The caller has checked for an existing observer in this transaction.
    pub fn observe(&mut self, id: u32, record: Arc<T>) {
        assert!(self
            .links
            .insert((id, true), Link::Observed(record))
            .is_none());
    }

    /// Drop the detached record only after leaving the parent guard.
    #[must_use]
    pub fn unobserve(&mut self, id: u32, record: &Weak<T>) -> Option<Arc<T>> {
        let Entry::Occupied(entry) = self.links.entry((id, true)) else {
            return None;
        };
        let Link::Observed(current) = entry.get() else {
            unreachable!()
        };
        if !core::ptr::eq(Arc::as_ptr(current), record.as_ptr()) {
            return None;
        }
        let Link::Observed(detached) = entry.remove() else {
            unreachable!()
        };
        Some(detached)
    }

    pub fn prune(&mut self) {
        self.links.retain(|_, link| match link {
            Link::Natural(w) => w.strong_count() != 0,
            Link::Observed(_) => true,
        });
        self.sweep_at = self.links.len().saturating_mul(2).max(32);
    }

    /// PID order with the natural child before its debugger record.
    pub fn iter(&self) -> Iter<'_, T> {
        Iter(Some(self.links.range(..)))
    }

    /// At most two records, in the same order as a full scan.
    pub fn for_pid(&self, id: u32) -> Iter<'_, T> {
        Iter(Some(self.links.range((id, false)..=(id, true))))
    }
}

// A selected child owns its reference independently. The caller may drop
// the parent guard on the successful return path before delivering wakes.
pub struct Iter<'a, T>(Option<Range<'a, (u32, bool), Link<T>>>);
impl<T> Iter<'_, T> {
    pub(super) fn empty() -> Self {
        Self(None)
    }
}
impl<T> Iterator for Iter<'_, T> {
    type Item = Arc<T>;
    fn next(&mut self) -> Option<Self::Item> {
        self.0.as_mut()?.find_map(|(_, link)| match link {
            Link::Natural(w) => w.upgrade(),
            Link::Observed(child) => Some(child.clone()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;
    #[test]
    fn wait_candidates_translate_specific_pids_and_preserve_group_scans() {
        use crate::{files::pid::descriptor::WaitKey, lifecycle::wait::Wait};
        let mut m = Members::default();
        let children: Vec<_> = (1..=1024).map(Arc::new).collect();
        for child in &children {
            m.attach(**child, child);
        }
        m.observe(1010, Arc::new(2000));
        let pid = Wait::parse(1, 95, [1, 10, 0, 4, 0, 0], |_| panic!()).unwrap();
        let specific = Wait::parse(1, 260, [10, 0, 0, 0, 0, 0], |_| panic!()).unwrap();
        for request in [pid, specific] {
            assert_eq!(request.candidates(&m, |_| None).count(), 0);
            let ids: Vec<_> = request
                .candidates(&m, |local| Some(1000 + local))
                .map(|v| *v)
                .collect();
            assert_eq!(ids, [1010, 2000]);
        }
        let fd = Wait::parse(1, 95, [3, 99, 0, 4, 0, 0], |_| {
            Ok((1010, WaitKey::fresh(), false))
        })
        .unwrap();
        assert_eq!(fd.candidates(&m, |_| panic!()).count(), 2);
        for (number, which) in [
            (260, 0),
            (260, u64::MAX),
            (260, (-10i32) as u64),
            (95, 0),
            (95, 2),
        ] {
            let request = Wait::parse(1, number, [which, 10, 0, 4, 0, 0], |_| panic!()).unwrap();
            assert_eq!(request.candidates(&m, |_| panic!()).count(), 1025);
        }
    }

    #[test]
    fn automatic_retirement_keeps_weak_links_bounded_without_waits() {
        let mut m = Members::default();
        let first = Arc::new(1);
        m.attach(1, &first);
        for id in 2..4096 {
            m.attach(id, &Arc::new(id));
        }
        assert!(m.links.len() <= 32);
        assert_eq!(m.iter().count(), 1);
        assert!(Arc::ptr_eq(&m.for_pid(1).next().unwrap(), &first));
    }

    #[test]
    fn observer_retention_and_removal_use_the_original_record() {
        let mut m = Members::default();
        let first = Arc::new(1);
        let original = Arc::new(2);
        let observer = Arc::downgrade(&original);
        m.observe(42, original);
        m.attach(42, &first);
        assert_eq!(m.iter().map(|c| *c).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(m.for_pid(42).map(|c| *c).collect::<Vec<_>>(), [1, 2]);
        drop(first);
        m.prune();
        assert_eq!(m.iter().count(), 1);
        let detached = m.unobserve(42, &observer).unwrap();
        assert_eq!(*detached, 2);
        m.observe(42, Arc::new(3));
        assert!(m.unobserve(42, &observer).is_none());
        assert!(m.observed(42));
        assert_eq!(*m.iter().next().unwrap(), 3);
        drop(detached);
        assert!(observer.upgrade().is_none());
    }

    #[test]
    fn stale_natural_child_cannot_remove_a_reused_pid() {
        let mut m = Members::default();
        let old = Arc::new(42);
        let new = Arc::new(42);
        m.attach(42, &old);
        m.attach(42, &new);
        m.rekey(42, 43, &old);
        m.detach(42, &old);
        assert_eq!(m.iter().count(), 1);
        assert!(Arc::ptr_eq(&m.iter().next().unwrap(), &new));
        m.detach(42, &new);
        assert_eq!(m.iter().count(), 0);
    }
}
