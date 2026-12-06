// SPDX-License-Identifier: GPL-3.0-or-later
//! Persistent View aliases retain canonical HardwareStorage and use its host
//! borrow gate. Other CpuMemory providers retain their original entry loans.
//! Ordinary generated loads/stores perform no lock, copy or metadata update.
use std::{collections::HashMap, sync::Arc};
use trames_memory::{Access, FastmemAllocator, FastmemMapping, FastmemStorage, HardwarePageInfo};
struct Resident {
    mapping: Arc<FastmemMapping>,
    info: Vec<HardwarePageInfo>,
    write: bool,
    private_writes: bool,
}
use trames_memory::{CpuMemory, FastmemReservation, PageWriter, PAGE_SIZE};

pub const ARENA_BITS: u32 = 34;
pub struct Arena {
    pub membase: Arc<std::sync::atomic::AtomicUsize>,
    reservation: Option<FastmemReservation>,
    projected: HashMap<u64, bool>,
    writers: Vec<PageWriter>,
    resident: HashMap<u64, Resident>,
    version: Option<(u64, u64, u64)>,
    private_writers: usize,
    // Only providers requiring per-page publication live here. Canonical
    // private RAM uses the existing one-bit VM publication, as hardware MMUs do.
    publications: HashMap<u64, Vec<u64>>,
    allocator: FastmemAllocator,
}
impl Arena {
    pub fn new() -> std::io::Result<Self> {
        if !FastmemStorage::available() {
            return Err(std::io::Error::other("fastmem alias/revoke unavailable"));
        }
        let reservation = FastmemReservation::new(ARENA_BITS as u8)?;
        Ok(Self {
            membase: Arc::new(std::sync::atomic::AtomicUsize::new(reservation.base())),
            reservation: Some(reservation),
            projected: HashMap::new(),
            writers: Vec::new(),
            resident: HashMap::new(),
            version: None,
            private_writers: 0,
            publications: HashMap::new(),
            allocator: FastmemAllocator::default(),
        })
    }
    pub fn base(&self) -> Option<usize> {
        self.reservation.as_ref().map(FastmemReservation::base)
    }
    /// View mappings survive fallback and CPU returns; mapping changes are
    /// consumed by sync. Legacy page loans end before leaving their CPU borrow.
    pub fn project(&mut self, memory: &mut impl CpuMemory, address: u64, write: bool) -> bool {
        if let Some(view) = memory.fastmem_view() {
            return self.project_resident(view, address, write);
        }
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
                self.membase.store(0, std::sync::atomic::Ordering::Relaxed);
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
    pub fn wait_for_access(
        &self,
        memory: &mut impl CpuMemory,
        address: u64,
    ) -> Option<Arc<trames_memory::HardwareWait>> {
        let granule = trames_memory::host_mapping_granule() as u64;
        if let Some(binding) = self.resident.get(&(address & !(granule - 1))) {
            return binding.mapping.wait_for_access();
        }
        let (storage, _) = memory
            .fastmem_view()?
            .retained_hardware_page(address & !(PAGE_SIZE - 1))?;
        storage.fastmem_storage()?.wait_for_access()
    }
    pub fn sync(&mut self, view: &mut trames_memory::parallel::View) {
        let (generation, writes) = view.hardware_view_version();
        let now = (view.instruction_identity().0, generation, writes);
        if self.version == Some(now) {
            return;
        }
        if let Some(old) = self.version {
            if old.0 != now.0 {
                self.clear_resident();
                self.allocator.clear();
            } else if old.1 != now.1 {
                let ranges = view
                    .hardware_mapping_ranges(old.1)
                    .map(|r| r.collect::<Vec<_>>());
                let mut revoked = Vec::new();
                let mut retained_writers = Vec::new();
                for (&page, binding) in &self.resident {
                    if ranges.as_ref().is_some_and(|ranges| {
                        !ranges.iter().any(|r| {
                            r.start < page + trames_memory::host_mapping_granule() as u64
                                && r.end > page
                        })
                    }) {
                        continue;
                    }
                    let same = binding.info.iter().enumerate().all(|(i, expected)| {
                        view.hardware_page_info(page + i as u64 * PAGE_SIZE)
                            .is_ok_and(|info| info == *expected)
                    });
                    if !same {
                        revoked.push(page);
                    } else if binding.write {
                        retained_writers.push(page);
                    }
                }
                self.revoke_resident(revoked);
                for page in retained_writers {
                    self.refresh_publication(view, page);
                }
            }
        }
        if self.private_writers != 0 {
            view.mark_hardware_private_writes();
        }
        for pages in self.publications.values() {
            for &page in pages {
                let _ = view.mark_hardware_write(page);
            }
        }
        self.version = Some(now);
    }
    fn project_resident(
        &mut self,
        view: &mut trames_memory::parallel::View,
        address: u64,
        write: bool,
    ) -> bool {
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
        let mut owners = Vec::with_capacity(granule / PAGE_SIZE as usize);
        let mut infos = Vec::with_capacity(owners.capacity());
        for offset in (0..granule).step_by(PAGE_SIZE as usize) {
            let Ok((storage, info)) = (unsafe {
                view.export_hardware_page_with_mapping(
                    guest + offset as u64,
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
            if info.exclusive
                || !info.permissions.read
                || write && (!info.writable || info.permissions.execute)
            {
                return false;
            }
            let Some(native) = storage.fastmem_storage() else {
                return false;
            };
            if let Some(first) = owners.first() {
                let first: &Arc<dyn trames_memory::HardwareStorage> = first;
                if storage.pointer() as usize != first.pointer() as usize + offset
                    || !native.same_allocation(first.fastmem_storage().unwrap())
                {
                    return false;
                }
            }
            infos.push(info);
            owners.push(storage);
        }
        let storage = &owners[0];
        let native = storage.fastmem_storage().unwrap();
        let Some(base) = self.base() else {
            return false;
        };
        if write {
            if let Some(binding) = self.resident.get_mut(&guest) {
                if binding.mapping.same_owner(storage) && unsafe { binding.mapping.upgrade_write() }
                {
                    binding.write = true;
                    binding.info = infos;
                    self.refresh_publication(view, guest);
                    return true;
                }
            }
        }
        self.remove_resident(guest); // Only replace this granule's old read grant.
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
                private_writes: false,
            },
        );
        if write {
            self.refresh_publication(view, guest);
        }
        true
    }
    fn refresh_publication(&mut self, view: &trames_memory::parallel::View, guest: u64) {
        let binding = self.resident.get_mut(&guest).unwrap();
        self.private_writers -= usize::from(binding.private_writes);
        binding.private_writes = false;
        let mut publications = Vec::new();
        for i in 0..binding.info.len() {
            let page = guest + i as u64 * PAGE_SIZE;
            match view.hardware_write_frame(page) {
                Ok(token) if !token.needs_publication() => binding.private_writes = true,
                // Keep the original fresh-page path for shared providers and
                // exceptional admission failures; never omit their publication.
                _ => publications.push(page),
            }
        }
        self.private_writers += usize::from(binding.private_writes);
        if publications.is_empty() {
            self.publications.remove(&guest);
        } else {
            self.publications.insert(guest, publications);
        }
    }
    fn remove_resident(&mut self, guest: u64) {
        if let Some(binding) = self.resident.remove(&guest) {
            self.private_writers -= usize::from(binding.private_writes);
        }
        self.publications.remove(&guest);
    }
    pub fn clear(&mut self) {
        let mut pages: Vec<_> = self.projected.keys().copied().collect();
        self.projected.clear();
        pages.sort_unstable();
        for guest in pages {
            if self.reservation.as_mut().is_some_and(|r| !r.revoke(guest)) {
                // A failed reset cannot leave physical aliases beyond the
                // original loan. Unmap the complete arena before releasing it.
                self.membase.store(0, std::sync::atomic::Ordering::Relaxed);
                self.reservation = None;
            }
        }
        for writer in self.writers.drain(..) {
            unsafe {
                writer.end();
            }
        }
    }
    fn clear_resident(&mut self) {
        self.revoke_resident(self.resident.keys().copied().collect());
    }
    fn revoke_resident(&mut self, mut pages: Vec<u64>) {
        // Retiring random subpages of a coalesced mapping can transiently
        // create O(number of pages) VMAs and make mmap fail during destruction.
        // Address order lets each PROT_NONE replacement merge with its retired
        // predecessor. Only the cold set of revoked pages is sorted.
        pages.sort_unstable();
        for page in pages {
            self.remove_resident(page);
        }
    }
}
impl Drop for Arena {
    fn drop(&mut self) {
        self.clear_resident();
        self.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
            let allocation = arena.allocator.allocate(guest).unwrap();
            let owner = unsafe { allocation.page(0, None) };
            let mapping = unsafe {
                owner.fastmem_storage().unwrap().bind(
                    owner.clone(),
                    arena.base().unwrap() + guest as usize,
                    false,
                )
            }
            .unwrap();
            arena.resident.insert(
                guest,
                Resident {
                    mapping,
                    info: Vec::new(),
                    write: false,
                    private_writes: false,
                },
            );
        }
        assert!(maps() < before + 8192, "aliases must actually coalesce");
        arena.clear_resident();
        assert!(arena.resident.is_empty());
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
        registry.use_hardware();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        let mut arena = Arena::new().unwrap();
        arena.sync(&mut view);
        assert!(arena.project(&mut view, granule, true));
        let pointer = (arena.base().unwrap() + granule as usize) as *mut u64;
        unsafe {
            pointer.write_volatile(42);
        }
        assert!(!arena.project(&mut view, granule * 3, true));
        assert_eq!(arena.resident.len(), 1);
        assert_eq!(unsafe { pointer.read_volatile() }, 42);
        assert_eq!(u64::from_le_bytes(view.read_array(granule).unwrap()), 42);
    }
}
