// SPDX-License-Identifier: GPL-3.0-or-later
//! Dirty sparse mappings. A write belongs to the file page which granted
//! it, even after the final translation has gone. There is no VA -> slot
//! table here. The link is allocated on first write, before granting access.
use super::*;
use crate::shmem::Alias;
use alloc::sync::Weak;
use core::sync::atomic::{AtomicBool, AtomicU64};
use trames_shared::state::Slot;

#[derive(Default)]
pub(crate) struct FileWrites {
    heads: Slot<Heads>,
    retry: AtomicBool,
    // Only conservative roots without a dirty-bit harvest use this stamp.
    pub(crate) stamp: AtomicU64,
}

// Stable shared storage is already the file. Its infallible metadata
// notification can complete at TLB acknowledgement without joining the mm.
// Other providers retain ordered publication, error and retry semantics.
#[derive(Default)]
struct Heads {
    shmem: Option<Arc<Alias>>,
    resident: Option<Arc<FileWrite>>,
    joined: Option<Arc<FileWrite>>,
}

enum Target<P, F> {
    Exact(P),
    File(F, bool),
}

pub(crate) struct FileWrite {
    queue: Weak<FileWrites>,
    target: Target<Weak<dyn PageBacking>, Weak<dyn FilePublication>>,
    storage: Weak<SharedPage>,
    observers: Arc<crate::hardware_writes::PageWriters>,
    link: Slot<Option<Pending>>,
}

// The queue, not the hardware token, pins both original owners. Removed
// bindings therefore consume no physical memory after the last publication.
struct Pending {
    target: Target<Arc<dyn PageBacking>, Arc<dyn FilePublication>>,
    storage: Arc<SharedPage>,
    mask: u64,
    next: Option<Arc<FileWrite>>,
}

impl core::fmt::Debug for FileWrite {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("FileWrite").finish_non_exhaustive()
    }
}

impl FileWrite {
    pub(crate) fn new(
        mm: &Mm,
        provider: &Arc<dyn PageBacking>,
        bytes: &Arc<SharedPage>,
    ) -> Result<Arc<Self>, MemoryError> {
        crate::fork::try_arc(Self {
            queue: Arc::downgrade(&mm.file_writes),
            target: match provider.file_publication() {
                Some(file) => Target::File(file, provider.shared_dirty_tracking()),
                None => Target::Exact(Arc::downgrade(provider)),
            },
            storage: Arc::downgrade(bytes),
            observers: bytes
                .hardware_writers
                .get_or_publish(Default::default)
                .clone(),
            link: Default::default(),
        })
    }
    pub(crate) fn matches(&self, mm: &Mm, bytes: &Arc<SharedPage>) -> bool {
        self.queue.as_ptr() == Arc::as_ptr(&mm.file_writes)
            && self.storage.as_ptr() == Arc::as_ptr(bytes)
    }
    pub(crate) fn mark(self: &Arc<Self>, mask: u64) -> Result<(), MemoryError> {
        let queue = self.queue.upgrade().ok_or(MemoryError::InvalidRange)?;
        let target = match &self.target {
            Target::Exact(p) => Target::Exact(p.upgrade().ok_or(MemoryError::InvalidRange)?),
            Target::File(p, resident) => {
                Target::File(p.upgrade().ok_or(MemoryError::InvalidRange)?, *resident)
            }
        };
        let storage = self.storage.upgrade().ok_or(MemoryError::InvalidRange)?;
        self.enqueue(
            &queue,
            Pending {
                target,
                storage,
                mask,
                next: None,
            },
        );
        Ok(())
    }
    fn enqueue(self: &Arc<Self>, queue: &FileWrites, pending: Pending) {
        // The physical observer knows that at least one mm is dirty.
        // A commit may only consume the masks in its own address space.
        let mut item = Some(pending);
        self.link.with(|link| {
            if let Some(current) = link {
                current.mask |= item.as_ref().unwrap().mask;
            } else {
                // Lock order is link -> head. The consumer detaches the
                // head *before* inspecting links. No allocation, calls to
                // providers or last-owner drops under either gate.
                self.observers.enqueue();
                queue.heads.with(|heads| {
                    let mut entry = item.take().unwrap();
                    let head = match entry.target {
                        Target::File(_, true) => &mut heads.resident,
                        _ => &mut heads.joined,
                    };
                    entry.next = head.replace(self.clone());
                    *link = Some(entry);
                });
            }
        });
    }
}

