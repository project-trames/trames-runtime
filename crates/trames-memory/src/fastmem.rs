// SPDX-License-Identifier: GPL-3.0-or-later
//! Non-executable fastmem VA and compact, signal-safe generated-code recovery.
//! Physical page ownership remains in CpuMemory; this module never grants RAM.
use std::{
    ptr::NonNull,
    sync::atomic::{AtomicPtr, AtomicUsize, Ordering},
};

#[path = "fastmem_storage.rs"]
mod storage;
pub use storage::{FastmemAllocation, FastmemAllocator, FastmemMapping, FastmemStorage};

const GUARD: usize = 65536;
const BUDGET: usize = 128 * 1024 * 1024 * 1024;
static USED: AtomicUsize = AtomicUsize::new(0);

pub struct FastmemReservation {
    pointer: NonNull<u8>,
    length: usize,
    granule: usize,
    _registration: crate::mmu::NativeDataRange,
}
// SAFETY: ownership of the reserved VA and registration may move between
// threads. Mutations still require &mut self; access to projected bytes follows
// the retained HardwareStorage protocol, not Rust references to this object.
unsafe impl Send for FastmemReservation {}
impl FastmemReservation {
    /// Reserve inaccessible VA only. Standard Android starts at 16GiB; callers
    /// may request 8GiB or 32GiB. The shared budget includes both guard regions.
    pub fn new(bits: u8) -> std::io::Result<Self> {
        if !(33..=35).contains(&bits) {
            return Err(std::io::Error::other("unsupported fastmem geometry"));
        }
        let size = 1usize << bits;
        let length = size + 2 * GUARD;
        let reserved = length + size;
        USED.try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
            used.checked_add(reserved).filter(|&n| n <= BUDGET)
        })
        .map_err(|_| std::io::Error::other("fastmem VA budget"))?;
        let raw = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                reserved,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        if raw == libc::MAP_FAILED {
            USED.fetch_sub(reserved, Ordering::Relaxed);
            return Err(std::io::Error::last_os_error());
        }
        // Align membase to its full power-of-two extent. The low address bits
        // can then be inserted into a known arena pointer with one BFXIL; upper
        // guest bits are still checked before every new base is used.
        let base = (raw as usize + GUARD).next_multiple_of(size);
        let start = base - GUARD;
        let prefix = start - raw as usize;
        let suffix = reserved - prefix - length;
        unsafe {
            if prefix != 0 {
                libc::munmap(raw, prefix);
            }
            if suffix != 0 {
                libc::munmap((start + length) as *mut _, suffix);
            }
        }
        USED.fetch_sub(size, Ordering::Relaxed);
        let raw = start as *mut libc::c_void;
        let Some(registration) = crate::mmu::NativeDataRange::new(raw as usize, length) else {
            unsafe {
                libc::munmap(raw, length);
            }
            USED.fetch_sub(length, Ordering::Relaxed);
            return Err(std::io::Error::other("fastmem signal registration"));
        };
        Ok(Self {
            pointer: NonNull::new(raw.cast()).expect("non-null mmap"),
            length,
            granule: crate::host_mapping_granule(),
            _registration: registration,
        })
    }
    pub fn base(&self) -> usize {
        self.pointer.as_ptr() as usize + GUARD
    }
    pub fn size(&self) -> usize {
        self.length - 2 * GUARD
    }
    /// # Safety
    /// Source is a protected CpuMemory export for the complete host granule,
    /// with uniform readable permissions and a write grant if writable=true.
    /// Retain every original page loan until revoke or reservation destruction.
    /// No execution/host byte borrow may race replacement of this alias.
    pub unsafe fn project(&mut self, guest: u64, source: usize, writable: bool) -> bool {
        if guest >= self.size() as u64
            || !(guest as usize).is_multiple_of(self.granule)
            || !source.is_multiple_of(self.granule)
        {
            return false;
        }
        let target = (self.base() + guest as usize) as *mut libc::c_void;
        if !unsafe { crate::mmu::host::clone_alias(source as *mut _, target, self.granule) } {
            return false;
        }
        if unsafe {
            libc::mprotect(
                target,
                self.granule,
                libc::PROT_READ | if writable { libc::PROT_WRITE } else { 0 },
            )
        } == 0
        {
            return true;
        }
        // The caller must revoke/drop on failure, before any native execution.
        false
    }
    /// Replace an alias with PROT_NONE and release its physical reference.
    /// Failure requires dropping the reservation before releasing its loans.
    pub fn revoke(&mut self, guest: u64) -> bool {
        if guest >= self.size() as u64 || !(guest as usize).is_multiple_of(self.granule) {
            return false;
        }
        let target = (self.base() + guest as usize) as *mut libc::c_void;
        unsafe {
            libc::mmap(
                target,
                self.granule,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED | libc::MAP_NORESERVE,
                -1,
                0,
            ) == target
        }
    }
}
impl Drop for FastmemReservation {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.pointer.as_ptr().cast(), self.length);
        }
        USED.fetch_sub(self.length, Ordering::Relaxed);
    }
}

/// Both offsets are relative to the immutable publication's RX start. One
/// publication may pack many blocks into each host page.
#[derive(Clone, Copy)]
pub struct FastmemFault {
    pub instruction: u32,
    pub recovery: u32,
}
struct Table {
    start: usize,
    length: usize,
    sites: Box<[FastmemFault]>,
}
struct Slot {
    page: AtomicUsize,
    table: AtomicPtr<Table>,
}
const SLOTS: usize = 16384;
static TABLES: [Slot; SLOTS] = [const {
    Slot {
        page: AtomicUsize::new(0),
        table: AtomicPtr::new(std::ptr::null_mut()),
    }
}; SLOTS];
static PROBE: AtomicUsize = AtomicUsize::new(0);
// Written before publishing any table; the host granule is process-invariant.
// The signal handler must not call sysconf or initialize a lazy runtime value.
static CODE_GRANULE: AtomicUsize = AtomicUsize::new(4096);
fn bucket(page: usize, granule: usize) -> usize {
    (page / granule).wrapping_mul(0x9e3779b97f4a7c15) & (SLOTS - 1)
}

