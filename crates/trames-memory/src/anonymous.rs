// SPDX-License-Identifier: GPL-3.0-or-later
//! Unreached anonymous addresses own range metadata, not page descriptors.
use super::*;
use alloc::sync::Arc;
use std::sync::Mutex;

// A worker cannot borrow coordinator-owned VFS objects. Retain only the
// generation and virtual address until the existing mm checkpoint. Requests
// coalesce by page and never keep a cancelled waiter or a mapping alive.
pub(super) type Demands = trames_shared::memory::WeakIndex<PageWait>;
impl MemoryReport {
    pub(super) fn demand(&self, address: u64, mapping: u64) -> MemoryError {
        let requests = self.0.demands.get_or_publish(Default::default);
        if !self.alive() {
            return MemoryError::Unmapped(address);
        }
        let key = (u128::from(address & !(PAGE_SIZE - 1)) << 64) | u128::from(mapping);
        let (wait, created) = requests.intern(key, |_| true, Arc::default);
        // Retirement may have detached its batch just before installation.
        // A second actor can already hold the same wait.
        if !self.alive() {
            wait.finish();
            return MemoryError::Unmapped(address);
        }
        if created {
            self.wake_reads();
        }
        wait.fault(address)
    }
    pub(super) fn has_demands(&self) -> bool {
        self.0.demands.get().is_some_and(|q| q.slots() != 0)
    }
    pub(super) fn finish_demands(&self, mut memory: Option<&mut Memory>) {
        let Some(requests) = self.0.demands.get() else {
            return;
        };
        for (key, weak) in requests.drain() {
            let Some(wait) = weak.upgrade() else {
                continue;
            };
            if let Some(mm) = memory.as_deref_mut() {
                mm.activate_provider((key >> 64) as u64, key as u64);
            }
            wait.finish();
        }
    }
}

pub(super) struct Resident {
    pub bytes: Arc<SharedPage>,
    pub charge: Arc<Charge>,
}
#[derive(Default)]
struct NativeRanges {
    ranges: BTreeMap<u64, NativeRange>,
    refused: BTreeSet<(u64, usize)>,
}
#[derive(Clone)]
struct NativeRange {
    storage: Arc<dyn crate::HardwareRange>,
    charge: Arc<crate::cgroup_memory::NativeCharge>,
    cow_epoch: u64,
}
impl core::ops::Deref for NativeRange {
    type Target = dyn crate::HardwareRange;
    fn deref(&self) -> &Self::Target {
        self.storage.as_ref()
    }
}
pub(super) struct Store {
    pages: [parking_lot::RwLock<BTreeMap<u64, Arc<Resident>>>; 64],
    account: Arc<Account>,
    native: Option<Mutex<NativeRanges>>,
}
impl Drop for Store {
    fn drop(&mut self) {
        if let Some(native) = &mut self.native {
            // Teardown maintains lifetime hints without adding a whole-mm RSS
            // query. Process accounting samples explicitly before destruction.
            let native = native.get_mut().unwrap_or_else(|error| error.into_inner());
            let bytes = native.ranges.values().map(|range| range.len()).sum();
            self.account.note_native_retire(bytes);
        }
    }
}
fn store_shard(base: u64) -> usize {
    ((base >> 12) ^ (base >> 18)) as usize & 63
}
impl Store {
    fn new(account: Arc<Account>) -> Arc<Self> {
        Arc::new(Self {
            pages: core::array::from_fn(|_| parking_lot::RwLock::new(BTreeMap::new())),
            native: account
                .native_allowed()
                .then(|| Mutex::new(NativeRanges::default())),
            account,
        })
    }
    pub fn get(&self, base: u64) -> Arc<Resident> {
        self.get_with_slot(base, || None)
    }
    pub fn get_with_slot(
        &self,
        base: u64,
        slot: impl FnOnce() -> Option<Arc<crate::mmu::Slot>>,
    ) -> Arc<Resident> {
        if self.native.is_some() {
            return self.get_native(base, slot);
        }
        if let Some(resident) = self.lookup(base) {
            return resident;
        }
        self.pages[store_shard(base)]
            .write()
            .entry(base)
            .or_insert_with(|| {
                Arc::new(Resident {
                    bytes: Arc::new(SharedPage::from_owned(PageBytes::Zero, slot())),
                    charge: Charge::new(&self.account),
                })
            })
            .clone()
    }
    #[inline(never)]
    fn get_native(
        &self,
        base: u64,
        slot: impl FnOnce() -> Option<Arc<crate::mmu::Slot>>,
    ) -> Arc<Resident> {
        // An existing canonical page already excludes competing range admission.
        // Its retained Arc needs only the page shard, not the range index lock.
        if let Some(resident) = self.lookup(base) {
            return resident;
        }
        let native = self.native.as_ref().map(|n| n.lock().unwrap());
        let range = native
            .as_ref()
            .and_then(|n| n.ranges.range(..=base).next_back())
            .filter(|(start, r)| base - **start < r.len() as u64);
        self.pages[store_shard(base)]
            .write()
            .entry(base)
            .or_insert_with(|| {
                if let Some((&start, range)) = range {
                    let storage = Arc::new(RangePage {
                        range: range.storage.clone(),
                        offset: (base - start) as usize,
                    });
                    Arc::new(Resident {
                        bytes: Arc::new(SharedPage::from_hardware(storage)),
                        charge: Charge::native(
                            &self.account,
                            &range.charge,
                            (base - start) as usize,
                        ),
                    })
                } else {
                    Arc::new(Resident {
                        bytes: Arc::new(SharedPage::from_owned(PageBytes::Zero, slot())),
                        charge: Charge::new(&self.account),
                    })
                }
            })
            .clone()
    }
    pub fn lookup(&self, base: u64) -> Option<Arc<Resident>> {
        self.pages[store_shard(base)].read().get(&base).cloned()
    }
    pub fn remove(&self, base: u64) {
        self.pages[store_shard(base)].write().remove(&base);
    }
    pub fn populated(&self, start: u64, end: u64) -> Vec<u64> {
        let mut out = Vec::new();
        for shard in &self.pages {
            out.extend(
                shard
                    .read()
                    .range(start..end)
                    .filter_map(|(&base, p)| p.charge.present().then_some(base)),
            );
        }
        if let Some(native) = &self.native {
            for (&base, r) in native.lock().unwrap().ranges.iter() {
                out.extend(
                    r.populated_pages()
                        .into_iter()
                        .filter(|&offset| {
                            offset < r.len() && offset.is_multiple_of(PAGE_SIZE as usize)
                        })
                        .map(|offset| base + offset as u64)
                        .filter(|&at| at >= start && at < end),
                );
            }
            out.sort_unstable();
            out.dedup();
        }
        out
    }
    /// Observe residency without creating page descriptors. A native range
    /// owns physical residency even after a 4 KiB wrapper has been created.
    pub(super) fn residency(&self, start: u64, pages: &mut [u8]) -> Result<(), MemoryError> {
        let end = start + pages.len() as u64 * PAGE_SIZE;
        if pages.len() == 1 {
            pages[0] = u8::from(self.lookup(start).is_some_and(|p| p.charge.present()));
        } else {
            pages.fill(0);
            for shard in &self.pages {
                for (&at, p) in shard.read().range(start..end) {
                    pages[((at - start) / PAGE_SIZE) as usize] = u8::from(p.charge.present());
                }
            }
        }
        if let Some(native) = &self.native {
            let native = native.lock().unwrap();
            let first = native
                .ranges
                .range(..=start)
                .next_back()
                .map_or(start, |(&at, _)| at);
            for (&at, r) in native.ranges.range(first..end) {
                let lo = start.max(at);
                let hi = end.min(at + r.len() as u64);
                if hi > lo {
                    let indices =
                        ((lo - start) / PAGE_SIZE) as usize..((hi - start) / PAGE_SIZE) as usize;
                    r.residency((lo - at) as usize, &mut pages[indices])?;
                }
            }
        }
        Ok(())
    }
    /// Enumerate only present descriptors and admitted hardware extents. Virtual
    /// reservations can span terabytes, so do not build a mincore vector for the VMA.
    pub(super) fn visit_resident(
        &self,
        start: u64,
        end: u64,
        mut visit: impl FnMut(u64),
    ) -> Result<(), MemoryError> {
        let native = self.native.as_ref().map(|n| n.lock().unwrap());
        for shard in &self.pages {
            for (&base, page) in shard.read().range(start..end) {
                if page.charge.resident()
                    && !native.as_ref().is_some_and(|n| {
                        n.ranges
                            .range(..=base)
                            .next_back()
                            .is_some_and(|(&at, r)| base - at < r.len() as u64)
                    })
                {
                    visit(base);
                }
            }
        }
        if let Some(n) = native {
            let first = n
                .ranges
                .range(..=start)
                .next_back()
                .map_or(start, |(&at, _)| at);
            let mut flags = [0u8; (HARDWARE_MAPPING_CHUNK_SIZE / PAGE_SIZE) as usize];
            for (&at, r) in n.ranges.range(first..end) {
                let mut lo = at.max(start);
                let hi = end.min(at + r.len() as u64);
                while lo < hi {
                    let count = flags.len().min(((hi - lo) / PAGE_SIZE) as usize);
                    r.residency((lo - at) as usize, &mut flags[..count])?;
                    for (i, &bit) in flags[..count].iter().enumerate() {
                        if bit & 1 != 0 {
                            visit(lo + i as u64 * PAGE_SIZE);
                        }
                    }
                    lo += count as u64 * PAGE_SIZE;
                }
            }
        }
        Ok(())
    }
    pub fn native_contains(&self, address: u64) -> bool {
        self.native.as_ref().is_some_and(|n| {
            n.lock()
                .unwrap()
                .ranges
                .range(..=address)
                .next_back()
                .is_some_and(|(&base, r)| address - base < r.len() as u64)
        })
    }
    pub fn hardware_block_range(
        &self,
        base: u64,
        len: usize,
    ) -> Option<Arc<dyn crate::HardwareRange>> {
        if !self.account.native_allowed() {
            return None;
        }
        let native = self.native.as_ref()?.lock().unwrap();
        // Only forks after this fresh range was admitted can introduce COW
        // obligations in its bytes. An older fork elsewhere in the mm must not
        // permanently disable blocks for subsequently allocated private RAM.
        native
            .ranges
            .get(&base)
            .filter(|r| r.cow_epoch == self.account.cow_epoch() && r.len() == len && r.is_live())
            .map(|r| r.storage.clone())
    }

