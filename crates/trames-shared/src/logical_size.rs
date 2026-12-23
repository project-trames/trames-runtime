// SPDX-License-Identifier: GPL-3.0-or-later
//! Live scalar dependencies for retained inode/backing identities. Byte access
//! never takes these binding/observer locks; only real size or source changes do.
use crate::prelude::*;
use crate::{
    state::{Catalog, Slot},
    Published,
};
use alloc::{sync::Arc, sync::Weak};
use core::{sync::atomic::AtomicU64, sync::atomic::Ordering};

#[derive(Clone)]
pub struct LogicalSize(Arc<Value>);
struct Value {
    value: AtomicU64,
    revision: AtomicU64,
    parent: Slot<Option<Parent>>,
    followers: Catalog<Vec<Weak<Value>>>,
    changed: Published<fn()>,
    listeners: Published<crate::ChangeSource>,
}
struct Parent {
    source: LogicalSize,
    revision: u64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SizeCycle;
impl core::fmt::Display for SizeCycle {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("cyclic size dependency")
    }
}
impl core::error::Error for SizeCycle {}
impl LogicalSize {
    pub fn new(value: u64) -> Self {
        Self(Arc::new(Value {
            value: AtomicU64::new(value),
            revision: AtomicU64::new(0),
            parent: Slot::default(),
            followers: Catalog::default(),
            changed: Published::new(),
            listeners: Published::new(),
        }))
    }
    pub fn load(&self, order: Ordering) -> u64 {
        self.0.value.load(order)
    }
    pub fn changes(&self) -> &crate::ChangeSource {
        self.0.listeners.get_or_publish(Default::default)
    }
    pub fn revision(&self) -> u64 {
        self.0.revision.load(Ordering::Relaxed)
    }
    /// The notification must be bounded, nonblocking, and must not reenter the
    /// owning file/inode. VFS uses only its existing backing-generation counter.
    pub fn on_change(&self, changed: fn()) {
        self.0.changed.get_or_publish(|| changed);
    }
    /// Publish under the resource's existing mutation ownership. Scalar values
    /// are not a second byte-publication or ordinary-load memory barrier.
    pub fn store(&self, value: u64, order: Ordering) {
        let (old, previous) = self.0.parent.with(|parent| {
            let old = parent.take();
            let previous = self.load(Ordering::Relaxed);
            if old.is_some() || previous != value {
                self.0.value.store(value, order);
            }
            (old, previous)
        });
        if let Some(old) = old {
            old.source.remove(Arc::as_ptr(&self.0));
            self.notify(None);
        } else if previous != value {
            self.notify(Some((previous, value)));
        }
    }
    /// Retain a live source, including after an overlay changes its storage
    /// representation. Binding changes use the caller's existing acyclic source
    /// graph ownership; no global graph lock or resource thread is introduced.
    pub fn follow(&self, source: &Self) -> Result<(), SizeCycle> {
        // Metadata-only inode writes retain the same source. Its synchronous
        // notifications already maintain this value; do not traverse/register
        // the dependency graph again for those writes.
        if self.0.parent.with(|parent| {
            parent
                .as_ref()
                .is_some_and(|p| Arc::ptr_eq(&p.source.0, &source.0))
        }) {
            return Ok(());
        }
        let mut ancestor = Some(source.clone());
        while let Some(node) = ancestor {
            if Arc::ptr_eq(&self.0, &node.0) {
                return Err(SizeCycle);
            }
            ancestor = node
                .0
                .parent
                .with(|parent| parent.as_ref().map(|p| p.source.clone()));
        }
        // Register before taking the deciding snapshot. If an update wins
        // before binding it is included in the snapshot. A later refresh
        // observes the new binding under the same parent slot.
        source.0.followers.edit(|followers| {
            followers.retain(|w| w.strong_count() != 0 && w.as_ptr() != Arc::as_ptr(&self.0));
            followers.push(Arc::downgrade(&self.0));
        });
        let old = self.0.parent.with(|parent| {
            let revision = source.0.revision.load(Ordering::Acquire);
            let old = parent.replace(Parent {
                source: source.clone(),
                revision,
            });
            self.0
                .value
                .store(source.load(Ordering::Relaxed), Ordering::Relaxed);
            old
        });
        if let Some(old) = old.filter(|p| !Arc::ptr_eq(&p.source.0, &source.0)) {
            old.source.remove(Arc::as_ptr(&self.0));
        }
        self.notify(None);
        Ok(())
    }
    fn remove(&self, target: *const Value) {
        self.0
            .followers
            .edit(|followers| followers.retain(|w| w.as_ptr() != target && w.strong_count() != 0));
    }
    fn refresh(&self, source: &Self, resize: bool) {
        let changed = self.0.parent.with(|parent| {
            let Some(bound) = parent
                .as_mut()
                .filter(|p| Arc::ptr_eq(&p.source.0, &source.0))
            else {
                return None;
            };
            let revision = source.0.revision.load(Ordering::Acquire);
            if revision == bound.revision {
                return None;
            }
            bound.revision = revision;
            let value = source.load(Ordering::Relaxed);
            let previous = self.0.value.swap(value, Ordering::Relaxed);
            Some((previous, value))
        });
        if let Some(pair) = changed {
            self.notify(resize.then_some(pair));
        }
    }
    fn notify(&self, resize: Option<(u64, u64)>) {
        // A new follower sampling this revision must also see its length.
        // Ordinary size reads and the external revision query stay relaxed.
        self.0.revision.fetch_add(1, Ordering::Release);
        if let Some(listeners) = self.0.listeners.get() {
            if let Some((old, new)) = resize {
                listeners.resized(old, new);
            } else {
                listeners.notify();
            }
        }
        if let Some(changed) = self.0.changed.get() {
            changed();
        }
        // A refreshing child may publish its own change or remove itself.
        self.0.followers.with_snapshot(|followers| {
            for follower in followers.iter().filter_map(Weak::upgrade) {
                Self(follower).refresh(self, resize.is_some());
            }
        });
    }
}
impl Drop for Value {
    fn drop(&mut self) {
        if let Some(parent) = self.parent.replace(None) {
            parent.source.remove(self as *const Self);
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::sync::Barrier;

    #[test]
    fn retained_sources_propagate_rebind_and_reject_cycles() {
        let source = LogicalSize::new(12);
        let inode = LogicalSize::new(0);
        let projection = LogicalSize::new(0);
        inode.follow(&source).unwrap();
        projection.follow(&inode).unwrap();
        assert_eq!(projection.load(Ordering::Relaxed), 12);
        assert_eq!(source.follow(&projection), Err(SizeCycle));
        source.store(37, Ordering::Relaxed);
        assert_eq!(projection.load(Ordering::Relaxed), 37);
        let replacement = LogicalSize::new(9);
        inode.follow(&replacement).unwrap();
        source.store(100, Ordering::Relaxed);
        inode.refresh(&source, false); // An already captured old-source notification.
        assert_eq!(projection.load(Ordering::Relaxed), 9);
        replacement.store(21, Ordering::Relaxed);
        assert_eq!(projection.load(Ordering::Relaxed), 21);
        inode.store(5, Ordering::Relaxed);
        replacement.store(200, Ordering::Relaxed);
        assert_eq!(projection.load(Ordering::Relaxed), 5);
    }

    #[test]
    fn ordinary_reads_do_not_take_binding_or_follower_locks() {
        let source = LogicalSize::new(7);
        let inode = LogicalSize::new(0);
        inode.follow(&source).unwrap();
        inode.0.followers.inspect(|_| {
            inode.0.parent.with(|_| {
                assert_eq!(inode.load(Ordering::Relaxed), 7);
                assert_ne!(inode.revision(), 0);
            })
        });
    }

    #[test]
    fn dropping_observers_unregisters_and_releases_retained_sources() {
        let source = LogicalSize::new(7);
        let weak = Arc::downgrade(&source.0);
        let inode = LogicalSize::new(0);
        inode.follow(&source).unwrap();
        assert_eq!(source.0.followers.inspect(Vec::len), 1);
        drop(inode);
        assert!(source.0.followers.inspect(Vec::is_empty));
        let inode = LogicalSize::new(0);
        inode.follow(&source).unwrap();
        drop(source);
        assert!(weak.upgrade().is_some());
        drop(inode);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn concurrent_observers_survive_registration_and_remove_only_their_own_binding() {
        let source = LogicalSize::new(7);
        let observers: Vec<_> = (0..32).map(|_| LogicalSize::new(0)).collect();
        let barrier = Barrier::new(observers.len());
        std::thread::scope(|scope| {
            for observer in &observers {
                scope.spawn(|| {
                    barrier.wait();
                    observer.follow(&source).unwrap();
                    observer.follow(&source).unwrap();
                });
            }
        });
        assert_eq!(source.0.followers.inspect(Vec::len), observers.len());
        source.store(61, Ordering::Relaxed);
        assert!(observers.iter().all(|o| o.load(Ordering::Relaxed) == 61));
        std::thread::scope(|scope| {
            for (index, observer) in observers.iter().enumerate() {
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    if index % 2 == 0 {
                        observer.store(23, Ordering::Relaxed);
                    }
                });
            }
        });
        assert_eq!(source.0.followers.inspect(Vec::len), observers.len() / 2);
        source.store(83, Ordering::Relaxed);
        for (index, observer) in observers.iter().enumerate() {
            assert_eq!(
                observer.load(Ordering::Relaxed),
                if index % 2 == 0 { 23 } else { 83 }
            );
        }
        drop(observers);
        assert!(source.0.followers.inspect(Vec::is_empty));
    }

    #[test]
    fn concurrent_source_changes_and_registration_do_not_lose_the_last_size() {
        let source = LogicalSize::new(0);
        let other = LogicalSize::new(99);
        let inode = LogicalSize::new(0);
        let projection = LogicalSize::new(0);
        projection.follow(&inode).unwrap();
        let barrier = Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for value in 1..=2000 {
                    barrier.wait();
                    source.store(value, Ordering::Relaxed);
                    barrier.wait();
                    barrier.wait();
                }
            });
            for value in 1..=2000 {
                inode.follow(&other).unwrap();
                barrier.wait();
                inode.follow(&source).unwrap();
                barrier.wait();
                assert_eq!(projection.load(Ordering::Relaxed), value);
                barrier.wait();
            }
        });
    }
}
