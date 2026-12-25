// SPDX-License-Identifier: GPL-3.0-or-later
//! Writes belong to the original file page or explicit mapping slot. Each
//! physical page owns its changed cache lines. Neither requires a live
//! execution projection, including during an I/O failure or final release.
use super::*;
mod file;
#[cfg(test)]
mod tests;
use crate::residency::WriteSource;
use core::sync::atomic::Ordering::Relaxed;
pub(crate) use file::{FileWrite, FileWrites};
use trames_execution::memory::dirty::DirtyPages;
use trames_shared::collections::HashMap;

#[derive(Default)]
struct Batch {
    joined: JoinedWrites,
    coalesce: bool,
    published: HashMap<PublicationKey, u64>,
}
#[derive(Eq, PartialEq, Hash)]
enum PublicationKey {
    Allocation(u64),
    Source((u64, u64)),
    Shmem((u64, u64)),
}
impl Page {
    // A resident allocation can be shared by distinct backing aliases.
    // Pure page sources expose a stable (object, offset) key instead.
    fn publication_key(&self, bytes: Option<&SharedPage>) -> PublicationKey {
        bytes
            .map(|p| PublicationKey::Allocation(p.identity))
            .unwrap_or_else(|| {
                PublicationKey::Source(
                    self.backing
                        .as_ref()
                        .and_then(|b| b.object.parallel_key())
                        .expect("shared writer identity"),
                )
            })
    }
}
impl Memory {
    pub(crate) fn has_uncommitted(&self) -> bool {
        self.owner.mm.file_writes.pending()
            || self
                .owner
                .mm
                .writes
                .with(|j| j.as_ref().is_some_and(|j| j.pending()))
    }
    pub(super) fn write_set(&mut self) -> Option<Arc<DirtyPages>> {
        let words = self.owner.frames.len().div_ceil(64);
        if let Some(current) = self.owner.mm.writes.load() {
            // A page-table edit can leave read-only observers holding
            // retired slot numbers. Do not let those name a new mapping.
            if current.word_count() >= words
                && ((self.owner.edits.explicit.is_empty()
                    && !self.owner.edits.sparse)
                    // The only owners may be the mm and this local pin.
                    || Arc::strong_count(&current) == 2)
            {
                return Some(current);
            }
            if current.pending() {
                return None;
            }
        }
        let current = Arc::new(DirtyPages::new(self.owner.frames.len()));
        drop(self.owner.mm.writes.replace(Some(current.clone())));
        Some(current)
    }
    /// Workers journal mapped writes before the next original-mm commit. Aliases
    /// of the same file page share the physical frame's dirty fragments.
    pub(crate) fn worker_dirty_backing(&self, base: u64) -> Option<bool> {
        let Some(&index) = self.owner.pages.get(&base) else {
            let (_, range) = self.owner.anonymous.containing(base)?;
            let page = range.template.store.lookup(base)?.descriptor()?;
            let backing = page.backing.as_ref()?;
            if backing.private_current() {
                return Some(true);
            }
            let bytes = backing.object.shared_page()?;
            return (bytes.dirty.load(Relaxed) != 0
                || bytes.hardware_writers.get().is_some_and(|w| w.pending()))
            .then_some(false);
        };
        let page = self.owner.frames[index].as_ref()?;
        let backing = page.backing.as_ref()?;
        let pending = self
            .owner
            .mm
            .writes
            .load()
            .is_some_and(|journal| index / 64 < journal.word_count() && journal.armed(index));
        let staged = page.charge.written();
        let private = staged.is_some() && !backing.shared;
        let bytes = staged
            .map(|(_, p)| p)
            .or_else(|| backing.object.shared_page());
        (pending
            || bytes.is_some_and(|b| {
                b.dirty.load(Ordering::Relaxed) != 0
                    || b.hardware_writers.get().is_some_and(|w| w.pending())
            }))
        .then_some(private)
    }

    /// An old backend or a failed join may still own effects after every
    /// execution handle has returned. Do not revoke a slot while its writes are pending.
    /// Live anonymous edits already exclude the affected physical writers.
    pub(super) fn flush_before_edit(&mut self) -> Result<(), MemoryError> {
        if (self.owner.mm.private_writes_pending() || self.has_uncommitted())
            && !self.has_accessors()
        {
            self.publish_writes(false)?;
        }
        Ok(())
    }

