// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{hardware::WriteGrant, HardwareWriteFrame, MemoryError, Mm};
use alloc::{collections::BTreeMap, sync::Arc};
use core::{ops::Range, sync::atomic::Ordering::Relaxed};
use trames_execution::memory::dirty::DirtyPages;
use trames_shared::collections::HashMap;
use trames_shared::prelude::*;
use trames_shared::Published;

mod shmem;
mod writers;
pub(crate) use writers::PageWriters;
use writers::{Clock, Publication, Replay};

/// Entry to a live hardware root. A guest PTE records the actual stores.
/// This handle owns no translation, backing or execution permit. Its clock
/// is shared with the version observers of that root's writable pages.
pub struct HardwareWriteEntry(Arc<Clock>);

const PRIVATE: u8 = 0;
const VERSIONED: u8 = 1;
const EXPLICIT: u8 = 2;

impl HardwareWriteEntry {
    /// The caller marks private RAM once per admitted mapping lease. When
    /// this returns false, publish under the root's binding lock instead.
    /// Do not advance a clock twice if an explicit binding is also present.
    pub fn try_publish(&self) -> bool {
        // Existing permissions are ordered by mapping admission. A racing
        // promotion records the first write before granting permission.
        // Revocation and removal require the exclusive mapping gate.
        match self.0.entry.load(Relaxed) {
            PRIVATE => true,
            VERSIONED => {
                self.0.sequence.fetch_add(1, Relaxed);
                true
            }
            _ => false,
        }
    }
}

