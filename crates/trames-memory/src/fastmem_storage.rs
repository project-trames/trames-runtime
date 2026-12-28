// SPDX-License-Identifier: GPL-3.0-or-later
//! Canonical hardware bytes and revocable persistent CPU aliases. No lock or
//! byte counter is touched by generated loads/stores. Host borrows use the
//! existing HardwareStorage gate; mapping changes use the View journal.
use crate::{HardwareStorage, MemoryError, SharedMapping};
use alloc::{sync::Arc, sync::Weak};
use core::{
    cell::RefCell,
    sync::atomic::{AtomicBool, Ordering},
};
use std::sync::Mutex;
use trames_shared::prelude::*;
#[path = "fastmem_run.rs"]
mod run;
pub use run::{FastmemBlock, FastmemWrite};
pub(crate) use run::{Installation, RunStorage};
struct Allocation {
    pointer: usize,
    len: usize,
}
impl Allocation {
    // Clone outside the CPU reservation first. A read grant must be
    // read-only even at the instant mremap publishes it to other CPUs.
    fn read_mirror(&self) -> Option<Self> {
        // SAFETY: the original allocation stays live throughout the clone.
        unsafe { Self::mirror(self.pointer, self.len) }
    }

    // SAFETY: source covers a retained, aligned host allocation for len bytes.
    unsafe fn mirror(source: usize, len: usize) -> Option<Self> {
        let p = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                len,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return None;
        }
        let mirror = Allocation {
            pointer: p as usize,
            len,
        };
        // SAFETY: the new reservation is ours alone. Nothing in a CPU
        // window can access the intermediate mapping before protection.
        if !unsafe { crate::mmu::host::clone_alias(source as *mut _, p, len) }
            || unsafe { libc::mprotect(p, len, libc::PROT_READ) } != 0
        {
            return None;
        }
        Some(mirror)
    }
}
impl Drop for Allocation {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.pointer as *mut _, self.len);
        }
    }
}
#[derive(Default)]
struct Gate {
    borrows: usize,
    aliases: Vec<Arc<Alias>>,
    waiters: Vec<Weak<crate::HardwareWait>>,
    // One bit per 4 KiB logical page in this host granule. A 16 KiB binding
    // cannot resume until every subpage's software monitor has handed back.
    software_exclusive: u64,
}
impl Gate {
    fn begin_host_access(&mut self) {
        if self.borrows == 0 {
            for alias in &self.aliases {
                assert!(alias.protect(false), "fastmem page revocation failed");
            }
        }
        self.borrows += 1;
    }
}
pub struct FastmemStorage {
    mapping: SharedMapping,
    gate: Arc<Mutex<Gate>>,
    // Only allocator-owned storage has a proven contiguous source mapping.
    slab: Option<Arc<Slab>>,
}
pub struct FastmemAllocation {
    mapping: SharedMapping,
    gate: Arc<Mutex<Gate>>,
    slab: Arc<Slab>,
}
// One window matches the fastmem region. Each allocator packs four
// independently placed windows in one backing VMA, without touching pages
// in unused windows or changing the per-granule borrow/retirement gates.
const WINDOW: usize = 2 * 1024 * 1024;
const SLAB: usize = 4 * WINDOW;
#[derive(Default)]
struct Slots {
    occupied: [u64; SLAB / crate::PAGE_SIZE as usize / 64],
}
impl Slots {
    // Ranges need not start or end on a bitmap word boundary.
    fn masks(offset: usize, len: usize) -> impl Iterator<Item = (usize, u64)> {
        let g = crate::host_mapping_granule();
        let first = offset / g;
        let end = (offset + len) / g;
        (first / 64..end.div_ceil(64)).map(move |i| {
            let lo = first.saturating_sub(64 * i);
            let hi = (end - 64 * i).min(64);
            (i, (u64::MAX << lo) & (u64::MAX >> (64 - hi)))
        })
    }
}
struct Slab {
    allocation: Allocation,
    read_only: std::sync::OnceLock<Option<Allocation>>,
    slots: Mutex<Slots>,
}
impl Slab {
    fn new() -> Result<Arc<Self>, MemoryError> {
        let p = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                SLAB,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(MemoryError::Limit);
        }
        Ok(Arc::new(Self {
            allocation: Allocation {
                pointer: p as usize,
                len: SLAB,
            },
            read_only: Default::default(),
            slots: Mutex::default(),
        }))
    }
    // mremap inherits the source's protections. Never expose a speculative
    // read grant as writable, even briefly, to an already executing peer.
    // This second source view shares all bytes and faults in no new pages.
    fn read_source(&self) -> Option<usize> {
        self.read_only
            .get_or_init(|| self.allocation.read_mirror())
            .as_ref()
            .map(|alias| alias.pointer)
    }
    fn take_at(self: &Arc<Self>, offset: usize, len: usize) -> Option<Slot> {
        let mut slots = self.slots.lock().unwrap();
        if Slots::masks(offset, len).any(|(word, bits)| slots.occupied[word] & bits != 0) {
            return None;
        }
        for (word, bits) in Slots::masks(offset, len) {
            slots.occupied[word] |= bits;
        }
        Some(Slot {
            slab: self.clone(),
            offset,
            len,
        })
    }
}
struct Slot {
    slab: Arc<Slab>,
    offset: usize,
    len: usize,
}
impl Slab {
    fn discard(&self, offset: usize, len: usize) {
        let pointer = (self.allocation.pointer + offset) as *mut libc::c_void;
        // Each Slot has already lost its final canonical owner. Keep all
        // bits occupied until discard (or explicit zeroing) has completed.
        if unsafe { libc::madvise(pointer, len, libc::MADV_REMOVE) } != 0 {
            unsafe {
                core::ptr::write_bytes(pointer.cast::<u8>(), 0, len);
            }
        }
        self.unreserve(offset, len);
    }
    // Only after discard or if the slot has provably never been exposed.
    fn unreserve(&self, offset: usize, len: usize) {
        let mut slots = self.slots.lock().unwrap();
        for (word, bits) in Slots::masks(offset, len) {
            slots.occupied[word] &= !bits;
        }
    }
}
struct Discard {
    slab: Arc<Slab>,
    start: usize,
    end: usize,
}
impl Drop for Discard {
    fn drop(&mut self) {
        self.slab.discard(self.start, self.end - self.start);
    }
}
#[derive(Default)]
struct Batch {
    run: Option<Discard>,
    #[cfg(test)]
    runs: usize,
}
impl Batch {
    fn append(&mut self, slot: &Slot) {
        if let Some(run) = &mut self.run {
            if Arc::ptr_eq(&run.slab, &slot.slab) && run.end == slot.offset {
                run.end += slot.len;
                return;
            }
        }
        self.run = Some(Discard {
            slab: slot.slab.clone(),
            start: slot.offset,
            end: slot.offset + slot.len,
        });
        #[cfg(test)]
        {
            self.runs += 1;
        }
    }
}
// Only a synchronous Vec drop on this thread can collect final Slot
// releases. A live owner in another VM, an escaped handle or a hole
// cannot contribute to the run. No storage survives the scope.
trames_shared::thread_local! {
    static RECLAIM: RefCell<Option<Batch>> = const { RefCell::new(None) };
}
impl Drop for Slot {
    fn drop(&mut self) {
        if self.len == 0 {
            return; // subdivided without giving up ownership
        }
        let queued = RECLAIM
            .try_with(|current| {
                let mut current = current.borrow_mut();
                let Some(batch) = current.as_mut() else {
                    return false;
                };
                batch.append(self);
                true
            })
            .unwrap_or(false);
        if !queued {
            self.slab.discard(self.offset, self.len);
        }
    }
}
impl FastmemAllocation {
    fn from_slot(slot: Slot) -> Self {
        let len = slot.len;
        let slab = slot.slab.clone();
        let pointer = slot.slab.allocation.pointer + slot.offset;
        let mapping = unsafe { SharedMapping::from_allocation(pointer as *mut u8, len, slot) };
        Self {
            mapping,
            gate: Arc::default(),
            slab,
        }
    }
    /// # Safety
    /// This subpage is unpublished and has never been handed out by this allocation.
    pub unsafe fn page(&self, offset: usize, bytes: Option<&[u8]>) -> Arc<dyn HardwareStorage> {
        assert!(
            offset.is_multiple_of(crate::PAGE_SIZE as usize)
                && offset + crate::PAGE_SIZE as usize <= self.mapping.allocation_len()
        );
        let mapping = self.mapping.with_offset(offset).unwrap();
        if let Some(bytes) = bytes {
            assert_eq!(bytes.len(), crate::PAGE_SIZE as usize);
            unsafe {
                core::ptr::copy_nonoverlapping(bytes.as_ptr(), mapping.pointer(), bytes.len());
            }
        }
        Arc::new(FastmemStorage {
            mapping,
            gate: self.gate.clone(),
            slab: Some(self.slab.clone()),
        })
    }
}
/// Adjacent granules in a guest region use adjacent offsets even on
/// random first touch. COW starts a fresh window if its offset is busy.
#[derive(Default)]
pub struct FastmemAllocator {
    windows: trames_shared::collections::HashMap<u64, Window>,
    next: Window,
}
#[derive(Default)]
struct Window {
    slab: Weak<Slab>,
    start: usize,
}
impl FastmemAllocator {
    pub fn clear(&mut self) {
        self.windows.clear();
        self.next = Window::default();
    }
    pub fn allocate(&mut self, address: u64) -> Result<FastmemAllocation, MemoryError> {
        self.allocate_slot(address, crate::host_mapping_granule())
            .map(FastmemAllocation::from_slot)
    }
    fn allocate_slot(&mut self, address: u64, len: usize) -> Result<Slot, MemoryError> {
        let g = crate::host_mapping_granule();
        assert!(address.is_multiple_of(g as u64) && len > 0 && len.is_multiple_of(g));
        let window = address / WINDOW as u64;
        let offset = (address % WINDOW as u64) as usize;
        assert!(len <= WINDOW - offset);
        if let Some(slot) = self
            .windows
            .get(&window)
            .and_then(|w| w.slab.upgrade()?.take_at(w.start + offset, len))
        {
            return Ok(slot);
        }
        // Only the allocator reserves whole windows. No allocator retains
        // storage after its last physical owner and alias have gone away.
        let slab = match self.next.slab.upgrade() {
            Some(slab) if self.next.start < SLAB => slab,
            _ => {
                let slab = Slab::new()?;
                self.next = Window {
                    slab: Arc::downgrade(&slab),
                    start: 0,
                };
                slab
            }
        };
        let start = self.next.start;
        self.next.start += WINDOW;
        let slot = slab.take_at(start + offset, len).unwrap();
        self.windows.insert(
            window,
            Window {
                slab: self.next.slab.clone(),
                start,
            },
        );
        Ok(slot)
    }
}
impl FastmemStorage {
    /// Probe the exact non-executable alias/revoke operations once per host
    /// process. A denied Android SYS_mremap leaves the executor on checked RAM.
    pub fn available() -> bool {
        static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *AVAILABLE.get_or_init(|| {
            let Ok(slab) = Slab::new() else {
                return false;
            };
            let len = crate::host_mapping_granule();
            let target = unsafe {
                libc::mmap(
                    core::ptr::null_mut(),
                    len,
                    libc::PROT_NONE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                )
            };
            if target == libc::MAP_FAILED {
                return false;
            }
            let target = Allocation {
                pointer: target as usize,
                len,
            };
            if !unsafe {
                crate::mmu::host::clone_alias(
                    slab.allocation.pointer as *mut _,
                    target.pointer as *mut _,
                    len,
                )
            } {
                return false;
            }
            unsafe {
                let source = slab.allocation.pointer as *mut u64;
                let alias = target.pointer as *mut u64;
                source.write_volatile(0x12345678);
                if alias.read_volatile() != 0x12345678 {
                    return false;
                }
                alias.write_volatile(0xabcdef01);
                source.read_volatile() == 0xabcdef01
                    && libc::mprotect(target.pointer as *mut _, len, libc::PROT_NONE) == 0
                    && libc::mprotect(
                        target.pointer as *mut _,
                        len,
                        libc::PROT_READ | libc::PROT_WRITE,
                    ) == 0
            }
        })
    }
    /// A checked exclusive reservation must observe all stores, including other
    /// VMs aliasing this physical storage. Retire native access for its lifetime;
    /// the existing region monitor then owns this exceptional page.
    pub fn use_software_exclusives(&self) {
        let mut gate = self.gate.lock().unwrap();
        let bit = self.monitor_bit();
        if gate.software_exclusive & bit != 0 {
            return;
        }
        for alias in &gate.aliases {
            assert!(alias.protect(false), "fastmem exclusive revocation failed");
        }
        gate.software_exclusive |= bit;
    }
    fn monitor_bit(&self) -> u64 {
        let offset = self.mapping.pointer() as usize & (crate::host_mapping_granule() - 1);
        1 << (offset / crate::PAGE_SIZE as usize)
    }
    pub(crate) fn has_software_exclusives(&self) -> bool {
        self.gate.lock().unwrap().software_exclusive & self.monitor_bit() != 0
    }
    /// # Safety
    /// The caller holds this logical page's complete byte/host-borrow guard
    /// and has invalidated every previously issued software reservation token.
    pub(crate) unsafe fn resume_hardware_after_invalidation(&self) {
        self.gate.lock().unwrap().software_exclusive &= !self.monitor_bit();
    }
    /// Register under the same gate as borrow completion: no lost wakeup and
    /// one token per blocked task (HardwareWait has one scheduling subscriber).
    pub fn wait_for_access(&self) -> Option<Arc<crate::HardwareWait>> {
        let mut gate = self.gate.lock().unwrap();
        if gate.borrows == 0 {
            return None;
        }
        let wait = Arc::new(crate::HardwareWait::default());
        gate.waiters.retain(|wait| wait.strong_count() != 0);
        gate.waiters.push(Arc::downgrade(&wait));
        Some(wait)
    }
    pub fn same_allocation(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.gate, &other.gate)
    }
    pub fn import(mapping: SharedMapping) -> Result<Arc<dyn HardwareStorage>, MemoryError> {
        if !(mapping.pointer() as usize).is_multiple_of(crate::host_mapping_granule()) {
            return Err(MemoryError::BackingIo(95));
        }
        Ok(Arc::new(Self {
            mapping,
            gate: Arc::default(),
            slab: None,
        }))
    }
    /// A hint only. A candidate must still be pinned and checked by the mm.
    pub fn has_next_granule(&self) -> bool {
        let Some(slab) = &self.slab else { return false };
        let len = crate::host_mapping_granule();
        let next = (self.pointer() as usize - slab.allocation.pointer) / len + 1;
        next < SLAB / len
            && slab.slots.lock().unwrap().occupied[next / 64] & (1 << (next % 64)) != 0
    }
    fn source(&self, writable: bool) -> Option<usize> {
        let pointer = self.pointer() as usize;
        if writable {
            return Some(pointer);
        }
        let slab = self.slab.as_ref()?;
        Some(slab.read_source()? + (pointer - slab.allocation.pointer))
    }
    /// # Safety
    /// Owner is this storage; target is a host-granule-aligned reservation that
    /// outlives the binding. Every subpage in the granule shares this gate and
    /// has compatible guest permissions. The caller owns this target exclusively.
    pub unsafe fn bind(
        &self,
        owner: Arc<dyn HardwareStorage>,
        target: usize,
        writable: bool,
    ) -> Option<Arc<FastmemMapping>> {
        let mut gate = self.gate.lock().unwrap();
        if gate.borrows != 0 || gate.software_exclusive != 0 {
            return None;
        }
        let len = crate::host_mapping_granule();
        // A slab keeps a read mirror for its entire lifetime. An import
        // has no such mirror. Stage one granule only until the target
        // holds its own alias. Never change the provider's protections.
        let staged;
        let source = if !writable && self.slab.is_none() {
            // SAFETY: the import and its gate retain the complete granule.
            staged = unsafe { Allocation::mirror(self.pointer() as usize, len) }?;
            staged.pointer
        } else {
            self.source(writable)?
        };
        if !unsafe { crate::mmu::host::clone_alias(source as *mut _, target as *mut _, len) } {
            return None;
        }
        let alias = Alias::new(target, writable, self.slab.is_some() || !writable);
        if !alias.protect(true) {
            alias.retire();
            return None;
        }
        gate.aliases.push(alias.clone());
        Some(Arc::new(FastmemMapping { owner, alias }))
    }
    /// Clone a contiguous run once while keeping independent host-borrow,
    /// exclusive, write-upgrade and retirement state for each granule.
    ///
    /// # Safety
    /// As for `bind`, for every consecutive granule starting at `target`.
    /// The first page of each granule must pin that granule's complete gate.
    pub unsafe fn bind_batch(
        owners: &[Arc<dyn HardwareStorage>],
        target: usize,
        writable: bool,
    ) -> Option<Vec<Arc<FastmemMapping>>> {
        let first = owners.first()?.fastmem_storage()?;
        let slab = first.slab.as_ref()?;
        let start = first.pointer() as usize;
        let len = crate::host_mapping_granule();
        let bytes = owners.len().checked_mul(len)?;
        if !start.is_multiple_of(len) || start.checked_add(bytes)? > slab.allocation.pointer + SLAB
        {
            return None;
        }
        let mut gates = Vec::with_capacity(owners.len());
        for (i, owner) in owners.iter().enumerate() {
            let storage = owner.fastmem_storage()?;
            if !Arc::ptr_eq(slab, storage.slab.as_ref()?)
                || storage.pointer() as usize != start + i * len
            {
                return None;
            }
            gates.push((i, &storage.gate));
        }
        // Same order as retire_batch, even for disjoint VM reservations.
        gates.sort_unstable_by_key(|(_, gate)| Arc::as_ptr(gate));
        if gates.windows(2).any(|w| Arc::ptr_eq(w[0].1, w[1].1)) {
            return None;
        }
        let mut locked = Vec::with_capacity(gates.len());
        for (i, gate) in gates {
            let guard = gate.lock().unwrap();
            if guard.borrows != 0 || guard.software_exclusive != 0 {
                return None;
            }
            locked.push((i, guard));
        }
        let source = first.source(writable)?;
        if !unsafe { crate::mmu::host::clone_alias(source as *mut _, target as *mut _, bytes) } {
            return None;
        }
        let mappings: Vec<_> = owners
            .iter()
            .enumerate()
            .map(|(i, owner)| {
                Arc::new(FastmemMapping {
                    owner: owner.clone(),
                    alias: Alias::new(target + i * len, writable, true),
                })
            })
            .collect();
        for (i, mut gate) in locked {
            gate.aliases.push(mappings[i].alias.clone());
        }
        Some(mappings)
    }
}
// SAFETY: stable canonical allocation. Host borrows synchronously mprotect all
// aliases before references form. Linux's TLB shootdown completes outstanding
// accesses; native faults leave through registered recovery stubs. Reactivation
// holds this same object gate and cannot overlap an outstanding host borrow.
unsafe impl HardwareStorage for FastmemStorage {
    fn pointer(&self) -> *mut u8 {
        self.mapping.pointer()
    }
    fn physical_address(&self) -> u64 {
        self.pointer() as u64
    }
    fn fastmem_storage(&self) -> Option<&FastmemStorage> {
        Some(self)
    }
    fn shared_mapping(&self) -> Option<SharedMapping> {
        Some(self.mapping.clone())
    }
    fn begin_host_access(&self) {
        let mut gate = self.gate.lock().unwrap();
        gate.begin_host_access();
    }
    fn end_host_access(&self) {
        let mut gate = self.gate.lock().unwrap();
        gate.borrows = gate
            .borrows
            .checked_sub(1)
            .expect("balanced hardware borrow");
        let waiters = if gate.borrows == 0 {
            core::mem::take(&mut gate.waiters)
        } else {
            Vec::new()
        };
        drop(gate);
        // Scheduler callbacks can immediately re-enter this storage.
        for wait in waiters.into_iter().filter_map(|wait| wait.upgrade()) {
            wait.fire();
        }
    }
}
pub struct FastmemMapping {
    owner: Arc<dyn HardwareStorage>,
    alias: Arc<Alias>,
}
struct Alias {
    target: usize,
    len: usize,
    writable: AtomicBool,
    active: AtomicBool,
    retired: AtomicBool,
}
impl Alias {
    fn new(target: usize, writable: bool, active: bool) -> Arc<Self> {
        Arc::new(Self {
            target,
            len: crate::host_mapping_granule(),
            writable: AtomicBool::new(writable),
            active: AtomicBool::new(active),
            retired: AtomicBool::new(false),
        })
    }
    fn protect(&self, active: bool) -> bool {
        if self.retired.load(Ordering::Relaxed) {
            return !active;
        }
        if self.active.load(Ordering::Relaxed) == active {
            return true;
        }
        let prot = if active {
            libc::PROT_READ
                | if self.writable.load(Ordering::Relaxed) {
                    libc::PROT_WRITE
                } else {
                    0
                }
        } else {
            libc::PROT_NONE
        };
        if unsafe { libc::mprotect(self.target as *mut _, self.len, prot) } != 0 {
            return false;
        }
        self.active.store(active, Ordering::Relaxed);
        true
    }
    fn retire(&self) {
        if self.retired.load(Ordering::Relaxed) {
            return;
        }
        Self::retire_range(self.target, self.len);
        self.active.store(false, Ordering::Relaxed);
        self.retired.store(true, Ordering::Relaxed);
    }
    fn retire_range(target: usize, len: usize) {
        // Release the physical alias before its canonical owner, without
        // disturbing any other granule in the reservation.
        let p = unsafe {
            libc::mmap(
                target as *mut _,
                len,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        assert_eq!(
            p as usize,
            target,
            "fastmem binding retirement failed: {}",
            trames_shared::io::Error::last_os_error()
        );
    }
}

impl FastmemMapping {
    /// Release the retired handles, coalescing only consecutive final
    /// storage drops. Reclaim is independent of the alias/gate lock order.
    pub fn release_batch(mappings: Vec<Arc<Self>>) {
        if mappings.len() < 2 {
            return;
        }
        let _ = RECLAIM.try_with(|current| {
            struct Restore<'a>(&'a RefCell<Option<Batch>>, Option<Batch>);
            impl Drop for Restore<'_> {
                fn drop(&mut self) {
                    self.0.replace(self.1.take());
                }
            }
            let _restore = Restore(current, current.replace(Some(Batch::default())));
            drop(mappings);
        });
    }
    /// Retire these alias grants with one PROT_NONE replacement per contiguous
    /// target range. Retained handles cannot reactivate or later revoke a reused
    /// target. Returns the number of range mmap operations.
    pub fn retire_batch(mappings: &[Arc<Self>]) -> usize {
        let mut sorted: Vec<_> = mappings.iter().map(Arc::as_ref).collect();
        sorted.sort_unstable_by_key(|m| (m.alias.target, Arc::as_ptr(&m.alias) as usize));
        sorted.dedup_by(|a, b| Arc::ptr_eq(&a.alias, &b.alias));
        Self::retire_under_gates(mappings, || Self::retire_spans(&sorted))
    }
    /// Return a complete data window to its initial inaccessible state.
    /// Holes already belong to the reservation and need no individual edits.
    ///
    /// # Safety
    /// The caller has stopped all execution in this window and supplies all
    /// and only its outstanding aliases. There are no other page loans.
    pub unsafe fn retire_window(
        reservation: &mut super::FastmemReservation,
        mappings: &[Arc<Self>],
    ) {
        let base = reservation.base();
        let size = reservation.size();
        debug_assert!(mappings
            .iter()
            .all(|m| m.alias.target >= base && m.alias.target + m.alias.len <= base + size));
        Self::retire_under_gates(mappings, || Alias::retire_range(base, size));
    }
    fn retire_under_gates<T>(mappings: &[Arc<Self>], unmap: impl FnOnce() -> T) -> T {
        let mut gates: Vec<_> = mappings
            .iter()
            .map(|m| m.owner.fastmem_storage().unwrap().gate.clone())
            .collect();
        // The same physical granule may have several guest aliases, including
        // in other VMs. Deduplicate and use one global gate order across batches.
        gates.sort_unstable_by_key(|gate| Arc::as_ptr(gate) as usize);
        gates.dedup_by(|a, b| Arc::ptr_eq(a, b));
        let mut guards: Vec<_> = gates.iter().map(|g| g.lock().unwrap()).collect();
        let result = unmap();
        // All original gates stay locked until the physical aliases are gone.
        // A host borrower cannot miss an alias while its mmap is still pending.
        for mapping in mappings {
            mapping.alias.active.store(false, Ordering::Relaxed);
            mapping.alias.retired.store(true, Ordering::Relaxed);
        }
        for gate in &mut guards {
            gate.aliases
                .retain(|alias| !alias.retired.load(Ordering::Relaxed));
        }
        result
    }
    fn retire_spans(mappings: &[&Self]) -> usize {
        let mut span = None;
        let mut ranges = 0;
        for mapping in mappings {
            let alias = &mapping.alias;
            if alias.retired.load(Ordering::Relaxed) {
                continue;
            }
            if let Some((start, end)) = span {
                if alias.target == end {
                    span = Some((start, end + alias.len));
                    continue;
                }
                Alias::retire_range(start, end - start);
                ranges += 1;
            }
            span = Some((alias.target, alias.target + alias.len));
        }
        if let Some((start, end)) = span {
            Alias::retire_range(start, end - start);
            ranges += 1;
        }
        ranges
    }
    /// Complete one checked, page-crossing store through existing CPU
    /// grants. Retirement, software monitors and host borrows use these same
    /// gates. Neither grant can disappear between the two parts of the store.
    ///
    /// # Safety
    /// The caller holds the current mapping and write publication scope for
    /// both granules, in one reservation, and supplies disjoint host bytes.
    #[cfg(target_arch = "aarch64")]
    pub unsafe fn try_write_split(&self, last: &Self, offset: usize, bytes: &[u8]) -> bool {
        let a = &self.alias;
        let b = &last.alias;
        let Some(end) = offset.checked_add(bytes.len()) else {
            return false;
        };
        if offset >= a.len || bytes.is_empty() || bytes.len() > 64 {
            return false;
        }
        if Arc::ptr_eq(a, b) {
            if end > a.len {
                return false;
            }
        } else if a.target + a.len != b.target || end <= a.len || end > a.len + b.len {
            return false;
        }
        let first = self.owner.fastmem_storage().unwrap();
        let second = last.owner.fastmem_storage().unwrap();
        // An imported file can be truncated asynchronously. Only allocator
        // storage is guaranteed to stay accessible while holding the gates.
        if first.slab.is_none() || second.slab.is_none() {
            return false;
        }
        let mut low = &first.gate;
        let mut high = &second.gate;
        if Arc::as_ptr(low) > Arc::as_ptr(high) {
            core::mem::swap(&mut low, &mut high);
        }
        let Ok(lo) = low.try_lock() else { return false };
        if lo.borrows != 0 || lo.software_exclusive != 0 {
            return false;
        }
        let _hi = if Arc::ptr_eq(low, high) {
            None
        } else {
            let Ok(hi) = high.try_lock() else {
                return false;
            };
            if hi.borrows != 0 || hi.software_exclusive != 0 {
                return false;
            }
            Some(hi)
        };
        for alias in [a, b] {
            if !alias.active.load(Ordering::Relaxed)
                || !alias.writable.load(Ordering::Relaxed)
                || alias.retired.load(Ordering::Relaxed)
            {
                return false;
            }
        }
        // SAFETY: both resident aliases are pinned and writable for the
        // complete range. Ordinary, potentially racing guest bytes never
        // become Rust references, just as for other raw CPU writes.
        unsafe { crate::raw::copy(bytes.as_ptr(), (a.target + offset) as *mut u8, bytes.len()) };
        true
    }

