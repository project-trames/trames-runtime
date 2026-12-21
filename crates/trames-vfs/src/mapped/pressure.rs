// SPDX-License-Identifier: GPL-3.0-or-later
//! Original mapped providers use existing writeback and layout admission.
use super::*;
use alloc::sync::Weak;
use trames_memory::{CgroupReclaim, CgroupWriteback, MemoryCgroup, PageWait, SyncExecutor};
use trames_shared::state::Catalog;

pub(super) struct Provider {
    node: Weak<Inode>,
    data: Arc<FileData>,
    state: Arc<MappingState>,
    pages: Arc<MetadataCell<BTreeMap<u64, Weak<FilePage>>>>,
    originals: Catalog<Vec<Weak<dyn Send + Sync>>>,
    executor: Slot<Option<Weak<dyn SyncExecutor>>>,
    writeback: CgroupWriteback,
}
impl Provider {
    pub(super) fn new(data: &MappedData, node: &NodeRef) -> Arc<Self> {
        Arc::new(Self {
            node: Arc::downgrade(node),
            data: data.data.clone(),
            state: data.state.clone(),
            pages: data.pages.clone(),
            originals: Default::default(),
            executor: Default::default(),
            writeback: CgroupWriteback::default(),
        })
    }
    pub(super) fn observe(&self, open: Arc<dyn Send + Sync>) {
        self.originals.edit(|originals| {
            originals.retain(|open| open.strong_count() != 0);
            if !originals
                .iter()
                .any(|old| core::ptr::addr_eq(old.as_ptr(), Arc::as_ptr(&open)))
            {
                originals.push(Arc::downgrade(&open));
            }
        });
        if let Some(executor) = crate::file_actor::sync_executor() {
            drop(self.executor.replace(Some(Arc::downgrade(&executor))));
        }
    }
}
impl CgroupReclaim for Provider {
    fn reclaim(&self, _: &MemoryCgroup, _: usize) -> usize {
        0
    }
    fn writeback(&self, group: &Arc<MemoryCgroup>, bytes: usize) -> Option<Arc<PageWait>> {
        let pages: trames_shared::collections::PageQueue<_> = self
            .pages
            .try_borrow()?
            .iter()
            .filter_map(|(&offset, page)| Some((offset, page.upgrade()?)))
            .filter(|(_, page)| page.owners.charged_within(group) && page.reconstructible())
            .take(bytes.div_ceil(PAGE_SIZE as usize))
            .collect();
        if pages.is_empty() {
            return None;
        }
        let generation = pages
            .iter()
            .map(|(_, page)| {
                (
                    page.identity,
                    page.version
                        .load(Ordering::Relaxed)
                        .wrapping_mul(2)
                        .wrapping_add(u64::from(page.dirty.load(Ordering::Relaxed))),
                )
            })
            .collect();
        let node = self.node.upgrade()?;
        let open = self
            .originals
            .inspect(|all| all.iter().find_map(Weak::upgrade))?;
        let executor = crate::file_actor::sync_executor()
            .or_else(|| self.executor.with(|executor| executor.as_ref()?.upgrade()))?;
        let resource = sync::Resource::pressure(
            node,
            open,
            self.data.clone(),
            self.state.clone(),
            pages,
            group.clone(),
        )?;
        self.writeback.submit(
            generation,
            group.clone(),
            bytes,
            Arc::new(resource),
            executor,
        )
    }
}
impl FilePage {
    fn reconstructible(&self) -> bool {
        matches!(&self.shared_reload, Some(PageStorage::Deferred { source, .. })
            if source.private_disk())
            && self.bytes.with(|storage| {
                self.current(storage)
                    && matches!(&**storage, PageStorage::Published { shared: false, .. })
            })
    }
    pub(super) fn discard_clean(&self, group: &MemoryCgroup) {
        if self.dirty.load(Ordering::Relaxed) || !self.owners.charged_within(group) {
            return;
        }
        let Some(PageStorage::Deferred {
            source,
            offset,
            state,
        }) = &self.shared_reload
        else {
            return;
        };
        let Some(_permit) = self.load_admission.try_enter() else {
            return;
        };
        let Some(owner) = self.owners.physical_owner() else {
            return;
        };
        // The layout writer excludes mutations. Detach only an unpinned
        // publication. A late fault observes deferred storage and waits on
        // the fill permit until cache retirement (or rollback) completes.
        let deferred = Arc::new(self.shared_reload.as_ref().unwrap().clone());
        let original = self.bytes.with(|storage| {
            if self.dirty.load(Ordering::Relaxed)
                || !matches!(&**storage, PageStorage::Published { shared: false, .. })
                || Arc::get_mut(storage).is_none()
            {
                return None;
            }
            Some(core::mem::replace(storage, deferred.clone()))
        });
        let Some(original) = original else {
            return;
        };
        let PageStorage::Published { bytes, .. } = &*original else {
            unreachable!()
        };
        if !source.discard_mapped_cache(*offset, &self.owners, bytes, || {
            drop(self.reclaimed_owner.replace(Arc::downgrade(&owner)));
        }) {
            let mut retired = original;
            self.bytes.with(|current| {
                if Arc::ptr_eq(current, &deferred) {
                    core::mem::swap(current, &mut retired);
                }
            });
            return;
        }
        self.source_generation.fetch_add(1, Ordering::Relaxed);
        drop(_permit);
        if let Some(state) = state.upgrade() {
            state.replaced(*offset..offset.saturating_add(PAGE_SIZE));
        }
    }
}