/// Publication is serialized against edits by the backend's binding lock.
/// Remember additions since the last published set so faulting in N pages
/// one at a time doesn't rescan the growing set N times. Removals leave
/// earlier dirty obligations intact until the original mm joins.
#[derive(Default)]
struct Batch {
    // Exact providers retain their original slot grouping. Only the active
    // binding owns the grant. A word names at most 64 real addresses.
    words: HashMap<usize, Vec<u64>>,
    // Sparse groups of 512 4K pages. Only backends harvesting guest PTEs
    // maintain this index. No frame or RAM ownership is retained here.
    tracked: Option<BTreeMap<u64, [u64; 8]>>,
    #[cfg(test)]
    regroupings: usize,
    epochs: HashMap<usize, (usize, Arc<core::sync::atomic::AtomicU64>)>,
    clock: Arc<Clock>,
    count: usize,
    slots: usize,
    direct: usize,
    aliased: usize,
    previous: u64,
    stamp: Published<u64>,
    added: Vec<u64>,
}
impl Batch {
    fn rebind(
        &mut self,
        va: u64,
        previous: Option<&HardwareWriteFrame>,
        write: Option<&HardwareWriteFrame>,
    ) {
        if let Some(tracked) = &mut self.tracked {
            let old = previous.is_some_and(HardwareWriteFrame::tracks_dirty);
            let new = write.is_some_and(HardwareWriteFrame::tracks_dirty);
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
        let conservative = self.tracked.is_none();
        if let Some(old) = previous {
            if let Some(writers) = old.writers() {
                let slot = old.root != usize::MAX;
                self.aliased -=
                    usize::from(writers.unbind(&self.clock, old.root, conservative && slot));
                self.count -= 1;
                if old.tracks_dirty() {
                    self.change();
                    self.direct -= usize::from(!slot);
                    self.slots -= usize::from(slot);
                    if conservative && self.slots == 0 && self.direct == 0 {
                        self.added.clear();
                        drop(self.clock.publication.replace(Publication::default()));
                    }
                }
            }
        }
        if let Some(new) = write {
            if let Some(writers) = new.writers() {
                let slot = new.root != usize::MAX;
                self.aliased +=
                    usize::from(writers.bind(&self.clock, new.root, conservative && slot));
                self.count += 1;
                if new.tracks_dirty() {
                    self.change();
                    self.direct += usize::from(!slot);
                    self.slots += usize::from(slot);
                    if conservative {
                        self.added.push(va);
                    }
                }
            }
        }
        self.track(
            va,
            previous.filter(|w| w.writers().is_none()),
            write.filter(|w| w.writers().is_none()),
        );
    }
    fn track(
        &mut self,
        va: u64,
        old: Option<&HardwareWriteFrame>,
        new: Option<&HardwareWriteFrame>,
    ) {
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
        if let Some(old) = old.filter(|w| matches!(w.grant, WriteGrant::Exact(..))) {
            let word = old.root / 64;
            let members = self.words.get_mut(&word).expect("tracked publication word");
            members.retain(|&address| va != address);
            if members.is_empty() {
                self.words.remove(&word);
            }
        }
        if let Some(new) = new.filter(|w| matches!(w.grant, WriteGrant::Exact(..))) {
            self.words.entry(new.root / 64).or_default().push(va);
        }
    }

    fn change(&mut self) {
        if let Some(stamp) = self.stamp.take() {
            // Drop invalid words outside the gate. Observers of earlier
            // stores still need the weak reference to the original journal.
            drop(self.clock.publication.with(|p| p.replay.take()));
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
    shmem: BTreeMap<u64, shmem::Binding>,
    bindings: BTreeMap<u64, HardwareWriteFrame>,
    batch: Batch,
    // A binding set belongs to one mm. Changes to the set are exclusive.
    // Concurrent publishers need only remember the last reconciled generation.
    vm: u64,
    validated: core::sync::atomic::AtomicU64,
    #[cfg(test)]
    pub(crate) replayed_words: core::sync::atomic::AtomicUsize,
    #[cfg(test)]
    pub(crate) force_scalar: bool,
}
impl Drop for HardwareWrites {
    fn drop(&mut self) {
        for binding in self.shmem.values() {
            binding.unbind(&mut self.batch);
        }
        for token in self.bindings.values() {
            if let Some(writers) = token.writers() {
                writers.unbind(
                    &self.batch.clock,
                    token.root,
                    self.batch.tracked.is_none() && token.root != usize::MAX,
                );
            }
        }
    }
}
impl HardwareWrites {
    /// The owning ExecutionState must harvest this set before each commit.
    /// Only direct versioned shared writers use the backend dirty bits.
    pub fn with_dirty_tracking() -> Self {
        let mut writes = Self::default();
        writes.batch.tracked = Some(BTreeMap::new());
        writes
    }
    /// Only valid for backends that harvest PTE dirty state before every
    /// joined commit. Conservative backends must still arm the journal.
    pub fn tracked_entry(&self) -> HardwareWriteEntry {
        assert!(self.batch.tracked.is_some());
        HardwareWriteEntry(self.batch.clock.clone())
    }
    /// Only a sparse file grant can have a pending hardware store at live
    /// withdrawal. Device slots are retired by their joined resource owner.
    pub fn tracks_files(&self) -> bool {
        self.batch.tracked.is_some() && (self.batch.direct != 0 || !self.shmem.is_empty())
    }
    /// Under the mapping writer after atomically disconnecting a dirty
    /// leaf, before dropping its store and its grant. No lookup by new VA.
    pub fn removed_dirty(&self, va: u64) {
        self.retirements()(va);
    }
    /// Disconnect only actual writable file leaves in a detached table.
    pub fn remove_file_leaves(&self, range: Range<u64>, mut take_dirty: impl FnMut(u64) -> bool) {
        self.detach_shmem(range.clone(), &mut take_dirty);
        for (&va, frame) in self.bindings.range(range) {
            if let Some(writer) = &frame.direct {
                if frame.writers().is_some() && take_dirty(va) {
                    writer.mark(u64::MAX).expect("detached file owner");
                }
            }
        }
    }
    pub fn tracked_chunks(&self) -> impl Iterator<Item = (u64, &[u64; 8])> {
        self.batch
            .tracked
            .iter()
            .flat_map(|m| m.iter().map(|(&base, mask)| (base, mask)))
    }
    /// Called by a dirty-bit backend under the same lock which retains
    /// the writable PTE. Harvest the actual issued binding. Never look up
    /// a replacement file at the same VA or create a slot for a sparse VMA.
    pub fn record_dirty(&self, va: u64, explicit: &mut dyn FnMut(u64)) {
        if self.batch.direct != 0 {
            if let Some(link) = self.bindings[&va].direct.as_ref() {
                link.mark(u64::MAX).expect("live dirty file binding");
                return;
            }
        }
        explicit(va);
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
    /// A backend without dirty bits can lose its writable PTE to another
    /// CPU before the first capture. Publish only those actual grants which
    /// are being withdrawn, while their original provider is still pinned.
    pub fn withdraw_conservative(&mut self, range: Range<u64>) -> Result<(), MemoryError> {
        debug_assert!(self.batch.tracked.is_none());
        self.withdraw(range, |frame| {
            if let Some(link) = &frame.direct {
                link.mark(u64::MAX)?;
            }
            Ok(())
        })
    }
    pub fn remove_range(&mut self, range: Range<u64>) {
        self.withdraw_shmem(range.clone());
        self.withdraw(range, |_| Ok(()))
            .expect("infallible removal");
    }
    // Descend once. Do not allocate an address list during reclamation.
    // On a failed conservative mark, retain that binding and its suffix.
    fn withdraw(
        &mut self,
        range: Range<u64>,
        mut before: impl FnMut(&HardwareWriteFrame) -> Result<(), MemoryError>,
    ) -> Result<(), MemoryError> {
        if range.is_empty() {
            return Ok(());
        }
        let mut result = Ok(());
        for (va, old) in self.bindings.extract_if(range, |_, frame| {
            if result.is_ok() {
                result = before(frame);
            }
            result.is_ok()
        }) {
            self.batch.rebind(va, Some(&old), None);
        }
        self.refresh_entry();
        result
    }
    /// Valid for the current binding set under the backend's editor lock.
    pub fn has_write_aliases(&self) -> bool {
        self.batch.aliased != 0
    }
    pub fn is_empty(&self) -> bool {
        self.shmem.is_empty() && self.bindings.is_empty()
    }
    pub fn replace(&mut self, va: u64, write: Option<HardwareWriteFrame>) {
        if !self.shmem.is_empty()
            && self
                .shmem
                .range(..=va)
                .next_back()
                .is_some_and(|(_, b)| b.end > va)
        {
            self.withdraw_shmem(va..va + crate::PAGE_SIZE);
            self.refresh_entry();
        }
        // Ordinary canonical RAM only needs the epoch's private-dirty bit.
        // Keep its original compact Page layout; retain tokens solely for
        // providers/code/allocation epochs that actually need publication.
        let write = write.filter(HardwareWriteFrame::needs_publication);
        if let Some(new) = &write {
            let verified = self.validated.get_mut();
            if self.bindings.is_empty() {
                self.vm = new.vm;
                *verified = new.issued;
            } else {
                *verified = (*verified).min(new.issued);
            }
            // An inconsistent backend key must never evade range validation.
            if self.vm != new.vm || va != new.base {
                self.vm = 0;
                *verified = 0;
            }
        }
        // Refreshing a retained grant must not unlink it. For an actual
        // change, one cursor selects both the old and new membership.
        match write {
            Some(new) => match self.bindings.entry(va) {
                alloc::collections::btree_map::Entry::Occupied(mut at) => {
                    if !at.get().same_destination(&new) {
                        self.batch.rebind(va, Some(at.get()), Some(&new));
                    }
                    at.insert(new);
                }
                alloc::collections::btree_map::Entry::Vacant(at) => {
                    self.batch.rebind(va, None, Some(&new));
                    at.insert(new);
                }
            },
            None => {
                let Some(old) = self.bindings.remove(&va) else {
                    return;
                };
                self.batch.rebind(va, Some(&old), None);
            }
        }
        self.refresh_entry();
    }
    fn refresh_entry(&mut self) {
        // A mismatched key or address space forces rejection before
        // publication. Recover after its withdrawal without penalizing
        // ordinary updates to a consistent set.
        if self.vm == 0 {
            if let Some(first) = self.bindings.values().next() {
                if self
                    .bindings
                    .iter()
                    .all(|(&key, t)| key == t.base && t.vm == first.vm)
                {
                    self.vm = first.vm;
                }
            }
        }
        if self.batch.tracked.is_some() {
            // The serialized binding editor publishes this before exposing
            // a new writable leaf. Keep the common entry read-only when
            // neither a version observer nor a provider needs an update.
            let entry = if (self.vm == 0 && !self.bindings.is_empty())
                || !self.batch.words.is_empty()
                || !self.batch.epochs.is_empty()
            {
                EXPLICIT
            } else if self.batch.count != 0 {
                VERSIONED
            } else {
                PRIVATE
            };
            let mode = &self.batch.clock.entry;
            if mode.load(Relaxed) != entry {
                mode.store(entry, Relaxed);
            }
        }
    }
    fn observe_journal(&self, journal: &Arc<DirtyPages>) {
        // The physical writer observes this mm's grants even for a scalar
        // publish or an accepted prefix followed by a stale token.
        let old = self.batch.clock.publication.with(|p| {
            if p.journal.as_ptr() == Arc::as_ptr(journal) {
                return None;
            }
            Some(core::mem::replace(
                p,
                Publication {
                    journal: Arc::downgrade(journal),
                    replay: None,
                },
            ))
        });
        drop(old);
    }
    fn arm_batch(&self, mm: &Mm, journal: &Arc<DirtyPages>, stamp: u64) -> Result<(), MemoryError> {
        let schema = mm.hardware_publication().identity();
        // Multiple grants to one physical page use the shared dirty mask.
        // Read-only aliases and unrelated pages need no registration here.
        let pack = self.batch.slots >= 8 && self.batch.aliased == 0;
        #[cfg(test)]
        let pack = pack && !self.force_scalar;
        if pack {
            let cached = self.batch.clock.publication.with(|p| {
                p.replay
                    .as_ref()
                    .filter(|r| {
                        r.stamp == stamp
                            && r.schema == schema
                            && p.journal.as_ptr() == Arc::as_ptr(journal)
                    })
                    .cloned()
            });
            if let Some(previous) = cached {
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
        for token in self.bindings.values().filter(|t| t.tracks_dirty()) {
            token.arm(journal, self.has_write_aliases())?;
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
            drop(self.batch.clock.publication.replace(Publication {
                journal: Arc::downgrade(journal),
                replay: Some(Arc::new(Replay {
                    stamp,
                    schema,
                    words: words.into_boxed_slice(),
                })),
            }));
        }
        Ok(())
    }
    /// Work done on entry, in bitmap words and allocation epochs. No scan.
    #[doc(hidden)]
    pub fn publication_sizes(&self) -> (usize, usize) {
        (self.batch.words.len(), self.batch.epochs.len())
    }

    fn validate(&self, mm: &Mm) -> Result<(), MemoryError> {
        if self.bindings.is_empty() {
            return Ok(());
        }
        if self.vm != mm.identity {
            return Err(MemoryError::InvalidRange);
        }
        let since = self.validated.load(Relaxed);
        // Use the same clock as the table reconciler. A post-fork
        // grant is valid from its actual issue point even when the fork
        // did not add or remove any file slots.
        let current = mm.hardware_generation();
        if since != 0 && since == current {
            return Ok(());
        }
        if let Some(ranges) = mm.hardware_mapping_ranges(since).filter(|_| since != 0) {
            for range in ranges.filter(|r| !r.is_empty()) {
                for (_, token) in self.bindings.range(range) {
                    token.validate(mm)?;
                }
            }
        } else {
            for token in self.bindings.values() {
                token.validate(mm)?;
            }
        }
        self.validated.store(current, Relaxed);
        Ok(())
    }

    /// Called with the root synchronized and edits excluded. The binding
    /// metadata, original mm and physical pages are sufficient even after
    /// every executor has returned its software view.
    pub fn publish(&self, mm: &Mm) -> Result<(), MemoryError> {
        self.validate(mm)?;
        let batch = &self.batch;
        let slots = batch.slots != 0 && self.batch.tracked.is_none();
        let need_journal = slots
            || self.batch.words.len()
                > usize::from(self.batch.words.contains_key(&(usize::MAX / 64)));
        let journal = if need_journal {
            Some(mm.writes.load().ok_or(MemoryError::InvalidRange)?)
        } else {
            None
        };
        mm.mark_private_writes();
        if batch.count != 0 {
            // Keep cross-mm version observers conservative even when the
            // persistence journal is driven by hardware dirty bits.
            batch.clock.sequence.fetch_add(1, Relaxed);
        }
        if self.batch.tracked.is_none() && (slots || batch.direct != 0) {
            let stamp = *batch.stamp.get_or_publish(crate::new_backing_identity);
            let journal = journal.as_ref().filter(|_| slots);
            let direct = (batch.direct != 0).then_some(&mm.file_writes.stamp);
            let seen = match (journal, direct) {
                (Some(j), Some(d)) if j.stamp() != d.load(Relaxed) => 0,
                (Some(j), _) => j.stamp(),
                (_, Some(d)) => d.load(Relaxed),
                _ => unreachable!(),
            };
            if seen != stamp {
                let aliased = self.has_write_aliases();
                if let Some(journal) = journal {
                    self.observe_journal(journal);
                    if aliased {
                        journal.require_coalescing();
                    }
                }
                let arm = |token: &HardwareWriteFrame| {
                    if !token.tracks_dirty() {
                        return Ok(());
                    }
                    if let Some(link) = &token.direct {
                        link.mark(u64::MAX)
                    } else {
                        token.arm(journal.expect("slot writer"), aliased)
                    }
                };
                let result = if seen != 0 && seen == batch.previous {
                    batch
                        .added
                        .iter()
                        .filter_map(|va| self.bindings.get(va))
                        .try_for_each(arm)
                } else if batch.direct == 0 {
                    self.arm_batch(mm, journal.unwrap(), stamp)
                } else {
                    // A slot bitmap has no meaning for a file binding.
                    // Only conservative roots need this once per drain.
                    self.bindings.values().try_for_each(arm)
                };
                result.inspect_err(|_| {
                    if let Some(j) = journal {
                        j.require_coalescing();
                    }
                })?;
                if let Some(j) = journal {
                    j.set_stamp(stamp);
                }
                if let Some(d) = direct {
                    d.store(stamp, Relaxed);
                }
            }
        }
        // Private canonical RAM still needs the joined dirty bit above, even
        // when no provider/code binding needs per-page publication.
        if self.batch.words.is_empty() && self.batch.epochs.is_empty() {
            return Ok(());
        }
        for (_, epoch) in self.batch.epochs.values() {
            epoch.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        }
        for (&word, members) in &self.batch.words {
            if word == usize::MAX / 64 {
                for va in members {
                    self.bindings[va].mark_exact()?;
                }
                continue;
            }
            let journal = journal.as_ref().expect("explicit publication");
            if word >= journal.word_count() {
                return Err(MemoryError::InvalidRange);
            }
            let mut accepted = 0;
            for va in members {
                let token = &self.bindings[va];
                if let Err(error) = token.mark_exact() {
                    journal.mark_word(word, accepted);
                    return Err(error);
                }
                accepted |= 1 << (token.root % 64);
            }
            journal.mark_word(word, accepted);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Memory;
    use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

    #[test]
    fn live_entries_observe_binding_changes_without_double_publishing() {
        let mut memory = Memory::default();
        memory
            .map_shared_anonymous(4096, 4096, crate::Permissions::RW, false)
            .unwrap();
        memory.write_array(4096, [0u8]).unwrap();
        let file = trames_shared::SharedFile::anonymous().unwrap();
        file.set_len(4096).unwrap();
        let device = Arc::new(AtomicU64::new(0));
        let mapping = unsafe { crate::SharedMapping::from_shared_file(file.map(0, 4096).unwrap()) }
            .with_external_revision(device.clone());
        memory.map(8192, 4096, crate::Permissions::RW).unwrap();
        memory.import_mapping(8192, 4096, mapping).unwrap();
        memory.write_array(8192, [0u8]).unwrap();
        memory.prepare_hardware().unwrap();
        let before_device = device.load(Relaxed);

        let view = memory.task_memory().unwrap();
        let shared = view.mm().hosted_root().hardware_write_frame(4096).unwrap();
        let writers = shared.writers().expect("versioned shared page").clone();
        let external = view.mm().hosted_root().hardware_write_frame(8192).unwrap();
        let mut root = HardwareWrites::with_dirty_tracking();
        let cpu = root.tracked_entry();
        let other = root.tracked_entry();
        assert!(cpu.try_publish());
        root.replace(4096, Some(shared));
        assert!(other.try_publish());
        assert_eq!(writers.revision(), 1);
        root.replace(8192, Some(external));
        assert!(!cpu.try_publish());
        assert_eq!(writers.revision(), 1);
        root.publish(view.mm()).unwrap();
        assert_eq!(writers.revision(), 2);
        assert_eq!(device.load(Relaxed), before_device + 1);
        root.remove_range(8192..12288);
        assert!(other.try_publish());
        assert_eq!(writers.revision(), 3);
        root.replace(4096, None);
        assert!(cpu.try_publish());
        assert_eq!(writers.revision(), 3);
        assert_eq!(device.load(Relaxed), before_device + 1);
    }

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
                    binding: alloc::sync::Weak::new(),
                    physical: alloc::sync::Weak::new(),
                    direct: None,
                    issued: 0,
                    grant: WriteGrant::Allocation(epoch.clone()),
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
        assert_eq!(writes.batch.epochs[&key].0, 4094);
        assert_eq!(
            writes.refresh_addresses(Some(core::slice::from_ref(&(0..20480)))),
            [4096, 16384]
        );
        // Stop at the first failed publication. Replaying the committed
        // prefix would double-decrement its allocation observers.
        let mut visited = Vec::new();
        let result = writes.withdraw(4096..u64::MAX, |frame| {
            visited.push(frame.base);
            if frame.base == 20480 {
                Err(MemoryError::InvalidRange)
            } else {
                Ok(())
            }
        });
        assert!(matches!(result, Err(MemoryError::InvalidRange)));
        assert_eq!(visited, [4096, 16384, 20480]);
        assert_eq!(writes.addresses().next(), Some(20480));
        assert_eq!(writes.batch.epochs[&key].0, 4092);
        writes.remove_range(0..u64::MAX);
        assert!(writes.is_empty() && writes.batch.epochs.is_empty());
    }

    #[test]
    fn repeated_token_refresh_keeps_groups_but_changed_epoch_is_replaced() {
        let mut memory = Memory::default();
        let mut revisions = Vec::new();
        let mut mappings = Vec::new();
        for address in [0x1000, 0x2000] {
            let file = trames_shared::SharedFile::anonymous().unwrap();
            file.set_len(4096).unwrap();
            let revision = Arc::new(AtomicU64::new(0));
            let mapping =
                unsafe { crate::SharedMapping::from_shared_file(file.map(0, 4096).unwrap()) }
                    .with_external_revision(revision.clone());
            memory.map(address, 4096, crate::Permissions::RW).unwrap();
            mappings.push(mapping.clone());
            memory.import_mapping(address, 4096, mapping).unwrap();
            memory.write_array(address, [0u8]).unwrap();
            revisions.push(revision);
        }
        memory.prepare_hardware().unwrap();

        let view = memory.task_memory().unwrap();
        let before = [revisions[0].load(Relaxed), revisions[1].load(Relaxed)];
        let one = view
            .mm()
            .hosted_root()
            .hardware_write_frame(0x1000)
            .unwrap();
        let two = view
            .mm()
            .hosted_root()
            .hardware_write_frame(0x2000)
            .unwrap();
        let mut writes = HardwareWrites::default();
        writes.replace(0x1000, Some(one.clone()));
        for _ in 0..10000 {
            writes.replace(0x1000, Some(one.clone()));
        }
        assert_eq!(
            writes.batch.regroupings, 1,
            "stable publication membership must not rebuild trees"
        );
        assert_eq!(writes.batch.epochs.len(), 1);
        writes.publish(view.mm()).unwrap();
        assert_eq!(revisions[0].load(Relaxed), before[0] + 1);
        assert_eq!(revisions[1].load(Relaxed), before[1]);
        writes.replace(0x3000, Some(two));
        assert_eq!(writes.publish(view.mm()), Err(MemoryError::InvalidRange));
        assert_eq!(revisions[0].load(Relaxed), before[0] + 1);
        assert_eq!(revisions[1].load(Relaxed), before[1]);
        writes.replace(0x3000, None);
        writes.publish(view.mm()).unwrap();
        assert_eq!(revisions[0].load(Relaxed), before[0] + 2);
        drop(view);
        memory.publish_joined().unwrap();
        memory.unmap(0x1000, 4096).unwrap();
        memory.map(0x1000, 4096, crate::Permissions::RW).unwrap();
        memory
            .import_mapping(0x1000, 4096, mappings.pop().unwrap())
            .unwrap();
        memory.write_array(0x1000, [0u8]).unwrap();
        memory.prepare_hardware().unwrap();
        let view = memory.task_memory().unwrap();
        let fresh = view
            .mm()
            .hosted_root()
            .hardware_write_frame(0x1000)
            .unwrap();
        let before = [revisions[0].load(Relaxed), revisions[1].load(Relaxed)];
        assert_eq!(writes.publish(view.mm()), Err(MemoryError::InvalidRange));
        writes.replace(0x1000, Some(fresh));
        drop(view);
        assert!(!memory.has_software_translations());
        writes.publish(&memory.owner.mm).unwrap();
        assert_eq!(revisions[0].load(Relaxed), before[0]);
        assert_eq!(revisions[1].load(Relaxed), before[1] + 1);
        writes.replace(0x1000, None);
        writes.publish(&memory.owner.mm).unwrap();
        assert_eq!(revisions[1].load(Relaxed), before[1] + 1);
        assert!(writes.batch.epochs.is_empty());
    }
}
