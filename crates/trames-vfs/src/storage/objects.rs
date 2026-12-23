// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-store journal ownership and the identity indexes shared with file close.
use crate::{
    operation::{Claim, Exclusive},
    Result,
};
use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use core::ops::{Deref, DerefMut};
use trames_shared::{
    collections::CatalogMap,
    state::{Catalog, Slot},
};

pub(super) struct Checkpoint<T> {
    gate: Exclusive,
    state: Slot<Option<T>>,
}
impl<T> Default for Checkpoint<T> {
    fn default() -> Self {
        Self {
            gate: Default::default(),
            state: Default::default(),
        }
    }
}
pub(super) struct Transaction<'a, T> {
    checkpoint: &'a Checkpoint<T>,
    value: Option<T>,
    _claim: Option<Claim<'a>>,
}
impl<T> Deref for Transaction<'_, T> {
    type Target = Option<T>;
    fn deref(&self) -> &Self::Target {
        &self.value
    }
}
impl<T> DerefMut for Transaction<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.value
    }
}
impl<T> Drop for Transaction<'_, T> {
    fn drop(&mut self) {
        // Publish before the claim drains final close and notifies waiters.
        let previous = self.checkpoint.state.replace(self.value.take());
        debug_assert!(previous.is_none());
    }
}
impl<T> Checkpoint<T> {
    pub(super) fn acquire(&self) -> Result<Transaction<'_, T>> {
        let claim = self.gate.for_caller()?;
        Ok(Transaction {
            checkpoint: self,
            value: self.state.replace(None),
            _claim: Some(claim),
        })
    }
}
impl<T: Send + 'static> Checkpoint<T> {
    pub(super) fn finish(
        self: &Arc<Self>,
        close: impl FnOnce(&mut Option<T>) + Send + Sync + 'static,
    ) {
        let checkpoint = self.clone();
        self.gate.finish(move || {
            // finish already owns the gate, including when invoked by the
            // previous transaction's destructor. Never acquire it recursively.
            let mut transaction = Transaction {
                checkpoint: &checkpoint,
                value: checkpoint.state.replace(None),
                _claim: None,
            };
            close(&mut transaction);
        });
    }
}

pub(super) struct Objects<F> {
    live: Catalog<CatalogMap<u64, Weak<F>>>,
    retired: Catalog<CatalogMap<u64, ()>>,
}
impl<F> Default for Objects<F> {
    fn default() -> Self {
        Self {
            live: Default::default(),
            retired: Default::default(),
        }
    }
}
impl<F> Objects<F> {
    pub(super) fn register(&self, ino: u64, file: &Arc<F>) {
        self.live
            .edit(|files| files.insert(ino, Arc::downgrade(file)));
    }
    pub(super) fn files(&self) -> Vec<Arc<F>> {
        let (files, dead) = self.live.inspect(|map| {
            let mut files = Vec::with_capacity(map.len());
            let mut dead = Vec::new();
            for (ino, file) in map.iter() {
                match file.upgrade() {
                    Some(file) => files.push(file),
                    None => dead.push(*ino),
                }
            }
            (files, dead)
        });
        if !dead.is_empty() {
            self.live.edit(|map| {
                for ino in &dead {
                    // A failed creation may already have been retried.
                    if map.get(ino).is_some_and(|file| file.strong_count() == 0) {
                        map.remove(ino);
                    }
                }
            });
        }
        files
    }
    pub(super) fn retire(&self, ino: u64) {
        self.retired.edit(|map| map.insert(ino, ()));
    }
    pub(super) fn pending(&self) -> bool {
        self.retired.inspect(|map| !map.is_empty())
    }
    pub(super) fn contains(&self, ino: u64) -> bool {
        self.retired.inspect(|map| map.contains_key(&ino))
    }
    /// Consumers own the store checkpoint. Producers may still retire other
    /// inodes during host I/O. Never replay I/O inside an optimistic edit.
    pub(super) fn reclaim(&self, ino: u64, remove: impl FnOnce(u64) -> Result<()>) -> Result<()> {
        if self.contains(ino) {
            remove(ino)?;
            self.retired.edit(|map| map.remove(&ino));
        }
        Ok(())
    }
    pub(super) fn sweep(&self, mut remove: impl FnMut(u64) -> Result<()>) -> Result<()> {
        if !self.pending() {
            return Ok(());
        }
        self.retired.with_snapshot(|map| {
            for ino in map.keys() {
                self.reclaim(*ino, &mut remove)?;
            }
            Ok(())
        })
    }
}