    pub fn export_range(
        &self,
        base: u64,
        len: usize,
        allocate: impl FnOnce() -> Result<Arc<dyn crate::HardwareRange>, MemoryError>,
    ) -> Result<Option<Arc<dyn crate::HardwareRange>>, MemoryError> {
        if !self.account.native_allowed() {
            return Ok(None);
        }
        let Some(native) = &self.native else {
            return Ok(None);
        };
        let mut native = native.lock().unwrap();
        if let Some(r) = native.ranges.get(&base).cloned() {
            if r.is_live() {
                return Ok((r.len() == len && r.cow_epoch == self.account.cow_epoch())
                    .then_some(r.storage));
            }
            // The former VM is gone. Preserve only its populated subpages in
            // the canonical store, then retire the coarse owner. Rebinding
            // each SharedPage can release that old RAM instead of retaining
            // a duplicate complete extent for the rest of the address space.
            for offset in r
                .populated_pages()
                .into_iter()
                .filter(|&a| a < r.len() && a.is_multiple_of(PAGE_SIZE as usize))
            {
                let address = base + offset as u64;
                self.pages[store_shard(address)]
                    .write()
                    .entry(address)
                    .or_insert_with(|| {
                        let page = Arc::new(RangePage {
                            range: r.storage.clone(),
                            offset,
                        });
                        Arc::new(Resident {
                            bytes: Arc::new(SharedPage::from_hardware(page)),
                            charge: Charge::native(&self.account, &r.charge, offset),
                        })
                    });
            }
            if self.account.note_native_retire(r.len()) {
                self.account.peak_bytes();
            }
            native.ranges.remove(&base);
            native.refused.insert((base, len));
            return Ok(None);
        }
        // An occupied page vetoes its containing block, but not disjoint
        // smaller runs. Reject overlaps in either direction under the same
        // lock used by individual page allocation.
        if native.refused.contains(&(base, len))
            || native
                .ranges
                .range(..base + len as u64)
                .next_back()
                .is_some_and(|(&at, r)| at + r.len() as u64 > base)
        {
            return Ok(None);
        }
        // Get and install take this object lock before the shards. No page can
        // acquire a competing canonical allocation while a range is admitted.
        if self
            .pages
            .iter()
            .any(|s| s.read().range(base..base + len as u64).next().is_some())
        {
            native.refused.insert((base, len));
            return Ok(None);
        }
        let range = allocate()?;
        if range.len() != len
            || !range.physical_address().is_multiple_of(len as u64)
            || !(range.pointer() as usize).is_multiple_of(PAGE_SIZE as usize)
        {
            return Err(MemoryError::InvalidRange);
        }
        let charge = self.account.register_native(&range);
        native.ranges.insert(
            base,
            NativeRange {
                storage: range.clone(),
                charge,
                cow_epoch: self.account.cow_epoch(),
            },
        );
        Ok(Some(range))
    }
}

struct RangePage {
    range: Arc<dyn crate::HardwareRange>,
    offset: usize,
}
// SAFETY: a checked, retained subpage of the canonical complete range. Its
// original hardware gate excludes actors before exposing any Rust byte borrow.
unsafe impl crate::HardwareStorage for RangePage {
    fn page_resident(&self) -> Result<u8, MemoryError> {
        let mut flag = [0];
        self.range.residency(self.offset, &mut flag)?;
        Ok(flag[0])
    }
    fn pointer(&self) -> *mut u8 {
        self.range.pointer().wrapping_add(self.offset)
    }
    fn physical_address(&self) -> u64 {
        self.range.physical_address() + self.offset as u64
    }
    fn is_live(&self) -> bool {
        self.range.is_live()
    }
    fn begin_host_access(&self) {
        self.range.begin_host_page(self.offset);
    }
    fn end_host_access(&self) {
        self.range.end_host_page(self.offset);
    }
    fn publish_host_write(&self, offset: usize, len: usize) {
        self.range.publish_host_write(self.offset + offset, len);
    }
}

#[derive(Clone)]
pub(super) struct Retirement {
    pub start: u64,
    pub end: u64,
    pub store: Arc<Store>,
}

