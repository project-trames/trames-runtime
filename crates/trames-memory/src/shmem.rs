// SPDX-License-Identifier: GPL-3.0-or-later
//! One cold file cache and one physical owner per offset. The hardware path
//! can reach a window without constructing a software descriptor for each VA.
//! All masks below are in FILE coordinates, including after a partial mremap.
use crate::{
    hardware_writes::PageWriters,
    residency::{Account, Charge},
    writeback::FileWrites,
    JoinedWrites, MemoryError, Mm, PageBacking, SharedPage, PAGE_SIZE,
};
use alloc::sync::{Arc, Weak};
use core::sync::atomic::{
    AtomicU64, AtomicUsize,
    Ordering::{Acquire, Relaxed, Release},
};
use trames_shared::state::{Slot, WeakSet};

pub const WINDOW: u64 = 64 * PAGE_SIZE;

pub(crate) fn mask(first: usize, count: usize) -> u64 {
    debug_assert!(count != 0 && first + count <= 64);
    (u64::MAX >> (64 - count)) << first
}

/// Only file storage with the original layout reader, reverse mappings and
/// stable, directly writable bytes can opt in. Executable and private faults
/// continue through the ordinary per-page provider.
pub trait ShmemMapping: Send + Sync {
    fn file(&self) -> &trames_shared::SharedFile;
    fn writable(&self) -> bool;
    fn allocated(&self, offset: u64, count: usize) -> usize;
    fn cold_residents(&self, offset: u64) -> usize;
    fn window(&self, offset: u64) -> Result<WindowPin, MemoryError>;
    /// Called after releasing the table editor. The mask has one bit per
    /// actually dirty PTE in this file window.
    fn publish(&self, base: u64, mask: u64, first: bool, joined: &mut JoinedWrites);
}

