// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{parallel::View, HardwareWriteFrame, MemoryError};
use std::{
    collections::{BTreeMap, HashMap},
    ops::Range,
    sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        Arc, OnceLock,
    },
};

/// One entry per writing address space, shared by all writable aliases of
/// these bytes. Only version observers and binding edits visit this list.
#[derive(Default, Debug)]
pub(crate) struct PageWriters(parking_lot::RwLock<Writers>);
#[derive(Default, Debug)]
struct Writers {
    retired: u64,
    live: Vec<Writer>,
}
#[derive(Debug)]
struct Writer {
    clock: Arc<AtomicU64>,
    start: u64,
    aliases: usize,
}
impl Writer {
    fn delta(&self) -> u64 {
        self.clock.load(Relaxed).wrapping_sub(self.start)
    }
}
impl PageWriters {
    fn bind(&self, clock: &Arc<AtomicU64>) {
        let mut writers = self.0.write();
        if let Some(w) = writers
            .live
            .iter_mut()
            .find(|w| Arc::ptr_eq(&w.clock, clock))
        {
            w.aliases += 1;
        } else {
            writers.live.push(Writer {
                clock: clock.clone(),
                start: clock.load(Relaxed),
                aliases: 1,
            });
        }
    }
    fn unbind(&self, clock: &Arc<AtomicU64>) {
        let mut writers = self.0.write();
        let i = writers
            .live
            .iter()
            .position(|w| Arc::ptr_eq(&w.clock, clock))
            .expect("registered writer");
        writers.live[i].aliases -= 1;
        if writers.live[i].aliases == 0 {
            let w = writers.live.swap_remove(i);
            writers.retired = writers.retired.wrapping_add(w.delta());
        }
    }
    pub(crate) fn revision(&self) -> u64 {
        let writers = self.0.read();
        writers
            .live
            .iter()
            .fold(writers.retired, |v, w| v.wrapping_add(w.delta()))
    }
}

/// Publication is serialized against edits by the backend's binding lock.
/// Remember additions since the last published set so faulting in N pages
/// one at a time doesn't rescan the growing set N times. Removals leave
/// earlier dirty obligations intact until the original mm joins.
#[derive(Default)]
struct Batch {
    clock: Arc<AtomicU64>,
    count: usize,
    previous: u64,
    stamp: OnceLock<u64>,
    added: Vec<u64>,
}
impl Batch {
    fn change(&mut self) {
        if let Some(stamp) = self.stamp.take() {
            self.previous = stamp;
            self.added.clear();
        }
    }
}

