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
    aliases: Vec<Weak<FastmemMapping>>,
}
pub struct FastmemStorage {
    mapping: SharedMapping,
    gate: Arc<Mutex<Gate>>,
}
pub struct FastmemAllocation {
    mapping: SharedMapping,
    gate: Arc<Mutex<Gate>>,
}
impl FastmemAllocation {
    pub fn new() -> Result<Self, MemoryError> {
        let len = crate::host_mapping_granule();
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(MemoryError::Limit);
        }
        let mapping = unsafe {
            SharedMapping::from_allocation(
                p.cast(),
                len,
                Allocation {
                    pointer: p as usize,
                    len,
                },
            )
        };
        Ok(Self {
            mapping,
            gate: Arc::default(),
        })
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
impl FastmemStorage {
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
        if gate.borrows != 0 {
            return None;
        }
        let len = crate::host_mapping_granule();
        if !unsafe {
            crate::mmu::host::clone_alias(self.mapping.pointer().cast(), target as *mut _, len)
        } {
            return None;
        }
        let map = Arc::new(FastmemMapping {
            owner,
            target,
            len,
            writable,
            active: AtomicBool::new(false),
        });
        if !map.protect(true) {
            return None;
        }
        gate.aliases.retain(|alias| alias.strong_count() != 0);
        gate.aliases.push(Arc::downgrade(&map));
        Some(map)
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
        if gate.borrows == 0 {
            gate.aliases.retain(|alias| {
                if let Some(alias) = alias.upgrade() {
                    assert!(alias.protect(false), "fastmem page revocation failed");
                    true
                } else {
                    false
                }
            });
        }
        gate.borrows += 1;
    }
    fn end_host_access(&self) {
        let mut gate = self.gate.lock().unwrap();
        gate.borrows = gate
            .borrows
            .checked_sub(1)
            .expect("balanced hardware borrow");
    }
}
pub struct FastmemMapping {
    owner: Arc<dyn HardwareStorage>,
    target: usize,
    len: usize,
    writable: bool,
    active: AtomicBool,
}
impl FastmemMapping {
    fn protect(&self, active: bool) -> bool {
        if self.active.load(Ordering::Relaxed) == active {
            return true;
        }
        let prot = if active {
            libc::PROT_READ | if self.writable { libc::PROT_WRITE } else { 0 }
        } else {
            libc::PROT_NONE
        };
        if unsafe { libc::mprotect(self.target as *mut _, self.len, prot) } != 0 {
            return false;
        }
        self.active.store(active, Ordering::Relaxed);
        true
    }
    pub fn activate(&self) -> bool {
        let gate = self.owner.fastmem_storage().unwrap().gate.lock().unwrap();
        gate.borrows == 0 && !self.active.load(Ordering::Relaxed) && self.protect(true)
    }
}
impl Drop for FastmemMapping {
    fn drop(&mut self) {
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
        assert_eq!(p as usize, self.target, "fastmem binding retirement failed");
    }
}
