// SPDX-License-Identifier: GPL-3.0-or-later
//! One publication domain per amd64 page-table root. Faults hold the leaf
//! shard before touching membership. Joined refresh drops the membership
//! lock before examining leaves. Only a hardware-quiescent join may harvest.
use super::{Access, RootRead, SharedTables, TablePage};
use parking_lot::RwLock;
use std::{
    ops::Range,
    sync::atomic::{AtomicBool, Ordering::Relaxed},
};
use trames_memory::{HardwareWriteFrame, HardwareWrites, MemoryError, Mm};

pub(super) struct Writers {
    present: AtomicBool,
    bindings: RwLock<HardwareWrites>,
}

impl Writers {
    pub(super) fn new() -> Self {
        Self {
            present: AtomicBool::new(false),
            bindings: RwLock::new(HardwareWrites::with_dirty_tracking()),
        }
    }
    pub(super) fn replace(&self, va: u64, token: Option<HardwareWriteFrame>) {
        if !self.present.load(Relaxed) && token.as_ref().is_none_or(|t| !t.needs_publication()) {
            return;
        }
        let mut writers = self.bindings.write();
        writers.replace(va, token);
        self.present.store(!writers.is_empty(), Relaxed);
    }
    pub(super) fn file_writers(&self) -> Option<parking_lot::RwLockReadGuard<'_, HardwareWrites>> {
        self.present
            .load(Relaxed)
            .then(|| self.bindings.read())
            .filter(|w| w.tracks_files())
    }
    pub(super) fn remove(&self, range: Range<u64>) {
        if self.present.load(Relaxed) {
            let mut writers = self.bindings.write();
            writers.remove_range(range);
            self.present.store(!writers.is_empty(), Relaxed);
        }
    }
}

impl<P: TablePage + Send + Sync> SharedTables<P> {
    /// Reconcile remaining write grants after sync_changes under joined mm
    /// custody. Return the previous membership and the affected subset sizes.
    pub fn refresh_writes(
        &self,
        memory: &RootRead<'_>,
        changes: Option<&[Range<u64>]>,
    ) -> Result<(usize, usize), MemoryError> {
        if !self.writers.present.load(Relaxed) {
            return Ok((0, 0));
        }
        let (total, addresses) = {
            let writers = self.writers.bindings.read();
            let total = writers.addresses().len();
            (total, writers.refresh_addresses(changes))
        };
        for &va in &addresses {
            let token = if self.lock(va).satisfies(va, Access::Write) {
                Some(memory.hardware_write_frame(va)?)
            } else {
                None
            };
            self.writers.replace(va, token);
        }
        Ok((total, addresses.len()))
    }

    /// Maintain observable versions at CPU exits. Persistence of direct,
    /// versioned pages is deferred to the hardware dirty-bit harvest.
    pub fn publish_writes(&self, memory: &Mm) -> Result<(), MemoryError> {
        if !self.writers.present.load(Relaxed) {
            memory.mark_private_writes();
            return Ok(());
        }
        self.writers.bindings.read().publish(memory)
    }

    /// Only at the original mm's join, with no live CPU installers.
    /// Clearing D advances the same mandatory pre-entry TLB generation as
    /// revocation, including for dormant vCPUs on a later root switch.
    /// Return whether the harvested grants may alias one physical page.
    pub fn harvest_writes(&self, mark: &mut dyn FnMut(u64)) -> bool {
        if !self.writers.present.load(Relaxed) {
            return false;
        }
        let writers = self.writers.bindings.read();
        self.harvest_dirty(writers.tracked_chunks(), &mut |va| {
            writers.record_dirty(va, mark)
        });
        writers.has_write_aliases()
    }

    /// Cold diagnostics only. Count registered publications and tracked chunks.
    pub fn writer_counts(&self) -> (usize, usize) {
        let writers = self.writers.bindings.read();
        let count = writers.addresses().len();
        let chunks = writers.tracked_chunks().count();
        (count, chunks)
    }
}