// Android AArch64 heap pointers retain a TBI/MTE tag in bits 63:56. The
// anonymous-frame discriminator must not occupy or strip any of those bits.
// Bit 55 lies outside the lower userspace VA (including 52-bit VA), below the
// tag byte, and above both guest page numbers and slab indices. This selects
// the same single-bit encoding at compile time; decoding preserves the tag.
#[cfg(all(target_os = "android", target_arch = "aarch64"))]
pub(super) const TOKEN: usize = 1usize << 55;
#[cfg(not(all(target_os = "android", target_arch = "aarch64")))]
pub(super) const TOKEN: usize = 1usize << (usize::BITS - 1);
#[derive(Clone)]
pub(super) struct Range {
    pub end: u64,
    pub page: Arc<Page>,
    pub store: Arc<Store>,
}
#[derive(Clone, Default)]
pub(super) struct Anonymous {
    pub live: Arc<crate::parallel::anonymous::Index>,
    pub ranges: BTreeMap<u64, Range>,
}
impl Anonymous {
    pub fn containing(&self, address: u64) -> Option<(u64, &Range)> {
        self.ranges
            .range(..=address)
            .next_back()
            .filter(|(_, r)| address < r.end)
            .map(|(&a, r)| (a, r))
    }
    pub fn page(&self, address: u64) -> Option<&Page> {
        Some(self.containing(address)?.1.page.as_ref())
    }
    pub fn overlaps(&self, start: u64, end: u64) -> bool {
        self.containing(start).is_some() || self.ranges.range(start..end).next().is_some()
    }
    pub fn bytes(&self) -> usize {
        self.ranges.iter().map(|(&a, r)| (r.end - a) as usize).sum()
    }
    pub fn remove(&mut self, start: u64, end: u64) {
        let mut keys: Vec<_> = self.ranges.range(start..end).map(|(&a, _)| a).collect();
        if let Some((a, _)) = self.containing(start) {
            if a < start {
                keys.push(a);
            }
        }
        for a in keys {
            let r = self.ranges.remove(&a).unwrap();
            if a < start {
                self.ranges.insert(
                    a,
                    Range {
                        end: start,
                        page: r.page.clone(),
                        store: r.store.clone(),
                    },
                );
            }
            if r.end > end {
                self.ranges.insert(
                    end,
                    Range {
                        end: r.end,
                        page: r.page,
                        store: r.store,
                    },
                );
            }
        }
    }
    pub fn insert(&mut self, start: u64, end: u64, page: Arc<Page>, account: &Arc<Account>) {
        self.insert_store(start, end, page, Store::new(account.clone()));
    }
    pub fn insert_store(
        &mut self,
        mut start: u64,
        mut end: u64,
        mut page: Arc<Page>,
        store: Arc<Store>,
    ) {
        debug_assert!(start < end && !self.overlaps(start, end));
        let same = |p: &Page, q: &Page| {
            p.permissions == q.permissions
                && p.mapping == q.mapping
                && p.instruction_revision == q.instruction_revision
        };
        if let Some((&a, r)) = self.ranges.range(..start).next_back() {
            if r.end == start && same(&r.page, &page) && Arc::ptr_eq(&r.store, &store) {
                start = a;
                page = r.page.clone();
                self.ranges.remove(&a);
            }
        }
        if self
            .ranges
            .get(&end)
            .is_some_and(|r| same(&r.page, &page) && Arc::ptr_eq(&r.store, &store))
        {
            end = self.ranges.remove(&end).unwrap().end;
        }
        self.ranges.insert(start, Range { end, page, store });
    }
    pub fn populated(&self) -> Vec<u64> {
        let mut seen = BTreeSet::new();
        let mut pages = Vec::new();
        for range in self.ranges.values() {
            if seen.insert(Arc::as_ptr(&range.store) as usize) {
                pages.extend(
                    range
                        .store
                        .populated(0, ADDRESS_LIMIT)
                        .into_iter()
                        .filter(|&base| {
                            self.containing(base)
                                .is_some_and(|(_, r)| Arc::ptr_eq(&r.store, &range.store))
                        }),
                );
            }
        }
        pages
    }
    pub fn prune(&self, changes: &[Retirement]) {
        let mut sampled_account = None;
        for change in changes {
            if let Some(native) = &change.store.native {
                let mut native = native.lock().unwrap();
                let first = change.start & !(HARDWARE_MAPPING_CHUNK_SIZE - 1);
                let candidates: Vec<_> = native
                    .ranges
                    .range(first..change.end)
                    .map(|(&base, r)| (base, r.len() as u64))
                    .collect();
                for (base, len) in candidates {
                    if !self
                        .overlapping(base, base + len)
                        .iter()
                        .any(|(_, r)| Arc::ptr_eq(&r.store, &change.store))
                    {
                        let account = &change.store.account;
                        if account.note_native_retire(len as usize)
                            && sampled_account != Some(Arc::as_ptr(account))
                        {
                            account.peak_bytes();
                            sampled_account = Some(Arc::as_ptr(account));
                        }
                        native.ranges.remove(&base);
                    }
                }
            }
            #[cfg(test)]
            note_prune_scope();
            let mut released = Vec::new();
            for shard in &change.store.pages {
                let mut pages = shard.write();
                let retired: Vec<_> = pages
                    .range(change.start..change.end)
                    .filter_map(|(&base, _)| {
                        #[cfg(test)]
                        note_prune_visit();
                        (!self
                            .containing(base)
                            .is_some_and(|(_, r)| Arc::ptr_eq(&r.store, &change.store)))
                        .then_some(base)
                    })
                    .collect();
                for base in retired {
                    released.push((base, pages.remove(&base).unwrap()));
                }
            }
            // Keep native reclamation contiguous across the 64 cache shards.
            // Destruction may invoke a host allocator; hold no shard lock.
            released.sort_unstable_by_key(|(base, _)| *base);
            for (_, page) in released {
                drop(page);
            }
        }
    }
    pub fn overlapping(&self, start: u64, end: u64) -> Vec<(u64, &Range)> {
        let mut out = Vec::new();
        if let Some((&base, r)) = self.ranges.range(..start).next_back() {
            if r.end > start {
                out.push((base, r));
            }
        }
        out.extend(self.ranges.range(start..end).map(|(&base, r)| (base, r)));
        out
    }
    pub fn fork(&self, account: &alloc::sync::Arc<residency::Account>) -> Self {
        Self {
            live: Default::default(),
            ranges: self
                .ranges
                .iter()
                .map(|(&a, r)| {
                    let mut page = (*r.page).clone();
                    page.charge = Charge::new(account);
                    (
                        a,
                        Range {
                            end: r.end,
                            page: Arc::new(page),
                            store: Store::new(account.clone()),
                        },
                    )
                })
                .collect(),
        }
    }
}
impl Memory {
    /// Publish a new RW anonymous range to existing execution Views. No old
    /// address, permission, byte owner, software alias or cached TLB is edited.
    /// Destructive edits still use the joined mapping boundary.
    pub fn map_anonymous_live(&mut self, address: u64, len: u64) -> Result<(), MemoryError> {
        if let Some(shared) = &self.shared {
            return shared.borrow_mut().map_anonymous_live(address, len);
        }
        let end = Self::mapping_end(address, len)?;
        if !self.is_free(address, len) {
            return Err(MemoryError::Overlap(address));
        }
        self.admit_region(address, end, Some(Permissions::RW), None)?;
        self.invalidate_proc_reads(address, end);
        self.advance_mapping_revision(address, end, Some(Permissions::RW));
        self.anonymous.insert(
            address,
            end,
            self.anonymous_page(Permissions::RW),
            &self.account,
        );
        let range = &self.anonymous.ranges[&address];
        self.anonymous.live.publish(address, range);
        self.note_anonymous_change(address, end);
        self.revision = self.revision.wrapping_add(1);
        self.invalidate_translations();
        Ok(())
    }
    pub(super) fn note_anonymous_change(&mut self, start: u64, end: u64) {
        self.parallel_anonymous_dirty = true;
        if self.parallel_cache.is_none() {
            return;
        }
        if let Some(last) = self.parallel_anonymous_changes.last_mut() {
            if start >= last.start && start <= last.end {
                last.end = last.end.max(end);
                return;
            }
        }
        self.parallel_anonymous_changes.push(start..end);
    }
    pub(super) fn retire_anonymous_range(&mut self, start: u64, end: u64) {
        for (base, r) in self.anonymous.overlapping(start, end) {
            let a = base.max(start);
            let b = r.end.min(end);
            if let Some(last) = self.anonymous_retired.last_mut() {
                if Arc::ptr_eq(&last.store, &r.store) && a >= last.start && a <= last.end {
                    last.end = last.end.max(b);
                    continue;
                }
            }
            self.anonymous_retired.push(Retirement {
                start: a,
                end: b,
                store: r.store.clone(),
            });
        }
    }
    pub(super) fn anonymous_index_changes(&self) -> Vec<core::ops::Range<u64>> {
        let mut ranges = self.parallel_anonymous_changes.clone();
        ranges.extend(self.anonymous_retired.iter().map(|r| r.start..r.end));
        ranges.extend(
            self.parallel_mappings
                .iter()
                .map(|&base| base..base + PAGE_SIZE),
        );
        ranges.sort_unstable_by_key(|r| r.start);
        let mut merged: Vec<core::ops::Range<u64>> = Vec::new();
        for r in ranges {
            if let Some(last) = merged.last_mut() {
                if r.start <= last.end {
                    last.end = last.end.max(r.end);
                    continue;
                }
            }
            merged.push(r);
        }
        merged
    }
    pub(super) fn anonymous_page(&self, permissions: Permissions) -> Arc<Page> {
        Arc::new(Page {
            bytes: Arc::new(PageBytes::Zero),
            charge: Charge::new(&self.account),
            permissions,
            instruction_revision: self.code_revision,
            backing: None,
            mapping: self.code_revision,
            data_revision: 0,
            parallel_dirty: false,
        })
    }
    /// Resolve isolated misses one at a time. Once an adjacent descriptor
    /// proves a run, prepare a bounded cluster in that direction with one
    /// interval edit. Never cross a split, populate bytes or spend RSS here.
    fn activate_provider(&mut self, base: u64, mapping: u64) {
        let Some((start, range)) = self.anonymous.containing(base) else {
            return;
        };
        if range.page.mapping != mapping || range.page.backing.is_none() {
            return;
        }
        let adjacent = |addr: &u64| {
            self.pages
                .get(addr)
                .and_then(|&i| self.frames[i].as_ref())
                .is_some_and(|p| p.mapping == mapping && p.backing.is_some())
        };
        let forward = base.checked_sub(PAGE_SIZE).as_ref().is_some_and(adjacent);
        let backward = !forward && adjacent(&(base + PAGE_SIZE));
        let store = range.store.clone();
        let template = range.page.clone();
        let end = range.end;
        let mut lo = base;
        let mut hi = base + PAGE_SIZE;
        self.invalidate_translations();
        for n in 0..256 {
            let at = if n == 0 {
                base
            } else if forward && hi < end {
                hi
            } else if backward && lo > start {
                lo - PAGE_SIZE
            } else {
                break;
            };
            let page = if let Some(existing) = self.sparse_pages.get_mut().remove(&at) {
                (*existing).clone()
            } else if n == 0 || store.lookup(at).is_some() {
                let page = self.sparse_page(at).clone();
                self.sparse_pages.get_mut().remove(&at);
                page
            } else {
                let mut page = (*template).clone();
                if page.backing.as_mut().unwrap().try_resolve(at).is_err() {
                    break;
                }
                page.charge = Charge::new(&self.account);
                page.register_backing();
                page
            };
            lo = lo.min(at);
            hi = hi.max(at + PAGE_SIZE);
            self.insert_owned_page(at, page);
        }
        self.retire_anonymous_range(lo, hi);
        self.anonymous.remove(lo, hi);
        self.parallel_anonymous_dirty = true;
        self.revision = self.revision.wrapping_add(1);
    }
    pub(super) fn materialize_descriptors(&mut self, address: u64, len: usize) {
        if self.anonymous.ranges.is_empty() || len == 0 {
            return;
        }
        let base = address & !(PAGE_SIZE - 1);
        let entry = self.translations[Translation::slot(base)].get();
        if len <= (PAGE_SIZE - address % PAGE_SIZE) as usize
            && entry.matches(base, Translation::VALID)
            && entry.frame & TOKEN == 0
        {
            return;
        }
        let end = address + len as u64;
        for base in (address & !(PAGE_SIZE - 1)..end).step_by(PAGE_SIZE as usize) {
            if self.anonymous.page(base).is_none() {
                continue;
            }
            let range = self.anonymous.containing(base).unwrap().1;
            let mut page = if range.page.backing.is_none()
                && !self.has_parallel_users()
                && range.store.lookup(base).is_none()
                && !range.store.native_contains(base)
            {
                let mut page = (*range.page).clone();
                page.charge = Charge::new(&self.account);
                page
            } else {
                self.sparse_page(base).clone()
            };
            if !self.has_parallel_users() {
                let range = self.anonymous.containing(base).unwrap().1;
                range.store.remove(base);
                if !page.charge.resident() {
                    page.bytes = Arc::new(PageBytes::Zero);
                }
            }

            self.sparse_pages.get_mut().remove(&base);
            self.invalidate_translations();
            self.retire_anonymous_range(base, base + PAGE_SIZE);
            self.anonymous.remove(base, base + PAGE_SIZE);
            self.insert_owned_page(base, page);
            self.parallel_anonymous_dirty = true;
            self.revision = self.revision.wrapping_add(1);
        }
    }
    pub(super) fn insert_owned_page(&mut self, base: u64, page: Page) {
        if self.parallel_cache.is_some() {
            self.parallel_mappings.insert(base);
        }
        if let Some(&frame) = self.pages.get(&base) {
            self.frames[frame] = Some(page);
        } else {
            let frame = if let Some(frame) = self.free_frames.pop() {
                self.frames[frame] = Some(page);
                frame
            } else {
                self.frames.push(Some(page));
                self.frames.len() - 1
            };
            self.pages.insert(base, frame);
        }
    }
    pub(super) fn sparse_page(&self, base: u64) -> &Page {
        let range = self
            .anonymous
            .containing(base)
            .expect("anonymous translation")
            .1;
        let mut pages = self.sparse_pages.borrow_mut();
        let page = pages.entry(base).or_insert_with(|| {
            let resident = range.store.get(base);
            let mut page = (*range.page).clone();
            page.charge = resident.charge.clone();
            if let Some(backing) = &mut page.backing {
                backing.resolve(base);
                page.register_backing();
            } else {
                page.bytes = Arc::new(PageBytes::Concurrent(resident.bytes.clone()));
            }
            Arc::new(page)
        });
        let pointer = Arc::as_ptr(page);
        drop(pages);
        // SAFETY: coordinator-local wrappers are retained until a VM mutation
        // invalidates translations. Insertion never moves an Arc allocation.
        unsafe { &*pointer }
    }
    pub(super) fn retire_sparse(&mut self, start: u64, end: u64) {
        // Destructive generations do not reuse the append-only publication
        // index. Retained Views keep the old immutable entries and byte owners.
        self.anonymous.live = Default::default();
        // Even unmapping only a reservation/hole rotates the publication
        // owner. Refresh cached snapshots before any later live mmap so its
        // successful result is visible to the calling View.
        self.parallel_anonymous_dirty = true;
        self.invalidate_translations();
        let pages = self.sparse_pages.get_mut();
        let keys: Vec<_> = pages.range(start..end).map(|(&base, _)| base).collect();
        for base in keys {
            pages.remove(&base);
        }
    }
}

#[cfg(test)]
trames_shared::thread_local! {
    static PRUNE_VISITS: Cell<usize> = const { Cell::new(0) };
    static INDEX_VISITS: Cell<usize> = const { Cell::new(0) };
    static PRUNE_SCOPES: Cell<usize> = const { Cell::new(0) };
    static REGION_LISTS: Cell<usize> = const { Cell::new(0) };
}
#[cfg(test)]
pub(crate) fn note_prune_visit() {
    PRUNE_VISITS.with(|count| count.set(count.get() + 1));
}