/// Hot metadata shared by the inode, projections and every address space.
/// No page-cache handles, locks, charges or byte wrappers per untouched page.
pub struct ShmemSet {
    versions: [AtomicU64; 64],
    dirty: AtomicU64,
    // One directory entry plus its in-flight or published mapping pins.
    // Zero is terminal, even for readers of an older directory snapshot.
    pins: AtomicUsize,
    aliases: WeakSet<Alias>,
    // Last writer's VA displacement. A lookup hint only. The local mm
    // must verify its own binding, file offset, PFN and current PTE.
    pub(crate) last_va: AtomicU64,
    pub(crate) writers: PageWriters,
}
impl AsRef<PageWriters> for ShmemSet {
    fn as_ref(&self) -> &PageWriters {
        &self.writers
    }
}
impl Default for ShmemSet {
    fn default() -> Self {
        Self {
            versions: [const { AtomicU64::new(0) }; 64],
            dirty: AtomicU64::new(0),
            pins: AtomicUsize::new(1),
            aliases: Default::default(),
            last_va: AtomicU64::new(u64::MAX),
            writers: Default::default(),
        }
    }
}
/// A directory pin moves into the alias with no gap for whole-window
/// discard. Cold dirty-bit observers own the bytes, not a mapping pin.
pub struct WindowPin(Arc<ShmemSet>);
impl core::ops::Deref for WindowPin {
    type Target = Arc<ShmemSet>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl Clone for WindowPin {
    fn clone(&self) -> Self {
        let set = self.0.clone();
        set.pins.fetch_add(1, Relaxed);
        Self(set)
    }
}
impl Drop for WindowPin {
    fn drop(&mut self) {
        self.0.pins.fetch_sub(1, Relaxed);
    }
}
impl ShmemSet {
    pub fn try_pin(self: &Arc<Self>) -> Option<WindowPin> {
        // Only lifetime arbitration. The file admission orders the bytes.
        self.pins
            .try_update(Relaxed, Relaxed, |n| (n != 0).then_some(n + 1))
            .ok()?;
        Some(WindowPin(self.clone()))
    }
    pub fn try_retire(&self) -> bool {
        self.pins.compare_exchange(1, 0, Relaxed, Relaxed).is_ok()
    }
    pub fn version(&self, slot: usize) -> u64 {
        self.versions[slot].load(Relaxed)
    }
    pub fn modified(&self, mut bits: u64) {
        while bits != 0 {
            self.versions[bits.trailing_zeros() as usize].fetch_add(1, Relaxed);
            bits &= bits - 1;
        }
    }
    pub fn changed(&self, bits: u64) -> bool {
        self.modified(bits);
        self.dirty.load(Relaxed) & bits != bits && self.dirty.fetch_or(bits, Relaxed) & bits != bits
    }
    pub fn clean(&self, bits: u64) {
        self.dirty.fetch_and(!bits, Relaxed);
    }
    /// Cold cache metadata and hot hardware bindings address the same bit.
    pub fn dirty_word(&self) -> &AtomicU64 {
        &self.dirty
    }
    pub fn dirty(&self, slot: usize) -> bool {
        let bit = 1 << slot;
        self.dirty.load(Relaxed) & bit != 0
            || self.aliases.with_snapshot(|aliases| {
                aliases
                    .iter()
                    .filter_map(Weak::upgrade)
                    .any(|a| a.pending.with(|p| a.current(p.mask) & bit != 0))
            })
    }
    pub fn resident_count(&self, slot: usize) -> usize {
        self.aliases.with_snapshot(|aliases| {
            aliases
                .iter()
                .filter_map(Weak::upgrade)
                .filter(|a| a.live() & (1 << slot) != 0)
                .count()
        })
    }
    /// A byte observer that appears after the PTEs sees the existing writer
    /// clocks too. Its per-page dirty queue remains independent.
    pub fn observe(self: &Arc<Self>, page: &SharedPage) {
        page.hardware_writers
            .get_or_publish(|| Arc::new(PageWriters::watch(self)));
    }
    pub fn invalidate(&self, bits: u64) {
        self.aliases.with_snapshot(|aliases| {
            for alias in aliases.iter().filter_map(Weak::upgrade) {
                alias.stale.fetch_or(bits, Release);
                alias.release(bits);
            }
        });
        self.clean(bits);
    }
}

#[derive(Default)]
pub(crate) struct Pending {
    pub mask: u64,
    pub next: Option<Arc<Alias>>,
}
/// A list entry is also the original dirty publication target. Neither an
/// unmapped VA nor its next occupant is consulted at harvest time.
pub(crate) struct Alias {
    pub set: WindowPin,
    pub base: u64,
    pub pending: Slot<Pending>,
    pub queue: Weak<FileWrites>,
    backing: Arc<dyn PageBacking>,
    account: Arc<Account>,
    resident: AtomicU64,
    stale: AtomicU64,
}
/// Adding new RSS bits to a live window is provisional until the shard
/// publishes the longer interval. A failed pin or a competing admission
/// only refunds these bits, never the original mapping.
pub(super) struct Extension<'a> {
    alias: &'a Alias,
    bits: u64,
}
impl Extension<'_> {
    pub(super) fn commit(mut self) {
        self.bits = 0;
    }
}
impl Drop for Extension<'_> {
    fn drop(&mut self) {
        if self.bits != 0 {
            self.alias.release(self.bits);
        }
    }
}
impl Alias {
    pub(super) fn extend(
        &self,
        mm: &Mm,
        backing: &Arc<dyn PageBacking>,
        base: u64,
        bits: u64,
    ) -> Option<Extension<'_>> {
        if self.base != base
            || !Arc::ptr_eq(&self.backing, backing)
            || !Arc::ptr_eq(&self.account, &mm.account)
            || self.current(bits) != bits
        {
            return None;
        }
        // An existing interval of this VMA pins the same file window.
        // Concurrent contenders may claim a disjoint suffix or win first.
        let bytes = bits.count_ones() as usize * PAGE_SIZE as usize;
        self.account.take(bytes).ok()?;
        if self
            .resident
            .try_update(Relaxed, Relaxed, |r| (r & bits == 0).then_some(r | bits))
            .is_err()
        {
            self.account.release(bytes);
            return None;
        }
        Some(Extension { alias: self, bits })
    }
    pub fn new(
        mm: &Mm,
        backing: &Arc<dyn PageBacking>,
        set: WindowPin,
        base: u64,
        bits: u64,
    ) -> Result<Arc<Self>, MemoryError> {
        Self::reserve(
            &mm.account,
            Arc::downgrade(&mm.file_writes),
            backing,
            set,
            base,
            bits,
        )
    }
    pub fn rebind(&self, account: &Arc<Account>, bits: u64) -> Result<Arc<Self>, MemoryError> {
        Self::reserve(
            account,
            self.queue.clone(),
            &self.backing,
            self.set.clone(),
            self.base,
            bits & self.live(),
        )
    }
    pub fn owners(&self, slot: usize) -> usize {
        self.set.resident_count(slot)
            + self
                .backing
                .shmem()
                .unwrap()
                .cold_residents(self.base + slot as u64 * PAGE_SIZE)
    }
    fn reserve(
        account: &Arc<Account>,
        queue: Weak<FileWrites>,
        backing: &Arc<dyn PageBacking>,
        set: WindowPin,
        base: u64,
        bits: u64,
    ) -> Result<Arc<Self>, MemoryError> {
        let alias = crate::fork::try_arc(Self {
            set,
            base,
            pending: Default::default(),
            queue,
            backing: backing.clone(),
            account: account.clone(),
            resident: AtomicU64::new(0),
            stale: AtomicU64::new(0),
        })?;
        alias
            .account
            .take(bits.count_ones() as usize * PAGE_SIZE as usize)?;
        alias.resident.store(bits, Relaxed);
        alias.set.aliases.insert(&alias);
        Ok(alias)
    }
    pub fn live(&self) -> u64 {
        self.resident.load(Relaxed)
    }
    pub fn release(&self, bits: u64) {
        let released = self.resident.fetch_and(!bits, Relaxed) & bits;
        if released != 0 {
            self.account
                .release(released.count_ones() as usize * PAGE_SIZE as usize);
        }
    }
    // The shard's successful descriptor publication transfers a single
    // RSS bit. No allocation, charge or pressure notification under its gate.
    pub fn transfer(&self, bit: u64, charge: &Charge) {
        if self.resident.fetch_and(!bit, Relaxed) & bit != 0 {
            charge.adopt_shmem(&self.account);
        }
    }
    pub fn current(&self, bits: u64) -> u64 {
        bits & !self.stale.load(Acquire)
    }
    pub fn publication_key(&self) -> (u64, u64) {
        let (identity, _) = self.backing.mapping_events().expect("shmem mapping domain");
        (identity, self.base)
    }
    pub fn publish(&self, bits: u64, joined: &mut JoinedWrites) {
        if bits != 0 {
            let first = self.set.changed(bits);
            self.backing
                .shmem()
                .unwrap()
                .publish(self.base, bits, first, joined);
        }
    }
}
impl Drop for Alias {
    fn drop(&mut self) {
        self.release(u64::MAX);
    }
}

/// The backing provider supplies the frames; the common mm owns admission
/// and retirement. One grant always fits a single file and PTE window.
pub struct ShmemAdmission<T> {
    pub frames: T,
    pub writable: bool,
    pub count: usize,
    pub(crate) first: usize,
    pub(crate) alias: Arc<Alias>,
}
impl<T> ShmemAdmission<T> {
    /// Check the entire original file interval under the table writer,
    /// before binding a writer or installing even the first PTE.
    pub fn is_current(&self) -> bool {
        let bits = mask(self.first, self.count);
        self.alias.current(bits) == bits
    }
}
