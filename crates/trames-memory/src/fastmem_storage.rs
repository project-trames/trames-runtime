// SPDX-License-Identifier: GPL-3.0-or-later
//! Canonical hardware bytes and revocable persistent CPU aliases. No lock or
//! byte counter is touched by generated loads/stores. Host borrows use the
//! existing HardwareStorage gate; mapping changes use the View journal.
use crate::{HardwareStorage, MemoryError, SharedMapping};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
struct Allocation {
    pointer: usize,
    len: usize,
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
}
pub struct FastmemAllocation {
    mapping: SharedMapping,
    gate: Arc<Mutex<Gate>>,
}
const SLAB: usize = 1024 * 1024;
#[derive(Default)]
struct Slots {
    occupied: [u64; 4],
}
struct Slab {
    allocation: Allocation,
    slots: Mutex<Slots>,
}
impl Slab {
    fn new() -> Result<Arc<Self>, MemoryError> {
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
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
            slots: Mutex::default(),
        }))
    }
    fn take_at(self: &Arc<Self>, offset: usize, len: usize) -> Option<Slot> {
        let mut slots = self.slots.lock().unwrap();
        let index = offset / len;
        let word = &mut slots.occupied[index / 64];
        let bit = 1 << (index % 64);
        if *word & bit != 0 {
            return None;
        }
        *word |= bit;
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
impl Drop for Slot {
    fn drop(&mut self) {
        let pointer = (self.slab.allocation.pointer + self.offset) as *mut libc::c_void;
        // No storage or alias owns this granule now. Discard its physical pages
        // without splitting the slab VMA; reused slots must start demand-zero.
        if unsafe { libc::madvise(pointer, self.len, libc::MADV_REMOVE) } != 0 {
            unsafe {
                std::ptr::write_bytes(pointer.cast::<u8>(), 0, self.len);
            }
        }
        let index = self.offset / self.len;
        self.slab.slots.lock().unwrap().occupied[index / 64] &= !(1 << (index % 64));
    }
}
impl FastmemAllocation {
    fn from_slot(slot: Slot) -> Self {
        let len = slot.len;
        let pointer = slot.slab.allocation.pointer + slot.offset;
        let mapping = unsafe { SharedMapping::from_allocation(pointer as *mut u8, len, slot) };
        Self {
            mapping,
            gate: Arc::default(),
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
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), mapping.pointer(), bytes.len());
            }
        }
        Arc::new(FastmemStorage {
            mapping,
            gate: self.gate.clone(),
        })
    }
}
/// Guest-window placement keeps adjacent aliases at adjacent file offsets even
/// when first touched in random order. COW can start a new slab for that window.
#[derive(Default)]
pub struct FastmemAllocator {
    windows: std::collections::HashMap<u64, Weak<Slab>>,
}
impl FastmemAllocator {
    pub fn clear(&mut self) {
        self.windows.clear();
    }
    pub fn allocate(&mut self, address: u64) -> Result<FastmemAllocation, MemoryError> {
        let len = crate::host_mapping_granule();
        assert!(address.is_multiple_of(len as u64));
        let window = address / SLAB as u64;
        let offset = (address % SLAB as u64) as usize;
        if let Some(slot) = self
            .windows
            .get(&window)
            .and_then(Weak::upgrade)
            .and_then(|slab| slab.take_at(offset, len))
        {
            return Ok(FastmemAllocation::from_slot(slot));
        }
        let slab = Slab::new()?;
        let slot = slab.take_at(offset, len).unwrap();
        self.windows.insert(window, Arc::downgrade(&slab));
        Ok(FastmemAllocation::from_slot(slot))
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
                    std::ptr::null_mut(),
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
        }))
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
        if !unsafe {
            crate::mmu::host::clone_alias(self.mapping.pointer().cast(), target as *mut _, len)
        } {
            return None;
        }
        let alias = Arc::new(Alias {
            target,
            len,
            writable: AtomicBool::new(writable),
            active: AtomicBool::new(false),
        });
        if !alias.protect(true) {
            alias.retire();
            return None;
        }
        gate.aliases.push(alias.clone());
        Some(Arc::new(FastmemMapping { owner, alias }))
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
            std::mem::take(&mut gate.waiters)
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
}
impl Alias {
    fn protect(&self, active: bool) -> bool {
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
        // Release the physical alias before its canonical owner, without
        // disturbing any other granule in the reservation.
        let p = unsafe {
            libc::mmap(
                self.target as *mut _,
                self.len,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        assert_eq!(
            p as usize,
            self.target,
            "fastmem binding retirement failed: {}",
            std::io::Error::last_os_error()
        );
    }
}

impl FastmemMapping {
    pub fn same_owner(&self, owner: &Arc<dyn HardwareStorage>) -> bool {
        Arc::ptr_eq(&self.owner, owner)
    }
    /// Upgrade an already checked writable mapping without temporarily
    /// revoking readers of the same canonical physical allocation.
    /// # Safety
    /// Caller revalidated write permission, COW ownership and every subpage.
    pub unsafe fn upgrade_write(&self) -> bool {
        let gate = self.owner.fastmem_storage().unwrap().gate.lock().unwrap();
        if gate.borrows != 0 || gate.software_exclusive != 0 {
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
                let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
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
        eprintln!("fastmem 256 MiB: {count} random-order canonical granules + aliases, VMA growth {growth}");
        assert!(growth < 1024, "per-page VMA growth: {growth}");
        drop(bindings);
        drop(owners);
        drop(allocations);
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
        assert!(allocator.windows.values().all(|s| s.strong_count() == 0));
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
        let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while weak.strong_count() != 0 {
            assert!(std::time::Instant::now() < until);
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