#[cfg(test)]
pub(crate) fn note_region_list() {
    REGION_LISTS.with(|count| count.set(count.get() + 1));
}
#[cfg(test)]
pub(crate) fn note_prune_scope() {
    PRUNE_SCOPES.with(|count| count.set(count.get() + 1));
}
#[cfg(test)]
pub(crate) fn note_index_visit() {
    INDEX_VISITS.with(|count| count.set(count.get() + 1));
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pruning_releases_native_owners_in_address_order_outside_shard_locks() {
        #[repr(align(4096))]
        struct Bytes([u8; 4096]);
        struct Probe {
            bytes: Box<core::cell::UnsafeCell<Bytes>>,
            base: u64,
            store: alloc::sync::Weak<Store>,
            retired: Arc<Mutex<Vec<(u64, bool)>>>,
        }
        // SAFETY: retained aligned test bytes; no concurrent byte actor runs.
        unsafe impl Send for Probe {}
        unsafe impl Sync for Probe {}
        unsafe impl crate::HardwareStorage for Probe {
            fn pointer(&self) -> *mut u8 {
                unsafe { core::ptr::addr_of_mut!((*self.bytes.get()).0).cast() }
            }
            fn physical_address(&self) -> u64 {
                self.base
            }
            fn begin_host_access(&self) {}
            fn end_host_access(&self) {}
        }
        impl Drop for Probe {
            fn drop(&mut self) {
                let store = self.store.upgrade().unwrap();
                let unlocked = store.pages.iter().all(|shard| shard.try_write().is_some());
                self.retired.lock().unwrap().push((self.base, unlocked));
            }
        }
        let memory = Memory::default();
        let store = Store::new(memory.account.clone());
        let retired = Arc::new(Mutex::new(Vec::new()));
        let expected: Vec<_> = (1..257).map(|i| (i * PAGE_SIZE, true)).collect();
        for &(base, _) in &expected {
            let bytes = SharedPage::from_hardware(Arc::new(Probe {
                bytes: Box::new(core::cell::UnsafeCell::new(Bytes([0; 4096]))),
                base,
                store: Arc::downgrade(&store),
                retired: retired.clone(),
            }));
            store.pages[store_shard(base)].write().insert(
                base,
                Arc::new(Resident {
                    bytes: Arc::new(bytes),
                    charge: Charge::new(&memory.account),
                }),
            );
        }
        Anonymous::default().prune(&[Retirement {
            store,
            start: PAGE_SIZE,
            end: 257 * PAGE_SIZE,
        }]);
        assert_eq!(*retired.lock().unwrap(), expected);
    }

    use crate::{parallel::Registry, CpuMemory};

    #[test]
    fn huge_accessible_vmas_keep_sparse_metadata_and_precise_faults() {
        let mut m = Memory::new(2 * PAGE_SIZE as usize);
        let base = 1 << 32;
        let len = 64 << 30;
        m.map(base, len, Permissions::RW).unwrap();
        assert!(m.pages.is_empty());
        assert_eq!(m.anonymous.ranges.len(), 1);
        assert_eq!(m.resident_bytes(), 0);
        let mut registry = Registry::default();
        let view = m.parallel_view(&mut registry).unwrap();
        assert_eq!(registry.metrics.full_rebuild_pages, 0);
        view.check_translation(base + len - 1).unwrap();
        assert_eq!(
            view.check_translation(base + len),
            Err(MemoryError::Unmapped(base + len))
        );
        assert_eq!(view.read_array::<8>(base + len - 8).unwrap(), [0; 8]);
        drop(view);
        m.protect(base + PAGE_SIZE, PAGE_SIZE, Permissions::R)
            .unwrap();
        assert!(matches!(
            m.write_array(base + PAGE_SIZE, [1]),
            Err(MemoryError::Permission { .. })
        ));
        m.write_array(base, [17]).unwrap();
        m.write_array(base + len - 1, [23]).unwrap();
        assert_eq!(m.resident_bytes(), 2 * PAGE_SIZE as usize);
        assert_eq!(
            m.write_array(base + 2 * PAGE_SIZE, [9]),
            Err(MemoryError::Limit)
        );
        m.unmap(base + 2 * PAGE_SIZE, len - 3 * PAGE_SIZE).unwrap();
        assert_eq!(
            m.read_array::<1>(base + 2 * PAGE_SIZE),
            Err(MemoryError::Unmapped(base + 2 * PAGE_SIZE))
        );
        assert_eq!(m.read_array::<1>(base + len - 1).unwrap(), [23]);
    }

    #[test]
    fn sparse_views_share_canonical_bytes_across_snapshot_generations() {
        let mut m = Memory::new(8 * PAGE_SIZE as usize);
        let base = 1 << 32;
        m.map(base, 1 << 30, Permissions::RW).unwrap();
        assert_eq!(m.read_array::<8>(base).unwrap(), [0; 8]);
        let mut registry = Registry::default();
        let mut first = m.parallel_view(&mut registry).unwrap();
        // Refresh before the first write, retaining both generations of ranges.
        backing::backing_changed();
        let mut second = m.parallel_view(&mut registry).unwrap();
        first.write_array(base, 7u64.to_le_bytes()).unwrap();
        assert_eq!(second.read_array::<8>(base).unwrap(), 7u64.to_le_bytes());
        assert_eq!(m.read_array::<8>(base).unwrap(), 7u64.to_le_bytes());
        second
            .atomic_update(base, 8, |b| {
                let n = u64::from_le_bytes(b.try_into().unwrap()) + 1;
                b.copy_from_slice(&n.to_le_bytes());
                ((), true)
            })
            .unwrap();
        assert_eq!(first.read_array::<8>(base).unwrap(), 8u64.to_le_bytes());
        drop(first);
        drop(second);
        m.commit_parallel().unwrap();
        assert_eq!(m.read_u64(base).unwrap(), 8);
        assert!(
            m.pages.is_empty(),
            "ordinary handoff must retain the sparse canonical page"
        );
        assert_eq!(m.resident_bytes(), PAGE_SIZE as usize);
        let mut child = m.clone();
        child.write_array(base, 99u64.to_le_bytes()).unwrap();
        assert_eq!(m.read_u64(base).unwrap(), 8);
        assert_eq!(child.read_u64(base).unwrap(), 99);
    }

    #[test]
    fn sparse_fork_with_retained_writer_copies_only_reached_bytes() {
        let mut m = Memory::default();
        let base = 1 << 32;
        m.map(base, 1 << 30, Permissions::RW).unwrap();
        let mut registry = Registry::default();
        let mut view = m.parallel_view(&mut registry).unwrap();
        view.write_array(base + PAGE_SIZE, [7; 8]).unwrap();
        let mut child = m.clone();
        view.write_array(base + PAGE_SIZE, [9; 8]).unwrap();
        assert_eq!(child.read_array::<8>(base + PAGE_SIZE).unwrap(), [7; 8]);
        child.write_array(base + 3 * PAGE_SIZE, [17]).unwrap();
        assert_eq!(view.read_array::<1>(base + 3 * PAGE_SIZE).unwrap(), [0]);
        drop(view);
        m.commit_parallel().unwrap();
        assert_eq!(m.read_array::<8>(base + PAGE_SIZE).unwrap(), [9; 8]);
    }

    #[test]
    fn sparse_shared_views_keep_atomic_updates_and_publish_one_vm_generation() {
        let mut m = Memory::default();
        let base = 1 << 32;
        m.map(base, 1 << 30, Permissions::RW).unwrap();
        let before = m.revision();
        let mut registry = Registry::default();
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let mut threads = Vec::new();
        for _ in 0..8 {
            let mut view = m.parallel_view(&mut registry).unwrap();
            let barrier = barrier.clone();
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                for _ in 0..1024 {
                    view.atomic_update(base, 8, |bytes| {
                        let value = u64::from_le_bytes(bytes.try_into().unwrap()) + 1;
                        bytes.copy_from_slice(&value.to_le_bytes());
                        ((), true)
                    })
                    .unwrap();
                }
            }));
        }
        for thread in threads {
            thread.join().unwrap();
        }
        m.commit_parallel().unwrap();
        assert_eq!(m.read_u64(base).unwrap(), 8192);
        assert_ne!(m.revision(), before);
        assert!(m.pages.is_empty());
        assert_eq!(m.resident_bytes(), PAGE_SIZE as usize);
    }

    #[test]
    fn sparse_partial_unmap_releases_only_removed_bytes_and_fork_stays_cow() {
        let mut m = Memory::default();
        let base = 1 << 32;
        m.map(base, 1 << 30, Permissions::RW).unwrap();
        let mut registry = Registry::default();
        let mut view = m.parallel_view(&mut registry).unwrap();
        for page in 0..4 {
            view.write_array(base + page * PAGE_SIZE, [page as u8 + 1])
                .unwrap();
        }
        drop(view);
        m.commit_parallel().unwrap();
        assert!(m.pages.is_empty());
        m.unmap(base + PAGE_SIZE, PAGE_SIZE).unwrap();
        assert_eq!(m.resident_bytes(), 3 * PAGE_SIZE as usize);
        let child = m.clone();
        let mut view = m.parallel_view(&mut registry).unwrap();
        view.write_array(base, [17]).unwrap();
        drop(view);
        m.commit_parallel().unwrap();
        assert_eq!(m.read_array::<1>(base).unwrap(), [17]);
        assert_eq!(child.read_array::<1>(base).unwrap(), [1]);
        assert_eq!(m.read_array::<1>(base + 2 * PAGE_SIZE).unwrap(), [3]);
    }

    #[test]
    fn local_unmap_prunes_only_changed_addresses_in_large_resident_vmas() {
        let mut m = Memory::default();
        let a = 1 << 32;
        let b = 1 << 34;
        let len = 1 << 20;
        for base in [a, b] {
            m.map(base, len, Permissions::RW).unwrap();
        }
        let mut registry = Registry::default();
        let mut view = m.parallel_view(&mut registry).unwrap();
        for base in [a, b] {
            for page in 0..len / PAGE_SIZE {
                view.write_array(base + page * PAGE_SIZE, [17]).unwrap();
            }
        }
        drop(view);
        m.commit_parallel().unwrap();
        assert!(m.pages.is_empty());
        PRUNE_VISITS.set(0);
        m.unmap(a + PAGE_SIZE, PAGE_SIZE).unwrap();
        assert!(
            PRUNE_VISITS.get() <= 2,
            "local release visited {} page entries",
            PRUNE_VISITS.get()
        );
        assert_eq!(m.resident_bytes(), (2 * len - PAGE_SIZE) as usize);
        assert_eq!(m.read_array::<1>(b).unwrap(), [17]);
    }

    #[test]
    fn retained_sparse_generation_publishes_late_writes_and_deferred_retirement() {
        let mut m = Memory::default();
        let base = 1 << 32;
        m.map(base, 1 << 30, Permissions::RW).unwrap();
        let mut registry = Registry::default();
        let mut old = m.parallel_view(&mut registry).unwrap();
        old.write_array(base, [7]).unwrap();
        old.write_array(base + PAGE_SIZE, [9]).unwrap();
        backing::backing_changed();
        drop(m.parallel_view(&mut registry).unwrap());
        m.commit_parallel().unwrap();
        let before = m.revision();
        old.write_array(base, [11]).unwrap();
        m.commit_parallel().unwrap();
        assert_ne!(m.revision(), before);
        assert_eq!(m.read_array::<1>(base).unwrap(), [11]);
        m.unmap(base + PAGE_SIZE, PAGE_SIZE).unwrap();
        drop(m.parallel_view(&mut registry).unwrap());
        assert_eq!(m.resident_bytes(), 2 * PAGE_SIZE as usize);
        drop(old);
        m.commit_parallel().unwrap();
        m.reclaim_unused();
        assert_eq!(m.resident_bytes(), PAGE_SIZE as usize);
        assert_eq!(m.read_array::<1>(base).unwrap(), [11]);
    }

    #[test]
    fn fragmented_vmas_use_direct_retirement_and_incremental_snapshot_updates() {
        let mut m = Memory::default();
        let first = 1 << 32;
        let stride = 1 << 20;
        let len = 128 << 10;
        for index in 0..2000 {
            m.map(first + index * stride, len, Permissions::RW).unwrap();
        }
        let mut registry = Registry::default();
        let mut view = m.parallel_view(&mut registry).unwrap();
        for index in 0..2000 {
            view.write_array(first + index * stride, [17]).unwrap();
        }
        let target = first + 1000 * stride;
        view.write_array(target + PAGE_SIZE, [23]).unwrap();
        drop(view);
        m.commit_parallel().unwrap();
        PRUNE_SCOPES.set(0);
        INDEX_VISITS.set(0);
        REGION_LISTS.set(0);
        assert_eq!(
            m.find_free(first + 2000 * stride, len),
            Some(first + 2000 * stride)
        );
        assert_eq!(REGION_LISTS.get(), 0);
        m.unmap(target + PAGE_SIZE, PAGE_SIZE).unwrap();
        assert!(
            PRUNE_SCOPES.get() <= 2,
            "visited {} stores/caches",
            PRUNE_SCOPES.get()
        );
        assert!(
            INDEX_VISITS.get() <= 2,
            "rebuilt {} index ranges",
            INDEX_VISITS.get()
        );
        assert_eq!(m.resident_bytes(), 2000 * PAGE_SIZE as usize);
        PRUNE_SCOPES.set(0);
        INDEX_VISITS.set(0);
        m.protect(target + 2 * PAGE_SIZE, PAGE_SIZE, Permissions::R)
            .unwrap();
        let view = m.parallel_view(&mut registry).unwrap();
        assert_eq!(view.read_array::<1>(first).unwrap(), [17]);
        assert_eq!(view.read_array::<1>(target).unwrap(), [17]);
        assert!(PRUNE_SCOPES.get() <= 1);
        assert!(INDEX_VISITS.get() <= 2);
        assert_eq!(REGION_LISTS.get(), 0);
    }

    #[test]
    fn remap_keeps_unreached_peer_store_canonical_across_incremental_updates() {
        let mut m = Memory::default();
        let a = 1 << 32;
        let b = 1 << 34;
        let c = 1 << 36;
        let len = 1 << 30;
        m.map(a, len, Permissions::RW).unwrap();
        m.map(b, len, Permissions::RW).unwrap();
        let mut registry = Registry::default();
        let view = m.parallel_view(&mut registry).unwrap();
        assert_eq!(view.read_array::<1>(b).unwrap(), [0]);
        drop(view);
        m.commit_parallel().unwrap();
        assert_eq!(m.read_array::<1>(b).unwrap(), [0]);
        m.write_array(a, [7]).unwrap();
        m.remap(a, len, c, len, false).unwrap();
        let mut view = m.parallel_view(&mut registry).unwrap();
        view.write_array(b, [17]).unwrap();
        drop(view);
        m.commit_parallel().unwrap();
        assert_eq!(m.read_array::<1>(b).unwrap(), [17]);
        assert_eq!(m.read_array::<1>(c).unwrap(), [7]);
    }

    #[test]
    fn sparse_precharged_zero_fork_cannot_be_modified_by_later_parent_worker() {
        let mut m = Memory::default();
        let base = 1 << 32;
        m.map(base, 1 << 30, Permissions::RW).unwrap();
        m.check(base, 1, Access::Write).unwrap();
        let child = m.clone();
        let mut view = m.parallel_view(&mut Registry::default()).unwrap();
        view.write_array(base, [17]).unwrap();
        assert_eq!(child.read_array::<1>(base).unwrap(), [0]);
    }

    #[test]
    fn sparse_remap_grows_zeroes_and_preserves_mapping_and_fork_isolation() {
        let mut m = Memory::default();
        let base = 1 << 32;
        let new = 1 << 36;
        let len = 1 << 30;
        m.map(base, len, Permissions::RW).unwrap();
        m.write_array(base + len - 8, [42; 8]).unwrap();
        let fork = m.clone();
        m.remap(base, len, new, 2 * len, false).unwrap();
        assert!(m.is_free(base, len));
        assert_eq!(m.read_array::<8>(new + len - 8).unwrap(), [42; 8]);
        assert_eq!(m.read_array::<8>(new + len).unwrap(), [0; 8]);
        m.write_array(new + len - 8, [19; 8]).unwrap();
        assert_eq!(fork.read_array::<8>(base + len - 8).unwrap(), [42; 8]);
        m.remap(new, 2 * len, new, len, false).unwrap();
        assert!(m.is_free(new + len, len));
        m.map(base, len, Permissions::R).unwrap();
        assert!(m.remap(new, len, base, len, false).is_err());
        assert_eq!(m.read_array::<8>(new + len - 8).unwrap(), [19; 8]);
    }

    #[test]
    fn sparse_discard_and_retained_views_release_quota_after_handoff() {
        let mut m = Memory::new(2 * PAGE_SIZE as usize);
        let base = 1 << 32;
        let len = 1 << 30;
        m.map(base, len, Permissions::RW).unwrap();
        let mut registry = Registry::default();
        let mut view = m.parallel_view(&mut registry).unwrap();
        view.write_array(base, [42]).unwrap();
        // Mutation keeps the old View's byte owners alive, as dense pages do.
        m.discard(base, len).unwrap();
        assert_eq!(m.read_array::<1>(base).unwrap(), [0]);
        assert_eq!(view.read_array::<1>(base).unwrap(), [42]);
        drop(view);
        m.commit_parallel().unwrap();
        m.reclaim_unused();
        assert_eq!(m.resident_bytes(), 0);
        m.write_array(base + PAGE_SIZE, [7]).unwrap();
        m.write_array(base + 2 * PAGE_SIZE, [8]).unwrap();
        m.discard(base, len).unwrap();
        assert_eq!(m.resident_bytes(), 0);
    }
}

