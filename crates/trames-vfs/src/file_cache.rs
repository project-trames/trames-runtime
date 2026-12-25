// SPDX-License-Identifier: GPL-3.0-or-later
//! Private-disk read cache. Mmap and ordinary IO retain the same bytes and
//! physical owner. Reclaim drops only clean pages with no external byte pin.
use crate::operation::Exclusive;
use crate::{Errno, Result};
use alloc::sync::{Arc, Weak};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering, Ordering::Relaxed};
use trames_memory::{
    CgroupMemoryKind, CgroupReclaim, MappedResidents, MemoryCgroup, SharedPage, PAGE_SIZE,
};
use trames_shared::prelude::*;
use trames_shared::{
    collections::CatalogMap,
    state::{Catalog, Slot},
};

// Eviction target, never a ceiling on mappings or pinned physical pages.
const MAX_PAGES: usize = 256;
const MISS_SCAN: usize = 32;

// Temporary transfer size, independent of file size and cache residency.
pub(super) const READ_WINDOW: usize = 64 * 1024;

/// Lives under one PlainFile byte read scope only. A miss can fetch adjacent
/// requested pages, but each page still wins its own fill, charge and byte
/// publication. A concurrent hit always takes precedence over these bytes.
#[derive(Default)]
pub(super) struct ReadWindow {
    base: u64,
    bytes: Vec<u8>,
}
impl ReadWindow {
    pub(super) fn page(
        &mut self,
        cache: &Cache,
        base: u64,
        end: u64,
        length: u64,
        mut read: impl FnMut(u64, usize) -> Result<Vec<u8>>,
    ) -> Result<Vec<u8>> {
        debug_assert!(base.is_multiple_of(PAGE_SIZE) && base < end && end <= length);
        let valid = (length - base).min(PAGE_SIZE) as usize;
        let mut offset = (base - self.base) as usize;
        if offset >= self.bytes.len() {
            // Never read across a known cached or mapped page, or beyond
            // the last page the caller requested. Throttled requests retain
            // their original page admission and resume granularity.
            let mut count = valid;
            if end - base > PAGE_SIZE && !crate::cgroup::io_limited() {
                let pages = (end - base).min(READ_WINDOW as u64).div_ceil(PAGE_SIZE);
                let stop = cache
                    .next(base + PAGE_SIZE)
                    .map_or(length, |(at, _)| at.min(length));
                count = (stop - base).min(pages * PAGE_SIZE) as usize;
            }
            self.bytes = read(base, count)?;
            self.base = base;
            offset = 0;
        }
        // A short device transfer in the middle of a page is not EOF.
        // Never publish a zero tail for bytes still present in the inode.
        while self.bytes.len() - offset < valid {
            let at = self.bytes.len() - offset;
            let more = read(base + at as u64, valid - at)?;
            if more.is_empty() {
                return Err(Errno(5));
            }
            self.bytes
                .try_reserve_exact(more.len())
                .map_err(|_| Errno(12))?;
            self.bytes.extend(more);
        }
        if offset == 0 && valid == self.bytes.len() {
            return Ok(core::mem::take(&mut self.bytes));
        }
        let mut page = Vec::new();
        page.try_reserve_exact(valid).map_err(|_| Errno(12))?;
        page.extend_from_slice(&self.bytes[offset..offset + valid]);
        Ok(page)
    }
}

