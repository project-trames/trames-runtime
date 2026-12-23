// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest shmem ownership follows SharedFile's original resource, including
//! native mappings and transferred FDs. No resource/accounting thread exists.
use crate::operation::Exclusive;
use crate::Result;
use alloc::sync::Arc;
use core::{sync::atomic::AtomicBool, sync::atomic::AtomicU64, sync::atomic::Ordering::Relaxed};
use trames_memory::{
    CgroupMemoryContext, CgroupMemoryKind, CgroupPageCharge, CgroupReservation, MappedResidents,
    PAGE_SIZE,
};
use trames_shared::io;
use trames_shared::prelude::*;
use trames_shared::{
    collections::CatalogMap,
    state::{SingleWriter, Slot, WeakSet},
};
use trames_shared::{SharedFile, SharedFileAccess, SharedFileAccounting, SharedFileCharge};
struct Context(CgroupMemoryContext);
impl trames_shared::SharedFileContext for Context {
    fn enter(&self) -> Box<dyn core::any::Any> {
        match self.0.enter_if_absent() {
            Some(scope) => Box::new(scope),
            None => Box::new(()),
        }
    }
}

pub(super) struct Page {
    pub owners: Arc<MappedResidents>,
    pub dirty: Arc<AtomicBool>,
    pub generation: AtomicU64,
    fill: Exclusive,
    bytes: Slot<(u64, alloc::sync::Weak<trames_memory::SharedPage>)>,
    observers: WeakSet<crate::mapped::MappingState>,
}
impl Default for Page {
    fn default() -> Self {
        Self {
            owners: Arc::new(MappedResidents::with_kind(CgroupMemoryKind::Shmem)),
            dirty: Arc::default(),
            generation: AtomicU64::new(0),
            fill: Exclusive::default(),
            bytes: Slot::default(),
            observers: WeakSet::default(),
        }
    }
}
impl Page {
    pub fn observe(&self, state: &Arc<crate::mapped::MappingState>) {
        self.observers.insert(state);
    }
    // Cells are indexed in the original SharedFile, including for FDs
    // imported by another inode. Coalesce the actual changed pages of
    // each observer without widening a discarded suffix to the whole mm.
    fn publish_replacements(pages: Vec<(u64, Arc<Page>)>) {
        use trames_shared::intervals::Ranges;
        let mut affected = alloc::collections::BTreeMap::new();
        for (index, cell) in pages {
            let start = index * PAGE_SIZE;
            cell.observers.with_snapshot(|watchers| {
                for state in watchers.iter().filter_map(alloc::sync::Weak::upgrade) {
                    let (_, bytes) = affected
                        .entry(Arc::as_ptr(&state))
                        .or_insert_with(|| (state, Ranges::default()));
                    bytes.insert(start, start.saturating_add(PAGE_SIZE));
                }
            });
        }
        for (state, bytes) in affected.into_values() {
            for (&lo, &hi) in bytes.spans() {
                state.replaced(lo..hi);
            }
        }
    }
    pub fn load(&self, file: &SharedFile, offset: u64) -> Result<Arc<trames_memory::SharedPage>> {
        let cached = || {
            self.bytes.with(|(version, bytes)| {
                if *version == self.generation.load(Relaxed) {
                    bytes.upgrade()
                } else {
                    None
                }
            })
        };
        if let Some(bytes) = cached() {
            return Ok(bytes);
        }
        let _fill = self.fill.for_caller()?;
        if let Some(bytes) = cached() {
            return Ok(bytes);
        }
        let generation = self.generation.load(Relaxed);
        let mapping = file
            .map(offset as usize, PAGE_SIZE as usize)
            .map_err(crate::resource_io::host_errno)?;
        // SAFETY: original SharedFile geometry and lifetime are retained in the
        // mapping; CPU aliases all reuse this resource's weak canonical page.
        let bytes = unsafe { trames_memory::SharedPage::from_file_mapping(mapping) };
        self.owners.bind_cache(&bytes);
        self.owners
            .publish_cache(&bytes)
            .map_err(crate::resource_io::memory_error)?;
        drop(self.bytes.replace((generation, Arc::downgrade(&bytes))));
        Ok(bytes)
    }
}
struct Extent {
    allocation: CgroupReservation,
}
#[derive(Clone)]
struct Allocation {
    end: u64,
    resource: Arc<Extent>,
}
#[derive(Clone, Default)]
struct State {
    allocated: CatalogMap<u64, Allocation>,
    pages: CatalogMap<u64, Arc<Page>>,
}
#[derive(Default)]
struct Inner {
    // SharedFile owns structural admission, including cold page registration.
    // A provisional loan that can change extents cannot escape that admission.
    // The initial import prepares a private, unpublished Account.
    state: SingleWriter<State>,
}
#[derive(Default)]
pub(super) struct Account {
    inner: Arc<Inner>,
}
struct Loan {
    inner: Arc<Inner>,
    inserted: Vec<(u64, Allocation)>,
    pins: Vec<(u64, CgroupPageCharge)>,
    offset: usize,
    length: usize,
    access: SharedFileAccess,
    committed: bool,
}
impl Account {
    fn cell(&self, offset: u64) -> Arc<Page> {
        let index = offset / PAGE_SIZE;
        let state = self.inner.state.read();
        // A metadata lookup does not admit memory. Actual SharedFile map/write
        // transactions install the slice before bytes can be published.
        if let Some(cell) = state.pages.get(&index) {
            return cell.clone();
        }
        let cell = Arc::new(Page::default());
        if let Some((&base, allocation)) = state.allocated.range(..=index).next_back() {
            if index < allocation.end {
                cell.owners.adopt_cache(
                    &allocation
                        .resource
                        .allocation
                        .page((index - base) as usize)
                        .expect("existing shmem slice"),
                );
            }
        }
        drop(state);
        #[cfg(target_os = "none")]
        if self
            .inner
            .state
            .try_edit_unique(|state| state.pages.insert_spare(index, || cell.clone()))
            .is_some()
        {
            return cell;
        }
        self.inner.state.edit(|state| {
            state.pages.insert(index, cell.clone());
        });
        cell
    }
    pub fn has_allocated_after(&self, length: u64) -> bool {
        self.inner
            .state
            .read()
            .allocated
            .last_key_value()
            .is_some_and(|(_, allocation)| allocation.end > length.div_ceil(PAGE_SIZE))
    }
    fn publish(&self, inserted: &[(u64, Allocation)]) {
        #[cfg(target_os = "none")]
        if let [(base, allocation)] = inserted {
            if self
                .inner
                .state
                .try_edit_unique(|state| state.allocated.insert_spare(*base, || allocation.clone()))
                .is_some()
            {
                return;
            }
        }
        self.inner.state.edit(|state| {
            for (base, allocation) in inserted {
                state.allocated.insert(*base, allocation.clone());
            }
        });
    }
    fn prepare(&self, offset: usize, length: usize, access: SharedFileAccess) -> io::Result<Loan> {
        let end = offset
            .checked_add(length)
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        let first = offset as u64 / PAGE_SIZE;
        let last = (end as u64).div_ceil(PAGE_SIZE);
        let state = self.inner.state.read();
        let mut cursor = first;
        if let Some((_, allocation)) = state.allocated.range(..=first).next_back() {
            cursor = cursor.max(allocation.end.min(last));
        }
        let mut gaps = Vec::new();
        for (&begin, allocation) in state.allocated.range(first..last) {
            if begin > cursor {
                gaps.push(cursor..begin);
            }
            cursor = cursor.max(allocation.end.min(last));
        }
        if cursor < last {
            gaps.push(cursor..last);
        }
        drop(state);
        let mut inserted = Vec::with_capacity(gaps.len());
        for gap in gaps {
            let allocation =
                CgroupReservation::new((gap.end - gap.start) as usize, CgroupMemoryKind::Shmem)
                    .map_err(|error| match error {
                        trames_memory::MemoryError::Pending(fault) => {
                            trames_shared::ResourcePending::io_error(fault.wait)
                        }
                        trames_memory::MemoryError::BackingIo(code) => {
                            io::Error::from_raw_os_error(code as i32)
                        }
                        _ => io::Error::from(io::ErrorKind::OutOfMemory),
                    })?;
            inserted.push((
                gap.start,
                Allocation {
                    end: gap.end,
                    resource: Arc::new(Extent { allocation }),
                },
            ));
        }
        // The rollback journal is also the staged batch. Publish multiple
        // gaps together, after all reservations have succeeded.
        if !inserted.is_empty() {
            self.publish(&inserted);
        }
        let state = self.inner.state.read();
        let mut pins = Vec::new();
        // Map/IO pins inherit original allocation; merely preallocating a huge
        // zero extent never creates a per-page graph. Uncontrolled slices need
        // no per-page pin allocation either.
        let scan = state
            .allocated
            .range(..=first)
            .next_back()
            .map_or(first, |(&base, _)| base);
        for (&base, allocation) in state.allocated.range(scan..last) {
            let from = first.max(base);
            let to = last.min(allocation.end);
            if from >= to {
                continue;
            }
            if access != SharedFileAccess::Allocate && allocation.resource.allocation.controlled() {
                for index in from..to {
                    pins.push((
                        index,
                        allocation
                            .resource
                            .allocation
                            .page((index - base) as usize)
                            .expect("allocated shared IO slice"),
                    ));
                }
            }
            // Gaps were inserted in offset order. Existing allocations
            // already own their slices and need no mapping-directory walk.
            if inserted
                .binary_search_by_key(&base, |(start, _)| *start)
                .is_ok()
            {
                for (&index, cell) in state.pages.range(from..to) {
                    cell.owners.adopt_cache(
                        &allocation
                            .resource
                            .allocation
                            .page((index - base) as usize)
                            .expect("allocated shared mapping slice"),
                    );
                }
            }
        }
        Ok(Loan {
            inner: self.inner.clone(),
            inserted,
            pins,
            offset,
            length,
            access,
            committed: false,
        })
    }
}
impl SharedFileAccounting for Account {
    fn write_chunk(&self, offset: usize, length: usize) -> usize {
        let capacity = trames_memory::CgroupMemoryTarget::allocation_capacity();
        if capacity >= length.saturating_add(PAGE_SIZE as usize) {
            return length;
        }
        let first = offset as u64 / PAGE_SIZE;
        let last = ((offset + length) as u64).div_ceil(PAGE_SIZE);
        let mut pages = (capacity / PAGE_SIZE as usize) as u64;
        let state = self.inner.state.read();
        let scan = state
            .allocated
            .range(..=first)
            .next_back()
            .map_or(first, |(&base, _)| base);
        let mut cursor = first;
        let prefix = |end: u64| {
            let count = (end * PAGE_SIZE)
                .saturating_sub(offset as u64)
                .min(length as u64) as usize;
            if count == 0 {
                length.min(PAGE_SIZE as usize - offset % PAGE_SIZE as usize)
            } else {
                count
            }
        };
        for (&base, allocation) in state.allocated.range(scan..last) {
            if base > cursor {
                let gap = base - cursor;
                if gap > pages {
                    return prefix(cursor + pages);
                }
                pages -= gap;
            }
            cursor = cursor.max(allocation.end).min(last);
        }
        if last - cursor > pages {
            prefix(cursor + pages)
        } else {
            length
        }
    }
    fn context(&self) -> Option<Arc<dyn trames_shared::SharedFileContext>> {
        Some(Arc::new(Context(CgroupMemoryContext::capture())))
    }
    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
    fn reserve(
        &self,
        offset: usize,
        length: usize,
        access: SharedFileAccess,
    ) -> io::Result<Box<dyn SharedFileCharge>> {
        self.prepare(offset, length, access)
            .map(|loan| Box::new(loan) as Box<dyn SharedFileCharge>)
    }
    fn truncate(&self, length: usize) {
        let limit = (length as u64).div_ceil(PAGE_SIZE);
        let mut changed = Vec::new();
        self.inner.state.edit(|state| {
            let mut remove = Vec::new();
            for (&index, cell) in state.pages.range(limit..) {
                cell.owners.invalidate_cache();
                cell.dirty.store(false, Relaxed);
                cell.generation.fetch_add(1, Relaxed);
                if Arc::strong_count(cell) == 1 && Arc::strong_count(&cell.owners) == 1 {
                    remove.push(index);
                }
                changed.push((index, cell.clone()));
            }
            for index in remove {
                state.pages.remove(&index);
            }
            // Only the suffix and at most one intersecting extent change.
            while let Some((&base, allocation)) = state.allocated.last_key_value() {
                if allocation.end <= limit {
                    break;
                }
                let keep = limit.saturating_sub(base);
                allocation.resource.allocation.truncate(keep as usize);
                if keep != 0 {
                    state.allocated.get_mut(&base).unwrap().end = limit;
                    break;
                }
                state.allocated.remove(&base);
            }
        });
        if !changed.is_empty() {
            trames_memory::backing_invalidated();
        }
        Page::publish_replacements(changed);
    }
}
impl SharedFileCharge for Loan {
    fn changed(&self) -> bool {
        !self.inserted.is_empty()
    }
    fn commit(mut self: Box<Self>, used: usize) -> Arc<dyn Send + Sync> {
        debug_assert!(used <= self.length);
        if self.access == SharedFileAccess::Write && used < self.length {
            let last = if used == 0 {
                self.offset as u64 / PAGE_SIZE
            } else {
                ((self.offset + used) as u64).div_ceil(PAGE_SIZE)
            };
            self.pins.retain(|(index, _)| *index < last);
            self.discard_from(last);
        }
        self.committed = true;
        Arc::new(core::mem::take(&mut self.pins))
    }
}
impl Loan {
    fn discard_from(&self, last: u64) {
        // An already charged write can finish after SharedAllocation has
        // released its structural admission. It has only pins to release,
        // even on a short write, and must never republish the directory.
        if self.inserted.is_empty() {
            return;
        }
        let mut changed = Vec::new();
        self.inner.state.edit(|state| {
            for (base, staged) in &self.inserted {
                let resource = &staged.resource;
                if let Some(allocation) = state
                    .allocated
                    .get(base)
                    .filter(|allocation| Arc::ptr_eq(&allocation.resource, resource))
                {
                    let end = allocation.end;
                    let keep = last.max(*base).min(end);
                    if keep == end {
                        continue;
                    }
                    for (&index, cell) in state.pages.range(keep..end) {
                        cell.owners.invalidate_cache();
                        cell.generation.fetch_add(1, Relaxed);
                        changed.push((index, cell.clone()));
                    }
                    resource.allocation.truncate((keep - *base) as usize);
                    if keep == *base {
                        state.allocated.remove(base);
                    } else {
                        state.allocated.get_mut(base).unwrap().end = keep;
                    }
                }
            }
        });
        Page::publish_replacements(changed);
    }
}
impl Drop for Loan {
    fn drop(&mut self) {
        if self.committed || self.inserted.is_empty() {
            return;
        }
        // The original SharedFile allocation transaction excludes another
        // reserve/truncate while provisional extents are visible here.
        self.discard_from(self.offset as u64 / PAGE_SIZE);
    }
}
pub(super) fn install(file: &SharedFile, imported: bool) -> Result<()> {
    if file.accounting::<Account>().is_some() {
        return Ok(());
    }
    let _native_root = imported.then(|| CgroupMemoryContext::default().enter());
    let account = Arc::new(Account::default());
    if imported && !file.is_empty() {
        // Unknown native input existed before guest import. Existing guest
        // identities recover their original accounting through SharedFile.
        let _root = CgroupMemoryContext::default().enter();
        let loan = account
            .prepare(0, file.len(), SharedFileAccess::Allocate)
            .map_err(crate::resource_io::host_errno)?;
        let _pins = Box::new(loan).commit(file.len());
    }
    if let Err(error) = file.set_accounting(account) {
        if file.accounting::<Account>().is_none() {
            return Err(crate::resource_io::host_errno(error));
        }
    }
    Ok(())
}
pub(super) fn cell(file: &SharedFile, offset: u64) -> Result<Arc<Page>> {
    file.with_accounting::<Account, _>(|account| account.cell(offset))
        .map_err(crate::resource_io::host_errno)?
        .ok_or(crate::Errno(5))
}
pub(super) fn has_allocated_after(file: &SharedFile, length: u64) -> bool {
    file.accounting::<Account>()
        .is_some_and(|account| account.has_allocated_after(length))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Vfs;
    use trames_memory::{CgroupMemoryTarget, Memory, MemoryCgroup, MemoryError, Permissions};

    #[test]
    fn short_write_to_an_existing_extent_cannot_change_a_later_reservation() {
        let account = Account::default();
        let size = PAGE_SIZE as usize;
        let allocate = || {
            let charge = account
                .reserve(0, 2 * size, SharedFileAccess::Allocate)
                .unwrap();
            drop(charge.commit(2 * size));
        };
        allocate();
        let loan = account
            .reserve(0, 2 * size, SharedFileAccess::Write)
            .unwrap();
        assert!(!loan.changed());
        account.truncate(0);
        allocate();
        let before = account
            .inner
            .state
            .read()
            .allocated
            .get(&0)
            .unwrap()
            .resource
            .clone();
        drop(loan.commit(1));
        let state = account.inner.state.read();
        let after = state.allocated.get(&0).unwrap();
        assert!(Arc::ptr_eq(&after.resource, &before));
        assert_eq!(after.end, 2);
    }
    #[test]
    fn sparse_tail_truncate_preserves_prefix_and_existing_pins() {
        let group = MemoryCgroup::new(None);
        let target = Arc::new(CgroupMemoryTarget::default());
        target.set(Some(group.clone()));
        let _scope = target.scope();
        let file = SharedFile::anonymous().unwrap();
        install(&file, false).unwrap();
        let size = PAGE_SIZE as usize;
        file.set_len(12 * size).unwrap();
        file.reserve_range(size, 3 * size).unwrap();
        file.reserve_range(8 * size, 2 * size).unwrap();
        let before = cell(&file, PAGE_SIZE).unwrap();
        let retained = cell(&file, 9 * PAGE_SIZE).unwrap();
        let pin = retained.load(&file, 9 * PAGE_SIZE).unwrap();
        assert_eq!(group.current(), 5 * size);
        file.set_len(2 * size + 1).unwrap();
        assert_eq!(group.current(), 3 * size);
        assert_eq!(before.generation.load(Relaxed), 0);
        assert_eq!(retained.generation.load(Relaxed), 1);
        assert!(!has_allocated_after(&file, 3 * PAGE_SIZE));
        drop(pin);
        assert_eq!(group.current(), 2 * size);
        file.set_len(0).unwrap();
        assert_eq!(group.current(), 0);
    }
    #[test]
    fn registration_racing_allocation_and_truncate_keeps_one_live_cell() {
        let file = SharedFile::anonymous().unwrap();
        install(&file, false).unwrap();
        let first = cell(&file, 0).unwrap();
        let start = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                start.wait();
                for _ in 0..128 {
                    file.set_len(PAGE_SIZE as usize).unwrap();
                    file.reserve_range(0, PAGE_SIZE as usize).unwrap();
                    file.set_len(0).unwrap();
                }
            });
            for _ in 0..3 {
                scope.spawn(|| {
                    start.wait();
                    for _ in 0..256 {
                        assert!(Arc::ptr_eq(&cell(&file, 0).unwrap(), &first));
                    }
                });
            }
        });
        assert_eq!(first.generation.load(Relaxed), 128);
        assert!(!has_allocated_after(&file, 0));
    }

    #[test]
    fn native_mappings_keep_first_owner_until_the_last_physical_pin() {
        let first = MemoryCgroup::new(None);
        let second = MemoryCgroup::new(None);
        second.set_limit(0);
        let target = Arc::new(CgroupMemoryTarget::default());
        target.set(Some(first.clone()));
        let _scope = target.scope();
        let file = SharedFile::anonymous().unwrap();
        install(&file, false).unwrap();
        file.set_len(2 * PAGE_SIZE as usize).unwrap();
        assert_eq!(first.current(), 0);
        let original = file.map(PAGE_SIZE as usize, PAGE_SIZE as usize).unwrap();
        target.set(Some(second.clone()));
        let alias = file.map(PAGE_SIZE as usize, PAGE_SIZE as usize).unwrap();
        assert_eq!(first.current(), PAGE_SIZE as usize);
        assert_eq!(second.current(), 0);
        file.set_len(0).unwrap();
        assert_eq!(first.current(), PAGE_SIZE as usize);
        drop(original);
        assert_eq!(first.current(), PAGE_SIZE as usize);
        drop(alias);
        assert_eq!(first.current(), 0);
    }

    #[test]
    fn guest_mmap_is_lazy_and_ordinary_io_shares_its_physical_owner() {
        let first = MemoryCgroup::new(None);
        let second = MemoryCgroup::new(None);
        second.set_limit(PAGE_SIZE as usize);
        let target = Arc::new(CgroupMemoryTarget::default());
        target.set(Some(first.clone()));
        let _scope = target.scope();
        let mut v = Vfs::default();
        let fd = v.memfd_create(b"accounted", 0).unwrap();
        v.truncate_fd(fd, 2 * PAGE_SIZE).unwrap();
        let mut memory = Memory::default();
        for address in [0x10000, 0x20000] {
            memory
                .map_backed(
                    address,
                    v.mapping_pages(fd, 0, 2 * PAGE_SIZE, true, true).unwrap(),
                    true,
                    Permissions::RW,
                    false,
                )
                .unwrap();
        }
        assert_eq!(first.current(), 0, "mmap reserves address space only");
        target.set(Some(second.clone()));
        assert_eq!(memory.read_array::<1>(0x10000), Ok([0]));
        assert_eq!(memory.read_array::<1>(0x20000), Ok([0]));
        assert_eq!(second.current(), PAGE_SIZE as usize);
        assert_eq!(memory.read_array::<1>(0x11000), Err(MemoryError::Limit));
        target.set(Some(first.clone()));
        first.set_limit(0);
        assert_eq!(v.pwrite(fd, b"shared", 0), Ok(6));
        assert_eq!(memory.read_array::<6>(0x20000).unwrap(), *b"shared");
        assert_eq!(first.current(), 0);
        assert_eq!(second.current(), PAGE_SIZE as usize);
        let native = v
            .shared_file(fd)
            .unwrap()
            .map(0, PAGE_SIZE as usize)
            .unwrap();
        v.truncate_fd(fd, 0).unwrap();
        drop(memory);
        v.close(fd).unwrap();
        assert_eq!(second.current(), PAGE_SIZE as usize);
        drop(native);
        assert_eq!(second.current(), 0);
    }

    #[test]
    fn exported_actor_survives_native_delivery_and_explicit_root_stays_root() {
        let creator = MemoryCgroup::new(None);
        let sender = MemoryCgroup::new(None);
        let denied = MemoryCgroup::new(None);
        denied.set_limit(0);
        let target = Arc::new(CgroupMemoryTarget::default());
        target.set(Some(creator.clone()));
        let scope = target.scope();
        let file = SharedFile::anonymous().unwrap();
        install(&file, false).unwrap();
        file.set_len(4 * PAGE_SIZE as usize).unwrap();
        target.set(Some(sender.clone()));
        let (fd, transfer) = file.export().unwrap();
        let raw = file.duplicate_fd().unwrap();
        drop(scope);
        let native = std::thread::spawn(move || {
            let native = SharedFile::import(fd).unwrap();
            native.write_at(0, b"accepted actor").unwrap();
            let raw = SharedFile::import(raw).unwrap();
            raw.write_at(PAGE_SIZE, b"original resource actor").unwrap();
            native
        })
        .join()
        .unwrap();
        assert!(transfer.claimed());
        assert_eq!(sender.current(), PAGE_SIZE as usize);
        assert_eq!(creator.current(), PAGE_SIZE as usize);
        let _scope = target.scope();
        target.set(Some(denied.clone()));
        assert_eq!(
            native
                .write_at(3 * PAGE_SIZE, b"denied")
                .unwrap_err()
                .kind(),
            io::ErrorKind::OutOfMemory
        );
        target.set(None);
        native
            .write_at(2 * PAGE_SIZE, b"explicit root actor")
            .unwrap();
        assert_eq!(sender.current(), PAGE_SIZE as usize);
        assert_eq!(creator.current(), PAGE_SIZE as usize);
        assert_eq!(denied.current(), 0);
        native.set_len(0).unwrap();
        assert_eq!(sender.current(), 0);
        assert_eq!(creator.current(), 0);
    }

    #[test]
    fn bounded_shared_write_returns_completed_prefix_and_failure_refunds_extents() {
        let group = MemoryCgroup::new(None);
        group.set_limit(PAGE_SIZE as usize);
        let target = Arc::new(CgroupMemoryTarget::default());
        target.set(Some(group.clone()));
        let _scope = target.scope();
        let file = SharedFile::anonymous().unwrap();
        install(&file, false).unwrap();
        assert_eq!(
            file.write_at(100, &vec![7; 2 * PAGE_SIZE as usize])
                .unwrap(),
            PAGE_SIZE as usize - 100
        );
        assert_eq!(file.len(), PAGE_SIZE as usize);
        assert_eq!(group.current(), PAGE_SIZE as usize);
        file.set_len(0).unwrap();
        assert_eq!(group.current(), 0);
        let limited = SharedFile::anonymous_in(trames_shared::SharedBudget::new(0)).unwrap();
        install(&limited, false).unwrap();
        assert!(limited.reserve_range(0, PAGE_SIZE as usize).is_err());
        assert_eq!(
            group.current(),
            0,
            "native quota failure also refunds cgroup admission"
        );
    }
}