#[cfg(test)]
mod native_tests {
    use super::*;
    use crate::{parallel::Registry, CpuMemory, HardwareRange, HardwareStorage};
    use core::sync::atomic::AtomicUsize;
    struct Native {
        length: usize,
        pointer: usize,
        resident: AtomicUsize,
        queries: AtomicUsize,
    }
    impl Native {
        fn new() -> Arc<Self> {
            Self::with_len(HARDWARE_MAPPING_CHUNK_SIZE as usize)
        }
        fn with_len(length: usize) -> Arc<Self> {
            let layout = core::alloc::Layout::from_size_align(length, PAGE_SIZE as usize).unwrap();
            let pointer = unsafe { alloc::alloc::alloc_zeroed(layout) };
            assert!(!pointer.is_null());
            Arc::new(Self {
                length,
                pointer: pointer as usize,
                resident: AtomicUsize::new(0),
                queries: AtomicUsize::new(0),
            })
        }
    }
    impl Drop for Native {
        fn drop(&mut self) {
            unsafe {
                alloc::alloc::dealloc(
                    self.pointer as *mut _,
                    core::alloc::Layout::from_size_align(self.length, PAGE_SIZE as usize).unwrap(),
                );
            }
        }
    }
    // SAFETY: test hardware stores are explicit raw writes; no concurrent actor.
    unsafe impl HardwareStorage for Native {
        fn pointer(&self) -> *mut u8 {
            self.pointer as *mut u8
        }
        fn physical_address(&self) -> u64 {
            0x200000
        }
        fn begin_host_access(&self) {}
        fn end_host_access(&self) {}
    }
    unsafe impl HardwareRange for Native {
        fn len(&self) -> usize {
            self.length
        }
        fn resident_bytes(&self) -> usize {
            self.queries.fetch_add(1, Ordering::Relaxed);
            self.resident.load(Ordering::Relaxed)
        }
        fn residency(&self, offset: usize, pages: &mut [u8]) -> Result<(), MemoryError> {
            for (index, flag) in pages.iter_mut().enumerate() {
                *flag = u8::from(
                    self.resident_bytes() != 0 && offset / PAGE_SIZE as usize + index == 3,
                );
            }
            Ok(())
        }
    }
    fn setup(limit: usize) -> (Memory, Registry) {
        let mut m = Memory::new(limit);
        m.map(0x200000, HARDWARE_MAPPING_CHUNK_SIZE, Permissions::RW)
            .unwrap();
        let mut r = Registry::default();
        r.use_hardware();
        m.prepare_hardware().unwrap();
        (m, r)
    }
    #[test]
    fn native_extent_admission_respects_existing_owners_and_vma_boundaries() {
        const LEN: u64 = 65536;
        let (mut m, mut r) = setup(ADDRESS_LIMIT as usize);
        let mut v = m.parallel_view(&mut r).unwrap();
        v.enable_hardware();
        let small = Native::with_len(LEN as usize);
        unsafe {
            v.export_hardware_extent(0x21f000, LEN, || Ok(small.clone()))
                .unwrap()
                .unwrap();
            assert!(v
                .export_hardware_range(0x200000, || panic!())
                .unwrap()
                .is_none());
            assert!(v
                .export_hardware_extent(0x218000, LEN / 2, || panic!())
                .unwrap()
                .is_none());
        }
        assert_eq!(m.resident_bytes(), 0);
        unsafe {
            small
                .pointer()
                .add(3 * PAGE_SIZE as usize)
                .cast::<u64>()
                .write(713);
        }
        small.resident.store(PAGE_SIZE as usize, Ordering::Relaxed);
        assert_eq!(v.read_array::<8>(0x213000).unwrap(), 713u64.to_le_bytes());
        drop(v);
        m.commit_parallel().unwrap();
        m.protect(0x22f000, PAGE_SIZE, Permissions::R).unwrap();
        m.unmap(0x236000, PAGE_SIZE).unwrap();
        let mut v = m.parallel_view(&mut r).unwrap();
        v.enable_hardware();
        for address in [0x220000, 0x230000] {
            assert!(
                unsafe { v.export_hardware_extent(address, LEN, || panic!()) }
                    .unwrap()
                    .is_none()
            );
        }
        drop(v);
        m.commit_parallel().unwrap();
        let mut child = m.clone();
        child.write_array(0x213000, 714u64.to_le_bytes()).unwrap();
        assert_eq!(m.read_array::<8>(0x213000).unwrap(), 713u64.to_le_bytes());
        m.unmap(0x210000, LEN).unwrap();
        assert_eq!(
            child.read_array::<8>(0x213000).unwrap(),
            714u64.to_le_bytes()
        );
    }
    #[test]
    fn refused_block_does_not_poison_its_empty_prefix() {
        let (mut m, mut r) = setup(ADDRESS_LIMIT as usize);
        let mut v = m.parallel_view(&mut r).unwrap();
        v.enable_hardware();
        v.read_array::<8>(0x218000).unwrap();
        unsafe {
            assert!(v
                .export_hardware_range(0x200000, || panic!())
                .unwrap()
                .is_none());
            assert!(v
                .export_hardware_extent(0x200000, 65536, || Ok(Native::with_len(65536)))
                .unwrap()
                .is_some());
        }
        let (mut m, mut r) = setup(65536);
        let mut v = m.parallel_view(&mut r).unwrap();
        v.enable_hardware();
        assert!(
            unsafe { v.export_hardware_extent(0x200000, 65536, || panic!()) }
                .unwrap()
                .is_none()
        );
    }
    #[test]
    fn native_peak_ceiling_skips_queries_but_current_and_growth_stay_fresh() {
        let group = crate::MemoryCgroup::new(None);
        let target = Arc::new(crate::CgroupMemoryTarget::default());
        target.set(Some(group.clone()));
        let _scope = target.scope();
        let (mut memory, mut registry) = setup(ADDRESS_LIMIT as usize);
        let native = Native::new();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        unsafe { view.export_hardware_range(0x200000, || Ok(native.clone())) }
            .unwrap()
            .unwrap();
        drop(view);
        memory.commit_parallel().unwrap();
        assert_eq!(memory.peak_resident_bytes(), 0);
        native.resident.store(PAGE_SIZE as usize, Ordering::Relaxed);
        assert_eq!(memory.peak_resident_bytes(), PAGE_SIZE as usize);
        native.resident.store(native.len(), Ordering::Relaxed);
        assert_eq!(memory.peak_resident_bytes(), native.len());
        let queries = native.queries.load(Ordering::Relaxed);
        for _ in 0..100 {
            assert_eq!(memory.peak_resident_bytes(), native.len());
        }
        assert_eq!(native.queries.load(Ordering::Relaxed), queries);
        native.resident.store(0, Ordering::Relaxed);
        assert_eq!(memory.resident_bytes(), 0);
        assert_eq!(group.current(), 0);
        assert!(native.queries.load(Ordering::Relaxed) >= queries + 2);

        memory
            .map(0x400000, HARDWARE_MAPPING_CHUNK_SIZE, Permissions::RW)
            .unwrap();
        let second = Native::new();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        unsafe { view.export_hardware_range(0x400000, || Ok(second.clone())) }
            .unwrap()
            .unwrap();
        drop(view);
        memory.commit_parallel().unwrap();
        native.resident.store(native.len(), Ordering::Relaxed);
        second.resident.store(second.len(), Ordering::Relaxed);
        assert_eq!(memory.peak_resident_bytes(), native.len() + second.len());
        assert_eq!(group.current(), native.len() + second.len());
    }
    #[test]
    fn sparse_native_retirement_samples_capacity_without_quadratic_queries() {
        sparse_native_retirement(false);
    }