    pub fn same_owner(&self, owner: &Arc<dyn HardwareStorage>) -> bool {
        Arc::ptr_eq(&self.owner, owner)
    }
    /// Upgrade an already checked writable mapping without temporarily
    /// revoking readers of the same canonical physical allocation.
    /// # Safety
    /// Caller revalidated write permission, COW ownership and every subpage.
    pub unsafe fn upgrade_write(&self) -> bool {
        let gate = self.owner.fastmem_storage().unwrap().gate.lock().unwrap();
        if self.alias.retired.load(Ordering::Relaxed)
            || gate.borrows != 0
            || gate.software_exclusive != 0
        {
            return false;
        }
        if unsafe {
            libc::mprotect(
                self.alias.target as *mut _,
                self.alias.len,
                libc::PROT_READ | libc::PROT_WRITE,
            )
        } != 0
        {
            return false;
        }
        self.alias.writable.store(true, Ordering::Relaxed);
        self.alias.active.store(true, Ordering::Relaxed);
        true
    }

    pub fn needs_reservation_handoff(&self) -> bool {
        self.owner
            .fastmem_storage()
            .unwrap()
            .gate
            .lock()
            .unwrap()
            .software_exclusive
            != 0
    }
    pub fn wait_for_access(&self) -> Option<Arc<crate::HardwareWait>> {
        self.owner.fastmem_storage().unwrap().wait_for_access()
    }
    pub fn activate(&self) -> bool {
        let gate = self.owner.fastmem_storage().unwrap().gate.lock().unwrap();
        gate.borrows == 0 && gate.software_exclusive == 0 && self.alias.protect(true)
    }
}
impl Drop for FastmemMapping {
    fn drop(&mut self) {
        if self.alias.retired.load(Ordering::Relaxed) {
            return;
        }
        let mut gate = self.owner.fastmem_storage().unwrap().gate.lock().unwrap();
        // Gate owns Alias independently of this Arc's strong count. A borrower
        // acquiring the gate before us still revokes this retiring mapping.
        self.alias.retire();
        gate.aliases
            .retain(|alias| !Arc::ptr_eq(alias, &self.alias));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[cfg(target_arch = "aarch64")]
    fn split_grants_require_both_live_writers_without_monitors_or_borrows() {
        let g = crate::host_mapping_granule();
        let arena = crate::FastmemReservation::new(33).unwrap();
        let mut allocator = FastmemAllocator::default();
        let owners: Vec<_> = (0..3)
            .map(|i| {
                let slot = allocator.allocate((i * g) as u64).unwrap();
                unsafe { slot.page(0, None) }
            })
            .collect();
        let mappings = unsafe { FastmemStorage::bind_batch(&owners, arena.base(), false) }.unwrap();
        let write = |second: usize, value: u8| unsafe {
            mappings[0].try_write_split(&mappings[second], g - 4, &[value; 12])
        };
        assert!(unsafe { mappings[0].upgrade_write() });
        assert!(!write(1, 17));
        assert!(unsafe { mappings[1].upgrade_write() });
        assert!(unsafe { mappings[2].upgrade_write() });
        assert!(!write(0, 17));
        assert!(!write(2, 17));
        let same = unsafe { mappings[0].try_write_split(&mappings[0], g - 4, &[7; 4]) };
        assert!(same);
        owners[1].begin_host_access();
        assert!(!write(1, 19));
        owners[1].end_host_access();
        assert!(!write(1, 21));
        assert_eq!(
            unsafe { ((arena.base() + g - 1) as *const u8).read_volatile() },
            7
        );
        assert!(mappings[1].activate());
        assert!(write(1, 23));
        assert_eq!(
            unsafe { ((arena.base() + g) as *const u8).read_volatile() },
            23
        );
        owners[1]
            .fastmem_storage()
            .unwrap()
            .use_software_exclusives();
        assert!(!write(1, 25));
        assert_eq!(
            unsafe { ((arena.base() + g - 1) as *const u8).read_volatile() },
            23
        );
        assert_eq!(FastmemMapping::retire_batch(&mappings), 1);
        assert!(!write(1, 29));
    }
    fn perms(at: usize) -> String {
        std::fs::read_to_string("/proc/self/maps")
            .unwrap()
            .lines()
            .find_map(|line| {
                let mut fields = line.split_whitespace();
                let (start, end) = fields.next()?.split_once('-')?;
                let range =
                    usize::from_str_radix(start, 16).ok()?..usize::from_str_radix(end, 16).ok()?;
                range
                    .contains(&at)
                    .then(|| fields.next().unwrap()[..2].to_owned())
            })
            .unwrap()
    }

    #[test]
    fn imported_read_alias_is_read_only_and_revocable_without_protecting_the_provider() {
        let g = crate::host_mapping_granule();
        let arena = crate::FastmemReservation::new(33).unwrap();
        let target = arena.base();
        let file = trames_shared::SharedFile::anonymous().unwrap();
        file.set_len(2 * g).unwrap();
        // SAFETY: the file is never truncated and access uses the import gate.
        let mapping = unsafe { SharedMapping::from_shared_file(file.map(g, g).unwrap()) };
        let owner = FastmemStorage::import(mapping).unwrap();
        let provider = owner.pointer();
        let storage = owner.fastmem_storage().unwrap();
        let bind = || unsafe { storage.bind(owner.clone(), target, false) };
        owner.begin_host_access();
        assert!(bind().is_none());
        assert_eq!(perms(target), "--");
        unsafe { provider.write_volatile(17) };
        owner.end_host_access();
        let grant = bind().unwrap();
        assert_eq!(perms(target), "r-");
        assert_eq!(perms(provider as usize), "rw");
        assert_eq!(unsafe { (target as *const u8).read_volatile() }, 17);
        owner.begin_host_access();
        assert_eq!(perms(target), "--");
        assert!(!grant.activate());
        unsafe { provider.write_volatile(53) };
        owner.end_host_access();
        assert!(grant.activate());
        assert_eq!(perms(target), "r-");
        assert_eq!(unsafe { (target as *const u8).read_volatile() }, 53);
        storage.use_software_exclusives();
        assert_eq!(perms(target), "--");
        assert!(!grant.activate());
        drop(grant);
        assert_eq!(perms(provider as usize), "rw");
    }

    #[test]
    fn an_uncloneable_import_does_not_disturb_the_cpu_window() {
        let len = crate::host_mapping_granule();
        let arena = crate::FastmemReservation::new(33).unwrap();
        let target = arena.base();
        let p = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED);
        let backing = Allocation {
            pointer: p as usize,
            len,
        };
        // SAFETY: this initialized mapping stays alive with its owner.
        let mapping = unsafe { SharedMapping::from_allocation(p.cast(), len, backing) };
        let owner = FastmemStorage::import(mapping).unwrap();
        let storage = owner.fastmem_storage().unwrap();
        assert!(unsafe { storage.bind(owner.clone(), target, false) }.is_none());
        assert_eq!(perms(target), "--");
        assert_eq!(perms(p as usize), "rw");
    }