pub struct FastmemCode {
    slots: Vec<usize>,
    _table: Box<Table>,
}
// SAFETY: publication is atomic, metadata immutable. The unsafe registration
// contract requires each native entry to pin the owning token until return.
unsafe impl Send for FastmemCode {}
unsafe impl Sync for FastmemCode {}
impl FastmemCode {
    /// # Safety
    /// Sites are exact faulting memory instructions and recovery stubs in this
    /// live immutable, whole-host-page code range. All blocks sharing a page
    /// have one publication owner and this one token; no overlapping table may
    /// be registered. Every executing thread retains that owner (Arc<Block>).
    /// Drop only after all executions return, before unmapping or reusing RX VA.
    pub unsafe fn register(
        start: usize,
        length: usize,
        sites: &[FastmemFault],
    ) -> std::io::Result<Self> {
        let granule = crate::host_mapping_granule();
        if start < granule
            || !start.is_multiple_of(granule)
            || length == 0
            || !length.is_multiple_of(granule)
            || length > u32::MAX as usize
            || start.checked_add(length).is_none()
            || sites.iter().any(|s| {
                s.instruction as usize >= length
                    || s.recovery as usize >= length
                    || s.instruction % 4 != 0
                    || s.recovery % 4 != 0
            })
            || sites
                .windows(2)
                .any(|s| s[0].instruction >= s[1].instruction)
        {
            return Err(std::io::Error::other("invalid fastmem recovery table"));
        }
        let mut result = Self {
            slots: Vec::new(),
            _table: Box::new(Table {
                start,
                length,
                sites: sites.into(),
            }),
        };
        let table = &mut *result._table as *mut Table;
        CODE_GRANULE.store(granule, Ordering::Relaxed);
        let mut previous = None;
        // Register only pages containing fault sites, once per real host page;
        // a 16KiB page no longer consumes four slots, nor one table per block.
        for site in sites {
            let page = (start + site.instruction as usize) & !(granule - 1);
            if previous == Some(page) {
                continue;
            }
            previous = Some(page);
            let first = bucket(page, granule);
            let Some((probe, slot)) =
                (0..SLOTS)
                    .map(|n| (n, (first + n) & (SLOTS - 1)))
                    .find(|&(_, slot)| {
                        TABLES[slot]
                            .page
                            .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
                            .is_ok()
                    })
            else {
                return Err(std::io::Error::other("fastmem code registry full"));
            };
            result.slots.push(slot);
            TABLES[slot].table.store(table, Ordering::Relaxed);
            PROBE.fetch_max(probe + 1, Ordering::Release);
            TABLES[slot].page.store(page, Ordering::Release);
        }
        Ok(result)
    }
}
impl Drop for FastmemCode {
    fn drop(&mut self) {
        for &slot in &self.slots {
            TABLES[slot].page.store(0, Ordering::Release);
        }
    }
}

pub(crate) fn recovery(pc: usize) -> Option<usize> {
    let granule = CODE_GRANULE.load(Ordering::Relaxed);
    let page = pc & !(granule - 1);
    let first = bucket(page, granule);
    for probe in 0..PROBE.load(Ordering::Acquire).min(SLOTS) {
        let slot = &TABLES[(first + probe) & (SLOTS - 1)];
        if slot.page.load(Ordering::Acquire) != page {
            continue;
        }
        // SAFETY: an interrupted generated-code entry retains the owning Block,
        // so its exact PC page cannot retire/recycle while this handler runs.
        // Unrelated PCs cannot dereference these tables. Allocation/publication
        // gives every host page one publication owner, even with many blocks.
        let table = unsafe { &*slot.table.load(Ordering::Relaxed) };
        let offset = pc.wrapping_sub(table.start);
        if offset >= table.length {
            return None;
        }
        return table
            .sites
            .binary_search_by_key(&(offset as u32), |site| site.instruction)
            .ok()
            .map(|index| table.start + table.sites[index].recovery as usize);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn compact_recovery_requires_exact_instruction_and_retires() {
        let granule = crate::host_mapping_granule();
        let page = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                granule * 3,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(page, libc::MAP_FAILED);
        let start = page as usize;
        let token = unsafe {
            FastmemCode::register(
                start,
                granule * 3,
                &[
                    FastmemFault {
                        instruction: 12,
                        recovery: 64,
                    },
                    FastmemFault {
                        instruction: 128,
                        recovery: 192,
                    },
                    FastmemFault {
                        instruction: (granule * 2 + 12) as u32,
                        recovery: (granule * 2 + 64) as u32,
                    },
                ],
            )
        }
        .unwrap();
        // Same-page blocks share a slot, and the middle page has no fault site.
        assert_eq!(token.slots.len(), 2);
        assert_eq!(recovery(start + 12), Some(start + 64));
        assert_eq!(recovery(start + 128), Some(start + 192));
        assert_eq!(recovery(start + granule + 12), None);
        assert_eq!(
            recovery(start + granule * 2 + 12),
            Some(start + granule * 2 + 64)
        );
        assert_eq!(recovery(start + 16), None);
        drop(token);
        assert_eq!(recovery(start + 12), None);
        assert_eq!(recovery(start + granule * 2 + 12), None);
        unsafe {
            libc::munmap(page, granule * 3);
        }
    }
}