    #[test]
    fn bulk_sparse_native_retirement_samples_only_once() {
        sparse_native_retirement(true);
    }

    fn sparse_native_retirement(bulk: bool) {
        let mut memory = Memory::new(ADDRESS_LIMIT as usize);
        let length = HARDWARE_MAPPING_CHUNK_SIZE;
        let owners: Vec<_> = (0..128)
            .map(|i| {
                memory
                    .map(0x200000 + i * length, length, Permissions::RW)
                    .unwrap();
                let native = Native::new();
                native.resident.store(PAGE_SIZE as usize, Ordering::Relaxed);
                native
            })
            .collect();
        let mut registry = Registry::default();
        registry.use_hardware();
        memory.prepare_hardware().unwrap();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        for (i, owner) in owners.iter().enumerate() {
            unsafe {
                view.export_hardware_range(0x200000 + i as u64 * length, || Ok(owner.clone()))
            }
            .unwrap()
            .unwrap();
        }
        drop(view);
        memory.commit_parallel().unwrap();
        if bulk {
            memory
                .unmap(0x200000, owners.len() as u64 * length)
                .unwrap();
            memory.commit_parallel().unwrap();
        } else {
            for i in 0..owners.len() {
                memory.unmap(0x200000 + i as u64 * length, length).unwrap();
                memory.commit_parallel().unwrap();
            }
        }
        assert_eq!(memory.resident_bytes(), 0);
        assert_eq!(
            memory.peak_resident_bytes(),
            owners.len() * PAGE_SIZE as usize
        );
        let queries: usize = owners
            .iter()
            .map(|owner| owner.queries.load(Ordering::Relaxed))
            .sum();
        assert!(
            queries <= if bulk { owners.len() } else { 2 * owners.len() },
            "sparse extents must not rescan every survivor: {queries}"
        );
    }

    #[test]
    fn last_native_extent_samples_unmap_but_not_unobserved_teardown() {
        for unmap in [true, false] {
            let (mut memory, mut registry) = setup(ADDRESS_LIMIT as usize);
            let native = Native::new();
            let mut view = memory.parallel_view(&mut registry).unwrap();
            view.enable_hardware();
            unsafe { view.export_hardware_range(0x200000, || Ok(native.clone())) }
                .unwrap()
                .unwrap();
            unsafe {
                native.pointer().cast::<u64>().write(117);
            }
            native.resident.store(PAGE_SIZE as usize, Ordering::Relaxed);
            drop(view);
            memory.commit_parallel().unwrap();
            if unmap {
                memory.unmap(0x200000, HARDWARE_MAPPING_CHUNK_SIZE).unwrap();
                memory.commit_parallel().unwrap();
                assert_eq!(memory.peak_resident_bytes(), PAGE_SIZE as usize);
                assert_eq!(memory.resident_bytes(), 0);
            } else {
                let queries = native.queries.load(Ordering::Relaxed);
                drop(memory);
                assert_eq!(native.queries.load(Ordering::Relaxed), queries);
            }
        }
    }

    #[test]
    fn releasing_fully_resident_extents_does_not_rescan_all_survivors() {
        let mut memory = Memory::new(ADDRESS_LIMIT as usize);
        let length = HARDWARE_MAPPING_CHUNK_SIZE;
        let owners: Vec<_> = (0..32)
            .map(|i| {
                memory
                    .map(0x200000 + i * length, length, Permissions::RW)
                    .unwrap();
                let native = Native::new();
                native.resident.store(native.len(), Ordering::Relaxed);
                native
            })
            .collect();
        let mut registry = Registry::default();
        registry.use_hardware();
        memory.prepare_hardware().unwrap();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        for (i, owner) in owners.iter().enumerate() {
            unsafe {
                view.export_hardware_range(0x200000 + i as u64 * length, || Ok(owner.clone()))
            }
            .unwrap()
            .unwrap();
        }
        drop(view);
        memory.commit_parallel().unwrap();
        let queries = || {
            owners
                .iter()
                .map(|owner| owner.queries.load(Ordering::Relaxed))
                .sum::<usize>()
        };
        let before = queries();
        for i in 0..owners.len() {
            memory.unmap(0x200000 + i as u64 * length, length).unwrap();
            drop(memory.parallel_view(&mut registry).unwrap());
            memory.commit_parallel().unwrap();
        }
        assert_eq!(memory.peak_resident_bytes(), owners.len() * length as usize);
        assert_eq!(memory.resident_bytes(), 0);
        assert!(
            queries() - before <= owners.len(),
            "one sample captures the peak before release"
        );
    }
    #[test]
    fn an_untouched_native_fork_withdraws_the_block_without_inventing_residency() {
        let group = crate::MemoryCgroup::new(None);
        let target = Arc::new(crate::CgroupMemoryTarget::default());
        target.set(Some(group.clone()));
        let _scope = target.scope();
        let (mut memory, mut registry) = setup(ADDRESS_LIMIT as usize);
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        unsafe { view.export_hardware_range(0x200000, || Ok(Native::new())) }
            .unwrap()
            .unwrap();
        drop(view);
        memory.commit_parallel().unwrap();
        let child = memory.clone();
        assert_eq!(memory.resident_bytes(), 0);
        assert_eq!(child.resident_bytes(), 0);
        assert_eq!(group.current(), 0);
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        assert!(
            unsafe { view.export_hardware_range(0x200000, || panic!("forked zero extent")) }
                .unwrap()
                .is_none()
        );
        view.write_array(0x203000, [41]).unwrap();
        drop(view);
        memory.commit_parallel().unwrap();
        assert_eq!(child.read_array::<1>(0x203000).unwrap(), [0]);
        assert_eq!(memory.read_array::<1>(0x203000).unwrap(), [41]);
        drop(child);
        drop(memory);
        assert_eq!(group.current(), 0);
    }

