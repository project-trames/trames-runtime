// SPDX-License-Identifier: GPL-3.0-or-later
//! Persistent View aliases retain canonical HardwareStorage and use its host
//! borrow gate. Other CpuMemory providers retain their original entry loans.
//! Ordinary generated loads/stores perform no lock, copy or metadata update.
use std::{
    collections::{BTreeMap, HashMap},
    ops::Range,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex,
    },
};
use trames_execution::memory::changes::MappingChanges;
use trames_memory::{
    parallel::View, Access, CpuMemory, FastmemAllocator, FastmemMapping, FastmemReservation,
    FastmemStorage, HardwarePageInfo, HardwareStorage, HardwareWriteFrame, HardwareWrites,
    PageWriter, PAGE_SIZE,
};
#[path = "fastmem_scan.rs"]
mod scan;

struct Resident {
    mapping: Arc<FastmemMapping>,
    info: Vec<HardwarePageInfo>,
    write: bool,
}

pub const ARENA_BITS: u32 = 34;
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Version {
    mm: u64,
    generation: u64,
    writes: u64,
    publication: (u64, u64),
}
const REGION_BITS: u32 = 21;
const SHARDS: usize = u64::BITS as usize;
fn index(address: u64) -> usize {
    (address >> REGION_BITS) as usize & (SHARDS - 1)
}
fn affected(ranges: &[Range<u64>]) -> u64 {
    let mut mask = 0;
    for range in ranges {
        // Already aligned, merged, nonempty and clipped to the reservation.
        let count = ((range.end - 1) >> REGION_BITS) - (range.start >> REGION_BITS) + 1;
        if count >= SHARDS as u64 {
            return u64::MAX;
        }
        mask |= ((1u64 << count) - 1).rotate_left(index(range.start) as u32);
    }
    mask
}

impl Version {
    fn read(view: &View) -> Self {
        Self {
            mm: view.instruction_identity().0,
            generation: view.mm().hardware_generation(),
            writes: view.fastmem_write_round(),
            publication: view.mm().hardware_publication().identity(),
        }
    }
}

// A sync publishes all edits before any worker enters this version. Ordinary
// faults never take the editor lock. Unchanged versions do not lock at all.
#[derive(Default)]
struct Stamp {
    mm: AtomicU64,
    generation: AtomicU64,
    writes: AtomicU64,
    publication: [AtomicU64; 2],
}
impl Stamp {
    fn matches(&self, v: Version) -> bool {
        v.generation != 0
            && self.generation.load(Ordering::Acquire) == v.generation
            && self.mm.load(Ordering::Relaxed) == v.mm
            && self.writes.load(Ordering::Acquire) == v.writes
            && self.publication[0].load(Ordering::Acquire) == v.publication.0
            && self.publication[1].load(Ordering::Acquire) == v.publication.1
            && self.generation.load(Ordering::Acquire) == v.generation
    }
    fn publish(&self, v: Version) {
        self.mm.store(v.mm, Ordering::Relaxed);
        self.writes.store(v.writes, Ordering::Release);
        self.publication[0].store(v.publication.0, Ordering::Release);
        self.publication[1].store(v.publication.1, Ordering::Release);
        self.generation.store(v.generation, Ordering::Release);
    }
}

pub struct Arena {
    pub membase: Arc<AtomicUsize>,
    stamp: Stamp,
    pub(super) editor: Mutex<Option<Version>>,
    shards: Box<[Mutex<Shard>; SHARDS]>,
    // One bit per shard. Update only on transitions between empty/nonempty.
    writable: AtomicU64,
    publishing: AtomicU64,
    // This owns the reservation until *after* all resident aliases retire.
    // Only custom, entry-scoped CpuMemory loans mutate it.
    loans: Mutex<Loans>,
    #[cfg(test)]
    pub(super) sync_calls: AtomicUsize,
    #[cfg(test)]
    checked_pages: AtomicUsize,
    #[cfg(test)]
    retire_ranges: AtomicUsize,
}

struct Loans {
    membase: Arc<AtomicUsize>,
    reservation: Option<FastmemReservation>,
    projected: HashMap<u64, bool>,
    writers: Vec<PageWriter>,
}

#[derive(Default)]
struct Shard {
    resident: BTreeMap<u64, Resident>,
    blocks: BTreeMap<u64, trames_memory::FastmemBlock>,
    scan: Option<scan::Sequence>,
    writable_granules: usize,
    publications: HardwareWrites,
    allocator: FastmemAllocator,
}

