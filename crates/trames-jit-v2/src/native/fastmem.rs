// SPDX-License-Identifier: GPL-3.0-or-later
//! First-stage private entry loans. No stripe lock, byte slice, byte copy or
//! extra permission test exists in generated ordinary loads/stores. Mapping
//! preparation reuses CpuMemory's protected export and ends before fallback.
use std::collections::HashMap;
use trames_memory::{CpuMemory, FastmemReservation, PageWriter, PAGE_SIZE};

pub const ARENA_BITS: u32 = 34;
pub struct Arena {
    reservation: Option<FastmemReservation>,
    projected: HashMap<u64, bool>,
    writers: Vec<PageWriter>,
}
impl Arena {
    pub fn new() -> std::io::Result<Self> {
        Ok(Self {
            reservation: Some(FastmemReservation::new(ARENA_BITS as u8)?),
            projected: HashMap::new(),
            writers: Vec::new(),
        })
    }
    pub fn base(&self) -> Option<usize> {
        self.reservation.as_ref().map(FastmemReservation::base)
    }
    /// The caller has fetched/compiled the block before acquiring these loans.
    /// Further exports and immutable code fetches may follow; clear before
    /// fallback, callbacks, mapping changes or leaving this CPU slice.
    pub fn project(&mut self, memory: &mut impl CpuMemory, address: u64, write: bool) -> bool {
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
        let mut source = 0;
        for offset in (0..granule).step_by(PAGE_SIZE as usize) {
            // SAFETY: private protected export; no CpuMemory access follows
            // except another metadata-only export. No exclusive instruction or
            // native callback runs while these page loans are alive.
            let Some(page) = (unsafe { memory.cpu_native_page(guest + offset as u64, write) })
            else {
                self.clear();
                return false;
            };
            // Linux cannot represent write-only pages, and a 16KiB granule must
            // comprise contiguous 4KiB exports of the same access class.
            if page.read == 0 || write && page.write != page.read {
                self.clear();
                return false;
            }
            if offset == 0 {
                source = page.read;
            }
            if page.read != source + offset {
                self.clear();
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
            self.clear();
        }
        ok
    }
    pub fn clear(&mut self) {
        for (guest, _) in self.projected.drain() {
            if self.reservation.as_mut().is_some_and(|r| !r.revoke(guest)) {
                // A failed reset cannot leave physical aliases beyond the
                // original loan. Unmap the complete arena before releasing it.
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
impl Drop for Arena {
    fn drop(&mut self) {
        self.clear();
    }
}
