// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest shmem ownership follows SharedFile's original resource, including
//! native mappings and transferred FDs. No resource/accounting thread exists.
#[cfg(not(target_os = "none"))]
use crate::operation::Exclusive;
use crate::Result;
use alloc::sync::Arc;
use core::{sync::atomic::AtomicU64, sync::atomic::Ordering::Relaxed};
use trames_memory::shmem::{ShmemSet, WindowPin};
use trames_memory::{
    CgroupMemoryContext, CgroupMemoryKind, CgroupPageCharge, CgroupReservation, PAGE_SIZE,
};
use trames_shared::prelude::*;
use trames_shared::{
    allocation::{FileCharge, RangeCommit},
    io,
};
use trames_shared::{
    collections::FileIndex,
    state::{SingleWriter, WeakSet},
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
    state: crate::file_cache::PageState,
    pub generation: AtomicU64,
    // Punch replaces the shared source, but only a truncate can discard a
    // MAP_PRIVATE copy which the process has already written.
    pub truncation: AtomicU64,
    pub publication: trames_shared::state::WeakTarget<crate::mapped::Offset>,
    #[cfg(not(target_os = "none"))]
    fill: Exclusive,
    #[cfg(not(target_os = "none"))]
    bytes: trames_shared::state::Slot<(u64, alloc::sync::Weak<trames_memory::SharedPage>)>,
}
impl core::ops::Deref for Page {
    type Target = crate::file_cache::PageState;
    fn deref(&self) -> &Self::Target {
        &self.state
    }
}
impl Page {
    fn new(hot: &Arc<ShmemSet>, slot: usize) -> Self {
        Self {
            state: crate::file_cache::PageState {
                owners: trames_memory::MappedResidents::with_kind(CgroupMemoryKind::Shmem),
                dirty: crate::file_cache::Dirty::Shared(hot.clone(), 1 << slot),
            },
            generation: AtomicU64::new(0),
            truncation: AtomicU64::new(0),
            publication: Default::default(),
            #[cfg(not(target_os = "none"))]
            fill: Exclusive::default(),
            #[cfg(not(target_os = "none"))]
            bytes: Default::default(),
        }
    }
}
impl Cell {
    pub fn load(&self, file: &SharedFile, offset: u64) -> Result<Arc<trames_memory::SharedPage>> {
        // Hosted descriptors can map different host addresses. Resident
        // storage already publishes one canonical CPU object per frame.
        #[cfg(not(target_os = "none"))]
        let (_fill, generation) = {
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
            (_fill, self.generation.load(Relaxed))
        };
        let mapping = file
            .map(offset as usize, PAGE_SIZE as usize)
            .map_err(crate::resource_io::host_errno)?;
        // SAFETY: original SharedFile geometry and lifetime are retained in the
        // mapping; CPU aliases all reuse this resource's weak canonical page.
        let bytes = unsafe { trames_memory::SharedPage::from_file_mapping(mapping) };
        self.owners
            .bind_and_publish_cache(&bytes)
            .map_err(crate::resource_io::memory_error)?;
        #[cfg(target_os = "none")]
        self.segment.hot.observe(&bytes);
        #[cfg(not(target_os = "none"))]
        drop(self.bytes.replace((generation, Arc::downgrade(&bytes))));
        Ok(bytes)
    }
}
#[derive(Clone)]
pub(super) struct Allocation {
    pub(super) end: u64,
    // File page number corresponding to slice zero of the ORIGINAL resource.
    // Both sides of a punched reservation retain that coordinate system.
    origin: u64,
    // None is an admitted root-owned range. Only a charged range has
    // individually pinnable slices and an independent retirement boundary.
    resource: Option<Arc<CgroupReservation>>,
}
impl Allocation {
    pub(super) fn reserved(base: u64, end: u64, resource: CgroupReservation) -> Self {
        Self {
            origin: base,
            end,
            resource: Some(Arc::new(resource)),
        }
    }
    pub(super) fn discard(allocated: &mut FileIndex<Self>, start: u64, end: u64) {
        if start >= end {
            return;
        }
        while let Some((&base, range)) = allocated.before(end) {
            if range.end <= start {
                break;
            }
            let mut range = allocated.remove(&base).unwrap();
            if let Some(resource) = &range.resource {
                resource.punch(
                    (base.max(start) - range.origin) as usize,
                    (range.end.min(end) - range.origin) as usize,
                );
            }
            if range.end > end {
                allocated.insert(end, range.clone());
            }
            if base < start {
                range.end = start;
                allocated.insert(base, range);
                break;
            }
        }
    }
    pub(super) fn slice(&self, index: u64) -> CgroupPageCharge {
        self.resource
            .as_ref()
            .map_or_else(CgroupPageCharge::root_owned, |lease| {
                lease
                    .page((index - self.origin) as usize)
                    .expect("allocated shmem slice")
            })
    }