    #[test]
    fn unlimited_cgroup_native_usage_survives_limit_changes_and_migration() {
        let parent = crate::MemoryCgroup::new(None);
        let original = crate::MemoryCgroup::new(Some(parent.clone()));
        let other = crate::MemoryCgroup::new(None);
        let target = Arc::new(crate::CgroupMemoryTarget::default());
        target.set(Some(original.clone()));
        let _scope = target.scope();
        let (mut memory, mut registry) = setup(ADDRESS_LIMIT as usize);
        let native = Native::new();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        assert!(view.hardware_ranges_enabled());
        unsafe {
            view.export_hardware_range(0x200000, || Ok(native.clone()))
                .unwrap()
                .unwrap();
            native
                .pointer()
                .add(3 * PAGE_SIZE as usize)
                .cast::<u64>()
                .write(713);
        }
        native.resident.store(PAGE_SIZE as usize, Ordering::Relaxed);
        assert_eq!(original.current(), PAGE_SIZE as usize);
        assert_eq!(parent.current(), PAGE_SIZE as usize);
        assert_eq!(memory.resident_bytes(), PAGE_SIZE as usize);
        assert!(original.format_stat().starts_with("anon 4096\n"));
        target.set(Some(other.clone()));
        assert_eq!(
            other.current(),
            0,
            "migration does not move existing physical bytes"
        );
        parent.set_high(PAGE_SIZE as usize);
        drop(view);
        memory.commit_parallel().unwrap();
        memory.set_cgroup_controlled(true).unwrap();
        assert_eq!(
            memory.read_array::<8>(0x203000).unwrap(),
            713u64.to_le_bytes()
        );
        assert_eq!(
            original.current(),
            PAGE_SIZE as usize,
            "native-to-page transfer is counted once"
        );
        assert_eq!(memory.resident_bytes(), PAGE_SIZE as usize);
        memory.write_array(0x204000, [42]).unwrap();
        assert_eq!(other.current(), PAGE_SIZE as usize);
        target.set(Some(original.clone()));
        parent.set_high(usize::MAX);
        parent.set_limit(PAGE_SIZE as usize);
        assert_eq!(memory.write_array(0x205000, [42]), Err(MemoryError::Limit));
        parent.set_limit(usize::MAX);
        memory.set_cgroup_controlled(false).unwrap();
        drop(memory);
        assert_eq!(original.current(), 0);
        assert_eq!(parent.current(), 0);
        assert_eq!(other.current(), 0);
    }

    #[test]
    fn unlimited_cgroup_native_fork_keeps_one_physical_charge_until_cow() {
        let group = crate::MemoryCgroup::new(None);
        let other = crate::MemoryCgroup::new(None);
        let target = Arc::new(crate::CgroupMemoryTarget::default());
        target.set(Some(group.clone()));
        let _scope = target.scope();
        let (mut memory, mut registry) = setup(ADDRESS_LIMIT as usize);
        let native = Native::new();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        unsafe {
            view.export_hardware_range(0x200000, || Ok(native.clone()))
                .unwrap()
                .unwrap();
            native
                .pointer()
                .add(3 * PAGE_SIZE as usize)
                .cast::<u64>()
                .write(713);
        }
        native.resident.store(PAGE_SIZE as usize, Ordering::Relaxed);
        drop(view);
        memory.commit_parallel().unwrap();
        let mut child = memory.clone();
        assert_eq!(group.current(), PAGE_SIZE as usize);
        assert_eq!(memory.resident_bytes(), PAGE_SIZE as usize);
        assert_eq!(child.resident_bytes(), PAGE_SIZE as usize);
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        assert!(
            unsafe { view.export_hardware_range(0x200000, || panic!("post-fork extent")) }
                .unwrap()
                .is_none()
        );
        drop(view);
        target.set(Some(other.clone()));
        child.write_array(0x203000, 919u64.to_le_bytes()).unwrap();
        assert_eq!(group.current(), PAGE_SIZE as usize);
        assert_eq!(other.current(), PAGE_SIZE as usize);
        assert_eq!(
            memory.read_array::<8>(0x203000).unwrap(),
            713u64.to_le_bytes()
        );
        drop(memory);
        assert_eq!(group.current(), 0);
        assert_eq!(
            child.read_array::<8>(0x203000).unwrap(),
            919u64.to_le_bytes()
        );
        drop(child);
        assert_eq!(other.current(), 0);
    }

