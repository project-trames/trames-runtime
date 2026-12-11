// SPDX-License-Identifier: GPL-3.0-or-later
use std::{collections::BTreeMap, sync::Arc};
use trames_memory::{parallel::View, HardwareWriteFrame, MemoryError};
/// Current writable bindings, with the same joined-epoch publication contract
/// as HVF. Membership changes only while this worker's page tables are stopped.
/// Tokens/epochs retain metadata, never the physical guest allocation.
#[derive(Default)]
pub(crate) struct Writes {
    pub(crate) bindings: BTreeMap<u64, HardwareWriteFrame>,
    words: BTreeMap<usize, u64>,
    epochs: BTreeMap<usize, (usize, Arc<std::sync::atomic::AtomicU64>)>,
}
impl Writes {
    pub(crate) fn replace(&mut self, va: u64, write: Option<HardwareWriteFrame>) {
        // Ordinary canonical RAM only needs the epoch's private-dirty bit.
        // Keep its original compact Page layout; retain tokens solely for
        // providers/code/allocation epochs that actually need publication.
        let write = write.filter(HardwareWriteFrame::needs_publication);
        let previous = self.bindings.remove(&va);
        self.track(previous.as_ref(), write.as_ref());
        if let Some(write) = write {
            self.bindings.insert(va, write);
        }
    }
    fn track(&mut self, old: Option<&HardwareWriteFrame>, new: Option<&HardwareWriteFrame>) {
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
    pub(crate) fn publish(&self, memory: &View) -> std::result::Result<(), MemoryError> {
        memory.mark_hardware_private_writes();
        for (_, epoch) in self.epochs.values() {
            epoch.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        for (&word, &bits) in &self.words {
            memory.mark_hardware_write_word(word, bits)?;
        }
        Ok(())
    }
}
