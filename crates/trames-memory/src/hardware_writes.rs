// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{parallel::View, HardwareWriteFrame, MemoryError};
use std::{collections::HashMap, sync::Arc};
/// Current writable bindings, with the same joined-epoch publication contract
/// as native execution. Backend object locks serialize binding edits; publication
/// takes the same object's read lock while shared page tables may be active.
/// Tokens/epochs retain metadata, never the physical guest allocation.
#[derive(Default)]
pub struct HardwareWrites {
    bindings: HashMap<u64, HardwareWriteFrame>,
    words: HashMap<usize, u64>,
    #[cfg(test)]
    regroupings: usize,
    epochs: HashMap<usize, (usize, Arc<std::sync::atomic::AtomicU64>)>,
}
impl HardwareWrites {
    pub fn addresses(&self) -> impl Iterator<Item = u64> + '_ {
        self.bindings.keys().copied()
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
                if same_epoch && old.publication_word() == new.publication_word() {
                    *old = write.expect("present replacement");
                    return;
                }
            }
        }
        let previous = self.bindings.remove(&va);
        self.track(previous.as_ref(), write.as_ref());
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
