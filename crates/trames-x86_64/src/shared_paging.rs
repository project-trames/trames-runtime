// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-mm user tables; each CPU retains its private supervisor PML4 half.
//!
//! Hardware contract: Intel SDM Vol.3A §§4.8, 4.10.4.2–4.10.4.3. Aligned
//! 64-bit atomic entries are shared with hardware A/D updates. No Rust byte
//! references alias walkers. Children are initialized before Release publication
//! of a present parent; x86 TSO orders those stores for hardware walkers. Fresh
//! non-present admission needs no invalidation. Replacements, size changes and
//! withdrawal advance a generation; their old owners survive until the transport
//! proves every possible user has flushed or stopped with mandatory preentry
//! invalidation. This is an amd64 MMU implementation, not an ARM BBM protocol.
mod writes;
use crate::paging::{MapError, TablePage, BLOCK_SIZE, PAGE_SIZE};
use parking_lot::{Mutex, MutexGuard};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    ops::Range,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};
use trames_execution::memory::changes::TableRefresh;
use trames_execution::{GuestAbi, X86_64Abi};
use trames_memory::HardwareAdmission;
use trames_memory::{Access, HardwarePageInfo, HardwareRange, HardwareStorage, RootRead};
const PHYSICAL: u64 = 0x000f_ffff_ffff_f000;
const NX: u64 = 1 << 63;
const LARGE: u64 = 1 << 7;
const SHARDS: usize = 64;
fn entry(page: &impl TablePage, index: usize) -> &AtomicU64 {
    // SAFETY: TablePage guarantees stable aligned storage. All software accesses
    // here are atomic. No &u64 or byte reference aliases a hardware walker.
    assert!(index < 512);
    unsafe { &*page.pointer().as_ptr().add(index).cast::<AtomicU64>() }
}
fn zero(page: &impl TablePage) {
    for index in 0..512 {
        entry(page, index).store(0, Ordering::Relaxed);
    }
}
fn physical<E>(address: u64, limit: u64) -> Result<(), MapError<E>> {
    if address & !PHYSICAL != 0 || address >= limit {
        Err(MapError::PhysicalAddress(address))
    } else {
        Ok(())
    }
}
fn address<E>(va: u64) -> Result<(), MapError<E>> {
    if va >= X86_64Abi::ADDRESS_LIMIT || !va.is_multiple_of(PAGE_SIZE) {
        Err(MapError::VirtualAddress(va))
    } else {
        Ok(())
    }
}
fn flags(info: HardwarePageInfo) -> u64 {
    5 | (u64::from(info.writable) << 1) | if info.permissions.execute { 0 } else { NX }
}
struct Upper<P> {
    pdpts: [Option<P>; 256],
    pds: BTreeMap<u64, Arc<P>>,
}
enum Backing {
    Page(Arc<dyn HardwareStorage>),
    Range(Arc<dyn HardwareRange>, usize),
}
struct Leaf {
    backing: Backing,
    info: Option<HardwarePageInfo>,
    flags: u64,
}
impl Leaf {
    fn physical(&self) -> u64 {
        match &self.backing {
            Backing::Page(p) => p.physical_address(),
            Backing::Range(p, n) => p.physical_address() + *n as u64,
        }
    }
    fn live(&self) -> bool {
        match &self.backing {
            Backing::Page(p) => p.is_live(),
            Backing::Range(p, _) => p.is_live(),
        }
    }
}
enum Mapping<P> {
    Large {
        owner: Arc<dyn HardwareRange>,
        flags: u64,
    },
    Small {
        pt: Arc<P>,
        leaves: Box<[Option<Leaf>; 512]>,
        count: u16,
    },
}
struct Chunk<P> {
    // Last joined edit affecting this installed block. Faults never clear it.
    // It remains valid even if a later step of reconciliation fails.
    last_edit: u64,
    directory: Arc<P>,
    mapping: Option<Mapping<P>>,
}
struct Shard<P> {
    chunks: HashMap<u64, Chunk<P>>,
}
enum Retired<P> {
    Leaf(Leaf),
    Mapping(Mapping<P>),
}
/// Shared lower-half page tables. Upper levels grow monotonically. Lock order
/// is chunk shard -> upper -> retired, never the reverse. Retirement drops
/// provider/control owners outside its lock.
pub struct SharedTables<P: TablePage + Send + Sync> {
    pml4: [AtomicU64; 256],
    pml4_version: AtomicU64,
    upper: Mutex<Upper<P>>,
    shards: [Mutex<Shard<P>>; SHARDS],
    tlb_generation: AtomicU64,
    retired: Mutex<VecDeque<(u64, Retired<P>)>>,
    physical_limit: u64,
    writers: writes::Writers,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapResult {
    Installed,
    AlreadyPresent,
    Replaced,
}
#[derive(Default, Debug)]
pub struct SyncStats {
    pub retired: usize,
    pub chunks: usize,
    pub examined: usize,
    pub changed: usize,
}
/// Retained metadata for diagnostics and native lease tests; never a byte borrow.
pub struct Binding {
    pub owner: Arc<dyn HardwareStorage>,
    pub range: Option<Arc<dyn HardwareRange>>,
    pub info: Option<HardwarePageInfo>,
    pub physical: u64,
    pub large: bool,
}
/// Holds one 2 MiB shard from the race check through Runtime admission.
pub struct ChunkGuard<'a, P: TablePage + Send + Sync> {
    tables: &'a SharedTables<P>,
    shard: MutexGuard<'a, Shard<P>>,
    key: u64,
}
impl<P: TablePage + Send + Sync> SharedTables<P> {
    pub fn new(physical_bits: u8) -> Result<Self, MapError<std::convert::Infallible>> {
        if !(12..=52).contains(&physical_bits) {
            return Err(MapError::PhysicalAddress(u64::from(physical_bits)));
        }
        Ok(Self {
            pml4: std::array::from_fn(|_| AtomicU64::new(0)),
            pml4_version: AtomicU64::new(1),
            upper: Mutex::new(Upper {
                pdpts: std::array::from_fn(|_| None),
                pds: BTreeMap::new(),
            }),
            shards: std::array::from_fn(|_| {
                Mutex::new(Shard {
                    chunks: HashMap::new(),
                })
            }),
            tlb_generation: AtomicU64::new(0),
            retired: Mutex::new(VecDeque::new()),
            physical_limit: 1 << physical_bits,
            writers: writes::Writers::new(),
        })
    }
    /// Inspect only registered 4K writer leaves, retaining the mm's shard
    /// lock during the walk. The caller has joined all hardware actors and
    /// does not reverse the shard -> binding lock order on live paths.
    /// A cleared D bit needs a mandatory flush even on a previously idle CPU.
    fn harvest_dirty<'a>(
        &self,
        chunks: impl Iterator<Item = (u64, &'a [u64; 8])>,
        mark: &mut dyn FnMut(u64),
    ) {
        use trames_execution::memory::dirty::{harvest_chunk, take_x86_dirty};
        let mut changed = false;
        for (base, mask) in chunks {
            let guard = self.lock(base);
            let table = match guard
                .shard
                .chunks
                .get(&guard.key)
                .and_then(|c| c.mapping.as_ref())
            {
                Some(Mapping::Small { pt, .. }) => Some(pt),
                _ => None,
            };
            changed |= harvest_chunk(
                base,
                mask,
                |index| take_x86_dirty(entry(table?.as_ref(), index)),
                mark,
            );
        }
        if changed {
            self.retire([]);
        }
    }
    pub fn pml4_version(&self) -> u64 {
        self.pml4_version.load(Ordering::Acquire)
    }
    pub fn tlb_generation(&self) -> u64 {
        self.tlb_generation.load(Ordering::Acquire)
    }
    /// # Safety
    /// The private root's CPU is stopped. On a new mm reset synced_version to
    /// zero and invalidate old translations before dropping the old mm lease.
    pub unsafe fn sync_root(&self, root: &mut impl TablePage, synced_version: &mut u64) -> bool {
        let version = self.pml4_version();
        if version == *synced_version {
            return false;
        }
        for (i, pte) in self.pml4.iter().enumerate() {
            entry(root, i).store(pte.load(Ordering::Acquire), Ordering::Release);
        }
        *synced_version = version;
        true
    }
    pub fn note_joined_mappings(&self, generation: u64, ranges: &[Range<u64>]) {
        trames_memory::visit_table_edits(
            &self.shards,
            BLOCK_SIZE,
            ranges,
            |shard| &mut shard.chunks,
            |chunk| chunk.last_edit = generation,
        );
    }
    pub fn lock(&self, va: u64) -> ChunkGuard<'_, P> {
        let key = va >> 21;
        ChunkGuard {
            tables: self,
            shard: self.shards[key as usize & 63].lock(),
            key,
        }
    }
    fn directory<E>(
        &self,
        va: u64,
        alloc: &mut impl FnMut() -> Result<P, E>,
    ) -> Result<Arc<P>, MapError<E>> {
        let mut upper = self.upper.lock();
        let key = va >> 30;
        if let Some(pd) = upper.pds.get(&key) {
            return Ok(pd.clone());
        }
        let slot = (va >> 39) as usize;
        if upper.pdpts[slot].is_none() {
            let page = alloc().map_err(MapError::Storage)?;
            physical(page.physical_address(), self.physical_limit)?;
            zero(&page);
            let gpa = page.physical_address();
            upper.pdpts[slot] = Some(page);
            self.pml4[slot].store(gpa | 7, Ordering::Release);
            self.pml4_version.fetch_add(1, Ordering::Release);
        }
        let page = alloc().map_err(MapError::Storage)?;
        physical(page.physical_address(), self.physical_limit)?;
        zero(&page);
        let page = Arc::new(page);
        let gpa = page.physical_address();
        upper.pds.insert(key, page.clone());
        entry(
            upper.pdpts[slot].as_ref().unwrap(),
            ((va >> 30) & 511) as usize,
        )
        .store(gpa | 7, Ordering::Release);
        Ok(page)
    }
    fn retire(&self, items: impl IntoIterator<Item = Retired<P>>) {
        let mut retired = self.retired.lock();
        // Assign generations under this lock so different shards cannot append
        // generations out of order. Old owners remain retained locally meanwhile.
        let generation = self.tlb_generation.fetch_add(1, Ordering::Release) + 1;
        retired.extend(items.into_iter().map(|item| (generation, item)));
    }
    /// # Safety
    /// All possible users of generations <= acked completed full TLB/walk-cache
    /// invalidation, or are stopped and cannot enter before that invalidation.
    pub unsafe fn reclaim_up_to(&self, acked: u64) -> usize {
        let mut retired = self.retired.lock();
        let mut ready = Vec::new();
        while retired
            .front()
            .is_some_and(|(generation, _)| *generation <= acked)
        {
            ready.push(retired.pop_front().unwrap().1);
        }
        drop(retired);
        let count = ready.len();
        for item in ready {
            match item {
                Retired::Leaf(leaf) => drop(leaf),
                Retired::Mapping(mapping) => drop(mapping),
            }
        }
        count
    }
    pub fn retired_count(&self) -> usize {
        self.retired.lock().len()
    }
    pub fn binding(&self, va: u64) -> Option<Binding> {
        let guard = self.lock(va);
        let chunk = guard.shard.chunks.get(&guard.key)?;
        match chunk.mapping.as_ref()? {
            Mapping::Large { owner, .. } => Some(Binding {
                owner: owner.clone(),
                range: Some(owner.clone()),
                info: None,
                physical: owner.physical_address() + (va & (BLOCK_SIZE - 1)),
                large: true,
            }),
            Mapping::Small { leaves, .. } => {
                let leaf = leaves[((va >> 12) & 511) as usize].as_ref()?;
                let owner: Arc<dyn HardwareStorage> = match &leaf.backing {
                    Backing::Page(owner) => owner.clone(),
                    Backing::Range(owner, _) => owner.clone(),
                };
                let range = match &leaf.backing {
                    Backing::Range(owner, _) => Some(owner.clone()),
                    _ => None,
                };
                Some(Binding {
                    owner,
                    range,
                    info: leaf.info,
                    physical: leaf.physical(),
                    large: false,
                })
            }
        }
    }
    /// Cold diagnostic enumeration. Production fault/synchronization paths use
    /// chunk guards and bounded ranges, never this complete snapshot.
    pub fn bindings(&self) -> Vec<(u64, Binding)> {
        let mut addresses = Vec::new();
        for shard in &self.shards {
            for (&key, chunk) in &shard.lock().chunks {
                match &chunk.mapping {
                    Some(Mapping::Large { .. }) => addresses.extend(
                        (key * BLOCK_SIZE..(key + 1) * BLOCK_SIZE).step_by(PAGE_SIZE as usize),
                    ),
                    Some(Mapping::Small { leaves, .. }) => addresses.extend(
                        leaves
                            .iter()
                            .enumerate()
                            .filter(|(_, p)| p.is_some())
                            .map(|(i, _)| key * BLOCK_SIZE + i as u64 * PAGE_SIZE),
                    ),
                    None => (),
                }
            }
        }
        addresses
            .into_iter()
            .filter_map(|va| self.binding(va).map(|binding| (va, binding)))
            .collect()
    }
    pub fn chunk_pages(&self, va: u64) -> usize {
        let guard = self.lock(va);
        match guard
            .shard
            .chunks
            .get(&guard.key)
            .and_then(|c| c.mapping.as_ref())
        {
            Some(Mapping::Large { .. }) => 512,
            Some(Mapping::Small { count, .. }) => usize::from(*count),
            None => 0,
        }
    }
    pub fn mapped_pages(&self) -> usize {
        self.shards
            .iter()
            .map(|s| {
                s.lock()
                    .chunks
                    .values()
                    .map(|c| match &c.mapping {
                        None => 0,
                        Some(Mapping::Large { .. }) => 512,
                        Some(Mapping::Small { count, .. }) => usize::from(*count),
                    })
                    .sum::<usize>()
            })
            .sum()
    }
    /// Withdraw a live metadata interval with the mm's export/install writer
    /// held. Tiny edits touch only their chunks; enormous holes inspect only
    /// the bounded shard directories, never every virtual 2 MiB address.
    pub fn invalidate_range<E>(
        &self,
        range: Range<u64>,
        mut alloc: impl FnMut() -> Result<P, E>,
    ) -> Result<usize, MapError<E>> {
        address(range.start)?;
        if range.end > X86_64Abi::ADDRESS_LIMIT || !range.end.is_multiple_of(PAGE_SIZE) {
            return Err(MapError::VirtualAddress(range.end));
        }
        if range.is_empty() {
            return Ok(0);
        }
        let first = range.start >> 21;
        let last = (range.end - 1) >> 21;
        let mut removed = 0;
        if last - first < SHARDS as u64 {
            for key in first..=last {
                removed += self
                    .lock(key * BLOCK_SIZE)
                    .invalidate(range.clone(), &mut alloc)?;
            }
        } else {
            for mutex in &self.shards {
                let mut shard = mutex.lock();
                let keys: Vec<_> = shard
                    .chunks
                    .keys()
                    .copied()
                    .filter(|key| *key >= first && *key <= last)
                    .collect();
                for key in keys {
                    let mut chunk = ChunkGuard {
                        tables: self,
                        shard,
                        key,
                    };
                    removed += chunk.invalidate(range.clone(), &mut alloc)?;
                    shard = chunk.shard;
                }
            }
        }
        if removed != 0 {
            self.writers.remove(range);
        }
        Ok(removed)
    }
    /// Once per mm at the original joined preparation boundary. None denotes
    /// expired history/COW. No bytes are populated, charged or borrowed here.
    pub fn sync_changes<E>(
        &self,
        memory: &RootRead<'_>,
        refresh: &TableRefresh,
        mut alloc: impl FnMut() -> Result<P, E>,
    ) -> Result<SyncStats, MapError<E>> {
        let changes = refresh.ranges();
        let delta = trames_execution::memory::changes::MappingChanges::new(changes);
        let mut stats = SyncStats::default();
        for (shard_index, mutex) in self.shards.iter().enumerate() {
            let mut shard = mutex.lock();
            let keys = delta.block_keys(
                BLOCK_SIZE,
                shard_index,
                SHARDS,
                shard.chunks.keys().copied(),
                |key| shard.chunks.contains_key(&key),
            );
            for key in keys {
                let base = key * BLOCK_SIZE;
                let chunk = shard.chunks.get_mut(&key).unwrap();
                if chunk.mapping.is_none() {
                    continue;
                }
                if !refresh.needs_check(chunk.last_edit) {
                    continue;
                }
                if !memory.has_mapping_in(base, base + BLOCK_SIZE) {
                    let count = match chunk.mapping.as_ref().unwrap() {
                        Mapping::Large { .. } => 512,
                        Mapping::Small { count, .. } => usize::from(*count),
                    };
                    entry(chunk.directory.as_ref(), (key & 511) as usize).swap(0, Ordering::AcqRel);
                    self.retire([Retired::Mapping(chunk.mapping.take().unwrap())]);
                    stats.changed += count;
                    stats.retired += 1;
                    shard.chunks.remove(&key);
                    continue;
                }
                stats.chunks += 1;
                if let Some(Mapping::Large { owner, .. }) = &chunk.mapping {
                    if owner.is_live()
                        && memory
                            .hardware_block_range(base)
                            .is_some_and(|current| Arc::ptr_eq(owner, &current))
                    {
                        continue;
                    }
                    let whole = delta.covers(base, BLOCK_SIZE);
                    if whole || !owner.is_live() {
                        entry(chunk.directory.as_ref(), (key & 511) as usize)
                            .swap(0, Ordering::AcqRel);
                        self.retire([Retired::Mapping(chunk.mapping.take().unwrap())]);
                        stats.changed += 512;
                        stats.retired += 1;
                        shard.chunks.remove(&key);
                        continue;
                    }
                    self.split(chunk, key, &mut alloc)?;
                }
                let Some(Mapping::Small { pt, leaves, count }) = &mut chunk.mapping else {
                    continue;
                };
                // Metadata intervals skip unmapped holes without asking Runtime
                // for per-leaf permissions/storage. Cached PTEs in those holes
                // are still atomically withdrawn and their owners retired.
                let mapped = changes.is_none().then(|| {
                    let mut ranges = Vec::new();
                    let end = (base + BLOCK_SIZE).min(X86_64Abi::ADDRESS_LIMIT);
                    let mut cursor = base;
                    while let Some(range) = memory.next_mapped_range(cursor, end) {
                        cursor = range.end;
                        ranges.push(range);
                        if cursor == end {
                            break;
                        }
                    }
                    ranges
                });
                for i in delta.leaves(base, BLOCK_SIZE, PAGE_SIZE) {
                    let va = base + i as u64 * PAGE_SIZE;
                    let leaf = &mut leaves[i];
                    let Some(old) = leaf.as_mut() else {
                        continue;
                    };
                    let current = if mapped
                        .as_ref()
                        .is_none_or(|ranges| ranges.iter().any(|r| r.contains(&va)))
                    {
                        stats.examined += 1;
                        memory.retained_hardware_page(va)
                    } else {
                        None
                    };
                    if let Some((storage, mut info)) = current {
                        if old.live()
                            && storage.physical_address() == old.physical()
                            && info.permissions.read
                        {
                            // Refresh only existing grants. A write upgrade
                            // must fault so the installer registers any new
                            // shared writer before publishing the writable PTE.
                            info.writable &= old.flags & 2 != 0;
                            let new = flags(info);
                            if old.flags != new {
                                entry(pt.as_ref(), i).swap(old.physical() | new, Ordering::AcqRel);
                                self.retire([]);
                                stats.changed += 1;
                            }
                            old.info = Some(info);
                            old.flags = new;
                            continue;
                        }
                    }
                    entry(pt.as_ref(), i).swap(0, Ordering::AcqRel);
                    self.retire([Retired::Leaf(leaf.take().unwrap())]);
                    *count -= 1;
                    stats.changed += 1;
                }
                if *count == 0 {
                    entry(chunk.directory.as_ref(), (key & 511) as usize).swap(0, Ordering::AcqRel);
                    self.retire([Retired::Mapping(chunk.mapping.take().unwrap())]);
                    stats.retired += 1;
                    shard.chunks.remove(&key);
                }
            }
        }
        Ok(stats)
    }
    fn split<E>(
        &self,
        chunk: &mut Chunk<P>,
        key: u64,
        alloc: &mut impl FnMut() -> Result<P, E>,
    ) -> Result<(), MapError<E>> {
        let Some(Mapping::Large { owner, flags }) = &chunk.mapping else {
            return Ok(());
        };
        let pt = alloc().map_err(MapError::Storage)?;
        physical(pt.physical_address(), self.physical_limit)?;
        // Large PAT(bit12) becomes small PAT(bit7). Preserve the A/D snapshot;
        // these bits are not used for Runtime residency or dirty accounting.
        let old = entry(chunk.directory.as_ref(), (key & 511) as usize).load(Ordering::Acquire);
        let leaf_flags = (*flags | (old & 0x60)) & !LARGE | ((old >> 12) & 1) << 7;
        let leaves = Box::new(std::array::from_fn(|i| {
            let offset = i * PAGE_SIZE as usize;
            entry(&pt, i).store(
                (owner.physical_address() + offset as u64) | leaf_flags,
                Ordering::Relaxed,
            );
            Some(Leaf {
                backing: Backing::Range(owner.clone(), offset),
                flags: leaf_flags,
                info: None,
            })
        }));
        let gpa = pt.physical_address();
        let old = chunk
            .mapping
            .replace(Mapping::Small {
                pt: Arc::new(pt),
                leaves,
                count: 512,
            })
            .unwrap();
        entry(chunk.directory.as_ref(), (key & 511) as usize).store(gpa | 7, Ordering::Release);
        self.retire([Retired::Mapping(old)]);
        Ok(())
    }
}
impl<P: TablePage + Send + Sync> ChunkGuard<'_, P> {
    pub fn permissions_match(
        &self,
        va: u64,
        permissions: trames_memory::Permissions,
    ) -> Option<bool> {
        let chunk = self.shard.chunks.get(&self.key)?;
        match chunk.mapping.as_ref()? {
            Mapping::Large { .. } => Some(permissions.write),
            Mapping::Small { leaves, .. } => {
                let leaf = leaves[((va >> 12) & 511) as usize].as_ref()?;
                Some(
                    leaf.info
                        .map_or(permissions == trames_memory::Permissions::RW, |i| {
                            i.permissions == permissions
                        }),
                )
            }
        }
    }
    pub fn satisfies(&self, va: u64, access: Access) -> bool {
        assert_eq!(va >> 21, self.key);
        let Some(chunk) = self.shard.chunks.get(&self.key) else {
            return false;
        };
        let bits = match &chunk.mapping {
            Some(Mapping::Large { owner, flags }) if owner.is_live() => *flags,
            Some(Mapping::Small { leaves, .. }) => match &leaves[((va >> 12) & 511) as usize] {
                Some(leaf) if leaf.live() => leaf.flags,
                _ => return false,
            },
            _ => return false,
        };
        match access {
            Access::Read => true,
            Access::Write => bits & 2 != 0,
            Access::Execute => bits & NX == 0,
        }
    }
    fn chunk<E>(
        &mut self,
        alloc: &mut impl FnMut() -> Result<P, E>,
    ) -> Result<&mut Chunk<P>, MapError<E>> {
        if !self.shard.chunks.contains_key(&self.key) {
            let directory = self.tables.directory(self.key * BLOCK_SIZE, alloc)?;
            self.shard.chunks.insert(
                self.key,
                Chunk {
                    last_edit: 0,
                    directory,
                    mapping: None,
                },
            );
        }
        Ok(self.shard.chunks.get_mut(&self.key).unwrap())
    }
    fn small<E>(
        &mut self,
        alloc: &mut impl FnMut() -> Result<P, E>,
    ) -> Result<&mut Mapping<P>, MapError<E>> {
        let tables = self.tables;
        let key = self.key;
        let chunk = self.chunk(alloc)?;
        tables.split(chunk, key, alloc)?;
        if chunk.mapping.is_none() {
            let pt = alloc().map_err(MapError::Storage)?;
            physical(pt.physical_address(), tables.physical_limit)?;
            zero(&pt);
            let gpa = pt.physical_address();
            chunk.mapping = Some(Mapping::Small {
                pt: Arc::new(pt),
                leaves: Box::new(std::array::from_fn(|_| None)),
                count: 0,
            });
            entry(chunk.directory.as_ref(), (key & 511) as usize).store(gpa | 7, Ordering::Release);
        }
        Ok(chunk.mapping.as_mut().unwrap())
    }
    /// Publish a uniform private RW/NX run into vacant PTEs. Never promote
    /// permissions or displace an existing leaf. The caller holds the chunk
    /// guard throughout admission, so only fresh translations become visible.
    pub fn map_4k_extent<E>(
        &mut self,
        va: u64,
        owner: Arc<dyn HardwareRange>,
        alloc: impl FnMut() -> Result<P, E>,
    ) -> Result<bool, MapError<E>> {
        self.install_extent(va, owner, false, alloc)
    }
    /// Reserve pre-authorized private RW/NX pages in nonpresent leaves.
    /// Only the marker can be exchanged for Present by the trusted monitor.
    /// Return a lease on this specific PT, never on its data allocations.
    pub fn stage_extent<E>(
        &mut self,
        va: u64,
        owner: Arc<dyn HardwareRange>,
        alloc: impl FnMut() -> Result<P, E>,
    ) -> Result<Option<Arc<P>>, MapError<E>> {
        if !self.install_extent(va, owner, true, alloc)? {
            return Ok(None);
        }
        let Some(Mapping::Small { pt, .. }) = &self.shard.chunks[&self.key].mapping else {
            unreachable!()
        };
        Ok(Some(pt.clone()))
    }
    /// A peer without the vCPU-local monitor window can fault first.
    pub fn activate_staged(&self, va: u64) {
        assert_eq!(va >> 21, self.key);
        if let Some(Mapping::Small { pt, .. }) = self
            .shard
            .chunks
            .get(&self.key)
            .and_then(|chunk| chunk.mapping.as_ref())
        {
            let pte = entry(pt.as_ref(), ((va >> 12) & 511) as usize);
            let old = pte.load(Ordering::Relaxed);
            if old & crate::monitor::STAGED_BIT != 0 {
                let _ = pte.compare_exchange(
                    old,
                    (old & !crate::monitor::STAGED_BIT) | 1,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                );
            }
        }
    }
    fn install_extent<E>(
        &mut self,
        va: u64,
        owner: Arc<dyn HardwareRange>,
        staged: bool,
        mut alloc: impl FnMut() -> Result<P, E>,
    ) -> Result<bool, MapError<E>> {
        address(va)?;
        assert_eq!(va >> 21, self.key);
        let len = owner.len() as u64;
        if !len.is_power_of_two()
            || len <= PAGE_SIZE
            || len > BLOCK_SIZE
            || !va.is_multiple_of(len)
            || va + len > X86_64Abi::ADDRESS_LIMIT
        {
            return Err(MapError::VirtualAddress(va));
        }
        let gpa = owner.physical_address();
        physical(gpa, self.tables.physical_limit)?;
        if gpa + len > self.tables.physical_limit {
            return Err(MapError::PhysicalAddress(gpa));
        }
        if self
            .shard
            .chunks
            .get(&self.key)
            .is_some_and(|c| matches!(c.mapping, Some(Mapping::Large { .. })))
        {
            return Ok(false);
        }
        let Mapping::Small { pt, leaves, count } = self.small(&mut alloc)? else {
            unreachable!()
        };
        let first = ((va >> 12) & 511) as usize;
        let run = &mut leaves[first..first + (len / PAGE_SIZE) as usize];
        if run.iter().any(Option::is_some) {
            return Ok(false);
        }
        for (i, slot) in run.iter_mut().enumerate() {
            let offset = i * PAGE_SIZE as usize;
            *slot = Some(Leaf {
                backing: Backing::Range(owner.clone(), offset),
                info: None,
                flags: 7 | NX,
            });
            let bits = if staged {
                6 | crate::monitor::STAGED_BIT
            } else {
                7
            };
            entry(pt.as_ref(), first + i)
                .store((gpa + offset as u64) | bits | NX, Ordering::Release);
        }
        *count += run.len() as u16;
        Ok(true)
    }
    /// Install the authorization and its associated writer as one operation.
    pub fn map_4k<E>(
        &mut self,
        va: u64,
        admission: HardwareAdmission,
        mut alloc: impl FnMut() -> Result<P, E>,
    ) -> Result<MapResult, MapError<E>> {
        let HardwareAdmission {
            owner: storage,
            info,
            write,
        } = admission;
        address(va)?;
        assert_eq!(va >> 21, self.key);
        physical(storage.physical_address(), self.tables.physical_limit)?;
        let tables = self.tables;
        let Mapping::Small { pt, leaves, count } = self.small(&mut alloc)? else {
            unreachable!()
        };
        let index = ((va >> 12) & 511) as usize;
        // All fallible validation and table allocation completed. No writer
        // may become visible before membership, or survive a failed install.
        tables.writers.replace(va, write);
        let new_flags = flags(info);
        let gpa = storage.physical_address();
        if leaves[index]
            .as_ref()
            .is_some_and(|old| old.physical() == gpa && old.flags == new_flags)
        {
            leaves[index].as_mut().unwrap().info = Some(info);
            return Ok(MapResult::AlreadyPresent);
        }
        let leaf = Leaf {
            backing: Backing::Page(storage),
            info: Some(info),
            flags: new_flags,
        };
        // Atomic replacement cannot tear with hardware A/D updates. Leaf
        // metadata is protected by this chunk's shard, never an mm-wide lock.
        let old = leaves[index].replace(leaf);
        if let Some(old) = old {
            entry(pt.as_ref(), index).swap(gpa | new_flags, Ordering::AcqRel);
            tables.retire([Retired::Leaf(old)]);
            Ok(MapResult::Replaced)
        } else {
            entry(pt.as_ref(), index).store(gpa | new_flags, Ordering::Release);
            *count += 1;
            Ok(MapResult::Installed)
        }
    }
    pub fn map_2m<E>(
        &mut self,
        va: u64,
        owner: Arc<dyn HardwareRange>,
        mut alloc: impl FnMut() -> Result<P, E>,
    ) -> Result<MapResult, MapError<E>> {
        address(va)?;
        assert_eq!(va >> 21, self.key);
        if !va.is_multiple_of(BLOCK_SIZE) || va + BLOCK_SIZE > X86_64Abi::ADDRESS_LIMIT {
            return Err(MapError::VirtualAddress(va));
        }
        let gpa = owner.physical_address();
        physical(gpa, self.tables.physical_limit)?;
        if !gpa.is_multiple_of(BLOCK_SIZE)
            || owner.len() < BLOCK_SIZE as usize
            || gpa + BLOCK_SIZE > self.tables.physical_limit
        {
            return Err(MapError::PhysicalAddress(gpa));
        }
        let tables = self.tables;
        let key = self.key;
        let chunk = self.chunk(&mut alloc)?;
        if matches!(&chunk.mapping, Some(Mapping::Large { owner: old, .. }) if Arc::ptr_eq(old, &owner))
        {
            return Ok(MapResult::AlreadyPresent);
        }
        let old = chunk.mapping.replace(Mapping::Large {
            owner,
            flags: 7 | NX | LARGE,
        });
        if let Some(old) = old {
            entry(chunk.directory.as_ref(), (key & 511) as usize)
                .swap(gpa | 7 | NX | LARGE, Ordering::AcqRel);
            tables.retire([Retired::Mapping(old)]);
            Ok(MapResult::Replaced)
        } else {
            entry(chunk.directory.as_ref(), (key & 511) as usize)
                .store(gpa | 7 | NX | LARGE, Ordering::Release);
            Ok(MapResult::Installed)
        }
    }
    pub fn invalidate<E>(
        &mut self,
        range: Range<u64>,
        mut alloc: impl FnMut() -> Result<P, E>,
    ) -> Result<usize, MapError<E>> {
        address(range.start)?;
        if range.end > X86_64Abi::ADDRESS_LIMIT || !range.end.is_multiple_of(PAGE_SIZE) {
            return Err(MapError::VirtualAddress(range.end));
        }
        let Some(chunk) = self.shard.chunks.get_mut(&self.key) else {
            return Ok(0);
        };
        let base = self.key * BLOCK_SIZE;
        let lo = range.start.max(base);
        let hi = range.end.min(base + BLOCK_SIZE);
        if lo >= hi {
            return Ok(0);
        }
        if lo == base && hi == base + BLOCK_SIZE {
            let Some(mapping) = chunk.mapping.take() else {
                return Ok(0);
            };
            let count = match &mapping {
                Mapping::Large { .. } => 512,
                Mapping::Small { count, .. } => usize::from(*count),
            };
            entry(chunk.directory.as_ref(), (self.key & 511) as usize).swap(0, Ordering::AcqRel);
            // A CPU can still have the old page-table pointer cached. Break
            // each tracked file leaf atomically with collecting its final D.
            if let Mapping::Small { pt, .. } = &mapping {
                if let Some(writers) = self.tables.writers.file_writers() {
                    writers.remove_file_leaves(lo..hi, |va| {
                        let index = ((va >> 12) & 511) as usize;
                        let old = entry(pt.as_ref(), index).swap(0, Ordering::AcqRel);
                        trames_execution::memory::dirty::x86_dirty(old) == Some(true)
                    });
                }
            }
            self.tables.retire([Retired::Mapping(mapping)]);
            self.shard.chunks.remove(&self.key);
            return Ok(count);
        }
        self.tables.split(chunk, self.key, &mut alloc)?;
        let Some(Mapping::Small { pt, leaves, count }) = &mut chunk.mapping else {
            return Ok(0);
        };
        let mut retired = Vec::new();
        let writers = self.tables.writers.file_writers();
        for va in (lo..hi).step_by(PAGE_SIZE as usize) {
            let index = ((va >> 12) & 511) as usize;
            if let Some(leaf) = leaves[index].take() {
                let old = entry(pt.as_ref(), index).swap(0, Ordering::AcqRel);
                if let Some(writers) = &writers {
                    if trames_execution::memory::dirty::x86_dirty(old) == Some(true) {
                        writers.removed_dirty(va);
                    }
                }
                retired.push(Retired::Leaf(leaf));
                *count -= 1;
            }
        }
        let removed = retired.len();
        if *count == 0 {
            entry(chunk.directory.as_ref(), (self.key & 511) as usize).swap(0, Ordering::AcqRel);
            retired.push(Retired::Mapping(chunk.mapping.take().unwrap()));
        }
        if removed != 0 {
            self.tables.retire(retired);
        }
        if chunk.mapping.is_none() {
            self.shard.chunks.remove(&self.key);
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    impl<P: TablePage + Send + Sync> ChunkGuard<'_, P> {
        fn map_test_page<E>(
            &mut self,
            va: u64,
            owner: Arc<dyn HardwareStorage>,
            info: HardwarePageInfo,
            alloc: impl FnMut() -> Result<P, E>,
        ) -> Result<MapResult, MapError<E>> {
            self.map_4k(
                va,
                HardwareAdmission {
                    owner,
                    info,
                    write: None,
                },
                alloc,
            )
        }
    }
    use super::*;
    use std::{
        alloc::{alloc_zeroed, dealloc, Layout},
        ptr::NonNull,
        sync::{atomic::AtomicUsize, Barrier, Weak},
        time::Duration,
    };
    use trames_memory::{
        Memory, MemoryError, PageBacking, Permissions, SharedPage, TaskMemory, WriteTracking,
    };
    #[repr(C, align(4096))]
    struct Words([AtomicU64; 512]);
    struct Page {
        words: Arc<Words>,
        gpa: u64,
    }
    // SAFETY: distinct initialized aligned atomic storage retained by this owner.
    unsafe impl TablePage for Page {
        fn physical_address(&self) -> u64 {
            self.gpa
        }
        fn pointer(&self) -> NonNull<u64> {
            NonNull::new(self.words.0.as_ptr().cast_mut().cast()).unwrap()
        }
    }
    struct Pool {
        next: AtomicU64,
        pages: Mutex<HashMap<u64, Weak<Words>>>,
    }
    impl Pool {
        fn new() -> Self {
            Self {
                next: AtomicU64::new(0x1000),
                pages: Mutex::new(HashMap::new()),
            }
        }
        fn page(&self) -> Result<Page, &'static str> {
            let gpa = self.next.fetch_add(PAGE_SIZE, Ordering::Relaxed);
            let words = Arc::new(Words(std::array::from_fn(|_| AtomicU64::new(0))));
            self.pages.lock().insert(gpa, Arc::downgrade(&words));
            Ok(Page { words, gpa })
        }
        fn walk(&self, root: &Page, va: u64) -> Option<(u64, u64)> {
            let mut word = entry(root, ((va >> 39) & 511) as usize).load(Ordering::Acquire);
            for shift in [30, 21, 12] {
                if word & 1 == 0 {
                    return None;
                }
                let page = self.pages.lock().get(&(word & PHYSICAL))?.upgrade()?;
                word = page.0[((va >> shift) & 511) as usize].load(Ordering::Acquire);
                if shift == 21 && word & LARGE != 0 {
                    return Some((
                        (word & PHYSICAL & !(BLOCK_SIZE - 1)) | (va & (BLOCK_SIZE - 1)),
                        word,
                    ));
                }
            }
            (word & 1 != 0).then_some(((word & PHYSICAL) | (va & 4095), word))
        }
    }
    struct Ram {
        ptr: NonNull<u8>,
        gpa: u64,
        size: usize,
    }
    // SAFETY: initialized allocation exclusively exercised as metadata in these
    // tests; no byte reference, unsynchronized host writer or hardware execution.
    unsafe impl Send for Ram {}
    unsafe impl Sync for Ram {}
    unsafe impl HardwareStorage for Ram {
        fn pointer(&self) -> *mut u8 {
            self.ptr.as_ptr()
        }
        fn physical_address(&self) -> u64 {
            self.gpa
        }
        fn begin_host_access(&self) {}
        fn end_host_access(&self) {}
    }
    unsafe impl HardwareRange for Ram {
        fn len(&self) -> usize {
            self.size
        }
        fn resident_bytes(&self) -> usize {
            self.size
        }
    }
    impl Ram {
        fn new(gpa: u64, size: usize) -> Arc<Self> {
            let layout = Layout::from_size_align(size, 4096).unwrap();
            // SAFETY: nonzero valid layout, owner releases exactly this layout.
            let ptr = NonNull::new(unsafe { alloc_zeroed(layout) }).unwrap();
            Arc::new(Self { ptr, gpa, size })
        }
    }
    impl Drop for Ram {
        fn drop(&mut self) {
            unsafe {
                dealloc(
                    self.ptr.as_ptr(),
                    Layout::from_size_align(self.size, 4096).unwrap(),
                )
            };
        }
    }
    fn info(write: bool) -> HardwarePageInfo {
        HardwarePageInfo {
            permissions: if write {
                Permissions::RW
            } else {
                Permissions::R
            },
            storage_id: 1,
            backing_version: 0,
            instruction_revision: (0, 0),
            exclusive: true,
            writable: write,
        }
    }
    fn admit_write(view: &TaskMemory, va: u64) -> HardwareAdmission {
        view.mm().with_hosted_root(|root| {
            // SAFETY: these tests own the only CPU and the simulated PTE.
            unsafe {
                root.resolve_hosted(
                    &view.fault(),
                    va,
                    Access::Write,
                    |bytes| {
                        let page = Ram::new(0x1000_0000 + va, 4096);
                        if let Some(src) = bytes {
                            std::ptr::copy_nonoverlapping(src.as_ptr(), page.pointer(), src.len());
                        }
                        Ok(page)
                    },
                    |_| panic!("unexpected import"),
                )
            }
            .unwrap()
        })
    }

    #[test]
    fn failed_install_never_registers_a_writer_and_withdrawal_removes_it() {
        let pool = Pool::new();
        let tables = SharedTables::<Page>::new(36).unwrap();
        let va = BLOCK_SIZE;
        let mut memory = Memory::unprojected(1 << 26);
        // Exercise explicit slots even without a software executor.
        let pages = trames_memory::SharedAnonymousPages::default().mapping(1);
        memory
            .map_backed(va, pages, true, Permissions::RW, false)
            .unwrap();
        let view = memory.task_memory().unwrap();
        let admission = admit_write(&view, va);
        assert!(admission.write.as_ref().unwrap().needs_publication());
        assert!(matches!(
            tables.lock(va).map_4k(va, admission, || Err("allocation")),
            Err(MapError::Storage("allocation"))
        ));
        assert_eq!(tables.writer_counts(), (0, 0));
        let admission = admit_write(&view, va);
        tables
            .lock(va)
            .map_4k(va, admission, || pool.page())
            .unwrap();
        // The slot is tracked, but nothing is dirty until the CPU sets PTE.D.
        assert_eq!(tables.writer_counts(), (1, 1));
        let harvest = || {
            let mut dirty = Vec::new();
            tables.harvest_writes(&mut |address| dirty.push(address));
            dirty
        };
        let before = tables.tlb_generation();
        assert!(harvest().is_empty());
        assert_eq!(tables.tlb_generation(), before);
        {
            let guard = tables.lock(va);
            let Some(Mapping::Small { pt, .. }) = &guard.shard.chunks[&guard.key].mapping else {
                panic!("missing installed leaf");
            };
            entry(pt.as_ref(), 0).fetch_or(0x60, Ordering::Relaxed);
        }
        assert_eq!(harvest(), [va]);
        assert_eq!(tables.tlb_generation(), before + 1);
        assert!(harvest().is_empty());
        tables
            .invalidate_range(va..va + PAGE_SIZE, || pool.page())
            .unwrap();
        assert_eq!(tables.writer_counts(), (0, 0));
        assert!(harvest().is_empty());
    }

    #[test]
    fn shared_ram_uses_a_live_clock_without_dirty_chunks() {
        let pool = Pool::new();
        let tables = SharedTables::<Page>::new(36).unwrap();
        let va = BLOCK_SIZE;
        let page = trames_memory::SharedAnonymousPages::default()
            .first(1)
            .unwrap();
        let mut memory = Memory::unprojected(1 << 26);
        memory
            .map_linear(va, PAGE_SIZE, page.clone(), true, Permissions::RW, false)
            .unwrap();
        let view = memory.task_memory().unwrap();
        tables
            .lock(va)
            .map_4k(va, admit_write(&view, va), || pool.page())
            .unwrap();
        assert_eq!(tables.writer_counts(), (1, 0));
        let before = page.version();
        tables.publish_writes(view.mm()).unwrap();
        assert_ne!(page.version(), before);
        tables
            .invalidate_range(va..va + PAGE_SIZE, || pool.page())
            .unwrap();
        assert_eq!(tables.writer_counts(), (0, 0));
        let retired = page.version();
        tables.publish_writes(view.mm()).unwrap();
        assert_eq!(page.version(), retired);
    }

    // Count actual file callbacks separately from changes to the RAM clock.
    struct FilePage {
        bytes: Arc<SharedPage>,
        published: AtomicU64,
    }
    impl PageBacking for FilePage {
        fn fixed_storage(&self) -> bool {
            true
        }
        fn shared_page(&self) -> Option<Arc<SharedPage>> {
            Some(self.bytes.clone())
        }
        fn write_tracking(&self) -> WriteTracking {
            WriteTracking::File
        }
        fn linear_mapping(&self) -> bool {
            true
        }
        fn next_page(&self, _: u64) -> Result<Arc<dyn PageBacking>, MemoryError> {
            Err(MemoryError::InvalidRange)
        }
        fn check(&self, _: u64) -> Result<(), MemoryError> {
            Ok(())
        }
        fn read(&self, offset: usize, out: &mut [u8]) -> Result<(), MemoryError> {
            self.bytes.copy_read(offset, out);
            Ok(())
        }
        fn write(&self, offset: usize, bytes: &[u8]) -> Result<(), MemoryError> {
            self.bytes.copy_write(offset, bytes);
            self.publish_write(offset, bytes.len())
        }
        fn publish_write(&self, _: usize, _: usize) -> Result<(), MemoryError> {
            self.published.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        fn sync(&self) -> Result<(), MemoryError> {
            Ok(())
        }
        fn version(&self) -> u64 {
            self.published.load(Ordering::Relaxed)
        }
        fn writable(&self) -> bool {
            true
        }
    }

    #[test]
    fn live_leaf_and_directory_withdrawal_preserve_only_the_last_dirty_write() {
        for span in [2 * PAGE_SIZE, BLOCK_SIZE] {
            let pool = Pool::new();
            let tables = SharedTables::<Page>::new(36).unwrap();
            let va = BLOCK_SIZE;
            let [dirty, clean] = [(); 2].map(|_| {
                Arc::new(FilePage {
                    bytes: Arc::new(SharedPage::zero()),
                    published: AtomicU64::new(0),
                })
            });
            let mut memory = Memory::unprojected(1 << 26);
            for (at, page) in [(va, &dirty), (va + PAGE_SIZE, &clean)] {
                memory
                    .map_linear(at, PAGE_SIZE, page.clone(), true, Permissions::RW, false)
                    .unwrap();
            }
            let view = memory.task_memory().unwrap();
            for at in [va, va + PAGE_SIZE] {
                tables
                    .lock(at)
                    .map_4k(at, admit_write(&view, at), || pool.page())
                    .unwrap();
            }
            assert_eq!(tables.writer_counts(), (2, 1));
            assert_eq!((dirty.version(), clean.version()), (0, 0));
            {
                let guard = tables.lock(va);
                let Some(Mapping::Small { pt, .. }) = &guard.shard.chunks[&guard.key].mapping
                else {
                    panic!("missing leaf");
                };
                entry(pt.as_ref(), 0).fetch_or(0x60, Ordering::Relaxed);
                entry(pt.as_ref(), 1).fetch_or(0x20, Ordering::Relaxed);
            }
            assert_eq!(
                tables
                    .invalidate_range(va..va + span, || pool.page())
                    .unwrap(),
                2
            );
            assert_eq!(tables.writer_counts(), (0, 0));
            drop(view);
            memory.publish_joined().unwrap();
            assert_eq!((dirty.version(), clean.version()), (1, 0));
            memory.publish_joined().unwrap();
            assert_eq!((dirty.version(), clean.version()), (1, 0));
        }
    }

    #[test]
    fn harvest_only_tracked_dirty_leaves_and_rearm_tlb() {
        let pool = Pool::new();
        let tables = SharedTables::<Page>::new(36).unwrap();
        let base = 0x200000;
        let pt = tables
            .lock(base)
            .stage_extent(base, Ram::new(0x1000_0000, 65536), || pool.page())
            .unwrap()
            .unwrap();
        for i in 0..16 {
            assert_eq!(entry(pt.as_ref(), i).load(Ordering::Relaxed) & 0x201, 0x200);
            tables.lock(base).activate_staged(base + i as u64 * 4096);
            assert_eq!(entry(pt.as_ref(), i).load(Ordering::Relaxed) & 0x201, 1);
        }
        let mask = [3, 0, 0, 0, 0, 0, 0, 0];
        let harvest = || {
            let mut dirty = Vec::new();
            tables.harvest_dirty(std::iter::once((base, &mask)), &mut |va| dirty.push(va));
            dirty
        };
        let before = tables.tlb_generation();
        assert!(harvest().is_empty());
        assert_eq!(tables.tlb_generation(), before);
        for i in [1, 2] {
            entry(pt.as_ref(), i).fetch_or(0x60, Ordering::Relaxed);
        }
        assert_eq!(harvest(), [base + 4096]);
        assert_eq!(tables.tlb_generation(), before + 1);
        assert_eq!(entry(pt.as_ref(), 1).load(Ordering::Relaxed) & 0x60, 0x20);
        assert_eq!(entry(pt.as_ref(), 2).load(Ordering::Relaxed) & 0x60, 0x60);
        assert!(harvest().is_empty());
        entry(pt.as_ref(), 1).fetch_or(0x40, Ordering::Relaxed);
        assert_eq!(harvest(), [base + 4096]);
        assert_eq!(tables.tlb_generation(), before + 2);
    }
    #[test]
    fn extent_publishes_only_vacant_leaves_and_retires_after_ack() {
        let pool = Pool::new();
        let tables = SharedTables::<Page>::new(36).unwrap();
        let ram = Ram::new(0x1000_0000, 65536);
        let owner = Arc::downgrade(&ram);
        let va = 0x1f0000;
        let before = tables.tlb_generation();
        assert!(tables
            .lock(va)
            .map_4k_extent(va, ram.clone(), || pool.page())
            .unwrap());
        assert_eq!(tables.mapped_pages(), 16);
        assert_eq!(tables.tlb_generation(), before);
        assert!(tables.binding(va - 4096).is_none());
        for i in 0..16 {
            let at = va + i * 4096;
            assert_eq!(tables.binding(at).unwrap().physical, ram.gpa + i * 4096);
            assert!(tables.lock(at).satisfies(at, Access::Write));
            assert!(!tables.lock(at).satisfies(at, Access::Execute));
        }
        tables
            .invalidate_range(va..va + 4096, || pool.page())
            .unwrap();
        assert!(!tables
            .lock(va)
            .map_4k_extent(va, ram, || pool.page())
            .unwrap());
        assert!(tables.binding(va).is_none());
        tables
            .invalidate_range(va..va + 65536, || pool.page())
            .unwrap();
        assert!(owner.upgrade().is_some());
        // SAFETY: no native CPU uses these tables.
        unsafe {
            tables.reclaim_up_to(tables.tlb_generation());
        }
        assert!(owner.upgrade().is_none());
    }
    #[test]
    fn live_sparse_invalidation_skips_virtual_holes_and_retains_owners_until_flush() {
        let pool = Pool::new();
        let tables = SharedTables::<Page>::new(36).unwrap();
        let ram = Ram::new(0x1000_0000, 4096);
        let owner = Arc::downgrade(&ram);
        for va in [0x4000, 1 << 44] {
            tables
                .lock(va)
                .map_test_page(va, ram.clone(), info(true), || pool.page())
                .unwrap();
        }
        drop(ram);
        assert_eq!(
            tables
                .invalidate_range(0..X86_64Abi::ADDRESS_LIMIT, || -> Result<Page, &str> {
                    panic!("whole-chunk withdrawal does not allocate")
                })
                .unwrap(),
            2
        );
        assert_eq!(tables.mapped_pages(), 0);
        assert!(owner.upgrade().is_some());
        let generation = tables.tlb_generation();
        assert_eq!(
            tables
                .invalidate_range(0..X86_64Abi::ADDRESS_LIMIT, || pool.page())
                .unwrap(),
            0
        );
        assert_eq!(tables.tlb_generation(), generation);
        // SAFETY: metadata-only fake walkers; no native CPU ever used these tables.
        unsafe {
            tables.reclaim_up_to(generation);
        }
        assert!(owner.upgrade().is_none());
    }
    #[test]
    fn twenty_same_page_faults_admit_once_and_preserve_private_monitor() {
        let pool = Pool::new();
        let tables = SharedTables::<Page>::new(36).unwrap();
        let ram = Ram::new(0x1000_0000, 4096);
        let barrier = Barrier::new(20);
        let admits = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..20 {
                s.spawn(|| {
                    barrier.wait();
                    let mut chunk = tables.lock(0x400000);
                    if !chunk.satisfies(0x400000, Access::Write) {
                        admits.fetch_add(1, Ordering::Relaxed);
                        chunk
                            .map_test_page(0x400000, ram.clone(), info(true), || pool.page())
                            .unwrap();
                    }
                });
            }
        });
        assert_eq!(admits.load(Ordering::Relaxed), 1);
        assert_eq!(tables.mapped_pages(), 1);
        assert_eq!(tables.tlb_generation(), 0);
        let mut root = pool.page().unwrap();
        entry(&root, 256).store(0xa55a, Ordering::Relaxed);
        let mut version = 0;
        unsafe {
            assert!(tables.sync_root(&mut root, &mut version));
            assert!(!tables.sync_root(&mut root, &mut version));
        }
        assert_eq!(entry(&root, 256).load(Ordering::Relaxed), 0xa55a);
        assert_eq!(pool.walk(&root, 0x400123).unwrap().0, ram.gpa + 0x123);
    }
    #[test]
    fn all_sixty_four_shards_mix_large_and_small_edits_and_reclaim() {
        let tables = SharedTables::<Page>::new(36).unwrap();
        let pool = Pool::new();
        let start = Barrier::new(64);
        std::thread::scope(|scope| {
            for index in 0..64u64 {
                let tables = &tables;
                let pool = &pool;
                let start = &start;
                scope.spawn(move || {
                    let base = index * BLOCK_SIZE;
                    let ram = Ram::new(0x1_0000_0000 + base, BLOCK_SIZE as usize);
                    start.wait();
                    let mut chunk = tables.lock(base);
                    chunk.map_2m(base, ram.clone(), || pool.page()).unwrap();
                    assert_eq!(
                        chunk
                            .invalidate(base + PAGE_SIZE..base + 2 * PAGE_SIZE, || pool.page())
                            .unwrap(),
                        1
                    );
                    assert!(chunk.satisfies(base, Access::Write));
                    assert!(!chunk.satisfies(base + PAGE_SIZE, Access::Read));
                    chunk
                        .map_test_page(
                            base + PAGE_SIZE,
                            Ram::new(0x2_0000_0000 + base, 4096),
                            info(false),
                            || pool.page(),
                        )
                        .unwrap();
                    assert!(!chunk.satisfies(base + PAGE_SIZE, Access::Write));
                    chunk.map_2m(base, ram, || pool.page()).unwrap();
                    assert_eq!(
                        chunk
                            .invalidate(base..base + BLOCK_SIZE, || pool.page())
                            .unwrap(),
                        512
                    );
                });
            }
        });
        assert_eq!(tables.mapped_pages(), 0);
        assert!(tables.retired_count() >= 64 * 4);
        unsafe {
            tables.reclaim_up_to(tables.tlb_generation());
        }
        assert_eq!(tables.retired_count(), 0);
        assert!(tables
            .shards
            .iter()
            .all(|shard| shard.lock().chunks.is_empty()));
    }

    #[test]
    fn independent_shards_do_not_serialize_fault_admission() {
        let tables = SharedTables::<Page>::new(36).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let held = tables.lock(0);
        std::thread::scope(|s| {
            s.spawn(|| {
                let _other = tables.lock(BLOCK_SIZE);
                tx.send(()).unwrap();
            });
            rx.recv_timeout(Duration::from_secs(5))
                .expect("another 2 MiB shard must not wait for the held shard");
            drop(held);
        });
    }
    #[test]
    fn split_partial_unmap_and_promotion_retain_every_old_owner_until_ack() {
        let tables = SharedTables::<Page>::new(36).unwrap();
        let pool = Pool::new();
        let ram = Ram::new(0x2000_0000, BLOCK_SIZE as usize);
        let weak = Arc::downgrade(&ram);
        tables
            .lock(0)
            .map_2m(0, ram.clone(), || pool.page())
            .unwrap();
        let mut root = pool.page().unwrap();
        let mut version = 0;
        unsafe {
            tables.sync_root(&mut root, &mut version);
        }
        assert_eq!(
            tables
                .lock(4096)
                .invalidate(4096..8192, || pool.page())
                .unwrap(),
            1
        );
        assert!(pool.walk(&root, 4096).is_none());
        assert_eq!(pool.walk(&root, 8192).unwrap().0, ram.gpa + 8192);
        assert_eq!(tables.mapped_pages(), 511);
        assert!(tables.tlb_generation() > 0);
        drop(ram);
        unsafe {
            tables.reclaim_up_to(0);
        }
        assert!(weak.upgrade().is_some());
        tables
            .lock(0)
            .invalidate(0..BLOCK_SIZE, || pool.page())
            .unwrap();
        assert!(
            weak.upgrade().is_some(),
            "withdrawal must not drop hardware storage before ack"
        );
        unsafe {
            tables.reclaim_up_to(tables.tlb_generation());
        }
        assert!(weak.upgrade().is_none());
        assert!(pool.walk(&root, 8192).is_none());
        let small = Ram::new(0x1000_0000, 4096);
        let old = Arc::downgrade(&small);
        tables
            .lock(0)
            .map_test_page(0, small.clone(), info(true), || pool.page())
            .unwrap();
        drop(small);
        let large = Ram::new(0x3000_0000, BLOCK_SIZE as usize);
        tables.lock(0).map_2m(0, large, || pool.page()).unwrap();
        assert!(old.upgrade().is_some());
        unsafe {
            tables.reclaim_up_to(tables.tlb_generation());
        }
        assert!(old.upgrade().is_none());
        assert_eq!(pool.walk(&root, 0x7123).unwrap().0, 0x3000_7123);
    }
    #[test]
    fn different_mm_root_sync_clears_low_half_without_touching_high_half() {
        let a = SharedTables::<Page>::new(36).unwrap();
        let b = SharedTables::<Page>::new(36).unwrap();
        let pool = Pool::new();
        a.lock(0)
            .map_test_page(0, Ram::new(0x1000_0000, 4096), info(false), || pool.page())
            .unwrap();
        let high = 1 << 39;
        b.lock(high)
            .map_test_page(high, Ram::new(0x1000_1000, 4096), info(true), || {
                pool.page()
            })
            .unwrap();
        let mut root = pool.page().unwrap();
        entry(&root, 511).store(1234, Ordering::Relaxed);
        let mut version = 0;
        unsafe {
            a.sync_root(&mut root, &mut version);
        }
        assert!(pool.walk(&root, 0).is_some());
        version = 0;
        unsafe {
            b.sync_root(&mut root, &mut version);
        }
        assert!(pool.walk(&root, 0).is_none());
        assert!(pool.walk(&root, high).is_some());
        assert_eq!(entry(&root, 511).load(Ordering::Relaxed), 1234);
    }
    #[test]
    fn allocation_failure_is_unpublished_and_last_user_page_excludes_large_leaf() {
        let tables = SharedTables::<Page>::new(36).unwrap();
        let pool = Pool::new();
        let ram = Ram::new(0x1000_0000, 4096);
        assert!(tables
            .lock(0)
            .map_test_page(0, ram.clone(), info(false), || Err::<Page, _>(
                "out of pages"
            ))
            .is_err());
        assert_eq!(tables.mapped_pages(), 0);
        assert!(!tables.lock(0).satisfies(0, Access::Read));
        let last = X86_64Abi::ADDRESS_LIMIT - PAGE_SIZE;
        tables
            .lock(last)
            .map_test_page(last, ram, info(false), || pool.page())
            .unwrap();
        assert!(tables
            .lock(last)
            .map_2m(
                last & !(BLOCK_SIZE - 1),
                Ram::new(0x2000_0000, BLOCK_SIZE as usize),
                || pool.page()
            )
            .is_err());
        let mut root = pool.page().unwrap();
        let mut version = 0;
        unsafe {
            tables.sync_root(&mut root, &mut version);
        }
        assert!(pool.walk(&root, last).is_some());
        assert!(pool.walk(&root, X86_64Abi::ADDRESS_LIMIT).is_none());
    }
    #[test]
    fn expired_history_withdraws_holes_without_querying_each_missing_frame() {
        let tables = SharedTables::<Page>::new(36).unwrap();
        let pool = Pool::new();
        let mut memory = trames_memory::Memory::default();
        memory.map(BLOCK_SIZE, BLOCK_SIZE, Permissions::RW).unwrap();
        memory.prepare_hardware().unwrap();
        let view = memory.task_memory().unwrap();
        for i in 0..512u64 {
            let va = BLOCK_SIZE + i * PAGE_SIZE;
            // SAFETY: exclusive hardware-mode fixture, initialized retained RAM,
            // no native walker or concurrent byte actor exists in this test.
            let trames_memory::HardwareAdmission {
                owner: storage,
                info: metadata,
                ..
            } = unsafe {
                view.mm().hosted_root().resolve_hosted(
                    &view.fault(),
                    va,
                    Access::Read,
                    |_| Ok(Ram::new(0x1000_0000 + i * PAGE_SIZE, 4096)),
                    |_| panic!("anonymous import"),
                )
            }
            .unwrap();
            tables
                .lock(va)
                .map_test_page(va, storage, metadata, || pool.page())
                .unwrap();
        }
        drop(view);
        memory.publish_joined().unwrap();
        memory
            .unmap(BLOCK_SIZE + 16 * PAGE_SIZE, 480 * PAGE_SIZE)
            .unwrap();
        memory.prepare_hardware().unwrap();
        let view = memory.task_memory().unwrap();
        let stats = tables
            .sync_changes(&view.mm().hosted_root(), &TableRefresh::All, || pool.page())
            .unwrap();
        assert_eq!(stats.examined, 32);
        assert_eq!(tables.mapped_pages(), 32);
        assert!(tables.lock(BLOCK_SIZE).satisfies(BLOCK_SIZE, Access::Read));
        assert!(!tables
            .lock(BLOCK_SIZE + 16 * PAGE_SIZE)
            .satisfies(BLOCK_SIZE + 16 * PAGE_SIZE, Access::Read));
        unsafe {
            tables.reclaim_up_to(tables.tlb_generation());
        }
        assert_eq!(tables.retired_count(), 0);
    }

    #[test]
    fn permission_replacement_advances_generation_but_absent_unmap_does_not() {
        let tables = SharedTables::<Page>::new(36).unwrap();
        let pool = Pool::new();
        let ram = Ram::new(0x1000_0000, 4096);
        tables
            .lock(0)
            .map_test_page(0, ram.clone(), info(true), || pool.page())
            .unwrap();
        assert_eq!(
            tables
                .lock(0)
                .map_test_page(0, ram.clone(), info(true), || pool.page())
                .unwrap(),
            MapResult::AlreadyPresent
        );
        assert_eq!(tables.tlb_generation(), 0);
        assert_eq!(
            tables
                .lock(0)
                .map_test_page(0, ram, info(false), || pool.page())
                .unwrap(),
            MapResult::Replaced
        );
        assert_eq!(tables.tlb_generation(), 1);
        assert!(!tables.lock(0).satisfies(0, Access::Write));
        assert_eq!(
            tables
                .lock(BLOCK_SIZE)
                .invalidate(BLOCK_SIZE..BLOCK_SIZE + PAGE_SIZE, || pool.page())
                .unwrap(),
            0
        );
        assert_eq!(tables.tlb_generation(), 1);
    }
}