impl Arena {
    pub fn new() -> std::io::Result<Self> {
        if !FastmemStorage::available() {
            return Err(std::io::Error::other("fastmem alias/revoke unavailable"));
        }
        let reservation = FastmemReservation::new(ARENA_BITS as u8)?;
        let membase = Arc::new(AtomicUsize::new(reservation.base()));
        Ok(Self {
            membase: membase.clone(),
            stamp: Stamp::default(),
            editor: Mutex::default(),
            shards: Box::new(std::array::from_fn(|_| Mutex::default())),
            writable: AtomicU64::new(0),
            publishing: AtomicU64::new(0),
            loans: Mutex::new(Loans {
                membase,
                reservation: Some(reservation),
                projected: HashMap::new(),
                writers: Vec::new(),
            }),
            #[cfg(test)]
            sync_calls: AtomicUsize::new(0),
            #[cfg(test)]
            checked_pages: AtomicUsize::new(0),
            #[cfg(test)]
            retire_ranges: AtomicUsize::new(0),
        })
    }
    pub(super) fn base(&self) -> Option<usize> {
        let base = self.membase.load(Ordering::Relaxed);
        (base != 0).then_some(base)
    }
    // Move only the per-region weak slot hints across an idle eviction.
    // Recreating them on every switch strands an entire sparse slab for
    // each new granule. Exclusive ownership excludes concurrent installers.
    pub(super) fn swap_allocators(&mut self, saved: &mut Vec<FastmemAllocator>) {
        saved.resize_with(SHARDS, FastmemAllocator::default);
        for (shard, saved) in self.shards.iter_mut().zip(saved) {
            std::mem::swap(&mut shard.get_mut().unwrap().allocator, saved);
        }
    }
    pub fn project(&self, memory: &mut impl CpuMemory, address: u64, write: bool) -> bool {
        let Some(view) = memory.fastmem_view() else {
            return self.loans.lock().unwrap().project(memory, address, write);
        };
        let Some(base) = self.base() else {
            return false;
        };
        view.with_mapping_read(|v| {
            let i = index(address);
            let previous = if write {
                self.scan_frontier(address)
            } else {
                None
            };
            let mut shard = self.shards[i].lock().unwrap();
            let before = shard.membership();
            let result = shard.project_fault(v, base, address, write, previous);
            self.update(i, before, &shard);
            result
        })
    }
    fn update(&self, i: usize, before: (bool, bool), shard: &Shard) {
        let after = shard.membership();
        for (mask, old, new) in [
            (&self.writable, before.0, after.0),
            (&self.publishing, before.1, after.1),
        ] {
            if new != old {
                if new {
                    mask.fetch_or(1 << i, Ordering::Release);
                } else {
                    mask.fetch_and(!(1 << i), Ordering::Release);
                }
            }
        }
    }
    /// Cold path only. Ordinary generated stores continue to take no locks.
    pub(super) fn write_split(&self, view: &mut View, address: u64, bytes: &[u8]) -> bool {
        if bytes.is_empty() || bytes.len() > 64 || address >= 1 << ARENA_BITS {
            return false;
        }
        let end = address + bytes.len() as u64 - 1;
        if end >= 1 << ARENA_BITS || address / PAGE_SIZE == end / PAGE_SIZE {
            return false;
        }
        let mask = trames_memory::host_mapping_granule() as u64 - 1;
        view.with_mapping_read(|view| {
            let (i, j) = (index(address), index(end));
            let previous = if i != j {
                self.scan_frontier(end)
            } else {
                None
            };
            let Ok(mut shard) = self.shards[i].try_lock() else {
                return false;
            };
            let mut other = if i != j {
                // At a region boundary take neither lock on contention.
                let Ok(next) = self.shards[j].try_lock() else {
                    return false;
                };
                Some(next)
            } else {
                None
            };
            if !self.stamp.matches(Version::read(view)) {
                return false;
            }
            let store = |first: &Shard, last: &Shard| {
                let (offset, left) = first.write_grant(address, mask)?;
                let (_, right) = last.write_grant(end, mask)?;
                // SAFETY: both shards pin their part of the same current
                // mapping and write round. A lost gate fails the entire store.
                Some(unsafe { left.try_write_split(right, offset, bytes) })
            };
            let last = other.as_deref().unwrap_or(&shard);
            if let Some(done) = store(&shard, last) {
                return done;
            }
            let Some(base) = self.base() else {
                return false;
            };
            if mask + 1 != PAGE_SIZE {
                return false;
            }
            let need_left = shard.write_grant(address, mask).is_none();
            let need_right = last.write_grant(end, mask).is_none();
            // With no grants, check the complete operand before exposing
            // either side. Otherwise only the uncovered side needs admission.
            // Asking the mm for an already granted page would needlessly
            // split the entire run and copy its bytes out of the window.
            if need_left && need_right && view.check(address, bytes.len(), Access::Write).is_err() {
                return false;
            }
            let project = |part: &mut Shard, at, hint| {
                let before = part.membership();
                let ok = part.project_fault(view, base, at, true, hint);
                self.update(index(at), before, part);
                ok
            };
            if need_left && !project(&mut shard, address, None) {
                return false;
            }
            if need_right && !project(other.as_deref_mut().unwrap_or(&mut shard), end, previous) {
                return false;
            }
            store(&shard, other.as_deref().unwrap_or(&shard)).unwrap_or(false)
        })
    }
    pub fn wait_for_access(
        &self,
        memory: &mut impl CpuMemory,
        address: u64,
    ) -> Option<Arc<trames_memory::HardwareWait>> {
        let granule = trames_memory::host_mapping_granule() as u64;
        let shard = self.shards[index(address)].lock().unwrap();
        if let Some(binding) = shard.resident.get(&(address & !(granule - 1))) {
            return binding.mapping.wait_for_access();
        }
        drop(shard);
        let (storage, _) = memory
            .fastmem_view()?
            .retained_hardware_page(address & !(PAGE_SIZE - 1))?;
        storage.fastmem_storage()?.wait_for_access()
    }
    pub fn clear(&self) {
        self.loans.lock().unwrap().clear();
    }
    pub fn sync(&self, view: &mut View) {
        if self.stamp.matches(Version::read(view)) {
            return;
        }
        // Same order as installation: mm read scope, increasing shard index,
        // then the canonical gate order in FastmemMapping::retire_batch.
        view.with_mapping_read(|view| {
            let mut previous = self.editor.lock().unwrap();
            let now = Version::read(view);
            if *previous == Some(now) {
                return;
            }
            self.stamp.generation.store(0, Ordering::Release);
            #[cfg(test)]
            self.sync_calls.fetch_add(1, Ordering::Relaxed);
            #[cfg(test)]
            self.checked_pages.store(0, Ordering::Relaxed);
            let reset = previous.is_some_and(|old| old.mm != now.mm);
            let ranges = match *previous {
                _ if reset => None,
                Some(old)
                    if old.generation != now.generation || old.publication != now.publication =>
                {
                    view.mm()
                        .hardware_sync_ranges(old.generation, old.publication.0)
                        .map(|ranges| {
                            MappingChanges::aligned(
                                ranges.into_iter(),
                                trames_memory::host_mapping_granule() as u64,
                                1 << ARENA_BITS,
                            )
                        })
                }
                _ => Some(Vec::new()),
            };
            let changed = ranges.as_deref().map_or(u64::MAX, affected);
            // Private pages need only the original mm's one-bit publication.
            // Shared providers are renewed even on a dirty-only join.
            let mut mask = changed | self.publishing.load(Ordering::Acquire);
            let mut retired = Vec::new();
            let mut locked = Vec::new();
            while mask != 0 {
                let i = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                let mut shard = self.shards[i].lock().unwrap();
                let before = shard.membership();
                let start = retired.len();
                if reset {
                    shard.drain(&mut retired);
                    shard.allocator.clear();
                } else if changed & (1 << i) != 0 {
                    let _checked = shard.reconcile(view, ranges.as_deref(), &mut retired);
                    #[cfg(test)]
                    self.checked_pages.fetch_add(_checked, Ordering::Relaxed);
                }
                if !shard.publications.is_empty() && shard.publications.publish(view.mm()).is_err()
                {
                    // A stale grant must fault through admission again.
                    shard.drain(&mut retired);
                }
                self.update(i, before, &shard);
                if retired.len() != start {
                    // Keep each removed target reserved against reinstallation
                    // through physical retirement, including across shards.
                    locked.push(shard);
                }
            }
            self.retire(&retired);
            drop(locked);
            FastmemMapping::release_batch(retired);
            if self.writable.load(Ordering::Acquire) != 0 {
                view.mm().mark_private_writes();
            }
            *previous = Some(now);
            self.stamp.publish(now);
        });
    }
    fn retire(&self, mappings: &[Arc<FastmemMapping>]) {
        if !mappings.is_empty() {
            let _ranges = FastmemMapping::retire_batch(mappings);
            #[cfg(test)]
            self.retire_ranges.store(_ranges, Ordering::Relaxed);
        }
    }
    fn clear_resident(&mut self) {
        let mut retired = Vec::new();
        for shard in &mut *self.shards {
            shard
                .get_mut()
                .unwrap_or_else(|e| e.into_inner())
                .drain(&mut retired);
        }
        if !retired.is_empty() {
            let loans = self.loans.get_mut().unwrap_or_else(|e| e.into_inner());
            // Persistent and entry-scoped arenas are disjoint. A unique
            // Arena owns all the mappings drained above, including aliases
            // whose handles may still be held by a retiring host borrower.
            assert!(loans.projected.is_empty() && loans.writers.is_empty());
            let reservation = loans.reservation.as_mut().expect("resident reservation");
            // SAFETY: exclusive arena ownership excludes execution or new
            // projections. No other loan can cover a hole in this window.
            unsafe { FastmemMapping::retire_window(reservation, &retired) };
            #[cfg(test)]
            self.retire_ranges.store(1, Ordering::Relaxed);
        }
        FastmemMapping::release_batch(retired);
        *self.writable.get_mut() = 0;
        *self.publishing.get_mut() = 0;
    }
    pub(super) fn recycle(&mut self) {
        self.clear_resident();
        self.stamp = Stamp::default();
        *self.editor.get_mut().unwrap() = None;
    }
}
impl Drop for Arena {
    fn drop(&mut self) {
        self.clear_resident();
        self.loans
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

impl Loans {
    fn project(&mut self, memory: &mut impl CpuMemory, address: u64, write: bool) -> bool {
        let Some(reservation) = &self.reservation else {
            return false;
        };
        let granule = trames_memory::host_mapping_granule();
        let guest = address & !(granule as u64 - 1);
        if self
            .projected
            .get(&guest)
            .is_some_and(|&writable| writable || !write)
        {
            return false; // A repeat fault is not repaired by the same alias.
        }
        if guest >= reservation.size() as u64 || !memory.cpu_native_available() {
            return false;
        }
        let checkpoint = self.writers.len();
        let mut source = 0;
        for offset in (0..granule).step_by(PAGE_SIZE as usize) {
            // SAFETY: private protected export; no CpuMemory access follows
            // except another metadata-only export. No exclusive instruction or
            // native callback runs while these page loans are alive.
            let Some(page) = (unsafe { memory.cpu_native_page(guest + offset as u64, write) })
            else {
                self.rollback(checkpoint);
                return false;
            };
            // Linux cannot represent write-only pages, and a 16KiB granule must
            // comprise contiguous 4KiB exports of the same access class.
            if page.read == 0 || write && page.write != page.read {
                self.rollback(checkpoint);
                return false;
            }
            if offset == 0 {
                source = page.read;
            }
            if page.read != source + offset {
                self.rollback(checkpoint);
                return false;
            }
            unsafe {
                page.writer.begin();
            }
            self.writers.push(page.writer);
        }
        self.projected.insert(guest, write);
        let ok = unsafe {
            self.reservation
                .as_mut()
                .unwrap()
                .project(guest, source, write)
        };
        if !ok {
            if !self.reservation.as_mut().unwrap().revoke(guest) {
                self.clear(); // Kernel could not revoke this alias: retire reservation.
                self.membase.store(0, Ordering::Relaxed);
                self.reservation = None;
            } else {
                self.projected.remove(&guest);
                self.rollback(checkpoint);
            }
        }
        ok
    }
    fn rollback(&mut self, checkpoint: usize) {
        for writer in self.writers.drain(checkpoint..) {
            unsafe {
                writer.end();
            }
        }
    }
    fn clear(&mut self) {
        let mut pages: Vec<_> = self.projected.keys().copied().collect();
        self.projected.clear();
        pages.sort_unstable();
        for guest in pages {
            if self.reservation.as_mut().is_some_and(|r| !r.revoke(guest)) {
                // A failed reset cannot leave physical aliases beyond the
                // original loan. Unmap the complete arena before releasing it.
                self.membase.store(0, Ordering::Relaxed);
                self.reservation = None;
            }
        }
        for writer in self.writers.drain(..) {
            unsafe {
                writer.end();
            }
        }
    }
}

impl Shard {
    fn membership(&self) -> (bool, bool) {
        (
            self.writable_granules != 0 || !self.blocks.is_empty(),
            !self.publications.is_empty(),
        )
    }
    fn drain(&mut self, retired: &mut Vec<Arc<FastmemMapping>>) {
        self.scan = None;
        self.blocks.clear();
        retired.extend(
            std::mem::take(&mut self.resident)
                .into_values()
                .map(|binding| binding.mapping),
        );
        self.writable_granules = 0;
        self.publications = HardwareWrites::default();
    }
    fn reconcile(
        &mut self,
        view: &View,
        ranges: Option<&[Range<u64>]>,
        retired: &mut Vec<Arc<FastmemMapping>>,
    ) -> usize {
        self.reconcile_blocks(view, ranges);
        let mut revoked = Vec::new();
        let mut retained_writers = Vec::new();
        let mut checked = 0;
        let mut check = |(&page, binding): (&u64, &Resident)| {
            checked += 1;
            let same = binding.info.iter().enumerate().all(|(i, expected)| {
                view.hardware_page_info(page + i as u64 * PAGE_SIZE)
                    .is_ok_and(|info| info == *expected)
            });
            if !same {
                revoked.push(page);
            } else if binding.write {
                retained_writers.push(page);
            }
        };
        if let Some(ranges) = ranges {
            for range in ranges {
                self.resident.range(range.clone()).for_each(&mut check);
            }
        } else {
            self.resident.iter().for_each(&mut check);
        }
        for page in revoked {
            retired.extend(self.take_resident(page));
        }
        for page in retained_writers {
            self.refresh_publication(view, page);
        }
        checked
    }
    fn project_resident(&mut self, view: &View, base: usize, address: u64, write: bool) -> bool {
        let granule = trames_memory::host_mapping_granule();
        let guest = address & !(granule as u64 - 1);
        // A 16KiB mixed/noncontiguous group remains on the original checked path.
        if guest >= 1 << ARENA_BITS {
            return false;
        }
        if let Some(binding) = self.resident.get(&guest) {
            if !write || binding.write {
                if binding.mapping.activate() {
                    return true;
                }
                if !binding.mapping.needs_reservation_handoff() {
                    return false;
                }
            }
        }
        let access = if write { Access::Write } else { Access::Read };
        let allocation = std::cell::OnceCell::new();
        let mut first: Option<Arc<dyn HardwareStorage>> = None;
        let mut infos = Vec::with_capacity(granule / PAGE_SIZE as usize);
        let mut publications = Vec::new();
        let mut private_write = true;
        for offset in (0..granule).step_by(PAGE_SIZE as usize) {
            let page = guest + offset as u64;
            let fault = if address & !(PAGE_SIZE - 1) == page {
                address
            } else {
                page
            };
            // SAFETY: sole installer for this region under the mapping read scope.
            // Every subpage must be admitted before binding the host alias.
            let Ok(Some(admission)) = (unsafe {
                view.admit_fastmem_data(
                    fault,
                    access,
                    |bytes| match allocation.get_or_init(|| self.allocator.allocate(guest)) {
                        Ok(allocation) => Ok(allocation.page(offset, bytes)),
                        Err(error) => Err(error.clone()),
                    },
                    FastmemStorage::import,
                )
            }) else {
                return false;
            };
            let info = admission.info;
            let storage = admission.owner;
            if info.exclusive
                || !info.permissions.read
                || write && (!info.writable || info.permissions.execute)
            {
                return false;
            }
            let Some(native) = storage.fastmem_storage() else {
                return false;
            };
            if info.permissions.execute && !native.has_read_only_source() {
                return false;
            }
            if let Some(first) = &first {
                if storage.pointer() as usize != first.pointer() as usize + offset
                    || !native.same_allocation(first.fastmem_storage().unwrap())
                {
                    return false;
                }
            } else {
                first = Some(storage);
            }
            // The original mm can grant an already write-ready private
            // page on read. Consume that exact grant only if every subpage
            // agrees. Never request write access to upgrade a read fault.
            private_write &= info.writable
                && !info.permissions.execute
                && admission
                    .write
                    .as_ref()
                    .is_some_and(|w| !w.needs_publication());
            if write {
                let Some(token) = admission.write else {
                    return false;
                };
                if token.needs_publication() {
                    publications.push((page, token));
                }
            }
            infos.push(info);
        }
        let write = write || private_write;
        let storage = &first.unwrap();
        let native = storage.fastmem_storage().unwrap();
        if write {
            if let Some(binding) = self.resident.get_mut(&guest) {
                if binding.mapping.same_owner(storage) && unsafe { binding.mapping.upgrade_write() }
                {
                    if binding.write {
                        self.writable_granules -= 1;
                        for i in 0..binding.info.len() {
                            self.publications
                                .replace(guest + i as u64 * PAGE_SIZE, None);
                        }
                    }
                    binding.write = true;
                    binding.info = infos;
                    self.install_publications(publications);
                    return true;
                }
            }
        }
        self.remove_resident(guest); // Only replace this granule's old read grant.
        if publications.is_empty()
            && !infos[0].permissions.execute
            && !self.resident.contains_key(&(guest + granule as u64))
            && native.has_next_granule()
            && self.project_batch(view, base, guest, storage, &infos, write)
        {
            return true;
        }
        let Some(mapping) = (unsafe { native.bind(storage.clone(), base + guest as usize, write) })
        else {
            return false;
        };
        self.resident.insert(
            guest,
            Resident {
                mapping,
                info: infos,
                write,
            },
        );
        if write {
            self.install_publications(publications);
        }
        true
    }
    #[cold]
    fn project_batch(
        &mut self,
        view: &View,
        base: usize,
        guest: u64,
        first: &Arc<dyn HardwareStorage>,
        infos: &[HardwarePageInfo],
        write: bool,
    ) -> bool {
        const NEIGHBORS: usize = 7;
        let granule = trames_memory::host_mapping_granule() as u64;
        let start = guest + granule;
        let end =
            (start + NEIGHBORS as u64 * granule).min(((guest >> REGION_BITS) + 1) << REGION_BITS);
        let end = self
            .resident
            .range(start..end)
            .next()
            .map_or(end, |(&page, _)| page);
        let count = ((end - start) / PAGE_SIZE) as usize;
        let mut pages: [_; NEIGHBORS * 4] = std::array::from_fn(|_| None);
        if count == 0 || count > pages.len() {
            return false;
        }
        let Ok(root) = view.mm().read_root() else {
            return false;
        };
        // SAFETY: the same mapping scope and shard protect the complete run.
        // Only inspect already charged and exported private storage. Read
        // admission also returns a write token for an already writable private
        // page. Never request a speculative COW, shared grant or UFFD fault.
        let n = unsafe { root.resolve_resident_prefix(start, Access::Read, &mut pages[..count]) };
        if n < infos.len() {
            return false;
        }
        let mut owners = vec![first.clone()];
        let mut metadata = vec![infos.to_vec()];
        'run: for group in pages[..n].chunks_exact(infos.len()) {
            let at = guest + owners.len() as u64 * granule;
            let owner = &group[0].as_ref().unwrap().1.owner;
            let Some(native) = owner.fastmem_storage() else {
                break;
            };
            for (i, item) in group.iter().enumerate() {
                let (address, admission) = item.as_ref().unwrap();
                let info = admission.info;
                if *address != at + i as u64 * PAGE_SIZE
                    || info.permissions != infos[i].permissions
                    || info.exclusive
                    || info.writable != infos[i].writable
                    || write
                        && !admission
                            .write
                            .as_ref()
                            .is_some_and(|w| !w.needs_publication())
                    || admission.owner.pointer() as usize
                        != first.pointer() as usize + (*address - guest) as usize
                    || !admission
                        .owner
                        .fastmem_storage()
                        .is_some_and(|s| native.same_allocation(s))
                {
                    break 'run;
                }
            }
            owners.push(owner.clone());
            metadata.push(group.iter().map(|p| p.as_ref().unwrap().1.info).collect());
        }
        if owners.len() == 1 {
            return false;
        }
        // SAFETY: absent resident range in this shard, compatible subpages
        // checked above. bind_batch rechecks slab extent and every gate.
        let Some(mappings) =
            (unsafe { FastmemStorage::bind_batch(&owners, base + guest as usize, write) })
        else {
            return false;
        };
        if write {
            self.writable_granules += mappings.len();
        }
        for (i, (mapping, info)) in mappings.into_iter().zip(metadata).enumerate() {
            self.resident.insert(
                guest + i as u64 * granule,
                Resident {
                    mapping,
                    info,
                    write,
                },
            );
        }
        true
    }
    fn refresh_publication(&mut self, view: &trames_memory::parallel::View, guest: u64) {
        for i in 0..self.resident[&guest].info.len() {
            let page = guest + i as u64 * PAGE_SIZE;
            let Ok(token) = view.hardware_write_frame(page) else {
                self.remove_resident(guest);
                return;
            };
            self.publications.replace(page, Some(token));
        }
    }
    fn install_publications(&mut self, publications: Vec<(u64, HardwareWriteFrame)>) {
        self.writable_granules += 1;
        for (page, token) in publications {
            self.publications.replace(page, Some(token));
        }
    }
    fn remove_resident(&mut self, guest: u64) {
        drop(self.take_resident(guest));
    }
    fn take_resident(&mut self, guest: u64) -> Option<Arc<FastmemMapping>> {
        let binding = self.resident.remove(&guest)?;
        if binding.write {
            self.writable_granules -= 1;
            if !self.publications.is_empty() {
                for i in 0..binding.info.len() {
                    self.publications
                        .replace(guest + i as u64 * PAGE_SIZE, None);
                }
            }
        }
        Some(binding.mapping)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn executable_tables_are_read_only_and_writable_code_stays_checked() {
        use trames_memory::{Memory, Permissions};
        let g = trames_memory::host_mapping_granule() as u64;
        let mut memory = Memory::default();
        memory.map(g, g, Permissions::RW).unwrap();
        memory.write_array(g, [42]).unwrap();
        memory.protect(g, g, Permissions::RX).unwrap();
        let mut registry = trames_memory::parallel::Registry::default();
        registry.use_fastmem();
        let arena = Arena::new().unwrap();
        {
            let mut view = memory.parallel_view(&mut registry).unwrap();
            view.enable_fastmem();
            arena.sync(&mut view);
            for _ in 1..PAGE_SIZE {
                assert!(!arena.project(&mut view, g, false));
                assert_eq!(view.read_array::<1>(g), Ok([42]));
            }
            if g == PAGE_SIZE {
                assert!(arena.project(&mut view, g, false));
                assert!(view.instruction_sharing_identity(g).is_none());
                assert!(!arena.shards[index(g)].lock().unwrap().resident[&g].write);
                // SAFETY: a current read-only alias covers the table.
                let table = (arena.base().unwrap() + g as usize) as *const u8;
                assert_eq!(unsafe { table.read_volatile() }, 42);
            } else {
                assert!(!arena.project(&mut view, g, false));
                assert_eq!(resident_count(&arena), 0);
            }
            assert!(!arena.project(&mut view, g, true));
        }
        memory.publish_joined().unwrap();
        memory
            .protect(
                g,
                g,
                Permissions {
                    execute: true,
                    ..Permissions::RW
                },
            )
            .unwrap();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_fastmem();
        arena.sync(&mut view);
        assert_eq!(resident_count(&arena), 0);
        for _ in 0..64 {
            assert!(!arena.project(&mut view, g, false));
        }
        assert!(!arena.project(&mut view, g, true));
    }

    #[test]
    fn observed_rx_tables_withdraw_the_proof_only_for_hot_readers() {
        use trames_memory::{Memory, Permissions};
        let g = trames_memory::host_mapping_granule() as u64;
        let mut memory = Memory::default();
        memory.map(g, g, Permissions::RW).unwrap();
        memory.write_array(g, 0xb9400001u32.to_le_bytes()).unwrap();
        memory.write_array(g + 8, [42]).unwrap();
        memory.protect(g, g, Permissions::RX).unwrap();
        let mut registry = trames_memory::parallel::Registry::default();
        registry.use_fastmem();
        let arena = Arena::new().unwrap();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_fastmem();
        arena.sync(&mut view);
        // The loader sees data first. A short scan must not prevent code
        // on this page from acquiring its instruction proof later.
        for _ in 0..256 {
            assert!(!arena.project(&mut view, g + 8, false));
            assert_eq!(view.read_array::<1>(g + 8), Ok([42]));
        }
        assert_eq!(view.fetch_u32(g), Ok(0xb9400001));
        let token = view.instruction_sharing_identity(g).unwrap();
        let before = view.instruction_identity();
        for _ in 257..8 * PAGE_SIZE {
            assert!(!arena.project(&mut view, g + 8, false));
            assert_eq!(view.read_array::<1>(g + 8), Ok([42]));
        }
        assert_eq!(view.instruction_sharing_identity(g), Some(token));
        assert_eq!(view.instruction_identity(), before);
        if g != PAGE_SIZE {
            assert!(!arena.project(&mut view, g + 8, false));
            assert_eq!(view.instruction_sharing_identity(g), Some(token));
            return;
        }
        assert!(arena.project(&mut view, g + 8, false));
        assert!(!arena.shards[index(g)].lock().unwrap().resident[&g].write);
        assert_ne!(view.instruction_identity(), before);
        assert_eq!(view.instruction_sharing_identity(g), None);
        assert!(!arena.project(&mut view, g + 8, true));
        assert!(view.write_array(g + 8, [7]).is_err());
        assert!(view.instruction_words_equal(g, &[0xb9400001]).unwrap());
        assert!(!view.instruction_words_equal(g, &[0xb9400002]).unwrap());
    }

    #[test]
    fn recycled_arena_keeps_only_the_reservation_across_address_spaces() {
        use trames_memory::{Memory, Permissions};
        let mut arena = Arena::new().unwrap();
        let window = arena.base().unwrap();
        let g = trames_memory::host_mapping_granule() as u64;
        let base = 1 << REGION_BITS;
        let mut saved = Vec::new();
        let mut previous = None;
        for value in [37u8, 82] {
            let mut memory = Memory::default();
            memory.map(base, 3 * g, Permissions::RW).unwrap();
            memory.write_array(base, [value]).unwrap();
            let mut registry = trames_memory::parallel::Registry::default();
            registry.use_fastmem();
            let mut view = memory.parallel_view(&mut registry).unwrap();
            view.enable_fastmem();
            arena.sync(&mut view);
            assert!(arena.project(&mut view, base, true));
            assert!(arena.project(&mut view, base + 2 * g, true));
            drop(previous.take());
            // SAFETY: a live write grant covers this byte in the new mm.
            assert_eq!(
                unsafe { ((window + base as usize) as *const u8).read_volatile() },
                value
            );
            let pinned = arena.shards[index(base)].lock().unwrap().resident[&base]
                .mapping
                .clone();
            arena.swap_allocators(&mut saved);
            arena.recycle();
            assert_eq!(arena.base(), Some(window));
            assert_eq!(resident_count(&arena), 0);
            assert_eq!(arena.writable.load(Ordering::Relaxed), 0);
            assert_eq!(arena.publishing.load(Ordering::Relaxed), 0);
            assert!(!arena.stamp.matches(Version::read(&view)));
            assert!(arena.editor.lock().unwrap().is_none());
            assert!(!pinned.activate());
            previous = Some(pinned);
        }
    }
    #[test]
    fn idle_arena_eviction_keeps_adjacent_pages_together_without_reusing_live_slots() {
        let step = trames_memory::host_mapping_granule();
        let mut saved = Vec::new();
        let mut first = Arena::new().unwrap();
        let a = first.shards[0]
            .get_mut()
            .unwrap()
            .allocator
            .allocate(0)
            .unwrap();
        // SAFETY: first subpage of this unpublished allocation.
        let kept = unsafe { a.page(0, None) };
        drop(a);
        first.swap_allocators(&mut saved);
        drop(first);

        let mut next = Arena::new().unwrap();
        next.swap_allocators(&mut saved);
        let allocator = &mut next.shards[0].get_mut().unwrap().allocator;
        let adjacent = allocator.allocate(step as u64).unwrap();
        let replacement = allocator.allocate(0).unwrap();
        // SAFETY: first subpage of each distinct, unpublished allocation.
        let adjacent = unsafe { adjacent.page(0, None) };
        let replacement = unsafe { replacement.page(0, None) };
        assert_eq!(adjacent.pointer() as usize, kept.pointer() as usize + step);
        assert_ne!(replacement.pointer(), kept.pointer());
    }

    fn resident_count(arena: &Arena) -> usize {
        arena
            .shards
            .iter()
            .map(|shard| shard.lock().unwrap().resident.len())
            .sum()
    }
    #[test]
    fn region_masks_wrap_and_delta_installation_skips_a_busy_shard() {
        use trames_memory::{Memory, Permissions};
        let page = trames_memory::host_mapping_granule() as u64;
        let cycle = 1 << (REGION_BITS + 6);
        let mask = |range| affected(std::slice::from_ref(&range));
        assert_eq!(mask(cycle - page..cycle + page), (1 << 63) | 1);
        assert_eq!(mask(0..cycle), u64::MAX);
        assert_eq!(affected(&[page..2 * page, cycle..cycle + page]), 1);
        let mut memory = Memory::default();
        let other = 1 << REGION_BITS;
        memory.map(page, page, Permissions::RW).unwrap();
        memory.map(other, 2 * page, Permissions::RW).unwrap();
        let mut registry = trames_memory::parallel::Registry::default();
        registry.use_fastmem();
        let arena = Arena::new().unwrap();
        {
            let mut view = memory.parallel_view(&mut registry).unwrap();
            view.enable_fastmem();
            arena.sync(&mut view);
            assert!(arena.project(&mut view, page, true));
            assert!(arena.project(&mut view, other, true));
        }
        memory.publish_joined().unwrap();
        memory.protect(other, page, Permissions::R).unwrap();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_fastmem();
        let held = arena.shards[index(page)].lock().unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let arena = &arena;
            scope.spawn(move || {
                arena.sync(&mut view);
                assert!(!arena.project(&mut view, other, true));
                assert!(arena.project(&mut view, other + page, true));
                send.send(()).unwrap();
            });
            let done = receive.recv_timeout(std::time::Duration::from_secs(2));
            drop(held);
            done.unwrap();
        });
        assert_eq!(arena.checked_pages.load(Ordering::Relaxed), 1);
        assert_eq!(resident_count(&arena), 2);
    }
    #[test]
    fn fault_around_reinstalls_only_contiguous_existing_private_granules() {
        use trames_memory::{Memory, Permissions};
        let g = trames_memory::host_mapping_granule() as u64;
        let base = 1 << REGION_BITS;
        let mut memory = Memory::default();
        memory.map(base, 16 * g, Permissions::RW).unwrap();
        let mut registry = trames_memory::parallel::Registry::default();
        registry.use_fastmem();
        let mut arena = Arena::new().unwrap();
        {
            let mut view = memory.parallel_view(&mut registry).unwrap();
            view.enable_fastmem();
            arena.sync(&mut view);
            let host = (arena.base().unwrap() + base as usize) as *mut u8;
            // Seed individual grants without creating a first-touch scan.
            for i in (0..10).step_by(2).chain((1..10).step_by(2)).chain([11]) {
                assert!(arena.project(&mut view, base + i * g, true));
                unsafe {
                    host.add((i * g) as usize).write_volatile(i as u8);
                }
            }
            assert!(view.retained_hardware_page(base + 10 * g).is_none());
            arena.clear_resident();
            assert!(arena.project(&mut view, base, true));
            assert_eq!(resident_count(&arena), 8);
            assert_eq!(unsafe { host.add((7 * g) as usize).read_volatile() }, 7);
            assert!(arena.project(&mut view, base + 8 * g, false));
            assert_eq!(resident_count(&arena), 10);
            assert!(view.retained_hardware_page(base + 10 * g).is_none());
            // Both already private grants are write-ready on re-admission.
            for i in [8, 9] {
                let at = base + i * g;
                assert!(arena.shards[index(at)].lock().unwrap().resident[&at].write);
            }
            unsafe {
                host.add((9 * g) as usize).write_volatile(42);
            }
            assert_eq!(view.read_array::<1>(base + 9 * g), Ok([42]));
        }
        memory.publish_joined().unwrap();
        memory.protect(base + 3 * g, g, Permissions::R).unwrap();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_fastmem();
        arena.sync(&mut view);
        arena.clear_resident();
        assert!(arena.project(&mut view, base, true));
        assert_eq!(resident_count(&arena), 3);
        assert!(arena.project(&mut view, base + 3 * g, false));
        assert!(!arena.shards[index(base)].lock().unwrap().resident[&(base + 3 * g)].write);
        assert!(!arena.project(&mut view, base + 3 * g, true));
    }
    #[test]
    fn cpu_native_and_resident_grants_follow_protect_and_replacement() {
        use trames_memory::{Memory, NativeMemory, Permissions};

        let page = trames_memory::host_mapping_granule() as u64;
        let address = page * 2 - 7;
        let mut memory = Memory::default();
        memory.map(page, page, Permissions::RW).unwrap();
        let mut registry = trames_memory::parallel::Registry::default();
        registry.use_fastmem();
        let arena = Arena::new().unwrap();
        for (permissions, replace, readable) in [
            (Permissions::RW, false, Some(0)),
            (Permissions::R, false, Some(41)),
            (Permissions::NONE, false, None),
            (Permissions::RW, false, Some(41)),
            (Permissions::R, true, Some(0)),
        ] {
            if replace {
                memory.map_fixed(page, page, permissions).unwrap();
            } else {
                memory.protect(page, page, permissions).unwrap();
            }
            let mut view = memory.parallel_view(&mut registry).unwrap();
            view.enable_fastmem();
            arena.sync(&mut view);
            if !permissions.write {
                assert_eq!(
                    arena.shards[index(page)].lock().unwrap().writable_granules,
                    0
                );
                assert!(arena.shards[index(page)]
                    .lock()
                    .unwrap()
                    .publications
                    .is_empty());
                assert!(!arena.shards[index(page)]
                    .lock()
                    .unwrap()
                    .resident
                    .contains_key(&page));
            }
            assert_eq!(view.read_array::<1>(address).ok(), readable.map(|v| [v]));
            assert_eq!(
                view.native_read_array::<1>(address).ok(),
                readable.map(|v| [v])
            );
            assert_eq!(arena.project(&mut view, address, false), permissions.read);
            if let Some(value) = readable {
                // SAFETY: this thread owns the live readable alias. No loan
                // or raw address survives this read or a mapping change.
                assert_eq!(
                    unsafe { *((arena.base().unwrap() + address as usize) as *const u8) },
                    value
                );
            }
            assert_eq!(arena.project(&mut view, address, true), permissions.write);
            assert_eq!(view.write_array(address, [41]).is_ok(), permissions.write);
            assert_eq!(
                view.fill_with(address, 1, |bytes| bytes.fill(41)).is_ok(),
                permissions.write
            );
            if permissions.write {
                assert_eq!(
                    arena.shards[index(page)].lock().unwrap().writable_granules,
                    1
                );
                assert!(arena.shards[index(page)]
                    .lock()
                    .unwrap()
                    .publications
                    .is_empty());
            }
        }
    }

