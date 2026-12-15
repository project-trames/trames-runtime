// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{parallel::View, HardwareWriteFrame, MemoryError};
use alloc::{collections::BTreeMap, sync::Arc, sync::Weak};
use core::{ops::Range, sync::atomic::AtomicU64, sync::atomic::Ordering::Relaxed};
use trames_execution::memory::dirty::DirtyPages;
use trames_shared::collections::HashMap;
use trames_shared::prelude::*;
use trames_shared::Published;

/// One entry per writing address space, shared by all writable aliases of
/// these bytes. Only version observers and binding edits visit this list.
#[derive(Default, Debug)]
pub(crate) struct PageWriters(parking_lot::RwLock<Writers>);
#[derive(Default, Debug)]
struct Writers {
    retired: u64,
    live: Vec<Writer>,
}
// Only conservative (non-PTE) backends build this cache. The original
// backend lock excludes membership changes during publication. Concurrent
// publishers may race to validate, but never replay a different schema.
#[derive(Debug)]
struct Replay {
    stamp: u64,
    schema: (u64, u64),
    journal: Weak<DirtyPages>,
    words: Box<[(usize, u64)]>,
}
#[derive(Default, Debug)]
struct Clock {
    sequence: AtomicU64,
    replay: parking_lot::RwLock<Option<Replay>>,
}