#[derive(Clone)]
pub(super) struct Contents {
    pub bytes: Arc<SharedPage>,
    pub valid: usize,
}
// Plain pages own a bit. A shmem page references its existing file window
// so IO, cached projections, direct mmap, sync and truncate cannot diverge.
pub(super) enum Dirty {
    Local(AtomicBool),
    Shared(Arc<trames_memory::shmem::ShmemSet>, u64),
}
impl Default for Dirty {
    fn default() -> Self {
        Self::Local(AtomicBool::new(false))
    }
}
impl Dirty {
    pub fn load(&self, order: Ordering) -> bool {
        match self {
            Self::Local(bit) => bit.load(order),
            Self::Shared(set, bit) => set.dirty_word().load(order) & bit != 0,
        }
    }
    pub fn swap(&self, value: bool, order: Ordering) -> bool {
        match self {
            Self::Local(bit) => bit.swap(value, order),
            Self::Shared(set, bit) => {
                let old = if value {
                    set.dirty_word().fetch_or(*bit, order)
                } else {
                    set.dirty_word().fetch_and(!bit, order)
                };
                old & bit != 0
            }
        }
    }
    pub fn store(&self, value: bool, order: Ordering) {
        if let Self::Local(bit) = self {
            bit.store(value, order);
        } else {
            self.swap(value, order);
        }
    }
}
// The original cache page is the unit of retention. A mapping keeps that
// page alive, including both its physical account and its dirty bit.
#[derive(Default)]
pub(super) struct PageState {
    pub owners: MappedResidents,
    pub dirty: Dirty,
}
impl PageState {
    pub fn new(kind: CgroupMemoryKind) -> Self {
        Self {
            owners: MappedResidents::with_kind(kind),
            dirty: Default::default(),
        }
    }
}
pub(super) struct Page {
    state: PageState,
    contents: Slot<Option<Contents>>,
    #[cfg(any(target_os = "none", test))]
    reading: Slot<Option<Arc<crate::disk_provider::device::Submission>>>,
    fill: Exclusive,
}
impl core::ops::Deref for Page {
    type Target = PageState;
    fn deref(&self) -> &Self::Target {
        &self.state
    }
}
impl Page {
    fn recycled(mut page: Arc<Self>) -> Option<Arc<Self>> {
        let original = Arc::get_mut(&mut page)?;
        if !original.state.owners.reset_cache() {
            return None;
        }
        // These bytes retire, rather than become a new allocation's identity.
        // A weak byte observer must see them die even when metadata is reused.
        #[cfg(any(target_os = "none", test))]
        drop(original.reading.replace(None));
        drop(original.contents.replace(None));
        original.dirty.store(false, Relaxed);
        Some(page)
    }
    pub fn new(kind: CgroupMemoryKind) -> Arc<Self> {
        Arc::new(Self {
            state: PageState::new(kind),
            contents: Slot::default(),
            #[cfg(any(target_os = "none", test))]
            reading: Slot::default(),
            fill: Exclusive::default(),
        })
    }
    pub fn contents(&self) -> Option<Contents> {
        self.contents.with(|contents| contents.clone())
    }
    pub fn adopt(&self, charge: &trames_memory::CgroupPageCharge) {
        if self.contents.with(|contents| contents.is_none()) {
            self.owners.adopt_cache(charge);
        }
    }
    pub fn load(
        &self,
        resource: Option<Arc<dyn CgroupReclaim>>,
        read: impl FnOnce() -> Result<Vec<u8>>,
    ) -> Result<Contents> {
        if let Some(contents) = self.contents() {
            return Ok(contents);
        }
        // PlainFile serializes changes of layout. Only concurrent fills of
        // the very same page need to wait. A failed fill owns no byte loan.
        let _fill = self.fill.for_caller()?;
        if let Some(contents) = self.contents() {
            return Ok(contents);
        }
        let charge = self
            .owners
            .cache_charge()
            .map_err(crate::resource_io::memory_error)?;
        if let Some(resource) = resource {
            // This fill registers again for every new physical allocation.
            // Root-owned bytes need no per-page weak-resource vector; mapped
            // providers keep their separate long-lived reclaimer registration.
            charge.register_reclaimer(&resource);
        }
        drop(charge);
        let mut input = match read() {
            Ok(input) => input,
            Err(error) => {
                self.owners.cancel_cache();
                return Err(error);
            }
        };
        let valid = input.len();
        assert!(valid <= PAGE_SIZE as usize, "one cache page per read");
        // A complete backend page already owns exactly these bytes. Keep that
        // allocation rather than allocate and copy a second physical buffer.
        // Short EOF input still publishes a full, zero-tailed canonical page.
        input.resize(PAGE_SIZE as usize, 0);
        let bytes = input.into_boxed_slice().try_into().unwrap();
        let loaded = Contents {
            bytes: Arc::new(SharedPage::from_box(bytes)),
            valid,
        };
        self.owners
            .publish_cache(&loaded.bytes)
            .map_err(crate::resource_io::memory_error)?;
        #[cfg(any(target_os = "none", test))]
        drop(self.reading.replace(None));
        drop(self.contents.replace(Some(loaded.clone())));
        Ok(loaded)
    }
    /// Only the enclosing inode byte writer changes valid lengths. Pin
    /// bytes across the copy, without holding the publication slot during IO.
    fn update(&self, write: impl FnOnce(&SharedPage, usize) -> usize) {
        #[cfg(any(target_os = "none", test))]
        drop(self.reading.replace(None));
        let Some(snapshot) = self.contents() else {
            return;
        };
        let valid = write(&snapshot.bytes, snapshot.valid);
        self.contents.with(|current| {
            if let Some(current) = current
                .as_mut()
                .filter(|c| Arc::ptr_eq(&snapshot.bytes, &c.bytes))
            {
                current.valid = valid;
            }
        });
    }
    pub fn zero(&self, start: usize, end: usize) {
        self.update(|page, valid| {
            page.with_write(start, end - start, |bytes| bytes.fill(0));
            valid
        });
    }
    pub fn zero_tail(&self, from: usize) {
        self.update(|page, valid| {
            page.with_write(from, PAGE_SIZE as usize - from, |bytes| bytes.fill(0));
            valid.min(from)
        });
    }
    pub fn invalidate(&self) {
        #[cfg(any(target_os = "none", test))]
        drop(self.reading.replace(None));
        let retired = self.contents.replace(None);
        self.owners.invalidate_cache();
        self.dirty.store(false, Relaxed);
        drop(retired);
    }
}
// Persistent directory snapshots can still name an evicted entry. Serialize
// handing out its page with detaching the last cache-owned reference. An old
// snapshot can never hand out recycled metadata for a different offset.
struct Entry(Slot<Option<Arc<Page>>>);
impl Entry {
    fn pin(&self) -> Option<Arc<Page>> {
        self.0.load()
    }
    fn detachable(page: &Page, clean_only: bool) -> bool {
        #[cfg(any(target_os = "none", test))]
        if clean_only
            && page
                .reading
                .with(|r| r.as_ref().is_some_and(|io| Arc::strong_count(io) > 1))
        {
            return false;
        }
        !clean_only
            || (!page.dirty.load(Relaxed)
                && page.contents.with(|contents| {
                    contents
                        .as_ref()
                        .is_none_or(|data| Arc::strong_count(&data.bytes) == 1)
                }))
    }
    fn detach(&self, clean_only: bool) -> Option<Arc<Page>> {
        self.detach_if(|page| Self::detachable(page, clean_only))
    }
    fn detach_if(&self, check: impl FnOnce(&Page) -> bool) -> Option<Arc<Page>> {
        self.0.with(|current| {
            let page = Arc::get_mut(current.as_mut()?)?;
            check(page).then(|| current.take().unwrap())
        })
    }
    fn reclaim(&self, physical: &Weak<SharedPage>) -> Option<Arc<Page>> {
        // A truncate and subsequent refill can keep the entry while
        // transferring ownership of its new physical page to another group.
        self.detach_if(|page| {
            !page.dirty.load(Relaxed)
                && page.contents.with(|current| {
                    current.as_ref().is_some_and(|data| {
                        physical.as_ptr() == Arc::as_ptr(&data.bytes)
                            && Arc::strong_count(&data.bytes) == 1
                    })
                })
        })
    }
}
type Pages = CatalogMap<u64, Arc<Entry>>;

