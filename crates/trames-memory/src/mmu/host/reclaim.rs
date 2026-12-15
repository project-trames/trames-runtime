// SPDX-License-Identifier: GPL-3.0-or-later
//! Only physical-slot creation/final release synchronizes here. Guest accesses
//! retain the existing ARM/region model and never visit this metadata.
use super::*;
use std::sync::Mutex;

#[derive(Default, Clone, Copy)]
struct Group {
    owners: usize,
    reusable: bool,
}
pub(super) struct Slots {
    granule: usize,
    groups: Mutex<Box<[Group]>>,
    #[cfg(test)]
    pub retired_bytes: AtomicUsize,
}
impl Slots {
    pub fn new(granule: usize) -> Self {
        Self {
            granule,
            groups: Mutex::new(vec![Group::default(); WINDOW / granule].into_boxed_slice()),
            #[cfg(test)]
            retired_bytes: AtomicUsize::new(0),
        }
    }
    pub fn retain(&self, address: *mut u8, offset: usize) {
        let mut groups = self.groups.lock().unwrap();
        let index = offset / self.granule;
        let group = &mut groups[index];
        #[cfg(target_vendor = "apple")]
        if group.reusable {
            // SAFETY: this mapping and the complete aligned host group are
            // owned; no new slot is published before reusable status ends.
            assert_eq!(
                unsafe {
                    libc::madvise(
                        address.add(index * self.granule).cast(),
                        self.granule,
                        libc::MADV_FREE_REUSE,
                    )
                },
                0,
                "reactivate owned reusable RAM before publishing a slot"
            );
        }
        #[cfg(not(target_vendor = "apple"))]
        let _ = address;
        group.reusable = false;
        group.owners += 1;
    }
    pub fn release(&self, address: *mut u8, offset: usize) {
        let mut groups = self.groups.lock().unwrap();
        let index = offset / self.granule;
        let group = &mut groups[index];
        assert!(group.owners != 0);
        group.owners -= 1;
        if group.owners != 0 {
            return;
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let advice = libc::MADV_REMOVE; // punch the shared memfd, including CPU aliases
        #[cfg(target_vendor = "apple")]
        let advice = libc::MADV_FREE_REUSABLE;
        // SAFETY: every 4KiB byte/slot owner in this host granule has ended.
        // Slot registration and retirement share this object lock, preventing
        // a concurrent new slot from racing the discard. CPU views only retain
        // raw aliases; any reached nonzero page also retains its physical slot.
        let result = unsafe {
            libc::madvise(
                address.add(index * self.granule).cast(),
                self.granule,
                advice,
            )
        };
        group.reusable = result == 0;
        #[cfg(test)]
        if result == 0 {
            self.retired_bytes
                .fetch_add(self.granule, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sixteen_k_group_keeps_all_four_k_neighbors_until_last_owner() {
        let mapping = Mapping::new().unwrap();
        let address = mapping.kernel.as_ptr();
        let slots = Slots::new(16384);
        for i in 0..4 {
            slots.retain(address, i * 4096);
            // SAFETY: sole test owner of this mapped 1MiB physical allocation.
            unsafe {
                core::ptr::write_bytes(address.add(i * 4096), (i + 1) as u8, 4096);
            }
        }
        slots.retain(address, 16384);
        unsafe {
            core::ptr::write_bytes(address.add(16384), 0x77, 4096);
        }
        for i in 0..3 {
            slots.release(address, i * 4096);
            assert_eq!(slots.retired_bytes.load(Ordering::Relaxed), 0);
            // No host-granule discard while the fourth 4KiB slot is live.
            assert_eq!(unsafe { address.add(3 * 4096).read() }, 4);
        }
        slots.release(address, 3 * 4096);
        assert_eq!(slots.retired_bytes.load(Ordering::Relaxed), 16384);
        // Retiring one complete host group never discards its live neighbor.
        assert_eq!(unsafe { address.add(16384).read() }, 0x77);
        slots.retain(address, 4096); // MADV_FREE_REUSE on Apple before reuse.
        unsafe {
            core::ptr::write_bytes(address.add(4096), 0, 4096);
        }
        slots.release(address, 4096);
        assert_eq!(slots.retired_bytes.load(Ordering::Relaxed), 32768);
        slots.release(address, 16384);
        assert_eq!(slots.retired_bytes.load(Ordering::Relaxed), 49152);
    }
}