    #[test]
    fn cgroup_policy_preserves_populated_native_bytes_and_charges_only_new_pages() {
        let (mut m, mut registry) = setup(ADDRESS_LIMIT as usize);
        let native = Native::new();
        let mut view = m.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        let old_version = view.hardware_view_version().0;
        unsafe {
            view.export_hardware_range(0x200000, || Ok(native.clone()))
                .unwrap()
                .unwrap();
            native
                .pointer()
                .add(3 * PAGE_SIZE as usize)
                .cast::<u64>()
                .write(713);
        }
        native.resident.store(PAGE_SIZE as usize, Ordering::Relaxed);
        let group = crate::MemoryCgroup::new(None);
        let other = crate::MemoryCgroup::new(None);
        group.set_limit(PAGE_SIZE as usize);
        let target = Arc::new(crate::CgroupMemoryTarget::default());
        target.set(Some(group.clone()));
        let _scope = target.scope();
        assert_eq!(
            m.set_cgroup_controlled(true),
            Err(MemoryError::InvalidRange)
        );
        drop(view);
        m.commit_parallel().unwrap();
        m.set_cgroup_controlled(true).unwrap();
        assert_eq!(m.read_array::<8>(0x203000).unwrap(), 713u64.to_le_bytes());
        assert_eq!(
            group.current(),
            0,
            "already populated native granule stays root-owned"
        );
        assert_eq!(m.resident_bytes(), PAGE_SIZE as usize);
        m.write_array(0x204000, [41]).unwrap();
        assert_eq!(group.current(), PAGE_SIZE as usize);
        assert_eq!(m.write_array(0x205000, [42]), Err(MemoryError::Limit));
        target.set(Some(other.clone()));
        m.write_array(0x206000, [43]).unwrap();
        assert_eq!(group.current(), PAGE_SIZE as usize);
        assert_eq!(other.current(), PAGE_SIZE as usize);
        let mut view = m.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        assert_ne!(view.hardware_view_version().0, old_version);
        assert!(!view.hardware_ranges_enabled());
        assert!(unsafe {
            view.export_hardware_range(0x200000, || panic!("controlled coarse export"))
        }
        .unwrap()
        .is_none());
        assert_eq!(
            view.read_array::<8>(0x203000).unwrap(),
            713u64.to_le_bytes()
        );
        drop(view);
        m.commit_parallel().unwrap();
        target.set(None);
        m.set_cgroup_controlled(false).unwrap();
        let mut view = m.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        assert!(
            view.hardware_ranges_enabled(),
            "root can admit untouched extents again"
        );
        assert_eq!(view.read_array::<1>(0x204000), Ok([41]));
        drop(view);
        drop(m);
        assert_eq!(group.current(), 0);
        assert_eq!(other.current(), 0);
    }
    #[test]
    fn native_ranges_share_late_bytes_and_never_charge_unreached_addresses() {
        let (mut m, mut r) = setup(ADDRESS_LIMIT as usize);
        let native = Native::new();
        let mut v = m.parallel_view(&mut r).unwrap();
        v.enable_hardware();
        unsafe {
            v.export_hardware_range(0x200000, || Ok(native.clone()))
                .unwrap()
                .unwrap();
        }
        assert_eq!(m.resident_bytes(), 0);
        unsafe {
            native
                .pointer()
                .add(3 * PAGE_SIZE as usize)
                .cast::<u64>()
                .write(713);
        }
        native.resident.store(PAGE_SIZE as usize, Ordering::Relaxed);
        assert_eq!(
            CpuMemory::resident(&v, 0x202000, 3 * PAGE_SIZE),
            Some(Ok(vec![0, 1, 0]))
        );
        assert!(m
            .anonymous
            .containing(0x203000)
            .unwrap()
            .1
            .store
            .lookup(0x203000)
            .is_none());
        assert_eq!(v.read_array::<8>(0x203000).unwrap(), 713u64.to_le_bytes());
        assert_eq!(m.resident_bytes(), PAGE_SIZE as usize);
        drop(v);
        m.commit_parallel().unwrap();
        assert_eq!(m.resident(0x203000, 2 * PAGE_SIZE).unwrap(), [1, 0]);
        native.resident.store(0, Ordering::Relaxed);
        assert_eq!(m.resident(0x203000, PAGE_SIZE).unwrap(), [0]);
        m.materialize_descriptors(0x203000, 1);
        assert!(m.pages.contains_key(&0x203000));
        assert_eq!(m.resident(0x203000, PAGE_SIZE).unwrap(), [0]);
        let view = m.parallel_view(&mut r).unwrap();
        assert_eq!(
            CpuMemory::resident(&view, 0x203000, PAGE_SIZE),
            Some(Ok(vec![0]))
        );
        drop(view);
        m.commit_parallel().unwrap();
        assert_eq!(m.read_array::<8>(0x203000).unwrap(), 713u64.to_le_bytes());
        let mut child = m.clone();
        child.write_array(0x203000, 919u64.to_le_bytes()).unwrap();
        assert_eq!(m.read_array::<8>(0x203000).unwrap(), 713u64.to_le_bytes());
        assert_eq!(
            child.read_array::<8>(0x203000).unwrap(),
            919u64.to_le_bytes()
        );
    }
    #[test]
    fn blocks_track_forks_after_admission_and_withdraw_partial_permissions() {
        let (mut m, mut r) = setup(ADDRESS_LIMIT as usize);
        // Exercise the same already-forked account inherited by later mappings.
        m.map(0x10000, PAGE_SIZE, Permissions::RW).unwrap();
        m.write_array(0x10000, [7u8]).unwrap();
        let old_child = m.clone();
        assert_ne!(m.account.cow_epoch(), 0);
        let mut v = m.parallel_view(&mut r).unwrap();
        v.enable_hardware();
        assert!(v.hardware_block_range(0x200000).is_none());
        unsafe { v.export_hardware_range(0x200000, || Ok(Native::new())) }
            .unwrap()
            .unwrap();
        assert!(v.hardware_block_range(0x201000).is_some());
        drop(v);
        m.protect(0x203000, PAGE_SIZE, Permissions::R).unwrap();
        let mut v = m.parallel_view(&mut r).unwrap();
        v.enable_hardware();
        assert!(v.hardware_block_range(0x200000).is_none());
        drop(v);
        m.protect(0x203000, PAGE_SIZE, Permissions::RW).unwrap();
        // Uniform VMAs may remain split; inspect the original admitted store to
        // test the COW generation independently of VMA coalescing decisions.
        let store = m.anonymous.containing(0x200000).unwrap().1.store.clone();
        assert!(store
            .hardware_block_range(0x200000, HARDWARE_MAPPING_CHUNK_SIZE as usize)
            .is_some());
        m.write_array(0x10000, [9u8]).unwrap();
        let new_child = m.clone();
        assert!(store
            .hardware_block_range(0x200000, HARDWARE_MAPPING_CHUNK_SIZE as usize)
            .is_none());
        assert_eq!(old_child.read_array::<1>(0x10000).unwrap(), [7]);
        assert_eq!(new_child.read_array::<1>(0x10000).unwrap(), [9]);
    }
    #[test]
    fn native_range_admission_keeps_strict_quotas_and_existing_pages_authoritative() {
        let (mut m, mut r) = setup(64 << 20);
        let mut v = m.parallel_view(&mut r).unwrap();
        v.enable_hardware();
        assert!(unsafe {
            v.export_hardware_range(0x200000, || {
                panic!("bounded quota cannot admit untracked hardware stores")
            })
        }
        .unwrap()
        .is_none());
        drop(v);
        let (mut m, mut r) = setup(ADDRESS_LIMIT as usize);
        m.write_array(0x203000, 713u64.to_le_bytes()).unwrap();
        let mut v = m.parallel_view(&mut r).unwrap();
        v.enable_hardware();
        assert!(unsafe {
            v.export_hardware_range(0x200000, || panic!("never replace reached canonical bytes"))
        }
        .unwrap()
        .is_none());
        assert_eq!(v.read_array::<8>(0x203000).unwrap(), 713u64.to_le_bytes());
    }
    #[test]
    fn native_policy_withdrawal_requires_join_and_invalidates_snapshot_admission() {
        let (mut m, mut r) = setup(ADDRESS_LIMIT as usize);
        let mut v = m.parallel_view(&mut r).unwrap();
        v.enable_hardware();
        assert!(v.hardware_ranges_enabled());
        assert_eq!(m.set_limit(64 << 20), Err(MemoryError::InvalidRange));
        drop(v);
        m.set_limit(64 << 20).unwrap();
        let mut v = m.parallel_view(&mut r).unwrap();
        v.enable_hardware();
        assert!(!v.hardware_ranges_enabled());
        assert!(
            unsafe { v.export_hardware_range(0x200000, || panic!("withdrawn native policy")) }
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn native_range_retirement_waits_for_retained_views_and_reuse_is_zero() {
        let (mut m, mut r) = setup(ADDRESS_LIMIT as usize);
        let native = Native::new();
        let weak = Arc::downgrade(&native);
        let mut v = m.parallel_view(&mut r).unwrap();
        v.enable_hardware();
        unsafe {
            v.export_hardware_range(0x200000, || Ok(native.clone()))
                .unwrap()
                .unwrap();
        }
        unsafe {
            native.pointer().cast::<u64>().write(117);
        }
        native.resident.store(PAGE_SIZE as usize, Ordering::Relaxed);
        drop(native);
        m.unmap(0x200000, HARDWARE_MAPPING_CHUNK_SIZE).unwrap();
        assert!(weak.upgrade().is_some());
        assert_eq!(v.read_array::<8>(0x200000).unwrap(), 117u64.to_le_bytes());
        m.map(0x200000, HARDWARE_MAPPING_CHUNK_SIZE, Permissions::RW)
            .unwrap();
        let mut fresh = m.parallel_view(&mut r).unwrap();
        fresh.enable_hardware();
        assert_eq!(fresh.read_array::<8>(0x200000).unwrap(), [0; 8]);
        drop(fresh);
        drop(v);
        m.commit_parallel().unwrap();
        m.reclaim_unused();
        assert!(weak.upgrade().is_none());
    }
}

#[cfg(test)]
mod live_tests {
    use super::*;
    use crate::{parallel::Registry, CpuMemory};
    #[test]
    fn live_anonymous_additions_reach_running_views_without_rebuilding_old_frames() {
        let mut m = Memory::new(2 * PAGE_SIZE as usize);
        m.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        let mut r = Registry::default();
        let mut old = m.parallel_view(&mut r).unwrap();
        old.write_array(0x1000, 7u64.to_le_bytes()).unwrap();
        m.map_anonymous_live(0x200000, HARDWARE_MAPPING_CHUNK_SIZE)
            .unwrap();
        assert_eq!(old.read_array::<8>(0x200000).unwrap(), [0; 8]);
        old.write_array(0x201000, 73u64.to_le_bytes()).unwrap();
        assert_eq!(m.resident_bytes(), 2 * PAGE_SIZE as usize);
        assert_eq!(old.read_array::<8>(0x1000).unwrap(), 7u64.to_le_bytes());
        assert_eq!(
            m.map_anonymous_live(0x201000, PAGE_SIZE),
            Err(MemoryError::Overlap(0x201000))
        );
        assert_eq!(old.write_array(0x202000, [1]), Err(MemoryError::Limit));
        drop(old);
        m.commit_parallel().unwrap();
        let fresh = m.parallel_view(&mut r).unwrap();
        assert_eq!(
            fresh.read_array::<8>(0x201000).unwrap(),
            73u64.to_le_bytes()
        );
        drop(fresh);
        assert_eq!(m.read_array::<8>(0x201000).unwrap(), 73u64.to_le_bytes());
    }
    #[test]
    fn live_additions_after_unmapping_a_reservation_reach_refreshed_views() {
        let mut m = Memory::default();
        m.map(0x100000, PAGE_SIZE, Permissions::RW).unwrap();
        m.reserve(0x400000, PAGE_SIZE, false).unwrap();
        let mut r = Registry::default();
        let mut original = m.parallel_view(&mut r).unwrap();
        original.write_array(0x100000, [17]).unwrap();
        drop(original);
        m.commit_parallel().unwrap();

        // V8 trims inaccessible reservations before its next malloc. There
        // need not be any anonymous page in the removed address range.
        m.unmap(0x400000, PAGE_SIZE).unwrap();
        let mut refreshed = m.parallel_view(&mut r).unwrap();
        m.map_anonymous_live(0x200000, PAGE_SIZE).unwrap();
        refreshed.write_array(0x200000, [37]).unwrap();
        assert_eq!(refreshed.read_array::<1>(0x100000).unwrap(), [17]);
        drop(refreshed);
        m.commit_parallel().unwrap();
        assert_eq!(m.read_array::<1>(0x200000).unwrap(), [37]);
    }

    #[test]
    fn live_range_tokens_survive_other_snapshot_refreshes_and_retirement() {
        let mut m = Memory::default();
        let mut r = Registry::default();
        let mut old = m.parallel_view(&mut r).unwrap();
        m.map_anonymous_live(0x200000, HARDWARE_MAPPING_CHUNK_SIZE)
            .unwrap();
        old.write_array(0x201000, 17u64.to_le_bytes()).unwrap();
        let mut later = m.parallel_view(&mut r).unwrap();
        later.write_array(0x201000, 37u64.to_le_bytes()).unwrap();
        assert_eq!(old.read_array::<8>(0x201000).unwrap(), 37u64.to_le_bytes());
        m.protect(0x201000, PAGE_SIZE, Permissions::R).unwrap();
        let protected = m.parallel_view(&mut r).unwrap();
        assert!(matches!(
            protected.check(0x201000, 1, Access::Write),
            Err(MemoryError::Permission { .. })
        ));
        assert_eq!(old.read_array::<8>(0x201000).unwrap(), 37u64.to_le_bytes());
        drop(protected);
        drop(later);
        drop(old);
        m.commit_parallel().unwrap();
        m.unmap(0x200000, HARDWARE_MAPPING_CHUNK_SIZE).unwrap();
        let absent = m.parallel_view(&mut r).unwrap();
        assert_eq!(
            absent.check_translation(0x201000),
            Err(MemoryError::Unmapped(0x201000))
        );
    }
    #[test]
    fn live_additions_keep_one_store_across_concurrent_software_atomics() {
        let mut m = Memory::default();
        let mut r = Registry::default();
        let original = m.parallel_view(&mut r).unwrap();
        m.map_anonymous_live(0x200000, PAGE_SIZE).unwrap();
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let mut v = original.clone();
                std::thread::spawn(move || {
                    for _ in 0..200 {
                        loop {
                            let mut bytes = [0; 8];
                            let token = v.exclusive_read(0x200000, &mut bytes).unwrap();
                            let next = u64::from_le_bytes(bytes) + 1;
                            if v.exclusive_write(0x200000, &next.to_le_bytes(), Some(token))
                                .unwrap()
                            {
                                break;
                            }
                        }
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(
            original.read_array::<8>(0x200000).unwrap(),
            1600u64.to_le_bytes()
        );
        drop(original);
        m.commit_parallel().unwrap();
        assert_eq!(m.read_array::<8>(0x200000).unwrap(), 1600u64.to_le_bytes());
    }
}