    #[test]
    fn adjacent_aliases_preserve_independent_gates_and_access_modes() {
        let g = crate::host_mapping_granule();
        let arena = crate::FastmemReservation::new(33).unwrap();
        let mut allocator = FastmemAllocator::default();
        let owners: Vec<_> = (0..4)
            .map(|i| {
                let slot = allocator.allocate((i * g) as u64).unwrap();
                unsafe { slot.page(0, None) }
            })
            .collect();
        let target = arena.base();
        let bind = || unsafe { FastmemStorage::bind_batch(&owners, target, false) };
        owners[1].begin_host_access();
        assert!(bind().is_none());
        owners[1].end_host_access();
        assert_eq!(perms(target), "--");
        let mappings = bind().unwrap();
        assert_eq!(perms(target + g), "r-");
        assert!(unsafe { mappings[1].upgrade_write() });
        assert_eq!(perms(target + g), "rw");
        assert_eq!(perms(target), "r-");
        owners[1].begin_host_access();
        assert_eq!(perms(target + g), "--");
        assert_eq!(perms(target + 2 * g), "r-");
        assert!(!mappings[1].activate());
        owners[1].end_host_access();
        assert!(mappings[1].activate());
        assert_eq!(perms(target + g), "rw");
        assert_eq!(FastmemMapping::retire_batch(&mappings), 1);
        assert_eq!(perms(target + 2 * g), "--");
        owners[3]
            .fastmem_storage()
            .unwrap()
            .use_software_exclusives();
        assert!(bind().is_none());
        assert_eq!(perms(target), "--");
    }
    #[test]
    fn release_runs_keep_unpublished_slots_busy_and_never_discard_holes() {
        let g = crate::host_mapping_granule();
        let slab = Slab::new().unwrap();
        let slots: Vec<_> = (0..72).map(|i| slab.take_at(i * g, g).unwrap()).collect();
        let other = Slab::new().unwrap();
        let other_slot = other.take_at(72 * g, g).unwrap();
        unsafe {
            core::ptr::write_bytes(slab.allocation.pointer as *mut u8, 0xa4, 72 * g);
        }
        RECLAIM.with(|current| {
            assert!(current.replace(Some(Batch::default())).is_none());
            let mut it = slots.into_iter();
            drop(it.by_ref().take(3).collect::<Vec<_>>());
            assert!(slab.take_at(0, g).is_none());
            let live = it.next().unwrap();
            drop(it.collect::<Vec<_>>());
            drop(other_slot);
            let batch = current.take().unwrap();
            assert_eq!(batch.runs, 3);
            drop(batch);
            for i in 0..72 {
                let value = unsafe { ((slab.allocation.pointer + i * g) as *const u8).read() };
                if i == 3 {
                    assert_eq!(value, 0xa4);
                    assert!(slab.take_at(i * g, g).is_none());
                } else {
                    assert_eq!(value, 0);
                    assert!(slab.take_at(i * g, g).is_some());
                }
            }
            drop(live);
        });
    }
    #[test]
    fn retired_alias_release_does_not_reclaim_retained_owners() {
        let arena = crate::FastmemReservation::new(33).unwrap();
        let g = crate::host_mapping_granule();
        let mut allocator = FastmemAllocator::default();
        let owners: Vec<_> = (0..8)
            .map(|i| {
                let allocation = allocator.allocate((i * g) as u64).unwrap();
                unsafe { allocation.page(0, Some(&[0x42; 4096])) }
            })
            .collect();
        let live = owners[4].clone();
        let mappings = unsafe { FastmemStorage::bind_batch(&owners, arena.base(), true) }.unwrap();
        let retained = mappings[2].clone();
        let start = owners[0].pointer() as usize;
        drop(owners);
        assert_eq!(FastmemMapping::retire_batch(&mappings), 1);
        FastmemMapping::release_batch(mappings);
        assert!(RECLAIM.with(|v| v.borrow().is_none()));
        assert_eq!(unsafe { live.pointer().read() }, 0x42);
        assert_eq!(unsafe { retained.owner.pointer().read() }, 0x42);
        assert!(!retained.activate());
        for i in [0, 1, 3, 5, 6, 7] {
            let allocation = allocator.allocate((i * g) as u64).unwrap();
            let page = unsafe { allocation.page(0, None) };
            assert_eq!(page.pointer() as usize, start + i * g);
            assert_eq!(unsafe { page.pointer().read() }, 0);
        }
    }
    #[test]
    fn batched_retirement_coalesces_ranges_and_cannot_revoke_reused_targets() {
        retire_then_rebind(false);
    }
    #[test]
    fn recycled_window_rejects_retained_handles_across_gaps_and_repeated_gates() {
        retire_then_rebind(true);
    }
    fn retire_then_rebind(whole_window: bool) {
        let granule = crate::host_mapping_granule();
        let mut arena = crate::FastmemReservation::new(33).unwrap();
        let base = arena.base();
        let mut allocator = FastmemAllocator::default();
        let allocations: Vec<_> = (0..3)
            .map(|i| allocator.allocate((i * granule) as u64).unwrap())
            .collect();
        let owners: Vec<_> = allocations
            .iter()
            .map(|a| unsafe { a.page(0, None) })
            .collect();
        let bind = |owner: &Arc<dyn HardwareStorage>, index: usize| unsafe {
            owner
                .fastmem_storage()
                .unwrap()
                .bind(owner.clone(), base + index * granule, true)
                .unwrap()
        };
        // Two aliases of one storage share a gate. The gap must remain outside
        // both retired ranges, and a repeated handle must not relock its gate.
        let mappings = vec![
            bind(&owners[0], 0),
            bind(&owners[0], 1),
            bind(&owners[1], 3),
            bind(&owners[2], 4),
        ];
        let mut batch = mappings.clone();
        batch.push(mappings[0].clone());
        batch.reverse();
        if whole_window {
            // SAFETY: batch includes every alias of this test reservation.
            unsafe { FastmemMapping::retire_window(&mut arena, &batch) };
        } else {
            assert_eq!(FastmemMapping::retire_batch(&batch), 2);
        }
        assert_eq!(FastmemMapping::retire_batch(&batch), 0);
        for mapping in &mappings {
            assert!(!mapping.activate());
            assert!(!unsafe { mapping.upgrade_write() });
        }
        for owner in &owners {
            assert!(owner
                .fastmem_storage()
                .unwrap()
                .gate
                .lock()
                .unwrap()
                .aliases
                .is_empty());
        }
        let replacement_allocation = allocator.allocate(0).unwrap();
        let replacement = unsafe { replacement_allocation.page(0, None) };
        let new_mapping = bind(&replacement, 0);
        unsafe {
            replacement.pointer().cast::<u64>().write_volatile(91);
        }
        drop(batch);
        drop(mappings);
        owners[0].begin_host_access();
        assert_eq!(unsafe { (arena.base() as *const u64).read_volatile() }, 91);
        owners[0].end_host_access();
        assert!(new_mapping.activate());
    }
    #[test]
    fn concurrent_retirement_batches_order_shared_gates_across_vms() {
        let granule = crate::host_mapping_granule();
        let allocations: Vec<_> = (0..2)
            .map(|i| {
                FastmemAllocator::default()
                    .allocate((i * granule) as u64)
                    .unwrap()
            })
            .collect();
        let owners: Vec<_> = allocations
            .iter()
            .map(|a| unsafe { a.page(0, None) })
            .collect();
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let threads: Vec<_> = (0..2)
                .map(|worker| {
                    let owners = &owners;
                    let barrier = &barrier;
                    scope.spawn(move || {
                        let arena = crate::FastmemReservation::new(33).unwrap();
                        for _ in 0..100 {
                            let mappings: Vec<_> = owners
                                .iter()
                                .enumerate()
                                .map(|(i, owner)| unsafe {
                                    owner
                                        .fastmem_storage()
                                        .unwrap()
                                        .bind(
                                            owner.clone(),
                                            arena.base() + (i ^ worker) * granule,
                                            false,
                                        )
                                        .unwrap()
                                })
                                .collect();
                            barrier.wait();
                            assert_eq!(FastmemMapping::retire_batch(&mappings), 1);
                            assert!(mappings.iter().all(|mapping| !mapping.activate()));
                        }
                    })
                })
                .collect();
            for thread in threads {
                thread.join().unwrap();
            }
        });
    }
    #[test]
    fn fastmem_wait_registration_races_completion_without_losing_wakeups() {
        let allocation = FastmemAllocator::default().allocate(0).unwrap();
        let owner = unsafe { allocation.page(0, None) };
        for _ in 0..1000 {
            owner.begin_host_access();
            let peer = owner.clone();
            let end = std::thread::spawn(move || peer.end_host_access());
            let wait = owner.fastmem_storage().unwrap().wait_for_access();
            end.join().unwrap();
            if let Some(wait) = wait {
                let calls = Arc::new(core::sync::atomic::AtomicUsize::new(0));
                let called = calls.clone();
                wait.subscribe(move || {
                    called.fetch_add(1, Ordering::Relaxed);
                });
                assert!(wait.ready());
                assert_eq!(calls.load(Ordering::Relaxed), 1);
            }
        }
        owner.begin_host_access();
        owner.begin_host_access();
        let wait = owner.fastmem_storage().unwrap().wait_for_access().unwrap();
        let cancelled = owner.fastmem_storage().unwrap().wait_for_access().unwrap();
        drop(cancelled);
        let peer = owner.clone();
        wait.subscribe(move || {
            assert!(peer.fastmem_storage().unwrap().wait_for_access().is_none())
        });
        owner.end_host_access();
        assert!(!wait.ready());
        owner.end_host_access();
        assert!(wait.ready());
    }
    fn map_count() -> usize {
        std::fs::read_to_string("/proc/self/maps")
            .unwrap()
            .lines()
            .count()
    }
    #[test]
    fn fastmem_slabs_keep_256_mib_source_and_alias_vmas_bounded() {
        let granule = crate::host_mapping_granule();
        let count = 256 * 1024 * 1024 / granule;
        let arena = crate::FastmemReservation::new(33).unwrap();
        let before = map_count();
        let mut allocator = FastmemAllocator::default();
        let order: Vec<_> = (0..count).map(|i| (i * 40503) % count).collect();
        let allocations: Vec<_> = order
            .iter()
            .map(|&i| allocator.allocate((i * granule) as u64).unwrap())
            .collect();
        let owners: Vec<_> = allocations
            .iter()
            .map(|a| unsafe { a.page(0, None) })
            .collect();
        let bindings: Vec<_> = owners
            .iter()
            .enumerate()
            .map(|(i, owner)| unsafe {
                owner
                    .fastmem_storage()
                    .unwrap()
                    .bind(owner.clone(), arena.base() + order[i] * granule, true)
                    .unwrap()
            })
            .collect();
        let growth = map_count().saturating_sub(before);
        trames_shared::eprintln!("fastmem 256 MiB: {count} random-order canonical granules + aliases, VMA growth {growth}");
        assert!(growth < 1024, "per-page VMA growth: {growth}");
        drop(bindings);
        drop(owners);
        drop(allocations);
    }
    #[test]
    fn region_windows_pack_sparse_granules_without_sharing_their_storage() {
        let mut allocator = FastmemAllocator::default();
        let granule = crate::host_mapping_granule();
        let stride = 64 * WINDOW;
        // Same region shard, far apart in the guest address space.
        let owners: Vec<_> = (0..5)
            .map(|n| {
                allocator
                    .allocate((n * stride + WINDOW - granule) as u64)
                    .unwrap()
            })
            .collect();
        let first = &owners[0].slab;
        assert!(owners[..4].iter().all(|o| Arc::ptr_eq(&o.slab, first)));
        assert!(!Arc::ptr_eq(&owners[4].slab, first));
        assert_eq!(
            first
                .slots
                .lock()
                .unwrap()
                .occupied
                .iter()
                .map(|word| word.count_ones())
                .sum::<u32>(),
            4
        );
        for (i, owner) in owners[..4].iter().enumerate() {
            let page = unsafe { owner.page(0, None) };
            assert_eq!(
                page.pointer() as usize,
                first.allocation.pointer + (i + 1) * WINDOW - granule
            );
            unsafe {
                page.pointer().write_volatile((i + 1) as u8);
            }
        }
        // Same guest offset, still owned by a different VM after a fork.
        let replacement = allocator.allocate((WINDOW - granule) as u64).unwrap();
        let fresh = unsafe { replacement.page(0, None) };
        assert_eq!(unsafe { fresh.pointer().read_volatile() }, 0);
        for (i, owner) in owners[..4].iter().enumerate() {
            assert_eq!(
                unsafe { owner.mapping.pointer().read_volatile() },
                (i + 1) as u8
            );
        }
        allocator.clear();
        assert!(allocator.next.slab.upgrade().is_none());
        assert!(allocator.windows.is_empty());
    }
    #[test]
    fn fastmem_slab_reuses_zeroed_granules_without_retaining_dead_storage() {
        let mut allocator = FastmemAllocator::default();
        let allocation = allocator.allocate(0).unwrap();
        let keep_slab = allocator
            .allocate(crate::host_mapping_granule() as u64)
            .unwrap();
        let storage = unsafe { allocation.page(0, None) };
        let pointer = storage.pointer();
        unsafe {
            pointer.write(0xff);
        }
        drop(storage);
        drop(allocation);
        let reused = allocator.allocate(0).unwrap();
        let storage = unsafe { reused.page(0, None) };
        assert_eq!(storage.pointer(), pointer);
        assert_eq!(unsafe { pointer.read() }, 0);
        drop(storage);
        drop(reused);
        drop(keep_slab);
        assert!(allocator
            .windows
            .values()
            .all(|w| w.slab.strong_count() == 0));
    }
    #[test]
    fn fastmem_host_borrow_revokes_alias_whose_last_arc_is_in_drop() {
        let allocation = FastmemAllocator::default().allocate(0).unwrap();
        let storage = unsafe { allocation.page(0, None) };
        let arena = crate::FastmemReservation::new(33).unwrap();
        let mapping = unsafe {
            storage
                .fastmem_storage()
                .unwrap()
                .bind(storage.clone(), arena.base(), true)
                .unwrap()
        };
        let weak = Arc::downgrade(&mapping);
        // Hold the original gate before Arc's strong count reaches zero. Drop
        // must wait, while a borrower still sees an independently owned Alias.
        let mut gate = storage.fastmem_storage().unwrap().gate.lock().unwrap();
        let worker = std::thread::spawn(move || drop(mapping));
        let until = trames_shared::time::Instant::now() + core::time::Duration::from_secs(2);
        while weak.strong_count() != 0 {
            assert!(trames_shared::time::Instant::now() < until);
            std::thread::yield_now();
        }
        assert!(weak.upgrade().is_none());
        assert_eq!(gate.aliases.len(), 1);
        gate.begin_host_access();
        assert!(!gate.aliases[0].active.load(Ordering::Relaxed));
        drop(gate);
        worker.join().unwrap();
        storage.end_host_access();
        assert!(storage
            .fastmem_storage()
            .unwrap()
            .gate
            .lock()
            .unwrap()
            .aliases
            .is_empty());
    }
}