    fn pin(&self, from: u64, to: u64, pins: &mut Vec<(u64, CgroupPageCharge)>) {
        if let Some(resource) = &self.resource {
            pins.extend((from..to).map(|index| {
                (
                    index,
                    resource
                        .page((index - self.origin) as usize)
                        .expect("shared IO slice"),
                )
            }));
        }
    }
}

// A cell pins the original segment even across catalog replacement. Only
// offsets actually requested by a mapping initialize owners or become visible
// to accounting. A segment is metadata, never a residency indication.
const WIDTH: u64 = trames_memory::shmem::WINDOW / PAGE_SIZE;
struct Directory {
    hot: Arc<ShmemSet>,
    // Do not reserve 64 PageStates (including cache owners, reclaimers,
    // fill gates and observer lists) for a one-page file or a hardware VMA.
    cold: [trames_shared::Published<Box<Page>>; WIDTH as usize],
}
type Segment = Arc<Directory>;

// Hardware-only faults carry just the hot state. Allocate the directory
// of byte/CPU handles only on the first request for a software descriptor.
#[derive(Clone)]
enum Window {
    Hot(Arc<ShmemSet>),
    Mapped(Segment),
}
impl Window {
    fn hot(&self) -> &Arc<ShmemSet> {
        match self {
            Self::Hot(hot) => hot,
            Self::Mapped(segment) => &segment.hot,
        }
    }
    fn directory(&self) -> Option<&Segment> {
        match self {
            Self::Hot(_) => None,
            Self::Mapped(segment) => Some(segment),
        }
    }
    fn try_retire(&self) -> bool {
        // Cell registration is serialized by file admission. Hardware faults
        // can pin a cached window independently, even before Alias::new.
        self.directory().is_none_or(|s| Arc::strong_count(s) == 1) && self.hot().try_retire()
    }
}
#[derive(Clone)]
pub(super) struct Cell {
    segment: Segment,
    slot: usize,
}
impl Cell {
    pub fn version(&self) -> u64 {
        self.segment.hot.version(self.slot)
    }
    pub fn dirty(&self) -> bool {
        self.segment.hot.dirty(self.slot)
    }
    pub fn changed(&self) -> bool {
        self.segment.hot.changed(1 << self.slot)
    }
    pub fn range_residents(&self) -> usize {
        self.segment.hot.resident_count(self.slot)
    }
}
impl core::ops::Deref for Cell {
    type Target = Page;
    fn deref(&self) -> &Page {
        self.segment.cold[self.slot]
            .get()
            .expect("published shmem cell")
    }
}