impl Alias {
    pub(crate) fn mark(self: &Arc<Self>, bits: u64) {
        // The linked alias pins the publication domain, not the file data.
        // Never acquire an inode lock or do IO under the page-table writer.
        let bits = self.current(bits);
        if bits == 0 {
            return;
        }
        // Release even the final queue reference outside the alias slot:
        // queue destruction drains pending links iteratively.
        let Some(queue) = self.queue.upgrade() else {
            return;
        };
        self.pending.with(|p| {
            if p.mask == 0 {
                self.set.writers.enqueue();
                p.next = queue.heads.with(|h| h.shmem.replace(self.clone()));
            }
            p.mask |= bits;
        });
    }
}
fn publish_shmem(mut cursor: Option<Arc<Alias>>, batch: &mut Batch) {
    while let Some(alias) = cursor {
        let entry = alias.pending.replace(Default::default());
        cursor = entry.next;
        let mut bits = alias.current(entry.mask);
        // Two writable VAs can contribute the very same dirty PTE offset.
        // Unaliased windows never allocate a set of published offsets.
        if alias.set.writers.dequeue() {
            let seen = batch
                .published
                .entry(PublicationKey::Shmem(alias.publication_key()))
                .or_default();
            bits &= !*seen;
            *seen |= bits;
        } else if !batch.published.is_empty() {
            bits &= !batch
                .published
                .get(&PublicationKey::Shmem(alias.publication_key()))
                .copied()
                .unwrap_or(0);
        }
        alias.publish(bits, &mut batch.joined);
    }
}

impl FileWrites {
    pub(crate) fn pending(&self) -> bool {
        self.heads
            .with(|h| h.shmem.is_some() || h.resident.is_some() || h.joined.is_some())
    }
    pub(crate) fn retry_required(&self) -> bool {
        self.retry.load(Relaxed)
    }
    pub(super) fn commit(&self, batch: &mut Batch) -> Result<bool, MemoryError> {
        if self.stamp.load(Relaxed) != 0 {
            self.stamp.store(0, Relaxed);
        }
        let heads = self.heads.replace(Heads::default());
        let changed = heads.shmem.is_some() || heads.resident.is_some() || heads.joined.is_some();
        publish_shmem(heads.shmem, batch);
        self.notify_resident(heads.resident, batch);
        let result = self.publish(heads.joined, batch);
        self.retry.store(result.is_err(), Relaxed);
        result.map(|_| changed)
    }

    pub(crate) fn finish_withdrawal(&self) {
        let (resident, shmem) = self.heads.with(|h| (h.resident.take(), h.shmem.take()));
        if resident.is_some() || shmem.is_some() {
            let mut batch = Batch::default();
            publish_shmem(shmem, &mut batch);
            self.notify_resident(resident, &mut batch);
        }
    }
    fn notify_resident(&self, head: Option<Arc<FileWrite>>, batch: &mut Batch) {
        self.publish(head, batch)
            .expect("resident metadata notification");
    }
    fn publish(
        &self,
        mut cursor: Option<Arc<FileWrite>>,
        batch: &mut Batch,
    ) -> Result<(), MemoryError> {
        let mut result = Ok(());
        // External kernel writers may still append while a retiring task
        // publishes. A mark after take creates a new, independent obligation.
        while let Some(writer) = cursor {
            let mut entry = writer.link.replace(None).expect("linked file writer");
            cursor = entry.next.take();
            batch.coalesce |= writer.observers.dequeue();
            let key = PublicationKey::Allocation(entry.storage.identity);
            if batch.coalesce {
                entry.mask &= !batch.published.get(&key).copied().unwrap_or(0);
            }
            if entry.mask == 0 {
                continue;
            }
            if result.is_ok() {
                let before = entry.mask;
                match &entry.target {
                    Target::File(file, _) => {
                        file.dirty(&mut batch.joined);
                        entry.mask = 0;
                    }
                    Target::Exact(provider) => {
                        result = publish_fragments(&mut entry.mask, |offset, len| {
                            provider.publish_joined_write(offset, len, &mut batch.joined)
                        });
                    }
                }
                if batch.coalesce {
                    *batch.published.entry(key).or_default() |= before & !entry.mask;
                }
            }
            if result.is_err() {
                writer.enqueue(self, entry);
            }
        }
        result
    }
}

impl Drop for FileWrites {
    fn drop(&mut self) {
        // A failed final write can leave arbitrarily many links. Do not
        // recursively release them on the vCPU kernel stack.
        let heads = self.heads.get_mut();
        let mut shmem = heads.shmem.take();
        while let Some(alias) = shmem {
            alias.set.writers.dequeue();
            shmem = alias.pending.replace(Default::default()).next;
        }
        for mut cursor in [heads.resident.take(), heads.joined.take()] {
            while let Some(writer) = cursor {
                writer.observers.dequeue();
                cursor = writer.link.replace(None).and_then(|mut p| p.next.take());
            }
        }
    }
}
