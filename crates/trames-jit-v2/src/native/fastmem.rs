// SPDX-License-Identifier: GPL-3.0-or-later
//! Persistent View aliases retain canonical HardwareStorage and use its host
//! borrow gate. Other CpuMemory providers retain their original entry loans.
//! Ordinary generated loads/stores perform no lock, copy or metadata update.
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};
use trames_memory::{Access, FastmemAllocator, FastmemMapping, FastmemStorage, HardwarePageInfo};
#[derive(Default)]
struct Publications {
    private: bool,
    pages: Vec<u64>,
}
impl Publications {
    fn add(&mut self, page: u64, token: Option<&trames_memory::HardwareWriteFrame>) {
        if token.is_some_and(|token| !token.needs_publication()) {
            self.private = true;
        } else {
            // A missing token during revalidation still requires publication.
            self.pages.push(page);
        }
    }
}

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
    resident: BTreeMap<u64, Resident>,
    version: Option<(u64, u64, u64)>,
    private_writers: usize,
    // Only providers requiring per-page publication live here. Canonical
    // private RAM uses the existing one-bit VM publication, as hardware MMUs do.
    publications: HashMap<u64, Vec<u64>>,
    allocator: FastmemAllocator,
    #[cfg(test)]
    pub(super) sync_calls: usize,
    #[cfg(test)]
    checked_pages: usize,
    #[cfg(test)]
    retire_ranges: usize,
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
            resident: BTreeMap::new(),
            version: None,
            private_writers: 0,
            publications: HashMap::new(),
            allocator: FastmemAllocator::default(),
            #[cfg(test)]
            sync_calls: 0,
            #[cfg(test)]
            checked_pages: 0,
            #[cfg(test)]
            retire_ranges: 0,
        })
    }
    pub fn base(&self) -> Option<usize> {
        self.reservation.as_ref().map(FastmemReservation::base)
    }
    /// View mappings survive fallback and CPU returns; mapping changes are
    /// consumed by sync. Legacy page loans end before leaving their CPU borrow.
    pub fn project(&mut self, memory: &mut impl CpuMemory, address: u64, write: bool) -> bool {
        if let Some(view) = memory.fastmem_view() {
            // Keep the mapping generation stable through the whole host
            // granule, including alias installation. Resume this CPU or wait
            // for a host borrow only after leaving the read scope.
            return view.with_mapping_read(|v| self.project_resident(v, address, write));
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
        #[cfg(test)]
        {
            self.sync_calls += 1;
            self.checked_pages = 0;
        }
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
                let granule = trames_memory::host_mapping_granule() as u64;
                let ranges = view.hardware_mapping_ranges(old.1).map(|ranges| {
                    let limit = 1u64 << ARENA_BITS;
                    let mut ranges: Vec<_> = ranges
                        .filter_map(|range| {
                            let start = range.start.min(limit) & !(granule - 1);
                            let end = (range.end.min(limit) + granule - 1) & !(granule - 1);
                            (start < end).then_some(start..end)
                        })
                        .collect();
                    ranges.sort_unstable_by_key(|range| range.start);
                    let mut merged: Vec<std::ops::Range<u64>> = Vec::new();
                    for range in ranges {
                        if let Some(last) = merged.last_mut().filter(|last| range.start <= last.end)
                        {
                            last.end = last.end.max(range.end);
                        } else {
                            merged.push(range);
                        }
                    }
                    merged
                });
                let mut revoked = Vec::new();
                let mut retained_writers = Vec::new();
                #[cfg(test)]
                let mut checked = 0;
                let mut check = |(&page, binding): (&u64, &Resident)| {
                    #[cfg(test)]
                    {
                        checked += 1;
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
                };
                if let Some(ranges) = ranges {
                    for range in ranges {
                        for binding in self.resident.range(range) {
                            check(binding);
                        }
                    }
                } else {
                    // An expired journal/full COW snapshot still requires the
                    // original complete comparison; no proof is fabricated.
                    for binding in &self.resident {
                        check(binding);
                    }
                }
                #[cfg(test)]
                {
                    self.checked_pages = checked;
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
        view: &trames_memory::parallel::View,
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
        let mut publications = Publications::default();
        for offset in (0..granule).step_by(PAGE_SIZE as usize) {
            let page = guest + offset as u64;
            let fault = if address & !(PAGE_SIZE - 1) == page {
                address
            } else {
                page
            };
            // SAFETY: sole arena installer under the mapping read scope.
            // Every subpage must be admitted before binding the host alias.
            let Ok(admission) = (unsafe {
                view.admit_hardware_page(
                    fault,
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
            let info = admission.info;
            let storage = admission.owner;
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
            if write {
                publications.add(page, admission.write.as_ref());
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
                    self.install_publications(guest, publications);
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
            self.install_publications(guest, publications);
        }
        true
    }
    fn refresh_publication(&mut self, view: &trames_memory::parallel::View, guest: u64) {
        let mut publications = Publications::default();
        for i in 0..self.resident[&guest].info.len() {
            let page = guest + i as u64 * PAGE_SIZE;
            publications.add(page, view.hardware_write_frame(page).ok().as_ref());
        }
        self.install_publications(guest, publications);
    }
    fn install_publications(&mut self, guest: u64, publications: Publications) {
        let binding = self.resident.get_mut(&guest).unwrap();
        self.private_writers -= usize::from(binding.private_writes);
        binding.private_writes = publications.private;
        self.private_writers += usize::from(binding.private_writes);
        if publications.pages.is_empty() {
            self.publications.remove(&guest);
        } else {
            self.publications.insert(guest, publications.pages);
        }
    }
    fn remove_resident(&mut self, guest: u64) {
        drop(self.take_resident(guest));
    }
    fn take_resident(&mut self, guest: u64) -> Option<Arc<FastmemMapping>> {
        self.publications.remove(&guest);
        if let Some(binding) = self.resident.remove(&guest) {
            self.private_writers -= usize::from(binding.private_writes);
            Some(binding.mapping)
        } else {
            None
        }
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
    fn revoke_resident(&mut self, pages: Vec<u64>) {
        let mappings: Vec<_> = pages
            .into_iter()
            .filter_map(|page| self.take_resident(page))
            .collect();
        let ranges = FastmemMapping::retire_batch(&mappings);
        #[cfg(test)]
        {
            self.retire_ranges = ranges;
        }
        #[cfg(not(test))]
        let _ = ranges;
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
    fn cpu_native_and_resident_grants_follow_protect_and_replacement() {
        use trames_memory::{Memory, NativeMemory, Permissions};

        let page = trames_memory::host_mapping_granule() as u64;
        let address = page * 2 - 7;
        let mut memory = Memory::default();
        memory.map(page, page, Permissions::RW).unwrap();
        let mut registry = trames_memory::parallel::Registry::default();
        registry.use_hardware();
        let mut arena = Arena::new().unwrap();
        for (permissions, replace, readable) in [
            (Permissions::RW, false, Some(0)),
            (Permissions::R, false, Some(41)),
            (Permissions::NONE, false, None),
            (Permissions::RW, false, Some(41)),
            (Permissions::R, true, Some(0)),
        ] {
            if replace {
                memory.map_fixed(page, page, permissions).unwrap();
            } else {
                memory.protect(page, page, permissions).unwrap();
            }
            let mut view = memory.parallel_view(&mut registry).unwrap();
            view.enable_hardware();
            arena.sync(&mut view);
            if !permissions.write {
                assert_eq!(arena.private_writers, 0);
                assert!(arena.publications.is_empty());
                assert!(!arena.resident.contains_key(&page));
            }
            assert_eq!(view.read_array::<1>(address).ok(), readable.map(|v| [v]));
            assert_eq!(
                view.native_read_array::<1>(address).ok(),
                readable.map(|v| [v])
            );
            assert_eq!(arena.project(&mut view, address, false), permissions.read);
            if let Some(value) = readable {
                // SAFETY: this thread owns the live readable alias. No loan
                // or raw address survives this read or a mapping change.
                assert_eq!(
                    unsafe { *((arena.base().unwrap() + address as usize) as *const u8) },
                    value
                );
            }
            assert_eq!(arena.project(&mut view, address, true), permissions.write);
            assert_eq!(view.write_array(address, [41]).is_ok(), permissions.write);
            assert_eq!(
                view.fill_with(address, 1, |bytes| bytes.fill(41)).is_ok(),
                permissions.write
            );
            if permissions.write {
                assert_eq!(arena.private_writers, 1);
                assert!(arena.publications.is_empty());
            }
        }
    }

    #[test]
    fn journal_sync_visits_only_changed_granules_and_batches_adjacent_retirement() {
        let granule = trames_memory::host_mapping_granule() as u64;
        let base = granule;
        let mut memory = trames_memory::Memory::default();
        memory
            .map(base, 64 * granule, trames_memory::Permissions::RW)
            .unwrap();
        let mut registry = trames_memory::parallel::Registry::default();
        registry.use_hardware();
        let mut arena = Arena::new().unwrap();
        {
            let mut view = memory.parallel_view(&mut registry).unwrap();
            view.enable_hardware();
            arena.sync(&mut view);
            for i in 0..64 {
                assert!(arena.project(&mut view, base + i * granule, true));
            }
            arena.sync(&mut view);
        }
        memory.commit_parallel().unwrap();
        // Repeated overlapping changes are one interval; a disjoint page is a
        // second interval. Neither operation should inspect the other 47 pages.
        memory
            .protect(
                base + 8 * granule,
                16 * granule,
                trames_memory::Permissions::R,
            )
            .unwrap();
        memory
            .protect(
                base + 12 * granule,
                4 * granule,
                trames_memory::Permissions::R,
            )
            .unwrap();
        memory.unmap(base + 48 * granule, granule).unwrap();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        arena.sync(&mut view);
        assert_eq!(arena.checked_pages, 17);
        assert_eq!(arena.retire_ranges, 2);
        assert_eq!(arena.resident.len(), 47);
        assert!(arena.resident.contains_key(&base));
        assert!(arena.resident.contains_key(&(base + 63 * granule)));
        arena.sync(&mut view);
        assert_eq!(arena.checked_pages, 0);
    }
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
        assert_eq!(
            arena.retire_ranges, 1,
            "the complete 512 MiB extent retires in one mmap"
        );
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