/// Current writable bindings, with the same joined-epoch publication contract
/// as native execution. Backend object locks serialize binding edits; publication
/// takes the same object's read lock while shared page tables may be active.
/// Tokens/epochs retain metadata, never the physical guest allocation.
#[derive(Default)]
pub struct HardwareWrites {
    bindings: BTreeMap<u64, HardwareWriteFrame>,
    words: HashMap<usize, u64>,
    batch: Batch,
    // Sparse groups of 512 4K pages. Only backends harvesting guest PTEs
    // maintain this index. No frame or RAM ownership is retained here.
    tracked: Option<BTreeMap<u64, [u64; 8]>>,
    #[cfg(test)]
    regroupings: usize,
    epochs: HashMap<usize, (usize, Arc<std::sync::atomic::AtomicU64>)>,
}
impl Drop for HardwareWrites {
    fn drop(&mut self) {
        for writers in self.bindings.values().filter_map(|w| w.writers.as_ref()) {
            writers.unbind(&self.batch.clock);
        }
    }
}
impl HardwareWrites {
    /// The owning ExecutionState must harvest this set before each commit.
    /// Only direct versioned shared writers use the backend dirty bits.
    pub fn with_dirty_tracking() -> Self {
        let mut writes = Self::default();
        writes.tracked = Some(BTreeMap::new());
        writes
    }
    pub fn tracked_chunks(&self) -> impl Iterator<Item = (u64, &[u64; 8])> {
        self.tracked
            .iter()
            .flat_map(|m| m.iter().map(|(&base, mask)| (base, mask)))
    }
    pub fn addresses(&self) -> impl ExactSizeIterator<Item = u64> + '_ {
        self.bindings.keys().copied()
    }
    /// Use the same normalized journal as the hardware leaf reconciliation.
    /// Collect before locking table shards. None is a full revalidation, while
    /// an empty delta (e.g. anonymous adoption) leaves all bindings in place.
    pub fn refresh_addresses(&self, changes: Option<&[Range<u64>]>) -> Vec<u64> {
        match changes {
            None => self.addresses().collect(),
            Some(ranges) => ranges
                .iter()
                .filter(|r| !r.is_empty())
                .flat_map(|r| self.bindings.range(r.clone()).map(|(&va, _)| va))
                .collect(),
        }
    }
    /// Withdraw through replace so writer clocks, epochs and dirty work follow
    /// exactly the same lifetime as on a single page fault.
    pub fn remove_range(&mut self, range: Range<u64>) {
        for va in self.refresh_addresses(Some(std::slice::from_ref(&range))) {
            self.replace(va, None);
        }
    }
    pub fn is_empty(&self) -> bool {
        self.bindings.is_empty()
    }
    pub fn replace(&mut self, va: u64, write: Option<HardwareWriteFrame>) {
        // Ordinary canonical RAM only needs the epoch's private-dirty bit.
        // Keep its original compact Page layout; retain tokens solely for
        // providers/code/allocation epochs that actually need publication.
        let write = write.filter(HardwareWriteFrame::needs_publication);
        // A joined snapshot can refresh a token without changing either
        // publication membership. Keep the exact new checked token, but avoid
        // removing/reinserting three trees and dropping/recreating epoch owners.
        if let Some(new) = write.as_ref() {
            if let Some(old) = self.bindings.get_mut(&va) {
                let same_epoch = match (old.publication_epoch(), new.publication_epoch()) {
                    (None, None) => true,
                    (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                    _ => false,
                };
                let same_writers = match (&old.writers, &new.writers) {
                    (None, None) => true,
                    (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                    _ => false,
                };
                if same_epoch && same_writers && old.publication_word() == new.publication_word() {
                    *old = write.expect("present replacement");
                    return;
                }
            }
        }
        let previous = self.bindings.remove(&va);
        if let Some(tracked) = &mut self.tracked {
            let old = previous.as_ref().is_some_and(|t| t.writers.is_some());
            let new = write.as_ref().is_some_and(|t| t.writers.is_some());
            if old != new {
                let base = va & !0x1f_ffff;
                let index = ((va >> 12) & 511) as usize;
                let words = tracked.entry(base).or_default();
                let bit = 1 << (index % 64);
                if new {
                    words[index / 64] |= bit;
                } else {
                    words[index / 64] &= !bit;
                    if words.iter().all(|&word| word == 0) {
                        tracked.remove(&base);
                    }
                }
            }
        }
        if let Some(writers) = previous.as_ref().and_then(|w| w.writers.as_ref()) {
            self.batch.change();
            writers.unbind(&self.batch.clock);
            self.batch.count -= 1;
            if self.batch.count == 0 {
                self.batch.added.clear();
            }
        }
        if let Some(writers) = write.as_ref().and_then(|w| w.writers.as_ref()) {
            self.batch.change();
            writers.bind(&self.batch.clock);
            self.batch.count += 1;
            if self.tracked.is_none() {
                self.batch.added.push(va);
            }
        }
        self.track(
            previous.as_ref().filter(|w| w.writers.is_none()),
            write.as_ref().filter(|w| w.writers.is_none()),
        );
        if let Some(write) = write {
            self.bindings.insert(va, write);
        }
    }
    fn track(&mut self, old: Option<&HardwareWriteFrame>, new: Option<&HardwareWriteFrame>) {
        #[cfg(test)]
        {
            self.regroupings += 1;
        }
        if let Some(epoch) = old.and_then(|write| write.publication_epoch()) {
            let key = Arc::as_ptr(epoch) as usize;
            let entry = self.epochs.get_mut(&key).expect("tracked allocation epoch");
            entry.0 -= 1;
            if entry.0 == 0 {
                self.epochs.remove(&key);
            }
        }
        if let Some(epoch) = new.and_then(|write| write.publication_epoch()) {
            self.epochs
                .entry(Arc::as_ptr(epoch) as usize)
                .or_insert_with(|| (0, epoch.clone()))
                .0 += 1;
        }
        if let Some((word, bit)) = old.and_then(|write| write.publication_word()) {
            let bits = self.words.get_mut(&word).expect("tracked publication word");
            *bits &= !bit;
            if *bits == 0 {
                self.words.remove(&word);
            }
        }
        if let Some((word, bit)) = new.and_then(|write| write.publication_word()) {
            *self.words.entry(word).or_default() |= bit;
        }
    }
    pub fn publish(&self, memory: &View) -> std::result::Result<(), MemoryError> {
        memory.mark_hardware_private_writes();
        let batch = &self.batch;
        if batch.count != 0 {
            // Keep cross-mm version observers conservative even when the
            // persistence journal is driven by hardware dirty bits.
            batch.clock.fetch_add(1, Relaxed);
        }
        if batch.count != 0 && self.tracked.is_none() {
            let stamp = *batch.stamp.get_or_init(crate::new_backing_identity);
            let seen = memory.hardware_batch_stamp();
            if seen != stamp {
                if seen != 0 && seen == batch.previous {
                    for va in &batch.added {
                        if let Some(token) = self.bindings.get(va).filter(|t| t.writers.is_some()) {
                            memory.arm_hardware_write(token)?;
                        }
                    }
                } else {
                    for token in self.bindings.values().filter(|t| t.writers.is_some()) {
                        memory.arm_hardware_write(token)?;
                    }
                }
                memory.set_hardware_batch_stamp(stamp);
            }
        }
        // Private canonical RAM still needs the joined dirty bit above, even
        // when no provider/code binding needs per-page publication.
        if self.words.is_empty() && self.epochs.is_empty() {
            return Ok(());
        }
        for (_, epoch) in self.epochs.values() {
            epoch.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        for (&word, &bits) in &self.words {
            memory.mark_hardware_write_word(word, bits)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{parallel::Registry, Memory};
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    #[test]
    fn sparse_refresh_and_withdraw_preserve_unrelated_membership() {
        let mut writes = HardwareWrites::default();
        let epoch = Arc::new(AtomicU64::new(0));
        let key = Arc::as_ptr(&epoch) as usize;
        for root in 0..4096 {
            let base = (root as u64 + 1) * 4096;
            writes.replace(
                base,
                Some(HardwareWriteFrame {
                    vm: 1,
                    base,
                    root,
                    storage: base,
                    publication: false,
                    writers: None,
                    epoch: Some(epoch.clone()),
                }),
            );
        }
        assert_eq!(writes.refresh_addresses(None).len(), 4096);
        assert!(writes.refresh_addresses(Some(&[])).is_empty());
        assert_eq!(
            writes.refresh_addresses(Some(&[0..4096, 8192..12288, 1 << 40..1 << 48])),
            [8192]
        );
        writes.remove_range(8192..16384);
        assert_eq!(writes.epochs[&key].0, 4094);
        assert_eq!(
            writes.refresh_addresses(Some(std::slice::from_ref(&(0..20480)))),
            [4096, 16384]
        );
        writes.remove_range(0..u64::MAX);
        assert!(writes.is_empty() && writes.epochs.is_empty());
    }

    #[test]
    fn repeated_token_refresh_keeps_groups_but_changed_epoch_is_replaced() {
        let mut memory = Memory::default();
        let mut revisions = Vec::new();
        for address in [0x1000, 0x2000] {
            let file = trames_shared::SharedFile::anonymous().unwrap();
            file.set_len(4096).unwrap();
            let revision = Arc::new(AtomicU64::new(0));
            let mapping =
                unsafe { crate::SharedMapping::from_shared_file(file.map(0, 4096).unwrap()) }
                    .with_external_revision(revision.clone());
            memory.map(address, 4096, crate::Permissions::RW).unwrap();
            memory.import_mapping(address, 4096, mapping).unwrap();
            memory.write_array(address, [0u8]).unwrap();
            revisions.push(revision);
        }
        memory.prepare_hardware().unwrap();
        let mut registry = Registry::default();
        registry.use_hardware();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        let before = [revisions[0].load(Relaxed), revisions[1].load(Relaxed)];
        let one = view.hardware_write_frame(0x1000).unwrap();
        let two = view.hardware_write_frame(0x2000).unwrap();
        let mut writes = HardwareWrites::default();
        writes.replace(0x1000, Some(one.clone()));
        for _ in 0..10000 {
            writes.replace(0x1000, Some(one.clone()));
        }
        assert_eq!(
            writes.regroupings, 1,
            "stable publication membership must not rebuild trees"
        );
        assert_eq!(writes.epochs.len(), 1);
        writes.publish(&view).unwrap();
        assert_eq!(revisions[0].load(Relaxed), before[0] + 1);
        assert_eq!(revisions[1].load(Relaxed), before[1]);
        writes.replace(0x1000, Some(two));
        writes.publish(&view).unwrap();
        assert_eq!(revisions[0].load(Relaxed), before[0] + 1);
        assert_eq!(revisions[1].load(Relaxed), before[1] + 1);
        writes.replace(0x1000, None);
        writes.publish(&view).unwrap();
        assert_eq!(revisions[1].load(Relaxed), before[1] + 1);
        assert!(writes.epochs.is_empty());
    }
}