#[derive(Clone, Default)]
struct State {
    allocated: FileIndex<Allocation>,
    pages: FileIndex<Window>,
}
impl State {
    fn windows(&self, range: core::ops::Range<u64>, mut apply: impl FnMut(u64, &ShmemSet, u64)) {
        if range.is_empty() {
            return;
        }
        for (&key, directory) in self
            .pages
            .range(range.start / WIDTH..range.end.div_ceil(WIDTH))
        {
            let start = key * WIDTH;
            let lo = range.start.saturating_sub(start);
            let hi = (range.end - start).min(WIDTH);
            let bits = (u64::MAX << lo) & (u64::MAX >> (WIDTH - hi));
            apply(start, directory.hot(), bits);
        }
    }
    fn cells(&self, range: core::ops::Range<u64>) -> impl Iterator<Item = (u64, &Page)> {
        self.pages
            .range(range.start / WIDTH..range.end.div_ceil(WIDTH))
            .filter_map(|(&key, w)| Some((key, w.directory()?)))
            .flat_map(move |(key, slots)| {
                let start = key * WIDTH;
                let lo = range.start.saturating_sub(start) as usize;
                let hi = (range.end - start).min(WIDTH) as usize;
                slots.cold[lo..hi]
                    .iter()
                    .enumerate()
                    .filter_map(move |(i, p)| Some((start + (lo + i) as u64, p.get()?.as_ref())))
            })
    }

    // Insert one uncovered interval in offset order. Only root allocations
    // can merge. Controlled extents keep their original slice numbering.
    fn insert(&mut self, base: u64, mut allocation: Allocation) {
        if allocation.resource.is_none() {
            if self
                .allocated
                .get(&allocation.end)
                .is_some_and(|right| right.resource.is_none())
            {
                allocation.end = self.allocated.remove(&allocation.end).unwrap().end;
            }
            if let Some((&left, prev)) = self.allocated.before(base) {
                if prev.end == base && prev.resource.is_none() {
                    self.allocated.get_mut(&left).unwrap().end = allocation.end;
                    return;
                }
            }
        }
        self.allocated.insert(base, allocation);
    }

    #[cfg(target_os = "none")]
    fn append(&mut self, base: u64, allocation: &Allocation) -> Option<()> {
        if self
            .allocated
            .get(&allocation.end)
            .is_some_and(|next| next.resource.is_none())
        {
            return None;
        }
        if let Some((&left, prev)) = self.allocated.before(base) {
            if prev.end == base && prev.resource.is_none() && allocation.resource.is_none() {
                self.allocated.get_unique_mut(&left)?.end = allocation.end;
                return Some(());
            }
        }
        self.allocated.insert_spare(base, || allocation.clone())
    }
}
#[derive(Default)]
pub(super) struct Account {
    // One file can be projected by several inodes. Keep weak invalidation
    // targets here, independent of the number of offsets they have faulted.
    observers: WeakSet<crate::mapped::MappingState>,
    // SharedFile serializes allocation changes, cell registration and
    // truncate. A loan with new extents holds this admission through commit.
    state: Arc<SingleWriter<State>>,
}
struct Loan {
    state: Arc<SingleWriter<State>>,
    // The common case (one uncovered interval) stays in the loan itself.
    first: Option<(u64, Allocation)>,
    more: Vec<(u64, Allocation)>,
    pins: Vec<(u64, CgroupPageCharge)>,
    offset: usize,
    length: usize,
}
impl Account {
    pub(super) fn observe(&self, state: &Arc<crate::mapped::MappingState>) {
        self.observers.insert(state);
    }
    // Called under SharedFile's allocation admission, including truncate.
    fn window(&self, key: u64, cells: bool) -> Window {
        let hot = match self.state.read().pages.get(&key).cloned() {
            Some(Window::Hot(hot)) if cells => hot,
            Some(window) => return window,
            None => Arc::default(),
        };
        let value = if cells {
            Window::Mapped(Arc::new(Directory {
                hot,
                cold: [const { trames_shared::Published::new() }; WIDTH as usize],
            }))
        } else {
            Window::Hot(hot)
        };
        #[cfg(target_os = "none")]
        if self
            .state
            .try_edit_unique(|state| state.pages.insert_spare(key, || value.clone()))
            .is_some()
        {
            return value;
        }
        self.state.edit(|state| {
            state.pages.insert(key, value.clone());
        });
        value
    }
    fn cell(&self, offset: u64) -> Cell {
        let index = offset / PAGE_SIZE;
        let slot = (index % WIDTH) as usize;
        let Window::Mapped(segment) = self.window(index / WIDTH, true) else {
            unreachable!()
        };
        segment.cold[slot].get_or_publish(|| {
            let cell = Box::new(Page::new(&segment.hot, slot));
            let state = self.state.read();
            if let Some((_, allocation)) = state.allocated.range(..=index).next_back() {
                if index < allocation.end {
                    cell.owners.adopt_cache(&allocation.slice(index));
                }
            }
            cell
        });
        Cell { segment, slot }
    }

