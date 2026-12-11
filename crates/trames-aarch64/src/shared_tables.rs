// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared 4K-granule TTBR0 tables. ARMv8 BBM is intentionally separate from
//! amd64's valid-to-valid replacement (Arm ARM D5.10.1/D5.10.2).
//!
//! Only naturally aligned AtomicU64 references alias hardware walkers. New
//! children are initialized before Release publication and DSB ISHST makes the
//! stores visible to walks. Invalid descriptors are not cached. Every existing
//! translation/size replacement first breaks to zero and retains its owners.
//! Make/reclamation requires the transport's actual TLBI acknowledgement or a
//! quiesced CPU held behind mandatory preentry TLBI. No such CPU may walk this
//! root between break and its flush. There is no software byte borrow here.
use parking_lot::{Mutex, MutexGuard};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    ops::Range,
    ptr::NonNull,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};
use trames_execution::{Aarch64Abi, GuestAbi};
use trames_memory::{parallel::View, Access, HardwarePageInfo, HardwareRange, HardwareStorage};
pub const PAGE: u64 = 4096;
pub const BLOCK: u64 = 1 << 21;
const ADDRESS: u64 = 0x0000_ffff_ffff_f000;
const SHARDS: usize = 64;
const COMMON: u64 = (1 << 11) | (1 << 10) | (3 << 8); // nG, AF, inner shareable, MAIR[0]
const PXN: u64 = 1 << 53;
const UXN: u64 = 1 << 54;
/// # Safety
/// Unique stable 4K aligned control storage/GPA, initialized before use, valid
/// until Drop; no byte/non-atomic reference aliases an active walker.
pub unsafe trait TablePage: Send + Sync {
    fn physical_address(&self) -> u64;
    fn pointer(&self) -> NonNull<u64>;
}
#[derive(Debug)]
pub enum Error<E> {
    Address(u64),
    Storage(E),
    WriteOnly,
}
impl<E: std::fmt::Display> std::fmt::Display for Error<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Address(a) => write!(f, "invalid ARM table address {a:#x}"),
            Self::Storage(e) => write!(f, "ARM control page: {e}"),
            Self::WriteOnly => write!(f, "hardware write-only page"),
        }
    }
}
fn entry(page: &impl TablePage, i: usize) -> &AtomicU64 {
    assert!(i < 512);
    // SAFETY: TablePage's stable aligned control-only allocation; all software
    // accesses are atomic. No Rust &u64/byte borrow spans a table access/run.
    unsafe { &*page.pointer().as_ptr().add(i).cast::<AtomicU64>() }
}
fn zero(page: &impl TablePage) {
    for i in 0..512 {
        entry(page, i).store(0, Ordering::Relaxed);
    }
}
fn publish() {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: architectural page-table publication, not a guest data fence.
    // No nomem: compiler memory motion across the DSB is forbidden as well.
    unsafe {
        std::arch::asm!("dsb ishst", options(nostack, preserves_flags));
    }
}
fn address<E>(va: u64) -> Result<(), Error<E>> {
    if va >= Aarch64Abi::ADDRESS_LIMIT || !va.is_multiple_of(PAGE) {
        Err(Error::Address(va))
    } else {
        Ok(())
    }
}
fn physical<E>(pa: u64) -> Result<(), Error<E>> {
    if pa & !ADDRESS != 0 || pa >= 1 << 40 {
        Err(Error::Address(pa))
    } else {
        Ok(())
    }
}
fn flags<E>(info: HardwarePageInfo) -> Result<u64, Error<E>> {
    if !info.permissions.read && info.permissions.write {
        return Err(Error::WriteOnly);
    }
    let ap = if info.writable {
        1
    } else if info.permissions.read {
        3
    } else {
        2
    };
    Ok(3 | COMMON | (ap << 6) | PXN | if info.permissions.execute { 0 } else { UXN })
}
fn permits(bits: u64, access: Access) -> bool {
    match access {
        Access::Read => (bits >> 6) & 1 != 0,
        Access::Write => (bits >> 6) & 3 == 1,
        Access::Execute => bits & UXN == 0,
    }
}
struct Upper<P> {
    l1: [Option<P>; 512],
    l2: BTreeMap<u64, Arc<P>>,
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
    Large(Arc<dyn HardwareRange>),
    Small {
        pt: P,
        leaves: Box<[Option<Leaf>; 512]>,
        count: u16,
    },
}
impl<P: TablePage> Mapping<P> {
    fn count(&self) -> usize {
        match self {
            Self::Large(_) => 512,
            Self::Small { count, .. } => usize::from(*count),
        }
    }
    fn descriptor(&self) -> u64 {
        match self {
            Self::Large(p) => p.physical_address() | 1 | COMMON | (1 << 6) | PXN | UXN,
            Self::Small { pt, .. } => pt.physical_address() | 3,
        }
    }
}
struct Chunk<P> {
    directory: Arc<P>,
    mapping: Option<Mapping<P>>,
    version: Option<u64>,
    barrier: u64,
    published: bool,
}
struct Shard<P> {
    chunks: HashMap<u64, Chunk<P>>,
}
enum Retired<P> {
    Leaf(Leaf),
    Mapping(Mapping<P>),
}
struct Retirement<P> {
    generation: u64,
    key: u64,
    owners: Vec<Retired<P>>,
}
/// Lock order: shard -> cold upper -> retirement. Reclaim removes tickets under
/// retirement custody, then finalizes only those chunks with no other lock held.
pub struct Tables<P: TablePage> {
    root: P,
    upper: Mutex<Upper<P>>,
    shards: [Mutex<Shard<P>>; SHARDS],
    generation: AtomicU64,
    completed: AtomicU64,
    retired: Mutex<VecDeque<Retirement<P>>>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Map {
    Installed,
    Present,
    Flush(u64),
}
#[derive(Default)]
pub struct SyncStats {
    pub examined: usize,
    pub changed: usize,
    pub chunks: usize,
    pub code: Vec<Arc<dyn HardwareStorage>>,
}
impl std::fmt::Debug for SyncStats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncStats")
            .field("examined", &self.examined)
            .field("changed", &self.changed)
            .field("chunks", &self.chunks)
            .field("code_pages", &self.code.len())
            .finish()
    }
}
/// Retained metadata-only diagnostic snapshot, never a guest byte borrow.
pub struct Binding {
    pub owner: Arc<dyn HardwareStorage>,
    pub physical: u64,
    pub large: bool,
    pub info: Option<HardwarePageInfo>,
}
pub struct Guard<'a, P: TablePage> {
    tables: &'a Tables<P>,
    shard: MutexGuard<'a, Shard<P>>,
    key: u64,
}
impl<P: TablePage> Tables<P> {
    pub fn new<E>(mut alloc: impl FnMut() -> Result<P, E>) -> Result<Self, Error<E>> {
        let root = alloc().map_err(Error::Storage)?;
        physical(root.physical_address())?;
        zero(&root);
        Ok(Self {
            root,
            upper: Mutex::new(Upper {
                l1: std::array::from_fn(|_| None),
                l2: BTreeMap::new(),
            }),
            shards: std::array::from_fn(|_| {
                Mutex::new(Shard {
                    chunks: HashMap::new(),
                })
            }),
            generation: AtomicU64::new(0),
            completed: AtomicU64::new(0),
            retired: Mutex::new(VecDeque::new()),
        })
    }
    pub fn root(&self) -> u64 {
        self.root.physical_address()
    }
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }
    pub fn completed(&self) -> u64 {
        self.completed.load(Ordering::Acquire)
    }
    pub fn lock(&self, va: u64) -> Guard<'_, P> {
        let key = va >> 21;
        Guard {
            tables: self,
            shard: self.shards[key as usize & 63].lock(),
            key,
        }
    }
    fn directory<E>(
        &self,
        va: u64,
        alloc: &mut impl FnMut() -> Result<P, E>,
    ) -> Result<Arc<P>, Error<E>> {
        let mut upper = self.upper.lock();
        let key = va >> 30;
        if let Some(p) = upper.l2.get(&key) {
            return Ok(p.clone());
        }
        let slot = (va >> 39) as usize;
        if upper.l1[slot].is_none() {
            let p = alloc().map_err(Error::Storage)?;
            physical(p.physical_address())?;
            zero(&p);
            let pa = p.physical_address();
            upper.l1[slot] = Some(p);
            entry(&self.root, slot).store(pa | 3, Ordering::Release);
            publish();
        }
        let p = alloc().map_err(Error::Storage)?;
        physical(p.physical_address())?;
        zero(&p);
        let p = Arc::new(p);
        let pa = p.physical_address();
        upper.l2.insert(key, p.clone());
        entry(
            upper.l1[slot].as_ref().unwrap(),
            ((va >> 30) & 511) as usize,
        )
        .store(pa | 3, Ordering::Release);
        publish();
        Ok(p)
    }
    fn retire(&self, key: u64, owners: Vec<Retired<P>>) -> u64 {
        // Complete break publication before publishing its generation/request.
        publish();
        let mut retired = self.retired.lock();
        let generation = self.generation.fetch_add(1, Ordering::Release) + 1;
        retired.push_back(Retirement {
            generation,
            key,
            owners,
        });
        generation
    }
    /// # Safety
    /// Every registered CPU has completed a real full-ASID TLBI through `acked`,
    /// detached this root, or is stopped behind a mandatory preentry TLBI. The
    /// transport closes request/native-entry races using the common Requests.
    pub unsafe fn reclaim(&self, acked: u64) {
        self.completed.fetch_max(acked, Ordering::Release);
        let ready = {
            let mut queue = self.retired.lock();
            let mut ready = Vec::new();
            while queue.front().is_some_and(|r| r.generation <= acked) {
                ready.push(queue.pop_front().unwrap());
            }
            ready
        };
        for item in ready {
            let mut guard = self.lock(item.key * BLOCK);
            if let Some(chunk) = guard.shard.chunks.get_mut(&item.key) {
                if chunk.barrier <= self.completed.load(Ordering::Acquire) {
                    if let Some(mapping) = &chunk.mapping {
                        if !chunk.published {
                            entry(chunk.directory.as_ref(), (item.key & 511) as usize)
                                .store(mapping.descriptor(), Ordering::Release);
                            publish();
                            chunk.published = true;
                        }
                    } else {
                        guard.shard.chunks.remove(&item.key);
                    }
                }
            }
            drop(guard);
            // No provider/control owner drops under a shard or retirement lock.
            for owner in item.owners {
                match owner {
                    Retired::Leaf(p) => drop(p),
                    Retired::Mapping(p) => drop(p),
                }
            }
        }
    }
    pub fn invalidate<E>(
        &self,
        range: Range<u64>,
        mut alloc: impl FnMut() -> Result<P, E>,
    ) -> Result<u64, Error<E>> {
        address(range.start)?;
        if range.end > Aarch64Abi::ADDRESS_LIMIT || !range.end.is_multiple_of(PAGE) {
            return Err(Error::Address(range.end));
        }
        if range.is_empty() {
            return Ok(0);
        }
        let first = range.start >> 21;
        let last = (range.end - 1) >> 21;
        let mut generation = 0;
        if last - first < SHARDS as u64 {
            for key in first..=last {
                generation = generation.max(
                    self.lock(key * BLOCK)
                        .invalidate(range.clone(), &mut alloc)?,
                );
            }
        } else {
            for mutex in &self.shards {
                let mut shard = mutex.lock();
                let keys: Vec<_> = shard
                    .chunks
                    .keys()
                    .copied()
                    .filter(|k| *k >= first && *k <= last)
                    .collect();
                for key in keys {
                    let mut guard = Guard {
                        tables: self,
                        shard,
                        key,
                    };
                    generation = generation.max(guard.invalidate(range.clone(), &mut alloc)?);
                    shard = guard.shard;
                }
            }
        }
        Ok(generation)
    }
    /// Reconcile once per mm at the joined metadata boundary. Unchanged chunks
    /// survive expired history. Changed leaves withdraw rather than creating a
    /// second shadow cache; the first CPU faults them into this shared root.
    pub fn synchronize<E>(
        &self,
        memory: &View,
        changes: Option<&[Range<u64>]>,
        mut alloc: impl FnMut() -> Result<P, E>,
    ) -> Result<SyncStats, Error<E>> {
        let mut stats = SyncStats::default();
        for (index, mutex) in self.shards.iter().enumerate() {
            let mut shard = mutex.lock();
            let mut keys = Vec::new();
            match changes {
                None => keys.extend(shard.chunks.keys().copied()),
                Some(ranges) => {
                    for r in ranges {
                        if r.is_empty() {
                            continue;
                        }
                        let first = r.start >> 21;
                        let last = (r.end - 1) >> 21;
                        if (last - first) / (SHARDS as u64) < shard.chunks.len() as u64 {
                            let begin = first + ((index as u64).wrapping_sub(first) & 63);
                            for key in (begin..=last).step_by(SHARDS) {
                                if shard.chunks.contains_key(&key) {
                                    keys.push(key);
                                }
                            }
                        } else {
                            keys.extend(
                                shard
                                    .chunks
                                    .keys()
                                    .copied()
                                    .filter(|k| *k >= first && *k <= last),
                            );
                        }
                    }
                }
            }
            keys.sort_unstable();
            keys.dedup();
            for key in keys {
                let base = key * BLOCK;
                let chunk = shard.chunks.get_mut(&key).unwrap();
                let current = memory.hardware_mapping_chunk_version(base);
                if changes.is_none() && current.is_some() && chunk.version == current {
                    continue;
                }
                stats.chunks += 1;
                let mut removed = Vec::new();
                match chunk.mapping.as_mut() {
                    Some(Mapping::Large(owner)) => {
                        if owner.is_live()
                            && memory
                                .hardware_block_range(base)
                                .is_some_and(|p| Arc::ptr_eq(owner, &p))
                        {
                            chunk.version = current;
                            continue;
                        }
                        if changes.is_none()
                            || !owner.is_live()
                            || changes.is_some_and(|rs| {
                                rs.iter().any(|r| r.start <= base && r.end >= base + BLOCK)
                            })
                        {
                            removed.push(base..base + BLOCK);
                        } else if let Some(changes) = changes {
                            removed.extend(changes.iter().cloned());
                        }
                    }
                    Some(Mapping::Small { leaves, .. }) => {
                        for (i, leaf) in leaves.iter_mut().enumerate() {
                            let va = base + i as u64 * PAGE;
                            if changes.is_some_and(|rs| !rs.iter().any(|r| r.contains(&va))) {
                                continue;
                            }
                            let Some(old) = leaf.as_mut() else {
                                continue;
                            };
                            stats.examined += 1;
                            if let Some((storage, info)) = memory.retained_hardware_page(va) {
                                if old.live()
                                    && storage.physical_address() == old.physical()
                                    && flags::<E>(info)? == old.flags
                                {
                                    if info.permissions.execute
                                        && old.info.is_none_or(|old| {
                                            old.instruction_revision != info.instruction_revision
                                                || old.backing_version != info.backing_version
                                        })
                                    {
                                        stats.code.push(storage);
                                    }
                                    old.info = Some(info);
                                    continue;
                                }
                            }
                            removed.push(va..va + PAGE);
                        }
                    }
                    None => {}
                }
                let mut guard = Guard {
                    tables: self,
                    shard,
                    key,
                };
                for r in removed {
                    stats.changed += guard.withdraw(r, &mut alloc)?.0;
                }
                if let Some(chunk) = guard.shard.chunks.get_mut(&key) {
                    chunk.version = current;
                }
                shard = guard.shard;
            }
        }
        Ok(stats)
    }
    pub fn mapped_pages(&self) -> usize {
        self.shards
            .iter()
            .map(|s| {
                s.lock()
                    .chunks
                    .values()
                    .filter_map(|c| c.mapping.as_ref())
                    .map(Mapping::count)
                    .sum::<usize>()
            })
            .sum()
    }
    /// Diagnostic snapshot of one mapping; not used by native entry.
    pub fn binding(&self, va: u64) -> Option<(u64, bool)> {
        self.binding_details(va).map(|b| (b.physical, b.large))
    }
    pub fn binding_details(&self, va: u64) -> Option<Binding> {
        let g = self.lock(va);
        let c = g.shard.chunks.get(&g.key)?;
        match c.mapping.as_ref()? {
            Mapping::Large(p) => Some(Binding {
                owner: p.clone(),
                physical: p.physical_address() + (va & (BLOCK - 1)),
                large: true,
                info: None,
            }),
            Mapping::Small { leaves, .. } => {
                let leaf = leaves[((va >> 12) & 511) as usize].as_ref()?;
                let owner: Arc<dyn HardwareStorage> = match &leaf.backing {
                    Backing::Page(p) => p.clone(),
                    Backing::Range(p, _) => p.clone(),
                };
                Some(Binding {
                    owner,
                    physical: leaf.physical(),
                    large: false,
                    info: leaf.info,
                })
            }
        }
    }
    /// Sparse diagnostic enumeration. Backends do not call it on execution,
    /// admission, publication or mapping-edit paths.
    pub fn bindings(&self) -> Vec<(u64, Binding)> {
        let mut result = Vec::new();
        for shard in &self.shards {
            let shard = shard.lock();
            for (&key, chunk) in &shard.chunks {
                match &chunk.mapping {
                    Some(Mapping::Large(p)) => result.push((
                        key << 21,
                        Binding {
                            owner: p.clone(),
                            physical: p.physical_address(),
                            large: true,
                            info: None,
                        },
                    )),
                    Some(Mapping::Small { leaves, .. }) => {
                        for (i, leaf) in leaves.iter().enumerate() {
                            let Some(leaf) = leaf else {
                                continue;
                            };
                            let owner: Arc<dyn HardwareStorage> = match &leaf.backing {
                                Backing::Page(p) => p.clone(),
                                Backing::Range(p, _) => p.clone(),
                            };
                            result.push((
                                (key << 21) + i as u64 * PAGE,
                                Binding {
                                    owner,
                                    physical: leaf.physical(),
                                    large: false,
                                    info: leaf.info,
                                },
                            ));
                        }
                    }
                    None => {}
                }
            }
        }
        result
    }
    /// Diagnostic count of generation-retained mapping owners.
    pub fn retired_count(&self) -> usize {
        self.retired.lock().len()
    }
}
impl<P: TablePage> Guard<'_, P> {
    pub fn pending(&self) -> Option<u64> {
        self.shard
            .chunks
            .get(&self.key)
            .map(|c| c.barrier)
            .filter(|g| *g > self.tables.completed.load(Ordering::Acquire))
    }
    pub fn satisfies(&self, va: u64, access: Access) -> bool {
        self.shard
            .chunks
            .get(&self.key)
            .is_some_and(|c| c.published)
            && self.pending().is_none()
            && self.permits(va, access)
    }
    /// Logical membership during a pending BBM. The transport uses this only
    /// to retain publication tokens for unaffected writable leaves, never to
    /// admit a native fault/retry before the pending barrier completes.
    pub fn permits(&self, va: u64, access: Access) -> bool {
        assert_eq!(va >> 21, self.key);
        let Some(c) = self.shard.chunks.get(&self.key) else {
            return false;
        };
        match &c.mapping {
            Some(Mapping::Large(p)) => p.is_live() && access != Access::Execute,
            Some(Mapping::Small { leaves, .. }) => leaves[((va >> 12) & 511) as usize]
                .as_ref()
                .is_some_and(|l| l.live() && permits(l.flags, access)),
            None => false,
        }
    }
    fn chunk<E>(
        &mut self,
        alloc: &mut impl FnMut() -> Result<P, E>,
    ) -> Result<&mut Chunk<P>, Error<E>> {
        if !self.shard.chunks.contains_key(&self.key) {
            let directory = self.tables.directory(self.key * BLOCK, alloc)?;
            self.shard.chunks.insert(
                self.key,
                Chunk {
                    directory,
                    mapping: None,
                    version: None,
                    barrier: 0,
                    published: false,
                },
            );
        }
        Ok(self.shard.chunks.get_mut(&self.key).unwrap())
    }
    pub fn set_version(&mut self, version: Option<u64>) {
        if let Some(c) = self.shard.chunks.get_mut(&self.key) {
            c.version = version;
        }
    }
    pub fn map_4k<E>(
        &mut self,
        va: u64,
        storage: Arc<dyn HardwareStorage>,
        info: HardwarePageInfo,
        mut alloc: impl FnMut() -> Result<P, E>,
    ) -> Result<Map, Error<E>> {
        address(va)?;
        assert_eq!(va >> 21, self.key);
        physical(storage.physical_address())?;
        let bits = flags(info)?;
        if let Some(g) = self.pending() {
            return Ok(Map::Flush(g));
        }
        let tables = self.tables;
        let key = self.key;
        let c = self.chunk(&mut alloc)?;
        if matches!(c.mapping, Some(Mapping::Large(_))) {
            let generation = Self::split(tables, c, key, &mut alloc)?;
            return Ok(Map::Flush(generation));
        }
        if c.mapping.is_none() {
            let pt = alloc().map_err(Error::Storage)?;
            physical(pt.physical_address())?;
            zero(&pt);
            c.mapping = Some(Mapping::Small {
                pt,
                leaves: Box::new(std::array::from_fn(|_| None)),
                count: 0,
            });
        }
        let Mapping::Small { pt, leaves, count } = c.mapping.as_mut().unwrap() else {
            unreachable!()
        };
        let i = ((va >> 12) & 511) as usize;
        if let Some(old) = leaves[i].as_mut() {
            if old.physical() == storage.physical_address() && old.flags == bits {
                old.info = Some(info);
                return Ok(Map::Present);
            }
            entry(pt, i).swap(0, Ordering::AcqRel);
            let old = leaves[i].take().unwrap();
            *count -= 1;
            c.barrier = tables.retire(key, vec![Retired::Leaf(old)]);
            return Ok(Map::Flush(c.barrier));
        }
        let pa = storage.physical_address();
        leaves[i] = Some(Leaf {
            backing: Backing::Page(storage),
            info: Some(info),
            flags: bits,
        });
        *count += 1;
        entry(pt, i).store(pa | bits, Ordering::Release);
        if !c.published {
            entry(c.directory.as_ref(), (key & 511) as usize)
                .store(c.mapping.as_ref().unwrap().descriptor(), Ordering::Release);
            c.published = true;
        }
        publish();
        Ok(Map::Installed)
    }
    pub fn map_2m<E>(
        &mut self,
        va: u64,
        owner: Arc<dyn HardwareRange>,
        mut alloc: impl FnMut() -> Result<P, E>,
    ) -> Result<Map, Error<E>> {
        address(va)?;
        assert_eq!(va >> 21, self.key);
        let pa = owner.physical_address();
        physical(pa)?;
        if !va.is_multiple_of(BLOCK)
            || !pa.is_multiple_of(BLOCK)
            || owner.len() < BLOCK as usize
            || pa + BLOCK > 1 << 40
        {
            return Err(Error::Address(pa));
        }
        if let Some(g) = self.pending() {
            return Ok(Map::Flush(g));
        }
        let tables = self.tables;
        let key = self.key;
        let c = self.chunk(&mut alloc)?;
        if matches!(&c.mapping,Some(Mapping::Large(old)) if Arc::ptr_eq(old,&owner)) {
            return Ok(Map::Present);
        }
        if let Some(old) = c.mapping.take() {
            entry(c.directory.as_ref(), (key & 511) as usize).swap(0, Ordering::AcqRel);
            c.published = false;
            c.barrier = tables.retire(key, vec![Retired::Mapping(old)]);
            return Ok(Map::Flush(c.barrier));
        }
        let m = Mapping::Large(owner);
        let descriptor = m.descriptor();
        c.mapping = Some(m);
        entry(c.directory.as_ref(), (key & 511) as usize).store(descriptor, Ordering::Release);
        c.published = true;
        publish();
        Ok(Map::Installed)
    }
    fn split<E>(
        tables: &Tables<P>,
        c: &mut Chunk<P>,
        key: u64,
        alloc: &mut impl FnMut() -> Result<P, E>,
    ) -> Result<u64, Error<E>> {
        let Some(Mapping::Large(owner)) = &c.mapping else {
            return Ok(c.barrier);
        };
        let pt = alloc().map_err(Error::Storage)?;
        physical(pt.physical_address())?;
        zero(&pt);
        let bits = 3 | COMMON | (1 << 6) | PXN | UXN;
        let leaves = Box::new(std::array::from_fn(|i| {
            let offset = i * PAGE as usize;
            entry(&pt, i).store(
                (owner.physical_address() + offset as u64) | bits,
                Ordering::Relaxed,
            );
            Some(Leaf {
                backing: Backing::Range(owner.clone(), offset),
                info: None,
                flags: bits,
            })
        }));
        // The initialized PT remains unreachable until its old Block's actual
        // TLBI/quiescence proof. Never publish a valid Block->Table replacement.
        entry(c.directory.as_ref(), (key & 511) as usize).swap(0, Ordering::AcqRel);
        c.published = false;
        let old = c
            .mapping
            .replace(Mapping::Small {
                pt,
                leaves,
                count: 512,
            })
            .unwrap();
        c.barrier = tables.retire(key, vec![Retired::Mapping(old)]);
        Ok(c.barrier)
    }
    fn withdraw<E>(
        &mut self,
        range: Range<u64>,
        alloc: &mut impl FnMut() -> Result<P, E>,
    ) -> Result<(usize, u64), Error<E>> {
        let Some(c) = self.shard.chunks.get_mut(&self.key) else {
            return Ok((0, 0));
        };
        let base = self.key * BLOCK;
        let lo = range.start.max(base);
        let hi = range.end.min(base + BLOCK);
        if lo >= hi {
            return Ok((0, 0));
        }
        // Even an already-zero leaf can still have a cached predecessor while
        // another writer waits for BBM. Its edit must join that same barrier.
        let mut generation = if c.barrier > self.tables.completed.load(Ordering::Acquire) {
            c.barrier
        } else {
            0
        };
        if lo == base && hi == base + BLOCK {
            if let Some(old) = c.mapping.take() {
                let count = old.count();
                entry(c.directory.as_ref(), (self.key & 511) as usize).swap(0, Ordering::AcqRel);
                c.published = false;
                c.barrier = self.tables.retire(self.key, vec![Retired::Mapping(old)]);
                return Ok((count, c.barrier));
            }
            return Ok((0, generation));
        }
        if matches!(c.mapping, Some(Mapping::Large(_))) {
            generation = generation.max(Self::split(self.tables, c, self.key, alloc)?);
        }
        let Some(Mapping::Small { pt, leaves, count }) = c.mapping.as_mut() else {
            return Ok((0, generation));
        };
        let mut owners = Vec::new();
        let mut removed = 0;
        for va in (lo..hi).step_by(PAGE as usize) {
            let i = ((va >> 12) & 511) as usize;
            if let Some(old) = leaves[i].take() {
                entry(pt, i).swap(0, Ordering::AcqRel);
                owners.push(Retired::Leaf(old));
                *count -= 1;
                removed += 1;
            }
        }
        if removed != 0 {
            if *count == 0 {
                entry(c.directory.as_ref(), (self.key & 511) as usize).swap(0, Ordering::AcqRel);
                c.published = false;
                owners.push(Retired::Mapping(c.mapping.take().unwrap()));
            }
            c.barrier = self.tables.retire(self.key, owners);
            generation = generation.max(c.barrier);
        }
        Ok((removed, generation))
    }
    pub fn invalidate<E>(
        &mut self,
        range: Range<u64>,
        mut alloc: impl FnMut() -> Result<P, E>,
    ) -> Result<u64, Error<E>> {
        Ok(self.withdraw(range, &mut alloc)?.1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        alloc::{alloc_zeroed, dealloc, Layout},
        sync::{atomic::AtomicUsize, Barrier, Weak},
    };
    use trames_memory::Permissions;
    #[repr(C, align(4096))]
    struct Words([AtomicU64; 512]);
    struct Page {
        words: Arc<Words>,
        pa: u64,
    }
    // SAFETY: distinct stable initialized atomic control-only allocation.
    unsafe impl TablePage for Page {
        fn physical_address(&self) -> u64 {
            self.pa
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
                next: AtomicU64::new(PAGE),
                pages: Mutex::new(HashMap::new()),
            }
        }
        fn page(&self) -> Result<Page, &'static str> {
            let pa = self.next.fetch_add(PAGE, Ordering::Relaxed);
            let words = Arc::new(Words(std::array::from_fn(|_| AtomicU64::new(0))));
            self.pages.lock().insert(pa, Arc::downgrade(&words));
            Ok(Page { pa, words })
        }
        fn walk(&self, root: u64, va: u64) -> Option<(u64, u64)> {
            let mut pa = root;
            for shift in [39, 30, 21, 12] {
                let page = self.pages.lock().get(&pa)?.upgrade()?;
                let bits = page.0[((va >> shift) & 511) as usize].load(Ordering::Acquire);
                if bits & 1 == 0 {
                    return None;
                }
                if shift == 12 || bits & 3 == 1 {
                    return Some((
                        (bits & ADDRESS & !((1 << shift) - 1)) | (va & ((1 << shift) - 1)),
                        bits,
                    ));
                }
                pa = bits & ADDRESS;
            }
            None
        }
    }
    struct Ram {
        pointer: NonNull<u8>,
        pa: u64,
        length: usize,
    }
    // SAFETY: metadata-only tests never access its data concurrently; initialized
    // allocation has exactly one owner and stable geometry until final Drop.
    unsafe impl Send for Ram {}
    unsafe impl Sync for Ram {}
    unsafe impl HardwareStorage for Ram {
        fn pointer(&self) -> *mut u8 {
            self.pointer.as_ptr()
        }
        fn physical_address(&self) -> u64 {
            self.pa
        }
        fn begin_host_access(&self) {}
        fn end_host_access(&self) {}
    }
    unsafe impl HardwareRange for Ram {
        fn len(&self) -> usize {
            self.length
        }
        fn resident_bytes(&self) -> usize {
            self.length
        }
    }
    impl Ram {
        fn new(pa: u64, length: usize) -> Arc<Self> {
            let layout = Layout::from_size_align(length, PAGE as usize).unwrap();
            Arc::new(Self {
                pointer: NonNull::new(unsafe { alloc_zeroed(layout) }).unwrap(),
                pa,
                length,
            })
        }
    }
    impl Drop for Ram {
        fn drop(&mut self) {
            unsafe {
                dealloc(
                    self.pointer.as_ptr(),
                    Layout::from_size_align(self.length, PAGE as usize).unwrap(),
                )
            };
        }
    }
    fn info(permissions: Permissions) -> HardwarePageInfo {
        HardwarePageInfo {
            permissions,
            storage_id: 1,
            backing_version: 0,
            instruction_revision: (0, 0),
            exclusive: true,
            writable: permissions.write,
        }
    }
    fn reclaim(t: &Tables<Page>, generation: u64) {
        // SAFETY: fake metadata-only walkers, no native CPU can cache an entry.
        unsafe { t.reclaim(generation) };
    }
    #[test]
    fn physical_replacement_breaks_to_zero_and_retains_old_owner_until_flush() {
        let p = Pool::new();
        let t = Tables::new(|| p.page()).unwrap();
        let old = Ram::new(0x10000000, 4096);
        let weak = Arc::downgrade(&old);
        assert_eq!(
            t.lock(0x4000)
                .map_4k(0x4000, old.clone(), info(Permissions::RW), || p.page())
                .unwrap(),
            Map::Installed
        );
        drop(old);
        let new = Ram::new(0x20000000, 4096);
        let Map::Flush(g) = t
            .lock(0x4000)
            .map_4k(0x4000, new.clone(), info(Permissions::RW), || p.page())
            .unwrap()
        else {
            panic!("replacement requires BBM")
        };
        assert!(p.walk(t.root(), 0x4000).is_none());
        assert!(weak.upgrade().is_some());
        assert_eq!(
            t.lock(0x4000)
                .map_4k(0x4000, new.clone(), info(Permissions::RW), || p.page())
                .unwrap(),
            Map::Flush(g)
        );
        assert_eq!(
            t.invalidate(0x4000..0x5000, || p.page()).unwrap(),
            g,
            "already-broken edits must join the predecessor's barrier"
        );
        reclaim(&t, g);
        assert!(weak.upgrade().is_none());
        assert_eq!(
            t.lock(0x4000)
                .map_4k(0x4000, new, info(Permissions::RW), || p.page())
                .unwrap(),
            Map::Installed
        );
        assert_eq!(p.walk(t.root(), 0x4000).unwrap().0, 0x20000000);
    }
    #[test]
    fn block_split_and_promotion_never_publish_valid_to_valid_descriptors() {
        let p = Pool::new();
        let t = Tables::new(|| p.page()).unwrap();
        let ram = Ram::new(0x10000000, BLOCK as usize);
        assert_eq!(
            t.lock(BLOCK)
                .map_2m(BLOCK, ram.clone(), || p.page())
                .unwrap(),
            Map::Installed
        );
        assert_eq!(p.walk(t.root(), BLOCK + PAGE).unwrap().1 & 3, 1);
        let generation = t
            .invalidate(BLOCK + PAGE..BLOCK + 2 * PAGE, || p.page())
            .unwrap();
        assert!(
            p.walk(t.root(), BLOCK).is_none(),
            "old Block broken; prepared PT not yet published"
        );
        assert_eq!(
            t.invalidate(BLOCK + PAGE..BLOCK + 2 * PAGE, || p.page())
                .unwrap(),
            generation
        );
        reclaim(&t, generation);
        assert_eq!(p.walk(t.root(), BLOCK).unwrap().1 & 3, 3);
        assert!(p.walk(t.root(), BLOCK + PAGE).is_none());
        assert_eq!(t.mapped_pages(), 511);
        let Map::Flush(generation) = t
            .lock(BLOCK)
            .map_2m(BLOCK, ram.clone(), || p.page())
            .unwrap()
        else {
            panic!("PT->Block requires BBM")
        };
        assert!(p.walk(t.root(), BLOCK).is_none());
        reclaim(&t, generation);
        assert_eq!(
            t.lock(BLOCK).map_2m(BLOCK, ram, || p.page()).unwrap(),
            Map::Installed
        );
        assert_eq!(t.mapped_pages(), 512);
        assert_eq!(p.walk(t.root(), BLOCK + PAGE).unwrap().1 & 3, 1);
    }
    #[test]
    fn permissions_and_execute_only_are_architectural_not_a_second_policy() {
        let p = Pool::new();
        let t = Tables::new(|| p.page()).unwrap();
        let ram = Ram::new(0x10000000, 4096);
        for permissions in [
            Permissions::RW,
            Permissions::R,
            Permissions::RX,
            Permissions {
                read: false,
                write: false,
                execute: true,
            },
        ] {
            loop {
                let mapped = t
                    .lock(0x4000)
                    .map_4k(0x4000, ram.clone(), info(permissions), || p.page())
                    .unwrap();
                match mapped {
                    Map::Flush(g) => reclaim(&t, g),
                    _ => break,
                }
            }
            let g = t.lock(0x4000);
            assert_eq!(g.satisfies(0x4000, Access::Read), permissions.read);
            assert_eq!(g.satisfies(0x4000, Access::Write), permissions.write);
            assert_eq!(g.satisfies(0x4000, Access::Execute), permissions.execute);
        }
        assert!(matches!(
            t.lock(0x4000).map_4k(
                0x4000,
                ram,
                info(Permissions {
                    read: false,
                    write: true,
                    execute: false
                }),
                || p.page()
            ),
            Err(Error::WriteOnly)
        ));
    }
    #[test]
    fn twenty_same_page_faults_admit_one_owner_and_one_table_chain() {
        let p = Pool::new();
        let t = Tables::new(|| p.page()).unwrap();
        let ram = Ram::new(0x10000000, 4096);
        let barrier = Barrier::new(20);
        let admissions = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..20 {
                scope.spawn(|| {
                    barrier.wait();
                    let mut g = t.lock(0x4000);
                    if !g.satisfies(0x4000, Access::Write) {
                        assert_eq!(
                            g.map_4k(0x4000, ram.clone(), info(Permissions::RW), || p.page())
                                .unwrap(),
                            Map::Installed
                        );
                        admissions.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        });
        assert_eq!(admissions.load(Ordering::Relaxed), 1);
        assert_eq!(t.mapped_pages(), 1);
        assert_eq!(p.pages.lock().len(), 4);
        assert_eq!(t.generation(), 0);
    }
    #[test]
    fn independent_2m_shards_do_not_wait_for_an_unrelated_fault_guard() {
        let p = Pool::new();
        let t = Tables::new(|| p.page()).unwrap();
        let held = t.lock(0);
        let (sent, received) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let _other = t.lock(BLOCK);
                sent.send(()).unwrap();
            });
            let independent = received.recv_timeout(std::time::Duration::from_secs(2));
            drop(held);
            independent.unwrap();
        });
    }
    #[test]
    fn sparse_whole_mm_invalidation_keeps_ram_and_control_pages_until_ack() {
        let p = Pool::new();
        let t = Tables::new(|| p.page()).unwrap();
        let ram = Ram::new(0x10000000, 4096);
        let weak = Arc::downgrade(&ram);
        for va in [0x4000, 1 << 44] {
            t.lock(va)
                .map_4k(va, ram.clone(), info(Permissions::RW), || p.page())
                .unwrap();
        }
        drop(ram);
        let live_before = p
            .pages
            .lock()
            .values()
            .filter(|p| p.strong_count() != 0)
            .count();
        let g = t
            .invalidate(0..Aarch64Abi::ADDRESS_LIMIT, || -> Result<Page, &str> {
                panic!("whole block withdrawal allocates no PT")
            })
            .unwrap();
        assert_eq!(t.mapped_pages(), 0);
        assert!(weak.upgrade().is_some());
        assert_eq!(
            p.pages
                .lock()
                .values()
                .filter(|p| p.strong_count() != 0)
                .count(),
            live_before
        );
        assert!(t.retired_count() >= 2);
        assert_eq!(
            t.invalidate(0..Aarch64Abi::ADDRESS_LIMIT, || p.page())
                .unwrap(),
            g
        );
        reclaim(&t, g);
        assert!(weak.upgrade().is_none());
        assert_eq!(t.retired_count(), 0);
        assert_eq!(
            p.pages
                .lock()
                .values()
                .filter(|p| p.strong_count() != 0)
                .count(),
            live_before - 2,
            "upper levels monotonic, leaf PTs reclaimed"
        );
        assert_eq!(
            t.invalidate(0..Aarch64Abi::ADDRESS_LIMIT, || p.page())
                .unwrap(),
            0
        );
    }
    #[test]
    fn partial_edit_of_a_prepared_split_cannot_escape_its_original_barrier() {
        let p = Pool::new();
        let t = Tables::new(|| p.page()).unwrap();
        let ram = Ram::new(0x10000000, BLOCK as usize);
        let weak = Arc::downgrade(&ram);
        t.lock(BLOCK)
            .map_2m(BLOCK, ram.clone(), || p.page())
            .unwrap();
        drop(ram);
        let one = t.invalidate(BLOCK..BLOCK + PAGE, || p.page()).unwrap();
        let two = t
            .invalidate(BLOCK + PAGE..BLOCK + 2 * PAGE, || p.page())
            .unwrap();
        assert!(two > one);
        reclaim(&t, one);
        assert!(
            p.walk(t.root(), BLOCK + 2 * PAGE).is_none(),
            "later BBM must delay make even when an earlier flush completes"
        );
        assert!(weak.upgrade().is_some());
        reclaim(&t, two);
        assert!(p.walk(t.root(), BLOCK).is_none());
        assert!(p.walk(t.root(), BLOCK + PAGE).is_none());
        assert!(p.walk(t.root(), BLOCK + 2 * PAGE).is_some());
        let done = t.invalidate(BLOCK..2 * BLOCK, || p.page()).unwrap();
        reclaim(&t, done);
        assert!(weak.upgrade().is_none());
    }
    #[test]
    fn pending_bbm_preserves_unaffected_writable_publication_membership() {
        let p = Pool::new();
        let t = Tables::new(|| p.page()).unwrap();
        let ram = Ram::new(0x10000000, 4096);
        for va in [0x4000, 0x5000] {
            t.lock(va)
                .map_4k(va, ram.clone(), info(Permissions::RW), || p.page())
                .unwrap();
        }
        let generation = t.invalidate(0x4000..0x5000, || p.page()).unwrap();
        {
            let guard = t.lock(0x5000);
            assert!(!guard.satisfies(0x5000, Access::Write));
            assert!(guard.permits(0x5000, Access::Write));
            assert!(!guard.permits(0x4000, Access::Write));
        }
        reclaim(&t, generation);
        assert!(t.lock(0x5000).satisfies(0x5000, Access::Write));
    }
    #[test]
    fn code_publication_retains_the_canonical_host_owner_after_table_retirement() {
        use trames_memory::{parallel::Registry, Memory};
        let p = Pool::new();
        let t = Tables::new(|| p.page()).unwrap();
        let mut memory = Memory::default();
        memory.map(0x10000, PAGE, Permissions::RW).unwrap();
        memory
            .write_array(0x10000, 0x14000000u32.to_le_bytes())
            .unwrap();
        memory.protect(0x10000, PAGE, Permissions::RX).unwrap();
        memory.prepare_hardware().unwrap();
        let mut registry = Registry::default();
        registry.use_hardware();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        let (owner, info) = unsafe {
            view.export_hardware_page(0x10000, Access::Execute, |bytes| {
                let ram = Ram::new(0x10000000, PAGE as usize);
                if let Some(bytes) = bytes {
                    std::ptr::copy_nonoverlapping(bytes.as_ptr(), ram.pointer(), bytes.len());
                }
                Ok(ram as Arc<dyn HardwareStorage>)
            })
        }
        .unwrap();
        let weak = Arc::downgrade(&owner);
        let pointer = owner.pointer();
        t.lock(0x10000)
            .map_4k(0x10000, owner, info, || p.page())
            .unwrap();
        drop(view);
        memory.commit_parallel().unwrap();
        memory.protect(0x10000, PAGE, Permissions::RW).unwrap();
        memory
            .write_array(0x10000, 0xd503201fu32.to_le_bytes())
            .unwrap();
        memory.protect(0x10000, PAGE, Permissions::RX).unwrap();
        memory.prepare_hardware().unwrap();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        let stats = t.synchronize(&view, None, || p.page()).unwrap();
        assert_eq!(stats.code.len(), 1);
        assert_eq!(stats.code[0].pointer(), pointer);
        let generation = t
            .invalidate(0..Aarch64Abi::ADDRESS_LIMIT, || p.page())
            .unwrap();
        reclaim(&t, generation);
        drop(view);
        drop(memory);
        drop(registry);
        assert!(
            weak.upgrade().is_some(),
            "publication keeps the exact host alias alive"
        );
        assert_eq!(unsafe { pointer.cast::<u32>().read() }, 0xd503201f);
        drop(stats);
        assert!(weak.upgrade().is_none());
    }
}