    #[test]
    fn journal_sync_visits_only_changed_granules_and_batches_adjacent_retirement() {
        let granule = trames_memory::host_mapping_granule() as u64;
        let base = granule;
        let mut memory = trames_memory::Memory::default();
        memory
            .map(base, 64 * granule, trames_memory::Permissions::RW)
            .unwrap();
        let mut registry = trames_memory::parallel::Registry::default();
        registry.use_fastmem();
        let arena = Arena::new().unwrap();
        {
            let mut view = memory.parallel_view(&mut registry).unwrap();
            view.enable_fastmem();
            arena.sync(&mut view);
            // Exercise per-page journal retirement independently of scans.
            for i in (0..64).step_by(2).chain((1..64).step_by(2)) {
                assert!(arena.project(&mut view, base + i * granule, true));
            }
            arena.sync(&mut view);
        }
        memory.publish_joined().unwrap();
        // Repeated overlapping changes are one interval; a disjoint page is a
        // second interval. Neither operation should inspect the other 47 pages.
        memory
            .protect(
                base + 8 * granule,
                16 * granule,
                trames_memory::Permissions::R,
            )
            .unwrap();
        memory
            .protect(
                base + 12 * granule,
                4 * granule,
                trames_memory::Permissions::R,
            )
            .unwrap();
        memory.unmap(base + 48 * granule, granule).unwrap();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_fastmem();
        arena.sync(&mut view);
        assert_eq!(arena.checked_pages.load(Ordering::Relaxed), 17);
        assert_eq!(arena.retire_ranges.load(Ordering::Relaxed), 2);
        assert_eq!(resident_count(&arena), 47);
        assert!(arena.shards[index(base)]
            .lock()
            .unwrap()
            .resident
            .contains_key(&base));
        assert!(arena.shards[index(base + 63 * granule)]
            .lock()
            .unwrap()
            .resident
            .contains_key(&(base + 63 * granule)));
        arena.checked_pages.store(0, Ordering::Relaxed);
        arena.sync(&mut view);
        assert_eq!(arena.checked_pages.load(Ordering::Relaxed), 0);
    }
    #[test]
    #[ignore = "large VMA teardown regression; run explicitly on Linux/Android"]
    fn coalesced_half_gibibyte_aliases_retire_without_vma_explosion() {
        let maps = || {
            std::fs::read_to_string("/proc/self/maps")
                .unwrap()
                .lines()
                .count()
        };
        let before = maps();
        let mut arena = Arena::new().unwrap();
        let granule = trames_memory::host_mapping_granule();
        let pages = (512 * 1024 * 1024) / granule;
        // Demand-zero canonical slabs need no bulk data allocation. Bindings
        // still exercise real kernel alias merging and per-granule retirement.
        for page in 0..pages {
            let guest = (page * granule) as u64;
            let mut shard = arena.shards[index(guest)].lock().unwrap();
            let allocation = shard.allocator.allocate(guest).unwrap();
            let owner = unsafe { allocation.page(0, None) };
            let mapping = unsafe {
                owner.fastmem_storage().unwrap().bind(
                    owner.clone(),
                    arena.base().unwrap() + guest as usize,
                    false,
                )
            }
            .unwrap();
            shard.resident.insert(
                guest,
                Resident {
                    mapping,
                    info: Vec::new(),
                    write: false,
                },
            );
        }
        assert!(maps() < before + 8192, "aliases must actually coalesce");
        arena.clear_resident();
        assert!(resident_count(&arena) == 0);
        assert_eq!(
            arena.retire_ranges.load(Ordering::Relaxed),
            1,
            "the complete 512 MiB extent retires in one mmap"
        );
        assert!(maps() < before + 1024, "retired aliases must coalesce too");
    }
    #[test]
    fn failed_projection_does_not_revoke_other_granules() {
        let granule = trames_memory::host_mapping_granule() as u64;
        let mut memory = trames_memory::Memory::default();
        memory
            .map(granule, granule, trames_memory::Permissions::RW)
            .unwrap();
        let mut registry = trames_memory::parallel::Registry::default();
        registry.use_fastmem();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_fastmem();
        let arena = Arena::new().unwrap();
        arena.sync(&mut view);
        assert!(arena.project(&mut view, granule, true));
        let pointer = (arena.base().unwrap() + granule as usize) as *mut u64;
        unsafe {
            pointer.write_volatile(42);
        }
        assert!(!arena.project(&mut view, granule * 3, true));
        assert_eq!(resident_count(&arena), 1);
        assert_eq!(unsafe { pointer.read_volatile() }, 42);
        assert_eq!(u64::from_le_bytes(view.read_array(granule).unwrap()), 42);
    }
}