    pub(super) fn publish_writes(&mut self, retain: bool) -> Result<(), MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().publish_writes(retain);
        }
        self.publish_private_writes();
        let journal = self.owner.mm.writes.load();
        let mut batch = Batch {
            coalesce: journal.as_ref().is_some_and(|j| j.may_alias()),
            ..Default::default()
        };
        if let Some(state) = &self.owner.mm.state {
            // Harvest every leaf first. After a fault in the provider the
            // backend has cleared its bits, but the entire suffix survives.
            let conservative = journal.as_ref().is_some_and(|j| j.stamp() != 0);
            let aliases = state.harvest_hardware_writes(&mut |va| {
                batch.coalesce |= conservative;
                let journal = journal.as_ref().expect("dirty explicit binding");
                let root = self.owner.pages[&va];
                if retain {
                    journal.arm(root);
                } else {
                    journal.arm_joined(root);
                }
            });
            batch.coalesce |= aliases;
        }
        if self.owner.mm.file_writes.commit(&mut batch)? {
            self.owner.revision = self.owner.revision.wrapping_add(1);
        }
        let result = if let Some(journal) = journal.filter(|j| !j.finish_empty()) {
            // Content joins may modify page metadata in place. Restore
            // only a loan valid on entry, including after a partial error.
            // A mapping edit that already withdrew its slots stays retired.
            let readers = self.owner.frames.readers();
            let result = journal.commit(retain, |root, armed| {
                let fragments = !armed || batch.coalesce || journal.has_fragments(root);
                self.publish_page(root, armed, fragments, retain, &mut batch)
            });
            self.owner.frames.expose(readers.as_ref());
            if result.is_err() && !batch.published.is_empty() {
                // An already published alias can occur beyond an unrelated failed slot.
                // Keep remaining software fragments, but never replay a
                // hardware observation after its last writer has detached.
                journal.retire_published(|root| {
                    let page = self.owner.frames[root].as_ref().unwrap();
                    let bytes = page
                        .charge
                        .written()
                        .map(|(_, p)| p)
                        .or_else(|| page.shared_write_storage());
                    batch.published.get(&page.publication_key(bytes.as_deref())) == Some(&u64::MAX)
                });
            }
            result
        } else {
            Ok(())
        };
        drop(batch);
        #[cfg(any(feature = "software-execution", test))]
        self.observe_join();
        if result.is_ok() {
            self.release_layout_publication();
        }
        result
    }

    fn publish_page(
        &mut self,
        root: usize,
        armed: bool,
        fragments: bool,
        retain: bool,
        batch: &mut Batch,
    ) -> Result<(), MemoryError> {
        let page = self.owner.frames[root]
            .as_ref()
            .expect("live dirty mapping");
        // A whole PTE grant names an original shared provider. Only
        // fragment writers, splits and aliases need the physical bytes.
        let loan = if fragments {
            page.charge.written()
        } else {
            None
        };
        let kind = loan.as_ref().map(|(kind, _)| *kind);
        let temporary = loan.as_ref().map(|_| page.charge.clone());
        let shared = page.backing.as_ref().filter(|b| b.shared);
        let physical = loan.map(|(_, bytes)| bytes).or_else(|| {
            if fragments {
                shared?.object.shared_page()
            } else {
                None
            }
        });
        let storage = physical
            .as_ref()
            .or_else(|| if fragments { page.bytes.shared() } else { None });
        let key = (armed && batch.coalesce).then(|| page.publication_key(storage.map(Arc::as_ref)));
        let mut mask = storage.map_or(0, |m| m.dirty.swap(0, Relaxed));
        if armed {
            mask = u64::MAX;
        }
        if let Some(key) = &key {
            mask &= !batch.published.get(key).copied().unwrap_or(0);
        }
        if mask != 0 {
            #[cfg(any(feature = "software-execution", test))]
            let mut split = false;
            if kind == Some(WriteSource::Copy) {
                let address = page
                    .backing
                    .as_ref()
                    .expect("copy provider")
                    .mapped_address();
                self.copy_fragments(
                    address,
                    physical.as_ref().expect("staged writer"),
                    &mut mask,
                )?;
            } else {
                if let Some(b) = shared {
                    publish_fragments(&mut mask, |offset, len| {
                        b.object
                            .publish_joined_write(offset, len, &mut batch.joined)
                    })
                    .inspect_err(|_| {
                        if let Some(bytes) = storage {
                            bytes.dirty.fetch_or(mask, Relaxed);
                        }
                    })?;
                }
                let original = &mut *self.owner;
                let page = original.frames[root].as_mut().unwrap();
                if let Some(new) = physical
                    .as_ref()
                    .filter(|_| kind == Some(WriteSource::Split))
                {
                    if !page.bytes.shared().is_some_and(|p| Arc::ptr_eq(p, new)) {
                        // A private file fault already produced this mm's
                        // page. Adopt the actual winning allocation, including
                        // any installed hardware leaf. Reading the provider
                        // again here could replace the page under a live PTE.
                        if let Some(file) = page.backing.as_mut().filter(|b| !b.private_copy) {
                            debug_assert!(!file.shared);
                            file.detached_copy(&page.charge);
                        }
                        page.bytes = Arc::new(PageBytes::Concurrent(new.clone()));
                        #[cfg(any(feature = "software-execution", test))]
                        {
                            split = true;
                        }
                    }
                }
                page.data_revision = page.data_revision.wrapping_add(1);
                original.revision = original.revision.wrapping_add(1);
                if page.permissions.execute {
                    page.instruction_revision = original.code_revision.wrapping_add(1);
                    self.advance_code_revision();
                }
            }
            #[cfg(any(feature = "software-execution", test))]
            self.observe_page_write(root, split);
            if let Some(key) = key {
                batch.published.insert(key, u64::MAX);
            }
        }
        if let Some(charge) = temporary.filter(|_| !retain) {
            charge.release_write();
        }
        Ok(())
    }

    // Only a noncanonical provider needs a copy. Release the physical guard
    // before the provider can block or invoke another memory operation.
    #[inline(never)]
    fn copy_fragments(
        &mut self,
        address: u64,
        bytes: &SharedPage,
        mask: &mut u64,
    ) -> Result<(), MemoryError> {
        let mut tmp = [0u8; PAGE_SIZE as usize];
        publish_fragments(mask, |offset, len| {
            bytes
                .lock(offset, len)
                .copy_read_into(offset, &mut tmp[..len]);
            self.write(address + offset as u64, &tmp[..len])
        })
        .inspect_err(|_| {
            bytes.dirty.fetch_or(*mask, Relaxed);
        })
    }
}
// Preserve an exact unpublished suffix after a provider failure.
fn publish_fragments(
    mask: &mut u64,
    mut publish: impl FnMut(usize, usize) -> Result<(), MemoryError>,
) -> Result<(), MemoryError> {
    while *mask != 0 {
        let first = mask.trailing_zeros() as usize;
        let count = (*mask >> first).trailing_ones() as usize;
        publish(first * 64, count * 64)?;
        *mask &= !(u64::MAX >> (64 - count) << first);
    }
    Ok(())
}