#[derive(Default)]
pub(super) struct Cache {
    pages: Catalog<Pages>,
    // A retained prefix must not restart the search at each mapping miss.
    reclaim_cursor: AtomicU64,
    #[cfg(test)]
    miss_probes: core::sync::atomic::AtomicUsize,
}
impl Cache {
    pub(super) fn resident_pages(&self) -> usize {
        self.pages.inspect(|pages| pages.len())
    }
    fn lookup(&self, offset: u64) -> Option<Arc<Page>> {
        self.pages.inspect(|pages| pages.get(&offset)?.pin())
    }
    pub fn resident(&self, offset: u64) -> bool {
        self.lookup(offset & !(PAGE_SIZE - 1))
            .is_some_and(|page| page.contents.with(|contents| contents.is_some()))
    }
    /// Called under this inode's original layout exclusion after writeback.
    /// Old executor/native byte pins keep their physical leases independently.
    pub fn discard_mapped(
        &self,
        offset: u64,
        owners: &MappedResidents,
        bytes: &Arc<SharedPage>,
        publish_owner: impl FnOnce(),
    ) -> bool {
        let Some(page) = self.lookup(offset) else {
            return false;
        };
        if !core::ptr::eq(&page.owners, owners) || page.dirty.load(Relaxed) {
            return false;
        }
        let Some(_fill) = page.fill.try_enter() else {
            return false;
        };
        if !page.contents.with(|contents| {
            contents
                .as_ref()
                .is_some_and(|old| Arc::ptr_eq(&old.bytes, bytes))
        }) {
            return false;
        }
        if !page.owners.mark_reclaimed() {
            return false;
        }
        let retired = page.contents.replace(None);
        // The mm checkpoint can run as soon as it observes the first
        // invalidated charge. Publish its group while fill is excluded.
        publish_owner();
        page.owners.invalidate_evicted_cache();
        drop(retired);
        true
    }
    /// A multi-page fast read may copy resident data, but must not issue a
    /// series of new backend requests which can start waiting halfway through.
    /// None is a before-IO fallback; copied cache hits have no IO side effects.
    pub(super) fn read_resident_into(
        &self,
        offset: u64,
        count: usize,
        out: &mut Vec<u8>,
    ) -> Option<Result<()>> {
        let before = out.len();
        if out.try_reserve_exact(count).is_err() {
            return Some(Err(crate::Errno(12)));
        }
        while out.len() - before < count {
            let at = offset + (out.len() - before) as u64;
            let base = at & !(PAGE_SIZE - 1);
            let Some(page) = self.lookup(base) else {
                out.truncate(before);
                return None;
            };
            let Some(contents) = page.contents() else {
                out.truncate(before);
                return None;
            };
            let within = (at - base) as usize;
            let chunk = (count - (out.len() - before)).min(contents.valid.saturating_sub(within));
            if chunk == 0 {
                break;
            }
            let start = out.len();
            out.resize(start + chunk, 0);
            contents.bytes.copy_read(within, &mut out[start..]);
        }
        Some(Ok(()))
    }
    fn remove_entry(&self, offset: u64, entry: &Arc<Entry>) {
        self.pages.edit(|pages| {
            if pages
                .get(&offset)
                .is_some_and(|current| Arc::ptr_eq(current, entry))
            {
                pages.remove(&offset);
            }
        });
    }
    fn recycle(&self) -> Option<Arc<Page>> {
        let cursor = self.reclaim_cursor.load(Relaxed);
        let (next, probes, victim) = self.pages.inspect(|pages| {
            let mut next = cursor;
            let mut probes = 0;
            let victim = if pages.len() >= MAX_PAGES {
                pages
                    .range(cursor..)
                    .chain(pages.range(..cursor))
                    .take(MISS_SCAN)
                    .find_map(|(&offset, entry)| {
                        next = offset.checked_add(PAGE_SIZE).unwrap_or(0);
                        probes += 1;
                        let page = entry.pin()?;
                        (Arc::strong_count(&page) == 2 && Entry::detachable(&page, true))
                            .then(|| (offset, entry.clone()))
                    })
            } else {
                None
            };
            (next, probes, victim)
        });
        if probes != 0 {
            // Just a hint. Two simultaneous misses may examine the same
            // range, but only one can detach a particular entry.
            self.reclaim_cursor.store(next, Relaxed);
            #[cfg(test)]
            self.miss_probes.fetch_add(probes, Relaxed);
        }
        let (offset, entry) = victim?;
        let page = entry.detach(true)?;
        self.remove_entry(offset, &entry);
        Page::recycled(page)
    }
    pub fn page(&self, offset: u64) -> Arc<Page> {
        debug_assert!(offset.is_multiple_of(PAGE_SIZE));
        if let Some(page) = self.lookup(offset) {
            return page;
        }
        let page = self
            .recycle()
            .unwrap_or_else(|| Page::new(CgroupMemoryKind::File));
        let entry = Arc::new(Entry(Slot::new(Some(page.clone()))));
        self.pages.edit(|pages| {
            if let Some(previous) = pages.get(&offset).and_then(|entry| entry.pin()) {
                return previous;
            }
            pages.insert(offset, entry.clone());
            page.clone()
        })
    }
    pub fn load(
        self: &Arc<Self>,
        offset: u64,
        read: impl FnOnce() -> Result<Vec<u8>>,
    ) -> Result<Contents> {
        let page = self.page(offset);
        let resource: Arc<dyn CgroupReclaim> = self.clone();
        page.load(Some(resource), read)
    }
    // The caller holds the inode byte read scope and the demand page's
    // fill claim. Never wait on a neighbour or leave a claim on a parked task.
    #[cfg(any(target_os = "none", test))]
    pub(super) fn submit_read(
        self: &Arc<Self>,
        source: &Arc<crate::storage::DiskBacking>,
        channel: &dyn crate::disk_provider::device::Channel,
        offset: u64,
        end: u64,
        length: u64,
    ) -> Result<Arc<crate::disk_provider::device::Submission>> {
        use crate::disk_provider::device::Submission;
        let remaining = length - offset;
        let first =
            Submission::prepare_read(source, offset, remaining.min(PAGE_SIZE) as usize, false)?;
        // Isolated faults stay single-page. Sequential faults and explicit
        // reads share the same window. Never spend speculative IO credits
        // for throttled reads, or run past the last page of a short read.
        let sequential = end == offset && offset >= PAGE_SIZE && self.resident(offset - PAGE_SIZE);
        let bytes = if sequential { remaining } else { end - offset };
        let count = bytes.min(READ_WINDOW as u64).div_ceil(PAGE_SIZE) as usize;
        if count <= 1 || crate::cgroup::io_limited() {
            channel
                .submit(first.request(), &[], first.clone())
                .map_err(|busy| busy.pending())?;
            return Ok(first);
        }
        let mut pages = Vec::with_capacity(count - 1);
        for i in 1..count {
            let page = self.page(offset + i as u64 * PAGE_SIZE);
            if page.contents().is_some() || page.reading.with(|r| r.is_some()) {
                break;
            }
            pages.push(page);
        }
        let mut claims = Vec::with_capacity(pages.len());
        let mut reads = Vec::with_capacity(pages.len() + 1);
        reads.push(first.clone());
        for page in &pages {
            let Some(claim) = page.fill.try_enter() else {
                break;
            };
            if page.contents().is_some() || page.reading.with(|r| r.is_some()) {
                break;
            }
            let at = offset + reads.len() as u64 * PAGE_SIZE;
            // A concurrent throttle change or allocation failure may
            // shorten speculation, never replace the demand page's wait.
            let Ok(Ok(read)) = crate::resource_io::resource_attempt(|| {
                Submission::prepare_read(source, at, (length - at).min(PAGE_SIZE) as usize, true)
            }) else {
                break;
            };
            reads.push(read);
            claims.push(claim);
        }
        let accepted = channel
            .submit_reads(&reads)
            .map_err(|busy| busy.pending())?;
        debug_assert!((1..=reads.len()).contains(&accepted));
        for (page, read) in pages.iter().zip(reads.into_iter().take(accepted).skip(1)) {
            drop(page.reading.replace(Some(read)));
        }
        Ok(first)
    }
    // Restartable reads and page faults share a fill. The inode read guard
    // and the page fill claim both end before the scheduler sees a wait.
    // A byte writer detaches the original request before changing the page.
    #[cfg(any(target_os = "none", test))]
    pub(super) fn fault(
        self: &Arc<Self>,
        offset: u64,
        read: impl FnOnce() -> Result<Arc<crate::disk_provider::device::Submission>>,
    ) -> Result<Contents> {
        let page = self.page(offset);
        page.load(Some(self.clone()), || {
            if let Some(request) = page.reading.with(|r| r.clone()) {
                let Some(result) = request.take() else {
                    return Err(crate::resource_io::disk_read(request));
                };
                drop(page.reading.replace(None));
                // A speculative backend failure is not an error on a future
                // read. Retry only that page, with the real reader's admission.
                if result.is_ok() || !request.speculative() {
                    return result;
                }
            }
            let request = read()?;
            if let Some(result) = request.take() {
                return result;
            }
            drop(page.reading.replace(Some(request.clone())));
            Err(crate::resource_io::disk_read(request))
        })
    }
    /// Called under the original PlainFile byte-write transaction. IO is
    /// write-through, so all retained cache pages remain reconstructible.
    #[cfg(test)]
    pub fn written(&self, offset: u64, input: &[u8]) {
        self.written_from(offset, input, None)
    }
    pub fn written_from(&self, offset: u64, input: &[u8], source: Option<&SharedPage>) {
        let end = offset + input.len() as u64;
        self.visit(offset & !(PAGE_SIZE - 1), end, |base, page| {
            page.update(|bytes, valid| {
                let from = offset.max(base);
                let to = end.min(base + PAGE_SIZE);
                // MAP_SHARED stores can race this older device snapshot.
                // It must never be copied back over its own live source.
                if !source.is_some_and(|page| core::ptr::eq(page, bytes)) {
                    bytes.copy_write(
                        (from - base) as usize,
                        &input[(from - offset) as usize..(to - offset) as usize],
                    );
                }
                valid.max((to - base) as usize)
            });
        });
    }
    // Pin one page at a time. Never replay a byte operation on catalog retry.
    fn visit(&self, mut start: u64, end: u64, mut visit: impl FnMut(u64, &Page)) {
        while start < end {
            let Some((offset, page)) = self.pages.inspect(|pages| {
                pages
                    .range(start..end)
                    .find_map(|(&offset, entry)| Some((offset, entry.pin()?)))
            }) else {
                break;
            };
            visit(offset, &page);
            start = offset.saturating_add(PAGE_SIZE);
        }
    }
    pub fn truncated(&self, length: u64) {
        let mut start = length & !(PAGE_SIZE - 1);
        if start < length {
            if let Some(page) = self.lookup(start) {
                page.update(|bytes, _| {
                    let keep = (length - start) as usize;
                    bytes.with_write(keep, PAGE_SIZE as usize - keep, |tail| tail.fill(0));
                    keep
                });
            }
            start = start.saturating_add(PAGE_SIZE);
        }
        // Preserve original metadata for retained mappings, even beyond EOF.
        while let Some((base, entry)) = self.next(start) {
            if let Some(page) = entry.pin() {
                page.invalidate();
            }
            if entry.detach(false).is_some() {
                self.remove_entry(base, &entry);
            }
            let Some(next) = base.checked_add(PAGE_SIZE) else {
                break;
            };
            start = next;
        }
    }
    pub fn extended(&self, before: u64, length: u64) {
        self.visit(before & !(PAGE_SIZE - 1), length, |base, page| {
            #[cfg(any(target_os = "none", test))]
            drop(page.reading.replace(None));
            page.contents.with(|contents| {
                if let Some(contents) = contents {
                    contents.valid = length.saturating_sub(base).min(PAGE_SIZE) as usize;
                }
            });
        });
    }
    fn next(&self, start: u64) -> Option<(u64, Arc<Entry>)> {
        self.pages.inspect(|pages| {
            pages
                .range(start..)
                .next()
                .map(|(&base, entry)| (base, entry.clone()))
        })
    }
}
impl CgroupReclaim for Cache {
    fn reclaim(&self, group: &MemoryCgroup, bytes: usize) -> usize {
        let mut freed = 0usize;
        let mut start = 0;
        while freed < bytes {
            // Walk each skipped prefix once. The observer only selects a
            // candidate. Detachment and accounting take place after validation.
            let candidate = self.pages.inspect(|pages| {
                pages.range(start..).find_map(|(&base, entry)| {
                    let page = entry.pin()?;
                    if Arc::strong_count(&page) != 2 || page.dirty.load(Relaxed) {
                        return None;
                    }
                    let physical = page.contents.with(|data| {
                        let bytes = &data.as_ref()?.bytes;
                        (Arc::strong_count(bytes) == 1).then(|| Arc::downgrade(bytes))
                    })?;
                    page.owners
                        .charged_within(group)
                        .then(|| (base, entry.clone(), physical))
                })
            });
            let Some((base, entry, physical)) = candidate else {
                break;
            };
            if let Some(page) = entry.reclaim(&physical) {
                self.remove_entry(base, &entry);
                if page.owners.mark_reclaimed() {
                    freed = freed.saturating_add(PAGE_SIZE as usize);
                }
            }
            let Some(next) = base.checked_add(PAGE_SIZE) else {
                break;
            };
            start = next;
        }
        freed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use trames_memory::{CgroupMemoryKind, CgroupMemoryTarget, CgroupPageCharge};

    #[test]
    fn contiguous_misses_stop_at_cached_pages_and_eof() {
        let cache = Arc::new(Cache::default());
        let mut input = ReadWindow::default();
        let mut requests = vec![];
        let p = PAGE_SIZE as usize;
        let length = 22 * p + 131;
        let bytes: Vec<_> = (0..length).map(|i| (i / p) as u8).collect();
        cache.load(18 * PAGE_SIZE, || Ok(vec![99; p])).unwrap();
        for base in (0..length).step_by(p) {
            let loaded = cache
                .load(base as u64, || {
                    input.page(
                        &cache,
                        base as u64,
                        length as u64,
                        length as u64,
                        |at, count| {
                            let at = at as usize;
                            requests.push((at, count));
                            Ok(bytes[at..at + count].to_vec())
                        },
                    )
                })
                .unwrap();
            let mut actual = vec![0; loaded.valid];
            loaded.bytes.copy_read(0, &mut actual);
            let expected = if base == 18 * p { 99 } else { (base / p) as u8 };
            assert_eq!(actual, vec![expected; p.min(length - base)]);
        }
        assert_eq!(
            requests,
            [(0, 16 * p), (16 * p, 2 * p), (19 * p, 3 * p + 131)]
        );
    }

    #[test]
    fn short_reads_complete_only_the_missing_suffix_and_never_poison_a_page() {
        let cache = Arc::new(Cache::default());
        let mut input = ReadWindow::default();
        let end = PAGE_SIZE + 1;
        let length = 9 * PAGE_SIZE;
        let first = input
            .page(&cache, 0, end, length, |at, n| {
                assert_eq!((at, n), (0, 8192));
                Ok(vec![1; 4100])
            })
            .unwrap();
        assert_eq!(first, vec![1; 4096]);
        let mut at = 4100;
        let second = input
            .page(&cache, PAGE_SIZE, end, length, |offset, n| {
                assert_eq!(offset, at);
                assert_eq!(n, 8192 - at as usize);
                let take = n.min(700);
                at += take as u64;
                Ok(vec![2; take])
            })
            .unwrap();
        assert_eq!(at, 8192);
        assert_eq!(&second[..4], &[1; 4]);
        assert_eq!(&second[4..], &[2; 4092]);

        let mut cold = ReadWindow::default();
        assert!(matches!(
            cache.load(0, || cold.page(&cache, 0, end, length, |_, _| Ok(vec![]))),
            Err(Errno(5))
        ));
        assert!(!cache.resident(0));
    }

    fn enter(
        group: &Arc<MemoryCgroup>,
    ) -> (Arc<CgroupMemoryTarget>, trames_memory::CgroupMemoryScope) {
        let target = Arc::new(CgroupMemoryTarget::default());
        target.set(Some(group.clone()));
        let scope = target.scope();
        (target, scope)
    }
    #[test]
    fn pressure_selection_does_not_follow_a_reloaded_page_to_another_group() {
        let first = MemoryCgroup::new(None);
        let second = MemoryCgroup::new(None);
        let (target, _scope) = enter(&first);
        let cache = Arc::new(Cache::default());
        let original = cache.load(0, || Ok(vec![1])).unwrap();
        let selected = Arc::downgrade(&original.bytes);
        let entry = cache.pages.inspect(|pages| pages.get(&0).unwrap().clone());
        let keep = entry.pin().unwrap();
        drop(original);
        cache.truncated(0);
        target.set(Some(second.clone()));
        drop(cache.load(0, || Ok(vec![2])).unwrap());
        drop(keep);
        assert!(entry.reclaim(&selected).is_none());
        assert_eq!(first.current(), 0);
        assert_eq!(second.current(), PAGE_SIZE as usize);
        assert_eq!(first.reclaim(PAGE_SIZE as usize), 0);
        assert_eq!(second.reclaim(PAGE_SIZE as usize), PAGE_SIZE as usize);
    }

    #[test]
    fn stale_directory_cannot_pin_a_page_recycled_for_another_offset() {
        let cache = Cache::default();
        let first = cache.page(0);
        let original = Arc::as_ptr(&first);
        let retired = cache.pages.inspect(|pages| pages.get(&0).unwrap().clone());
        assert!(retired.detach(true).is_none());
        let owner = first.clone();
        drop(first);
        assert!(retired.detach(true).is_none());
        drop(owner);
        for i in 1..MAX_PAGES {
            drop(cache.page(i as u64 * PAGE_SIZE));
        }
        let fresh = cache.page(MAX_PAGES as u64 * PAGE_SIZE);
        assert_eq!(Arc::as_ptr(&fresh), original);
        assert!(retired.pin().is_none());
        let replacement = cache.page(0);
        assert!(!Arc::ptr_eq(&fresh, &replacement));
        cache.remove_entry(0, &retired);
        assert!(Arc::ptr_eq(&replacement, &cache.page(0)));
    }

    #[test]
    fn concurrent_fill_issues_a_single_read_without_holding_the_directory() {
        let cache = Arc::new(Cache::default());
        let start = std::sync::Barrier::new(8);
        let count = core::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            let tasks: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        cache
                            .load(0, || {
                                count.fetch_add(1, Relaxed);
                                // Re-enter lookup and a different fill from the provider.
                                assert!(!cache.resident(0));
                                cache.load(PAGE_SIZE, || Ok(vec![7]))?;
                                Ok(vec![11])
                            })
                            .unwrap()
                            .bytes
                    })
                })
                .collect();
            for task in tasks {
                let bytes = task.join().unwrap();
                assert!(Arc::ptr_eq(
                    &bytes,
                    &cache.page(0).contents().unwrap().bytes
                ));
            }
        });
        assert_eq!(count.load(Relaxed), 1);
    }

    #[test]
    fn physical_pressure_reclaims_root_and_descendant_clean_pages_but_never_pins() {
        use core::sync::atomic::AtomicUsize;
        use trames_memory::{MemoryPressure, PressureMemory};
        let free = Arc::new(AtomicUsize::new(64 << 20));
        let sample = free.clone();
        let domain = MemoryPressure::physical(Arc::new(move || PressureMemory {
            total: 64 << 20,
            free: sample.load(Relaxed),
            available: sample.load(Relaxed),
        }));
        let root = domain.physical_root().unwrap();
        let child = MemoryCgroup::new(Some(root.clone()));
        let target = Arc::new(CgroupMemoryTarget::default());
        target.bind_pressure(&domain);
        let _scope = target.scope();
        let cache = Arc::new(Cache::default());
        let load = |i: u64| {
            cache
                .load(i * PAGE_SIZE, || Ok(vec![i as u8; PAGE_SIZE as usize]))
                .unwrap()
        };
        let pinned = load(0);
        let original = Arc::downgrade(&load(1).bytes);
        target.set(Some(child.clone()));
        let nested = Arc::downgrade(&load(2).bytes);
        target.set(None);
        assert_eq!(root.current(), 3 * PAGE_SIZE as usize);
        free.store(domain.watermarks()[1] - 1, Relaxed);
        drop(CgroupPageCharge::new(CgroupMemoryKind::Anonymous).unwrap());
        assert_eq!(root.current(), PAGE_SIZE as usize);
        assert_eq!(child.current(), 0);
        assert_eq!(domain.reclaimed(), 2);
        assert!(original.upgrade().is_none() && nested.upgrade().is_none());
        assert!(Arc::ptr_eq(&pinned.bytes, &load(0).bytes));
        drop(pinned);
        assert_eq!(root.reclaim(PAGE_SIZE as usize), PAGE_SIZE as usize);
    }

    #[test]
    fn ancestor_pressure_releases_original_cache_bytes_before_oom() {
        let parent = MemoryCgroup::new(None);
        let child = MemoryCgroup::new(Some(parent.clone()));
        parent.set_limit(PAGE_SIZE as usize);
        let (target, _scope) = enter(&child);
        let cache = Arc::new(Cache::default());
        let contents = cache.load(0, || Ok(vec![31; PAGE_SIZE as usize])).unwrap();
        let physical = Arc::downgrade(&contents.bytes);
        drop(contents);
        let anonymous = CgroupPageCharge::new(CgroupMemoryKind::Anonymous).unwrap();
        assert!(
            physical.upgrade().is_none(),
            "reclaim drops the physical allocation"
        );
        assert_eq!(child.current(), PAGE_SIZE as usize);
        assert_eq!(parent.current(), PAGE_SIZE as usize);
        assert!(target.take_oom().is_none());
        assert!(parent.format_stat().contains("pgsteal 1\n"));
        drop(anonymous);
        assert_eq!(parent.current(), 0);
    }
    #[test]
    fn reclaim_respects_original_group_dirty_state_and_byte_pins() {
        let first = MemoryCgroup::new(None);
        let other = MemoryCgroup::new(None);
        let (target, _scope) = enter(&first);
        let cache = Arc::new(Cache::default());
        let contents = cache.load(0, || Ok(vec![7; PAGE_SIZE as usize])).unwrap();
        target.set(Some(other.clone()));
        let again = cache
            .load(0, || panic!("cache hit must not read or recharge"))
            .unwrap();
        assert!(Arc::ptr_eq(&contents.bytes, &again.bytes));
        assert_eq!(other.current(), 0);
        assert_eq!(first.reclaim(PAGE_SIZE as usize), 0);
        drop(contents);
        drop(again);
        let page = cache.page(0);
        page.dirty.store(true, Relaxed);
        drop(page);
        assert_eq!(first.reclaim(PAGE_SIZE as usize), 0);
        cache.page(0).dirty.store(false, Relaxed);
        assert_eq!(other.reclaim(PAGE_SIZE as usize), 0);
        assert_eq!(first.reclaim(PAGE_SIZE as usize), PAGE_SIZE as usize);
        assert_eq!(first.current(), 0);
    }
    #[test]
    fn failed_read_releases_admission_and_growth_keeps_zero_holes() {
        let group = MemoryCgroup::new(None);
        let (_, _scope) = enter(&group);
        let cache = Arc::new(Cache::default());
        assert!(cache.load(0, || Err(Errno(5))).is_err());
        assert_eq!(group.current(), 0);
        let contents = cache.load(0, || Ok(vec![9; 2])).unwrap();
        cache.extended(2, 8);
        cache.written(7, &[3]);
        let mut bytes = [0; 8];
        contents.bytes.copy_read(0, &mut bytes);
        assert_eq!(bytes, [9, 9, 0, 0, 0, 0, 0, 3]);
        cache.truncated(1);
        contents.bytes.copy_read(0, &mut bytes);
        assert_eq!(bytes, [9, 0, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn partial_reclaim_skips_pins_dirty_and_foreign_pages_and_keeps_the_remaining_bytes() {
        let first = MemoryCgroup::new(None);
        let other = MemoryCgroup::new(None);
        let (target, _scope) = enter(&first);
        let cache = Arc::new(Cache::default());
        let pinned = cache.load(0, || Ok(vec![1; PAGE_SIZE as usize])).unwrap();
        drop(
            cache
                .load(PAGE_SIZE, || Ok(vec![2; PAGE_SIZE as usize]))
                .unwrap(),
        );
        cache.page(PAGE_SIZE).dirty.store(true, Relaxed);
        target.set(Some(other.clone()));
        let foreign = cache
            .load(2 * PAGE_SIZE, || Ok(vec![3; PAGE_SIZE as usize]))
            .unwrap();
        let foreign_bytes = Arc::downgrade(&foreign.bytes);
        drop(foreign);
        target.set(Some(first.clone()));
        drop(cache.page(3 * PAGE_SIZE)); // Unmaterialized metadata owns no bytes.
        let victim = cache
            .load(4 * PAGE_SIZE, || Ok(vec![4; PAGE_SIZE as usize]))
            .unwrap();
        let retired = Arc::downgrade(&victim.bytes);
        drop(victim);
        let retained = cache
            .load(5 * PAGE_SIZE, || Ok(vec![5; PAGE_SIZE as usize]))
            .unwrap();
        let remaining = Arc::downgrade(&retained.bytes);
        drop(retained);
        assert_eq!(cache.reclaim(&first, 0), 0);
        assert_eq!(first.current(), 4 * PAGE_SIZE as usize);
        assert_eq!(
            cache.reclaim(&first, PAGE_SIZE as usize),
            PAGE_SIZE as usize
        );
        assert!(retired.upgrade().is_none());
        assert!(foreign_bytes.upgrade().is_some());
        let remaining = remaining
            .upgrade()
            .expect("only the requested bytes were reclaimed");
        assert_eq!(first.current(), 3 * PAGE_SIZE as usize);
        assert_eq!(other.current(), PAGE_SIZE as usize);
        let mut value = [0; 1];
        pinned.bytes.copy_read(0, &mut value);
        assert_eq!(value, [1]);
        remaining.copy_read(0, &mut value);
        assert_eq!(value, [5]);
    }

    #[test]
    fn capacity_churn_retires_old_bytes_and_rebinds_only_unreferenced_metadata() {
        let first = MemoryCgroup::new(None);
        let next = MemoryCgroup::new(None);
        let (target, _scope) = enter(&first);
        let cache = Arc::new(Cache::default());
        let pinned = cache.load(0, || Ok(vec![7; PAGE_SIZE as usize])).unwrap();
        let mut retired = None;
        for index in 1..MAX_PAGES {
            let bytes = cache
                .load(index as u64 * PAGE_SIZE, || Ok(vec![8; PAGE_SIZE as usize]))
                .unwrap();
            if index == 1 {
                retired = Some(Arc::downgrade(&bytes.bytes));
            }
        }
        target.set(Some(next.clone()));
        let current = cache
            .load(MAX_PAGES as u64 * PAGE_SIZE, || {
                Ok(vec![9; PAGE_SIZE as usize])
            })
            .unwrap();
        assert!(retired.unwrap().upgrade().is_none());
        assert_eq!(first.current(), (MAX_PAGES - 1) * PAGE_SIZE as usize);
        assert_eq!(next.current(), PAGE_SIZE as usize);
        let current_bytes = Arc::downgrade(&current.bytes);
        drop(current);
        assert_eq!(next.reclaim(PAGE_SIZE as usize), PAGE_SIZE as usize);
        assert!(current_bytes.upgrade().is_none());
        assert_eq!(next.current(), 0);
        let mut value = [0; 1];
        pinned.bytes.copy_read(0, &mut value);
        assert_eq!(value, [7]);
    }

    #[test]
    fn mapped_prefix_has_bounded_miss_work_and_reclaim_still_finds_a_distant_victim() {
        const MAPPED: usize = 4096;
        let group = MemoryCgroup::new(None);
        group.set_limit(PAGE_SIZE as usize);
        let (_, _scope) = enter(&group);
        let cache = Arc::new(Cache::default());
        let mut pins: Vec<_> = (0..MAPPED)
            .map(|i| Some(cache.page(i as u64 * PAGE_SIZE)))
            .collect();
        assert_eq!(cache.pages.inspect(|pages| pages.len()), MAPPED);
        assert!(cache.miss_probes.load(Relaxed) <= MAPPED * MISS_SCAN);

        let victim = MAPPED / 2;
        let old = cache
            .load(victim as u64 * PAGE_SIZE, || {
                Ok(vec![7; PAGE_SIZE as usize])
            })
            .unwrap();
        let old_bytes = Arc::downgrade(&old.bytes);
        drop(old);
        pins[victim] = None;
        cache.reclaim_cursor.store(0, Relaxed);
        cache.miss_probes.store(0, Relaxed);
        let current = cache
            .load(MAPPED as u64 * PAGE_SIZE, || {
                Ok(vec![9; PAGE_SIZE as usize])
            })
            .unwrap();
        assert_eq!(cache.miss_probes.load(Relaxed), MISS_SCAN);
        assert!(old_bytes.upgrade().is_none());
        assert_eq!(group.current(), PAGE_SIZE as usize);
        assert!(!cache
            .pages
            .inspect(|pages| pages.contains_key(&(victim as u64 * PAGE_SIZE))));
        assert!(cache.pages.inspect(|pages| pages.contains_key(&0)));
        assert!(pins[0].is_some(), "mapped metadata cannot be recycled");
        let mut byte = [0];
        current.bytes.copy_read(0, &mut byte);
        assert_eq!(byte, [9]);
        drop(current);
        assert_eq!(group.reclaim(PAGE_SIZE as usize), PAGE_SIZE as usize);
        assert_eq!(group.current(), 0);
    }

    #[test]
    fn miss_cursor_wraps_and_eventually_recycles_unpinned_metadata() {
        let cache = Cache::default();
        let pins: Vec<_> = (0..MAX_PAGES)
            .map(|i| cache.page(i as u64 * PAGE_SIZE))
            .collect();
        let last = !(PAGE_SIZE - 1);
        drop(cache.page(last));
        cache.reclaim_cursor.store(last, Relaxed);
        let fresh = cache.page(MAX_PAGES as u64 * PAGE_SIZE);
        assert!(!cache.pages.inspect(|pages| pages.contains_key(&last)));
        assert_eq!(cache.reclaim_cursor.load(Relaxed), 0);
        assert!(cache.pages.inspect(|pages| pages.contains_key(&0)));
        drop(fresh);
        drop(pins);
        for i in 1..=MAX_PAGES {
            drop(cache.page((MAX_PAGES + i) as u64 * PAGE_SIZE));
        }
        assert!(!cache.pages.inspect(|pages| pages.contains_key(&0)));
    }
}