    pub(super) fn allocated(&self, offset: u64, count: usize) -> usize {
        let index = offset / PAGE_SIZE;
        self.state
            .read()
            .allocated
            .range(..=index)
            .next_back()
            .map_or(0, |(_, a)| {
                (a.end.saturating_sub(index) as usize).min(count)
            })
    }
    pub(super) fn cold_residents(&self, offset: u64) -> usize {
        let index = offset / PAGE_SIZE;
        self.state
            .read()
            .pages
            .get(&(index / WIDTH))
            .and_then(|w| w.directory()?.cold[(index % WIDTH) as usize].get())
            .map_or(0, |page| page.owners.resident_count())
    }
    pub(super) fn offset(&self, offset: u64) -> Option<Arc<crate::mapped::Offset>> {
        let index = offset / PAGE_SIZE;
        let state = self.state.read();
        state.pages.get(&(index / WIDTH))?.directory()?.cold[(index % WIDTH) as usize]
            .get()?
            .publication
            .upgrade()
    }

    // Shmem stores already target the file. Sync ends the dirty interval
    // only on registered offsets in the requested inclusive byte range.
    pub(super) fn clean(&self, start: u64, end: u64) {
        self.state
            .read()
            .windows(start / PAGE_SIZE..end / PAGE_SIZE + 1, |_, set, bits| {
                set.clean(bits)
            });
    }
    pub(super) fn modified(&self, start: u64, end: u64) {
        self.state.read().windows(
            start / PAGE_SIZE..end.div_ceil(PAGE_SIZE),
            |_, set, bits| set.modified(bits),
        );
    }
    pub fn has_allocated_after(&self, length: u64) -> bool {
        self.state
            .read()
            .allocated
            .range(..)
            .next_back()
            .is_some_and(|(_, allocation)| allocation.end > length.div_ceil(PAGE_SIZE))
    }
    fn prepare(&self, offset: usize, length: usize, access: SharedFileAccess) -> io::Result<Loan> {
        let end = offset
            .checked_add(length)
            .ok_or(io::ErrorKind::InvalidInput)?;
        let first = offset as u64 / PAGE_SIZE;
        let last = (end as u64).div_ceil(PAGE_SIZE);
        let mut loan = Loan {
            state: self.state.clone(),
            first: None,
            more: Vec::new(),
            pins: Vec::new(),
            offset,
            length,
        };
        let state = self.state.read();
        let scan = state
            .allocated
            .range(..=first)
            .next_back()
            .map_or(first, |(&base, _)| base);
        let mut cursor = first;
        for (&base, allocation) in state.allocated.range(scan..last) {
            if allocation.end <= first {
                continue;
            }
            if cursor < base {
                loan.gap(cursor, base);
            }
            cursor = allocation.end.min(last);
            if access != SharedFileAccess::Allocate {
                allocation.pin(first.max(base), cursor, &mut loan.pins);
            }
        }
        if cursor < last {
            loan.gap(cursor, last);
        }
        drop(state);
        // Neither the reservation nor its cache ownership is visible until
        // the provider succeeds. Dropping this loan rolls back all gaps.
        for (base, allocation) in loan.first.iter_mut().chain(&mut loan.more) {
            allocation.resource = CgroupReservation::for_extent(
                (allocation.end - *base) as usize,
                CgroupMemoryKind::Shmem,
            )
            .map_err(|error| match error {
                trames_memory::MemoryError::Pending(fault) => {
                    trames_shared::ResourcePending::io_error(fault.wait)
                }
                trames_memory::MemoryError::BackingIo(code) => {
                    io::Error::from_raw_os_error(code as i32)
                }
                _ => io::Error::from(io::ErrorKind::OutOfMemory),
            })?
            .map(Arc::new);
            if access != SharedFileAccess::Allocate {
                allocation.pin(*base, allocation.end, &mut loan.pins);
            }
        }
        Ok(loan)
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
        let state = self.state.read();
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
    fn admit(
        &self,
        offset: usize,
        length: usize,
        access: SharedFileAccess,
    ) -> io::Result<FileCharge<'_>> {
        let loan = self.prepare(offset, length, access)?;
        if loan.pins.is_empty() && loan.more.is_empty() {
            match &loan.first {
                None => return Ok(FileCharge::Existing),
                Some((base, gap))
                    if gap.resource.is_none()
                        && *base == offset as u64 / PAGE_SIZE
                        && gap.end == ((offset + length) as u64).div_ceil(PAGE_SIZE) =>
                {
                    return Ok(FileCharge::Uncharged(self))
                }
                _ => {}
            }
        }
        Ok(FileCharge::Reserved(Box::new(loan)))
    }
    fn truncate(&self, length: usize) {
        self.discard((length as u64).div_ceil(PAGE_SIZE), u64::MAX, true);
    }
    fn punch(&self, start: usize, end: usize) {
        let (start, end) = (start as u64, end as u64);
        self.discard(start.div_ceil(PAGE_SIZE), end / PAGE_SIZE, false);
        self.modified(start, end);
    }
}
impl Account {
    fn discard(&self, first: u64, last: u64, truncate: bool) {
        if first >= last {
            return;
        }
        let mut changed = trames_shared::intervals::Ranges::default();
        // The file admission excludes structural changes and new cells.
        // Inspect pins on the original root. Cloning a sparse root may
        // take additional references to inline directory entries.
        let remove: Vec<_> = {
            let state = self.state.read();
            state.windows(first..last, |base, hot, bits| {
                hot.invalidate(bits);
                changed.insert(
                    base.max(first) * PAGE_SIZE,
                    (base + WIDTH).min(last) * PAGE_SIZE,
                );
            });
            for (_, cell) in state.cells(first..last) {
                cell.owners.invalidate_cache();
                cell.generation.fetch_add(1, Relaxed);
                if truncate {
                    cell.truncation.fetch_add(1, Relaxed);
                }
                if let Some(offset) = cell.publication.upgrade() {
                    offset.retire_shared();
                }
            }
            // Keep the identity of pinned and boundary segments for regrowth.
            let lower = first.div_ceil(WIDTH);
            let upper = (last / WIDTH).max(lower);
            state
                .pages
                .range(lower..upper)
                .filter_map(|(&key, segment)| segment.try_retire().then_some(key))
                .collect()
        };
        self.state.edit(|state| {
            for key in remove {
                state.pages.remove(&key);
            }
            Allocation::discard(&mut state.allocated, first, last);
        });
        if !changed.is_empty() {
            trames_memory::backing_invalidated();
            self.observers.with_snapshot(|watchers| {
                for state in watchers.iter().filter_map(alloc::sync::Weak::upgrade) {
                    for (&lo, &hi) in changed.spans() {
                        state.replaced(lo..hi);
                    }
                }
            });
        }
    }
}
impl RangeCommit for Account {
    fn publish(&self, offset: usize, used: usize) {
        let first = offset as u64 / PAGE_SIZE;
        let end = ((offset + used) as u64).div_ceil(PAGE_SIZE);
        let allocation = Allocation {
            origin: first,
            end,
            resource: None,
        };
        {
            let state = self.state.read();
            for (_, cell) in state.cells(first..end) {
                cell.owners.adopt_cache(&CgroupPageCharge::root_owned());
            }
        }
        publish_one(&self.state, first, &allocation);
    }
}
fn publish_one(state: &SingleWriter<State>, base: u64, allocation: &Allocation) {
    #[cfg(target_os = "none")]
    if state
        .try_edit_unique(|state| state.append(base, allocation))
        .is_some()
    {
        return;
    }
    state.edit(|state| state.insert(base, allocation.clone()));
}
impl Loan {
    fn gap(&mut self, base: u64, end: u64) {
        let gap = (
            base,
            Allocation {
                origin: base,
                end,
                resource: None,
            },
        );
        if self.first.is_none() {
            self.first = Some(gap);
        } else {
            self.more.push(gap);
        }
    }

