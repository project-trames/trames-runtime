// SPDX-License-Identifier: GPL-3.0-or-later
//! Cold object changes. Publishers never own or enter an address space.
use crate::{prelude::*, state::Catalog};
use alloc::sync::{Arc, Weak};

pub trait ChangeListener: Send + Sync {
    /// Enqueue work only. Called under the publishing object's mutation scope.
    fn changed(&self);
    fn changed_range(&self, _bytes: core::ops::Range<u64>) {
        self.changed();
    }
    fn resized(&self, old: u64, new: u64) {
        self.changed_range(old.min(new)..old.max(new));
    }
}

#[derive(Default)]
pub struct ChangeSource(Catalog<Vec<Weak<dyn ChangeListener>>>);

impl ChangeSource {
    /// Subscribe before sampling the object's generation. A concurrent change
    /// is either included in that sample or delivered to the new listener.
    pub fn subscribe(&self, listener: &Arc<dyn ChangeListener>) {
        self.0.edit(|listeners| {
            listeners.retain(|w| w.strong_count() != 0);
            listeners.push(Arc::downgrade(listener));
        });
    }

    pub fn notify(&self) {
        self.visit(|l| l.changed());
    }
    pub fn notify_range(&self, bytes: core::ops::Range<u64>) {
        if !bytes.is_empty() {
            self.visit(|l| l.changed_range(bytes.clone()));
        }
    }
    pub fn resized(&self, old: u64, new: u64) {
        if old != new {
            self.visit(|l| l.resized(old, new));
        }
    }
    fn visit(&self, f: impl Fn(&dyn ChangeListener)) {
        self.0.with_snapshot(|listeners| {
            for listener in listeners.iter().filter_map(Weak::upgrade) {
                f(&*listener);
            }
        });
    }
}