#[derive(Debug)]
struct Writer {
    clock: Arc<Clock>,
    // When only one alias remains, recover its root without a per-page set.
    root_xor: usize,
    start: u64,
    aliases: usize,
}
impl Writer {
    fn delta(&self) -> u64 {
        self.clock.sequence.load(Relaxed).wrapping_sub(self.start)
    }
}
impl PageWriters {
    fn bind(&self, clock: &Arc<Clock>, root: usize) {
        let mut writers = self.0.write();
        if let Some(w) = writers
            .live
            .iter_mut()
            .find(|w| Arc::ptr_eq(&w.clock, clock))
        {
            w.aliases += 1;
            w.root_xor ^= root;
        } else {
            writers.live.push(Writer {
                clock: clock.clone(),
                start: clock.sequence.load(Relaxed),
                root_xor: root,
                aliases: 1,
            });
        }
    }
    fn unbind(&self, clock: &Arc<Clock>, root: usize) {
        let mut writers = self.0.write();
        let i = writers
            .live
            .iter()
            .position(|w| Arc::ptr_eq(&w.clock, clock))
            .expect("registered writer");
        writers.live[i].aliases -= 1;
        writers.live[i].root_xor ^= root;
        if writers.live[i].aliases == 0 {
            let w = writers.live.swap_remove(i);
            writers.retired = writers.retired.wrapping_add(w.delta());
        }
    }
    /// smaps can be queried through another mm sharing the same physical
    /// page. A packed replay updates only the originating mm's journal.
    pub(crate) fn pending(&self) -> bool {
        self.0.read().live.iter().any(|writer| {
            if writer.aliases != 1 {
                return false;
            }
            let replay = writer.clock.replay.read();
            replay
                .as_ref()
                .and_then(|r| r.journal.upgrade())
                .is_some_and(|journal| {
                    writer.root_xor / 64 < journal.word_count() && journal.armed(writer.root_xor)
                })
        })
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
    clock: Arc<Clock>,
    count: usize,
    previous: u64,
    stamp: Published<u64>,
    added: Vec<u64>,
}
impl Batch {
    fn change(&mut self) {
        if let Some(stamp) = self.stamp.take() {
            // No old root may be observed through a replacement binding.
            // This lock is released before any physical writer is edited.
            self.clock.replay.write().take();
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
    pub(crate) replayed_words: core::sync::atomic::AtomicUsize,
    #[cfg(test)]
    pub(crate) force_scalar: bool,
    #[cfg(test)]
    regroupings: usize,
    epochs: HashMap<usize, (usize, Arc<core::sync::atomic::AtomicU64>)>,
}
impl Drop for HardwareWrites {
    fn drop(&mut self) {
        for token in self.bindings.values() {
            if let Some(writers) = &token.writers {
                writers.unbind(&self.batch.clock, token.root);
            }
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
        for va in self.refresh_addresses(Some(core::slice::from_ref(&range))) {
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
                if same_epoch
                    && same_writers
                    && old.publication_word() == new.publication_word()
                    && (old.writers.is_none()
                        || (old.vm, old.base, old.storage) == (new.vm, new.base, new.storage))
                {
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
        if let Some(HardwareWriteFrame {
            writers: Some(writers),
            root,
            ..
        }) = &previous
        {
            self.batch.change();
            writers.unbind(&self.batch.clock, *root);
            self.batch.count -= 1;
            if self.batch.count == 0 {
                self.batch.added.clear();
            }
        }
        if let Some(HardwareWriteFrame {
            writers: Some(writers),
            root,
            ..
        }) = &write
        {
            self.batch.change();
            writers.bind(&self.batch.clock, *root);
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
    fn arm_batch(&self, memory: &View, stamp: u64) -> Result<(), MemoryError> {
        let journal = memory.hardware_journal();
        let schema = memory.hardware_publication().identity();
        // Aliased mappings also need their shared physical dirty mask.
        let pack = self.batch.count >= 8 && !memory.hardware_aliases();
        #[cfg(test)]
        let pack = pack && !self.force_scalar;
        if pack {
            let cached = self.batch.clock.replay.read();
            if let Some(previous) = cached.as_ref().filter(|r| {
                r.stamp == stamp && r.schema == schema && r.journal.as_ptr() == Arc::as_ptr(journal)
            }) {
                #[cfg(test)]
                self.replayed_words.fetch_add(previous.words.len(), Relaxed);
                for &(word, bits) in &previous.words {
                    journal.arm_word(word, bits);
                }
                return Ok(());
            }
        }

        // Validate the exact token/frame pairs before caching root slots.
        // Keep accepted prefixes armed if a later token is stale.
        let mut words = Vec::<(usize, u64)>::new();
        for token in self.bindings.values().filter(|t| t.writers.is_some()) {
            memory.arm_hardware_write(token)?;
            if pack {
                let word = token.root / 64;
                let bit = 1 << (token.root % 64);
                match words.last_mut() {
                    Some((index, mask)) if *index == word => *mask |= bit,
                    _ => words.push((word, bit)),
                }
            }
        }
        if pack {
            *self.batch.clock.replay.write() = Some(Replay {
                stamp,
                schema,
                journal: Arc::downgrade(journal),
                words: words.into_boxed_slice(),
            });
        }
        Ok(())
    }
    pub fn publish(&self, memory: &View) -> core::result::Result<(), MemoryError> {
        memory.mark_hardware_private_writes();
        let batch = &self.batch;
        if batch.count != 0 {
            // Keep cross-mm version observers conservative even when the
            // persistence journal is driven by hardware dirty bits.
            batch.clock.sequence.fetch_add(1, Relaxed);
        }
        if batch.count != 0 && self.tracked.is_none() {
            let stamp = *batch.stamp.get_or_publish(crate::new_backing_identity);
            let seen = memory.hardware_journal().stamp();
            if seen != stamp {
                if seen != 0 && seen == batch.previous {
                    for va in &batch.added {
                        if let Some(token) = self.bindings.get(va).filter(|t| t.writers.is_some()) {
                            memory.arm_hardware_write(token)?;
                        }
                    }
                } else {
                    self.arm_batch(memory, stamp)?;
                }
                memory.hardware_journal().set_stamp(stamp);
            }
        }
        // Private canonical RAM still needs the joined dirty bit above, even
        // when no provider/code binding needs per-page publication.
        if self.words.is_empty() && self.epochs.is_empty() {
            return Ok(());
        }
        for (_, epoch) in self.epochs.values() {
            epoch.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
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
    use core::sync::atomic::{AtomicU64, Ordering::Relaxed};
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
            writes.refresh_addresses(Some(core::slice::from_ref(&(0..20480)))),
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