    fn publish(&mut self, last: u64) {
        // An operation on existing allocations may have released structural
        // admission before IO. It must not touch a later generation.
        let Some((base, _)) = &self.first else { return };
        if *base >= last {
            return;
        }
        let state = self.state.read();
        for (base, allocation) in self.first.iter_mut().chain(&mut self.more) {
            if *base >= last {
                break;
            }
            if allocation.end > last {
                allocation.end = last;
                if let Some(resource) = &allocation.resource {
                    resource.truncate((last - *base) as usize);
                }
            }
            for (index, cell) in state.cells(*base..allocation.end) {
                cell.owners.adopt_cache(&allocation.slice(index));
            }
        }
        drop(state);
        if self.more.is_empty() {
            let (base, allocation) = self.first.as_ref().unwrap();
            publish_one(&self.state, *base, allocation);
            return;
        }
        self.state.edit(|state| {
            for (base, allocation) in self.first.iter().chain(&self.more) {
                if *base >= last {
                    break;
                }
                state.insert(*base, allocation.clone());
            }
        });
    }
}
impl SharedFileCharge for Loan {
    fn changed(&self) -> bool {
        self.first.is_some()
    }

    #[cfg(target_os = "none")]
    fn pin_frames(&mut self, first: u64, frames: &[trames_shared::ResidentFrame]) {
        for (index, pin) in self.pins.drain(..) {
            frames[(index - first) as usize].retain(Arc::new(pin));
        }
    }

    fn commit(mut self: Box<Self>, used: usize) -> trames_shared::allocation::ChargePin {
        debug_assert!(used <= self.length);
        if used == 0 {
            return None;
        }
        let last = ((self.offset + used) as u64).div_ceil(PAGE_SIZE);
        if used < self.length {
            self.pins.retain(|(index, _)| *index < last);
        }
        self.publish(last);
        if self.pins.is_empty() {
            return None;
        }
        Some(Arc::new(self.pins))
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
pub(super) fn window(file: &SharedFile, offset: u64) -> Result<WindowPin> {
    let key = offset / PAGE_SIZE / WIDTH;
    if let Some(owner) = file.accounting::<Account>() {
        if let Some(pin) = owner
            .state
            .read()
            .pages
            .get(&key)
            .and_then(|w| w.hot().try_pin())
        {
            return Ok(pin);
        }
    }
    // A retired entry can still appear in a snapshot. Observe the new
    // directory under the same file admission that completed its removal.
    file.with_accounting::<Account, _>(|account| {
        account
            .window(key, false)
            .hot()
            .try_pin()
            .expect("attached file window")
    })
    .map_err(crate::resource_io::host_errno)?
    .ok_or(crate::Errno(5))
}
pub(super) fn cell(file: &SharedFile, offset: u64) -> Result<Cell> {
    file.with_accounting::<Account, _>(|account| account.cell(offset))
        .map_err(crate::resource_io::host_errno)?
        .ok_or(crate::Errno(5))
}
/// Truncate and first-touch use the same allocation owner. Only precharged
/// whole pages are eligible. A sparse memfd hole must stay a hole.
pub(super) fn prepaid(file: &SharedFile, offset: u64) -> bool {
    let index = offset / PAGE_SIZE;
    file.accounting::<Account>().is_some_and(|owner| {
        owner
            .state
            .read()
            .allocated
            .range(..=index)
            .next_back()
            .is_some_and(|(_, range)| index < range.end)
    })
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
    fn a_hardware_window_only_builds_a_directory_for_a_cold_owner() {
        let account = Account::default();
        let first = account.window(0, false);
        assert!(first.directory().is_none());
        first.hot().changed(1 << 6);
        let pin = account.cell(6 * PAGE_SIZE);
        assert_eq!(pin.version(), 1);
        assert!(pin.dirty());
        let promoted = account.window(0, false);
        assert!(Arc::ptr_eq(first.hot(), promoted.hot()));
        assert_eq!(
            promoted
                .directory()
                .unwrap()
                .cold
                .iter()
                .filter(|slot| slot.get().is_some())
                .count(),
            1
        );
        drop(promoted);
        account.truncate(0);
        assert!(account.state.read().pages.get(&0).is_some());
        assert!(!pin.dirty());
        drop(pin);
        account.truncate(0);
        assert!(account.state.read().pages.is_empty());
        assert!(first.hot().try_pin().is_none());
        assert!(account.window(0, false).hot().try_pin().is_some());
    }

    #[test]
    fn sparse_directories_do_not_request_page_runs() {
        // Include the Arc header. Neither part should need a large object
        // allocation merely to register one sparse offset.
        let bytes = core::mem::size_of::<[usize; 2]>();
        assert!(core::mem::size_of::<Directory>() + bytes <= 2048);
        assert!(core::mem::size_of::<ShmemSet>() + bytes <= 1024);
    }

    #[test]
    fn inline_admission_preserves_partial_writes_and_bound_groups() {
        let file =
            SharedFile::anonymous_in(trames_shared::SharedBudget::new(4 * PAGE_SIZE as usize))
                .unwrap();
        install(&file, false).unwrap();
        let owner = file.accounting::<Account>().unwrap();
        let size = PAGE_SIZE as usize;
        let admit = || owner.admit(0, 2 * size, SharedFileAccess::Write).unwrap();
        assert!(matches!(admit(), FileCharge::Uncharged(_)));
        assert!(!prepaid(&file, 0));
        file.reserve_range(0, size).unwrap();
        assert!(prepaid(&file, 0));
        assert!(!prepaid(&file, PAGE_SIZE));
        assert!(matches!(
            owner.admit(0, size, SharedFileAccess::Map).unwrap(),
            FileCharge::Existing
        ));
        let target = Arc::new(CgroupMemoryTarget::default());
        let group = MemoryCgroup::new(None);
        target.set(Some(group.clone()));
        let _scope = target.scope();
        let loan = admit();
        assert!(matches!(loan, FileCharge::Reserved(_)));
        assert_eq!(group.current(), size);
        drop(loan);
        assert_eq!(group.current(), 0);
    }

    #[test]
    fn root_ranges_merge_across_holes_but_never_absorb_a_charged_page() {
        let size = PAGE_SIZE as usize;
        let account = Account::default();
        let reserve = |i| {
            account
                .reserve(i * size, size, SharedFileAccess::Map)
                .unwrap()
                .commit(size)
        };
        for i in (0..128).step_by(2).chain((1..128).step_by(2).rev()) {
            assert!(reserve(i).is_none());
        }
        assert_eq!(account.state.read().allocated.len(), 1);
        assert_eq!(account.state.read().allocated.get(&0).unwrap().end, 128);
        let owner = MemoryCgroup::new(None);
        let target = Arc::new(CgroupMemoryTarget::default());
        target.set(Some(owner.clone()));
        let _scope = target.scope();
        assert!(reserve(35).is_none());
        let old = account.cell(35 * PAGE_SIZE);
        old.owners.reserve_cache().unwrap();
        assert!(old.owners.physical_owner().is_none());
        let pin = reserve(129).unwrap();
        assert_eq!(owner.current(), size);
        target.set(None);
        assert!(reserve(128).is_none());
        assert!(reserve(130).is_none());
        {
            let state = account.state.read();
            assert_eq!(state.allocated.len(), 3);
            assert_eq!(state.allocated.get(&0).unwrap().end, 129);
            assert!(state.allocated.get(&129).unwrap().resource.is_some());
            assert!(state.allocated.get(&130).unwrap().resource.is_none());
        }
        account.truncate(0);
        assert_eq!(owner.current(), size);
        drop(pin);
        assert_eq!(owner.current(), 0);
    }

    #[test]
    fn failed_and_short_sparse_loans_publish_only_the_committed_prefix() {
        let size = PAGE_SIZE as usize;
        let account = Account::default();
        let cell = account.cell(3 * PAGE_SIZE);
        for offset in [size, 4 * size] {
            let reserved = account
                .reserve(offset, size, SharedFileAccess::Allocate)
                .unwrap();
            assert!(reserved.commit(size).is_none());
        }
        let owner = MemoryCgroup::new(None);
        let target = Arc::new(CgroupMemoryTarget::default());
        target.set(Some(owner.clone()));
        let _scope = target.scope();
        let start = size - 1;
        let write = || {
            account
                .reserve(start, 6 * size, SharedFileAccess::Write)
                .unwrap()
        };
        let provisional = write();
        assert_eq!(owner.current(), 5 * size);
        assert_eq!(account.state.read().allocated.len(), 2);
        assert!(cell.owners.physical_owner().is_none());
        drop(provisional);
        assert_eq!(owner.current(), 0);
        assert_eq!(cell.generation.load(Relaxed), 0);
        assert!(write().commit(0).is_none());
        assert_eq!(owner.current(), 0);
        let pin = write().commit(2 * size + 1).unwrap();
        assert_eq!(owner.current(), 2 * size);
        assert!(cell.owners.physical_owner().is_none());
        assert_eq!(account.state.read().allocated.get(&2).unwrap().end, 3);
        assert!(!account.has_allocated_after(5 * PAGE_SIZE));
        account.truncate(0);
        assert_eq!(owner.current(), 2 * size);
        drop(pin);
        assert_eq!(owner.current(), 0);
    }

    #[test]
    fn short_write_to_an_existing_extent_cannot_change_a_later_reservation() {
        let target = Arc::new(CgroupMemoryTarget::default());
        target.set(Some(MemoryCgroup::new(None)));
        let _scope = target.scope();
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
            .state
            .read()
            .allocated
            .get(&0)
            .unwrap()
            .resource
            .clone()
            .unwrap();
        drop(loan.commit(1));
        let state = account.state.read();
        let after = state.allocated.get(&0).unwrap();
        assert!(Arc::ptr_eq(after.resource.as_ref().unwrap(), &before));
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
    fn sparse_segments_keep_only_touched_cells_and_reuse_pinned_offsets() {
        let file = SharedFile::anonymous().unwrap();
        install(&file, false).unwrap();
        let account = file.accounting::<Account>().unwrap();
        let a = cell(&file, 0).unwrap();
        let b = cell(&file, 63 * PAGE_SIZE).unwrap();
        let c = cell(&file, 64 * PAGE_SIZE).unwrap();
        assert!(Arc::ptr_eq(&a.segment, &b.segment));
        assert!(!Arc::ptr_eq(&b.segment, &c.segment));
        assert_eq!(
            account
                .state
                .read()
                .cells(0..u64::MAX)
                .map(|(i, _)| i)
                .collect::<Vec<_>>(),
            [0, 63, 64]
        );
        assert!(!prepaid(&file, 0));
        drop(c);
        account.truncate(PAGE_SIZE as usize);
        assert_eq!(account.state.read().pages.len(), 1);
        assert!(core::ptr::eq(&*cell(&file, 63 * PAGE_SIZE).unwrap(), &*b));
        assert_eq!(
            (a.generation.load(Relaxed), b.generation.load(Relaxed)),
            (0, 1)
        );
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
                        assert!(core::ptr::eq(&*cell(&file, 0).unwrap(), &*first));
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
