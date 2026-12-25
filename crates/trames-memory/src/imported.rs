// SPDX-License-Identifier: GPL-3.0-or-later
//! Retained external resource bytes use the same shared-page memory model.
use crate::*;
use alloc::sync::Arc;

struct Import {
    allocation: SharedMapping,
    end: usize,
    domain: u64,
}
struct ImportedPage {
    import: Arc<Import>,
    offset: usize,
    bytes: Arc<SharedPage>,
}
impl Import {
    fn source(mapping: SharedMapping, len: u64) -> Result<Arc<dyn PageBacking>, MemoryError> {
        let offset = mapping.allocation_offset();
        let end = usize::try_from(len)
            .ok()
            .and_then(|n| offset.checked_add(n))
            .filter(|&end| {
                end <= mapping.allocation_len() && offset.is_multiple_of(PAGE_SIZE as usize)
            })
            .ok_or(MemoryError::InvalidRange)?;
        let bytes = mapping.shared_page();
        let import = Arc::new(Self {
            allocation: mapping,
            end,
            domain: new_backing_identity(),
        });
        Ok(Arc::new(ImportedPage {
            import,
            offset,
            bytes,
        }))
    }
}
impl PageBacking for ImportedPage {
    fn sync_required(&self) -> bool {
        false
    }
    fn external_code_updates(&self) -> bool {
        self.bytes.has_external_revision()
    }
    fn cpu_borrow_safe(&self) -> bool {
        true
    }
    fn parallel_key(&self) -> Option<(u64, u64)> {
        Some((self.bytes.identity, 0))
    }
    fn shared_page(&self) -> Option<Arc<SharedPage>> {
        Some(self.bytes.clone())
    }
    fn parallel_versioned(&self) -> bool {
        true
    }
    fn parallel_metadata_domain(&self) -> Option<(u64, u64)> {
        // The allocation/page identity and infallible checks never change.
        // CPU bytes and their live SharedPage version are not cached here.
        Some((self.import.domain, 0))
    }
    fn parallel_commit_isolated(&self) -> bool {
        true
    }
    fn native_resident(&self) -> bool {
        true
    }
    fn write_tracking(&self) -> WriteTracking {
        // Imported bytes are canonical. With no device epoch, aliases see
        // the SharedPage writer clock just like other shared RAM. There is
        // no file or secondary copy to publish on every hardware entry.
        self.bytes
            .external_write_epoch()
            .map_or(WriteTracking::Ram, WriteTracking::Allocation)
    }
    fn publish_write(&self, _: usize, _: usize) -> Result<(), MemoryError> {
        backing_changed();
        Ok(())
    }
    fn check(&self, _: u64) -> Result<(), MemoryError> {
        Ok(())
    }
    fn read(&self, offset: usize, out: &mut [u8]) -> Result<(), MemoryError> {
        self.bytes.copy_read(offset, out);
        Ok(())
    }
    fn write(&self, offset: usize, bytes: &[u8]) -> Result<(), MemoryError> {
        if !self.import.allocation.writable() {
            return Err(MemoryError::BackingIo(13));
        }
        self.bytes.copy_write(offset, bytes);
        backing_changed();
        Ok(())
    }
    fn with_read(
        &self,
        offset: usize,
        len: usize,
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, MemoryError> {
        self.bytes.with_read(offset, len, f);
        Ok(true)
    }
    fn with_write(
        &self,
        offset: usize,
        len: usize,
        f: &mut dyn FnMut(&mut [u8]),
    ) -> Result<bool, MemoryError> {
        if !self.import.allocation.writable() {
            return Err(MemoryError::BackingIo(13));
        }
        self.bytes.with_write(offset, len, f);
        backing_changed();
        Ok(true)
    }
    fn sync(&self) -> Result<(), MemoryError> {
        Ok(())
    }
    fn version(&self) -> u64 {
        self.bytes.revision()
    }
    fn writable(&self) -> bool {
        self.import.allocation.writable()
    }
    fn fixed_storage(&self) -> bool {
        true
    }
    fn linear_mapping(&self) -> bool {
        true
    }
    fn expandable(&self) -> bool {
        false
    }
    fn next_page(&self, pages: u64) -> Result<Arc<dyn PageBacking>, MemoryError> {
        let offset = usize::try_from(pages)
            .ok()
            .and_then(|p| p.checked_mul(PAGE_SIZE as usize))
            .and_then(|n| self.offset.checked_add(n))
            .filter(|&offset| offset < self.import.end)
            .ok_or(MemoryError::InvalidRange)?;
        let bytes = self
            .import
            .allocation
            .with_offset(offset)
            .ok_or(MemoryError::InvalidRange)?
            .shared_page();
        Ok(Arc::new(Self {
            import: self.import.clone(),
            offset,
            bytes,
        }))
    }
}

impl Memory {
    fn install_import(
        &mut self,
        address: u64,
        len: u64,
        mapping: SharedMapping,
        replace: bool,
    ) -> Result<(), MemoryError> {
        let permissions = if mapping.writable() {
            Permissions::RW
        } else {
            Permissions::R
        };
        let source = Import::source(mapping, len)?;
        self.map_linear(address, len, source, true, permissions, replace)
    }
    /// Map a new native resource under original structural-mm custody. The
    /// armed lease follows original backing identities through moved aliases;
    /// dropping it queues cleanup on the existing mm retirement path.
    pub fn map_imported_resource(
        &mut self,
        address: u64,
        len: u64,
        mapping: SharedMapping,
    ) -> Result<MappingLease, MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared
                .borrow_mut()
                .map_imported_resource(address, len, mapping);
        }
        Self::mapping_end(address, len)?;
        self.install_import(address, len, mapping, false)?;
        Ok(self.mapping_lease(address))
    }
    /// Replace an already-reserved writable range with an explicit shared resource
    /// mapping. The caller must use the ordinary joined structural-change boundary.
    /// Mapping owners, not a temporary native-call lease, retain the external bytes.
    pub fn import_mapping(
        &mut self,
        address: u64,
        len: u64,
        mapping: SharedMapping,
    ) -> Result<(), MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().import_mapping(address, len, mapping);
        }
        Self::mapping_end(address, len)?;
        let n = usize::try_from(len).map_err(|_| MemoryError::InvalidRange)?;
        self.check(address, n, Access::Write)?;
        self.check(address, n, Access::Read)?;
        self.install_import(address, len, mapping, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hardware_shared::tests::ImportedStorage;
    use alloc::{alloc::alloc_zeroed, alloc::dealloc};
    use core::{alloc::Layout, sync::atomic::AtomicUsize, sync::atomic::Ordering};
    struct Owner {
        pointer: usize,
        layout: Layout,
        drops: Arc<AtomicUsize>,
    }
    impl Drop for Owner {
        fn drop(&mut self) {
            unsafe { dealloc(self.pointer as *mut u8, self.layout) };
            self.drops.fetch_add(1, Ordering::Relaxed);
        }
    }
    fn mapping(drops: Arc<AtomicUsize>) -> SharedMapping {
        let size = crate::host_mapping_granule().max(4 * PAGE_SIZE as usize);
        let layout = Layout::from_size_align(size, size).unwrap();
        let pointer = unsafe { alloc_zeroed(layout) };
        assert!(!pointer.is_null());
        unsafe {
            SharedMapping::from_allocation(
                pointer,
                size,
                Owner {
                    pointer: pointer as usize,
                    layout,
                    drops,
                },
            )
        }
    }
    #[test]
    fn canonical_import_uses_one_live_clock_without_a_file_write_list() {
        let pages = mapping(Arc::new(AtomicUsize::new(0)));
        let mut memory = Memory::unprojected(DEFAULT_MEMORY_LIMIT);
        let mut writes = crate::HardwareWrites::with_dirty_tracking();
        let entry = writes.tracked_entry();
        for base in [0x10000, 0x20000] {
            memory.map(base, 4 * PAGE_SIZE, Permissions::RW).unwrap();
            memory
                .import_mapping(base, 4 * PAGE_SIZE, pages.clone())
                .unwrap();
        }
        let mut view = memory.task_memory().unwrap();
        for i in 0..4 {
            let address = 0x10000 + i * PAGE_SIZE;
            view.write_array(address, [i as u8]).unwrap();
            let frame = view
                .mm()
                .hosted_root()
                .hardware_write_frame(address)
                .unwrap();
            writes.replace(address, Some(frame));
        }
        let mut bytes = [0; 8];
        let reservation = view.exclusive_read(0x20000, &mut bytes).unwrap();
        let page = pages.shared_page();
        let before = page.revision();
        assert_eq!(writes.publication_sizes(), (0, 0));
        assert!(!writes.tracks_files());
        assert_eq!(writes.tracked_chunks().count(), 0);
        assert!(entry.try_publish());
        assert_ne!(page.revision(), before);
        assert!(!view
            .exclusive_write(0x20000, &bytes, Some(reservation))
            .unwrap());
        assert!(!view.mm().file_writes.pending());
        writes.remove_range(0x10000..0x14000);
        let retired = page.revision();
        assert!(entry.try_publish());
        assert_eq!(page.revision(), retired);
    }

    #[test]
    fn safe_mapping_clones_share_one_borrow_domain_across_memories() {
        let mapping = mapping(Arc::new(AtomicUsize::new(0)));
        let page = mapping.shared_page();
        let mut first = Memory::default();
        let mut second = Memory::default();
        for memory in [&mut first, &mut second] {
            memory.map(0x10000, PAGE_SIZE, Permissions::RW).unwrap();
            memory
                .import_mapping(0x10000, PAGE_SIZE, mapping.clone())
                .unwrap();
        }
        let mut registry = crate::parallel::Registry::default();
        let a = first.parallel_view(&mut registry).unwrap();
        let b = second.parallel_view(&mut Default::default()).unwrap();
        assert_eq!(
            a.hardware_page_info(0x10000).unwrap().storage_id,
            b.hardware_page_info(0x10000).unwrap().storage_id
        );
        assert!(Arc::ptr_eq(&mapping.shared_page(), &page));
        first.write(0x10000, &[43]).unwrap();
        assert_eq!(second.read_array::<1>(0x10000).unwrap(), [43]);
    }
    #[test]
    fn imported_bytes_are_canonical_for_cpu_views_fork_and_retained_lifetimes() {
        let drops = Arc::new(AtomicUsize::new(0));
        let mapping = mapping(drops.clone());
        let pointer = mapping.pointer();
        let mut memory = Memory::default();
        memory.map(0x10000, 2 * PAGE_SIZE, Permissions::RW).unwrap();
        memory.import_mapping(0x10000, PAGE_SIZE, mapping).unwrap();
        memory.write(0x10000, &[7; 8]).unwrap();
        assert_eq!(unsafe { pointer.read_volatile() }, 7);
        unsafe { pointer.add(8).write_volatile(9) };
        assert_eq!(memory.read_array::<1>(0x10008).unwrap(), [9]);
        memory.write(0x11000, &[11]).unwrap();
        let mut child = memory.clone();
        child.write(0x10000, &[13]).unwrap();
        child.write(0x11000, &[17]).unwrap();
        assert_eq!(memory.read_array::<1>(0x10000).unwrap(), [13]);
        assert_eq!(memory.read_array::<1>(0x11000).unwrap(), [11]);
        drop(child);
        let mut registry = crate::parallel::Registry::default();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.write(0x10000, &[19]).unwrap();
        assert_eq!(unsafe { pointer.read_volatile() }, 19);
        memory.unmap(0x10000, PAGE_SIZE).unwrap();
        drop(memory);
        drop(registry);
        assert_eq!(drops.load(Ordering::Relaxed), 0);
        assert_eq!(view.read_array::<1>(0x10000).unwrap(), [19]);
        drop(view);
        assert_eq!(drops.load(Ordering::Relaxed), 1);
    }
    #[test]
    fn readonly_native_import_is_live_cannot_gain_write_access_and_cleans_original_aliases() {
        let drops = Arc::new(AtomicUsize::new(0));
        let original = mapping(drops.clone());
        let pointer = original.pointer();
        // SAFETY: the original allocation stays initialized and retained; this
        // imported capability grants reads while its native owner updates data.
        let readonly = unsafe {
            SharedMapping::from_readonly_allocation(pointer, original.allocation_len(), original)
        };
        let page = readonly.shared_page();
        let mut memory = Memory::default();
        let lease = memory
            .map_imported_resource(0x10000, PAGE_SIZE, readonly)
            .unwrap();
        unsafe {
            pointer.write_volatile(23);
        }
        assert_eq!(memory.read_array::<1>(0x10000).unwrap(), [23]);
        assert!(memory.write(0x10000, &[1]).is_err());
        assert!(memory.protect(0x10000, PAGE_SIZE, Permissions::RW).is_err());
        // Even direct safe SharedPage consumers cannot create mutable references
        // into physically read-only native memory.
        assert!(std::panic::catch_unwind(core::panic::AssertUnwindSafe(
            || page.copy_write(0, &[1])
        ))
        .is_err());
        assert_eq!(unsafe { pointer.read_volatile() }, 23);
        drop(page);
        drop(lease);
        assert!(memory.mapping_cleanup_pending());
        assert!(memory.reap_mapping_cleanup().unwrap());
        assert!(memory.is_free(0x10000, PAGE_SIZE));
        assert_eq!(drops.load(Ordering::Relaxed), 1);
    }
    #[test]
    fn cancelled_import_follows_untouched_split_and_move_but_never_reused_addresses() {
        let drops = Arc::new(AtomicUsize::new(0));
        let mut mm = Memory::default();
        let p = PAGE_SIZE;
        let lease = mm
            .map_imported_resource(0x10000, 4 * p, mapping(drops.clone()))
            .unwrap();
        mm.protect(0x10000, p, Permissions::R).unwrap();
        mm.map_fixed(0x11000, p, Permissions::RW).unwrap();
        mm.remap(0x12000, 2 * p, 0x20000, 2 * p, false).unwrap();
        mm.map(0x12000, 2 * p, Permissions::RW).unwrap();
        mm.write(0x11000, &[71]).unwrap();
        mm.write(0x13000, &[37]).unwrap();
        drop(lease);
        assert!(mm.reap_mapping_cleanup().unwrap());
        assert!(mm.is_free(0x10000, p) && mm.is_free(0x20000, 2 * p));
        assert_eq!(mm.read_array::<1>(0x11000).unwrap(), [71]);
        assert_eq!(mm.read_array::<1>(0x13000).unwrap(), [37]);
        assert_eq!(drops.load(Ordering::Relaxed), 1);
    }
    #[test]
    fn import_checks_complete_geometry_and_permissions_before_replacing_bytes() {
        let drops = Arc::new(AtomicUsize::new(0));
        let mapping = mapping(drops);
        let mut memory = Memory::default();
        memory.map(0x10000, 2 * PAGE_SIZE, Permissions::RW).unwrap();
        memory.write(0x10000, &[23]).unwrap();
        memory.protect(0x11000, PAGE_SIZE, Permissions::R).unwrap();
        assert!(memory
            .import_mapping(0x10000, 2 * PAGE_SIZE, mapping.clone())
            .is_err());
        assert_eq!(memory.read_array::<1>(0x10000).unwrap(), [23]);
        assert!(memory.import_mapping(0x10001, PAGE_SIZE, mapping).is_err());
        assert_eq!(memory.read_array::<1>(0x10000).unwrap(), [23]);
    }
    #[test]
    fn stable_data_domains_skip_byte_version_scans_but_executable_pages_stay_live() {
        let mapping = mapping(Arc::new(AtomicUsize::new(0)));
        let mut memory = Memory::default();
        memory.map(0x10000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.import_mapping(0x10000, PAGE_SIZE, mapping).unwrap();
        let mut registry = crate::parallel::Registry::default();
        drop(memory.parallel_view(&mut registry).unwrap());
        memory.publish_joined().unwrap();
        let before = registry.metrics.backing_page_checks;
        memory.write(0x10000, &[7; 4]).unwrap();
        let view = memory.parallel_view(&mut registry).unwrap();
        assert_eq!(view.read_array::<4>(0x10000).unwrap(), [7; 4]);
        let data_epoch = view.instruction_identity();
        external_memory_changed();
        assert_eq!(view.instruction_identity(), data_epoch);
        drop(view);
        assert_eq!(registry.metrics.backing_page_checks, before);
        memory.publish_joined().unwrap();
        memory
            .protect(
                0x10000,
                PAGE_SIZE,
                Permissions {
                    execute: true,
                    ..Permissions::RW
                },
            )
            .unwrap();
        let before = memory.instruction_page_identity(0x10000).unwrap();
        memory.write(0x10000, &0xd503201fu32.to_le_bytes()).unwrap();
        assert_ne!(memory.instruction_page_identity(0x10000).unwrap(), before);
        drop(memory.parallel_view(&mut registry).unwrap());
        memory.publish_joined().unwrap();
        let before = registry.metrics.backing_page_checks;
        backing_changed();
        let view = memory.parallel_view(&mut registry).unwrap();
        assert_eq!(view.fetch_u32(0x10000).unwrap(), 0xd503201f);
        assert!(registry.metrics.backing_page_checks > before);
    }
    #[test]
    fn private_cow_cannot_grant_writes_to_the_imported_allocation() {
        let revision = Arc::new(core::sync::atomic::AtomicU64::new(0));
        let mapping =
            mapping(Arc::new(AtomicUsize::new(0))).with_external_revision(revision.clone());
        let mut memory = Memory::default();
        let source = Import::source(mapping.clone(), PAGE_SIZE).unwrap();
        memory
            .map_linear(0x10000, PAGE_SIZE, source, false, Permissions::RW, false)
            .unwrap();
        memory.map(0x20000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.import_mapping(0x20000, PAGE_SIZE, mapping).unwrap();
        memory.write(0x10000, &[31]).unwrap();
        let start = revision.load(Ordering::Relaxed);

        let mut view = memory.task_memory().unwrap();
        let mut bytes = [0; 8];
        let held = view.exclusive_read(0x20000, &mut bytes).unwrap();
        let token = view
            .mm()
            .hosted_root()
            .hardware_write_frame(0x10000)
            .unwrap();
        let publication = token.needs_publication();
        view.mm().hosted_root().publish_dirty(&token).unwrap();
        assert_eq!(revision.load(Ordering::Relaxed), start);
        assert!(!publication);
        view.write_array(0x10000, [52]).unwrap();
        assert_eq!(revision.load(Ordering::Relaxed), start);
        assert!(view.exclusive_write(0x20000, &bytes, Some(held)).unwrap());
        drop(view);
        memory.publish_joined().unwrap();
        assert_eq!(memory.read_array::<1>(0x10000).unwrap(), [52]);
        assert_eq!(memory.read_array::<1>(0x20000).unwrap(), [0]);
    }

    #[test]
    fn changing_execute_permission_rejects_stale_allocation_and_code_batches() {
        for tracked in [false, true] {
            let revision = Arc::new(core::sync::atomic::AtomicU64::new(0));
            let mapping =
                mapping(Arc::new(AtomicUsize::new(0))).with_external_revision(revision.clone());
            let mut memory = Memory::default();
            let base = 0x10000;
            memory.map(base, PAGE_SIZE, Permissions::RW).unwrap();
            memory.import_mapping(base, PAGE_SIZE, mapping).unwrap();
            memory.write(base, &[7]).unwrap();

            let mut writes = if tracked {
                crate::HardwareWrites::with_dirty_tracking()
            } else {
                crate::HardwareWrites::default()
            };
            let view = memory.task_memory().unwrap();
            writes.replace(
                base,
                Some(view.mm().hosted_root().hardware_write_frame(base).unwrap()),
            );
            writes.publish(view.mm()).unwrap();
            drop(view);
            memory.publish_joined().unwrap();
            for execute in [true, false] {
                memory
                    .protect(
                        base,
                        PAGE_SIZE,
                        Permissions {
                            execute,
                            ..Permissions::RW
                        },
                    )
                    .unwrap();
                let view = memory.task_memory().unwrap();
                let old = revision.load(Ordering::Relaxed);
                let code = view.instruction_page_identity(base);
                if execute {
                    assert!(code.is_ok());
                }
                assert_eq!(writes.publish(view.mm()), Err(MemoryError::InvalidRange));
                assert_eq!(revision.load(Ordering::Relaxed), old);
                assert_eq!(view.instruction_page_identity(base), code);
                writes.replace(
                    base,
                    Some(view.mm().hosted_root().hardware_write_frame(base).unwrap()),
                );
                writes.publish(view.mm()).unwrap();
                if execute {
                    assert_ne!(view.instruction_page_identity(base), code);
                } else {
                    assert_eq!(revision.load(Ordering::Relaxed), old + 1);
                }
                drop(view);
                memory.publish_joined().unwrap();
            }
            writes.remove_range(base..base + PAGE_SIZE);
            memory.unmap(base, PAGE_SIZE).unwrap();
        }
    }

    #[test]
    fn hardware_data_publication_uses_one_allocation_epoch_and_preserves_reservations() {
        for memory in [Memory::default(), Memory::unprojected(DEFAULT_MEMORY_LIMIT)] {
            check_allocation_writes(memory);
        }
    }
    fn check_allocation_writes(mut memory: Memory) {
        let revision = Arc::new(core::sync::atomic::AtomicU64::new(0));
        let mapping =
            mapping(Arc::new(AtomicUsize::new(0))).with_external_revision(revision.clone());
        memory.map(0x10000, PAGE_SIZE, Permissions::RW).unwrap();
        memory
            .import_mapping(0x10000, PAGE_SIZE, mapping.clone())
            .unwrap();
        memory.map(0x20000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.import_mapping(0x20000, PAGE_SIZE, mapping).unwrap();

        let explicit = memory.owner.pages.contains_key(&0x10000);
        let mut view = memory.task_memory().unwrap();
        view.write_array(0x10000, [0; 8]).unwrap();
        view.read_array::<1>(0x20000).unwrap();
        let first = view
            .mm()
            .hosted_root()
            .hardware_write_frame(0x10000)
            .unwrap();
        let alias = view
            .mm()
            .hosted_root()
            .hardware_write_frame(0x20000)
            .unwrap();
        assert!(first.needs_publication());
        assert!(first.publication_word().is_none());
        assert!(Arc::ptr_eq(first.publication_epoch().unwrap(), &revision));
        assert!(Arc::ptr_eq(alias.publication_epoch().unwrap(), &revision));
        let mut bytes = [0; 8];
        let reservation = view.exclusive_read(0x20000, &mut bytes).unwrap();
        view.mm()
            .hosted_root()
            .publish_dirty(&first.clone())
            .unwrap();
        assert_eq!(revision.load(Ordering::Relaxed), 1);
        assert!(!view
            .exclusive_write(0x20000, &bytes, Some(reservation))
            .unwrap());
        view.write_array(0x10000, [37]).unwrap();
        assert_eq!(view.read_array::<1>(0x20000).unwrap(), [37]);
        drop(view);
        memory.publish_joined().unwrap();
        assert_eq!(memory.read_array::<1>(0x10000).unwrap(), [37]);
        memory
            .protect(
                0x10000,
                PAGE_SIZE,
                Permissions {
                    execute: true,
                    ..Permissions::RW
                },
            )
            .unwrap();
        let code_epoch = memory.instruction_identity();
        revision.fetch_add(1, Ordering::Relaxed);
        external_memory_changed();
        assert_ne!(memory.instruction_identity(), code_epoch);
        let mut view = memory.task_memory().unwrap();
        view.write_array(0x10000, [38]).unwrap();
        let code = view
            .mm()
            .hosted_root()
            .hardware_write_frame(0x10000)
            .unwrap();
        assert!(code.publication_epoch().is_none());
        assert_eq!(code.publication_word().is_some(), explicit);
        let before = view.instruction_page_identity(0x10000).unwrap();
        let current_epoch = revision.load(Ordering::Relaxed);
        assert_eq!(
            view.mm().hosted_root().publish_dirty(&first),
            Err(MemoryError::InvalidRange)
        );
        assert_eq!(revision.load(Ordering::Relaxed), current_epoch);
        assert_eq!(view.instruction_page_identity(0x10000).unwrap(), before);
        view.mm().hosted_root().publish_dirty(&code).unwrap();
        assert_ne!(view.instruction_page_identity(0x10000).unwrap(), before);
    }
    #[test]
    fn external_publication_invalidates_serial_worker_code_and_exclusive_tokens() {
        let revision = Arc::new(core::sync::atomic::AtomicU64::new(0));
        let mapping =
            mapping(Arc::new(AtomicUsize::new(0))).with_external_revision(revision.clone());
        let pointer = mapping.pointer();
        let mut memory = Memory::default();
        memory.map(0x10000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.import_mapping(0x10000, PAGE_SIZE, mapping).unwrap();
        memory
            .protect(
                0x10000,
                PAGE_SIZE,
                Permissions {
                    execute: true,
                    ..Permissions::RW
                },
            )
            .unwrap();
        memory.write(0x10000, &0xd503201fu32.to_le_bytes()).unwrap();
        let serial = memory.instruction_page_identity(0x10000).unwrap();
        let serial_epoch = memory.instruction_identity();
        let mut view = memory.parallel_view(&mut Default::default()).unwrap();
        let worker = view.instruction_page_identity(0x10000).unwrap();
        let worker_epoch = view.instruction_identity();
        let mut old = [0; 8];
        let token = view.exclusive_read(0x10000, &mut old).unwrap();
        // Simulate device-owned raw bytes followed by its Vulkan wait boundary.
        unsafe { pointer.cast::<u32>().write_volatile(0xd65f03c0) };
        revision.fetch_add(1, Ordering::Relaxed);
        external_memory_changed();
        assert_ne!(memory.instruction_identity(), serial_epoch);
        assert_ne!(view.instruction_identity(), worker_epoch);
        assert_ne!(memory.instruction_page_identity(0x10000).unwrap(), serial);
        assert_ne!(view.instruction_page_identity(0x10000).unwrap(), worker);
        assert_eq!(view.fetch_u32(0x10000).unwrap(), 0xd65f03c0);
        assert!(!view.exclusive_write(0x10000, &old, Some(token)).unwrap());
    }

    fn resolve_imported_pages(
        task: &TaskMemory,
        base: u64,
        pages: u64,
    ) -> (Vec<Arc<dyn HardwareStorage>>, Vec<HardwareWriteFrame>) {
        let mut owners = Vec::with_capacity(pages as usize);
        let mut writes = Vec::with_capacity(pages as usize);
        for index in 0..pages {
            let va = base + index * PAGE_SIZE;
            // SAFETY: single test hardware root; imported mapping owns the bytes.
            let admission = unsafe {
                task.mm().hosted_root().resolve_hosted(
                    &task.fault(),
                    va,
                    Access::Write,
                    |_| panic!("imported mapping must not allocate private storage"),
                    |mapping| Ok(ImportedStorage::new(mapping)),
                )
            }
            .unwrap();
            owners.push(admission.owner);
            writes.push(admission.write.expect("writable imported page grant"));
        }
        (owners, writes)
    }

    #[derive(Clone, Copy)]
    enum ReleaseOrder {
        DeviceFirst,
        CpusFirst,
        WaitCancelledFirst,
    }

    fn check_imported_lifecycle(mut memory: Memory, order: ReleaseOrder) {
        let base = 0x10000;
        let pages = 4;
        let len = pages * PAGE_SIZE;

        // 1. Import a 4-page SharedMapping at 0x10000 with independent revision & drop counters.
        let old_drops = Arc::new(AtomicUsize::new(0));
        let old_revision = Arc::new(core::sync::atomic::AtomicU64::new(0));
        let old_mapping = mapping(old_drops.clone()).with_external_revision(old_revision.clone());
        let old_device = old_mapping.clone();
        let lease = memory
            .map_imported_resource(base, len, old_mapping)
            .unwrap();

        // 2. Resolve all 4 pages via TaskMemory and hosted hardware fault resolution.
        let task = memory.task_memory().unwrap();
        let (old_owners, old_writes) = resolve_imported_pages(&task, base, pages);
        for write in &old_writes {
            assert!(write.needs_publication());
            assert!(Arc::ptr_eq(
                write.publication_epoch().unwrap(),
                &old_revision
            ));
        }

        // 3. Register two CPUs on HardwareUsers and hand old physical storages to withdrawal.
        let users = HardwareUsers::<Arc<dyn HardwareStorage>, 2>::default();
        users.enter(0);
        users.enter(1);
        let wait = users.withdraw(old_owners).unwrap();
        assert!(!wait.ready());
        assert!(users.stale(0) && users.stale(1));
        assert_eq!(old_drops.load(Ordering::Relaxed), 0);

        // 4. Publish dirty writes, finish task access, partially protect/replace/move, cancel lease & reap.
        let rev_before = old_revision.load(Ordering::Relaxed);
        task.mm()
            .hosted_root()
            .publish_dirty(&old_writes[0])
            .unwrap();
        assert_eq!(old_revision.load(Ordering::Relaxed), rev_before + 1);
        drop(task);
        memory.publish_joined().unwrap();

        memory.protect(base, PAGE_SIZE, Permissions::R).unwrap();
        memory
            .map_fixed(base + PAGE_SIZE, PAGE_SIZE, Permissions::RW)
            .unwrap();
        memory.write(base + PAGE_SIZE, &[0x5a]).unwrap();
        memory
            .remap(
                base + 2 * PAGE_SIZE,
                2 * PAGE_SIZE,
                0x20000,
                2 * PAGE_SIZE,
                false,
            )
            .unwrap();

        drop(lease);
        assert!(memory.mapping_cleanup_pending());
        assert!(memory.reap_mapping_cleanup().unwrap());
        assert!(memory.is_free(base, PAGE_SIZE));
        assert!(memory.is_free(0x20000, 2 * PAGE_SIZE));
        assert_eq!(memory.read_array::<1>(base + PAGE_SIZE).unwrap(), [0x5a]);
        assert_eq!(old_drops.load(Ordering::Relaxed), 0);

        // 5. Reimport an independent 4-page SharedMapping at 0x10000, write known bytes, get new write grants.
        memory.unmap(base + PAGE_SIZE, PAGE_SIZE).unwrap();
        let new_drops = Arc::new(AtomicUsize::new(0));
        let new_revision = Arc::new(core::sync::atomic::AtomicU64::new(0));
        let new_mapping = mapping(new_drops.clone()).with_external_revision(new_revision.clone());
        let new_lease = memory
            .map_imported_resource(base, len, new_mapping)
            .unwrap();
        new_lease.commit();
        for index in 0..pages {
            let marker = [0x40 + index as u8; 8];
            memory.write(base + index * PAGE_SIZE, &marker).unwrap();
        }

        let mut task = memory.task_memory().unwrap();
        let (new_owners, new_writes) = resolve_imported_pages(&task, base, pages);
        for write in &new_writes {
            assert!(Arc::ptr_eq(
                write.publication_epoch().unwrap(),
                &new_revision
            ));
        }

        // 6. Publishing dirty with any old HardwareWriteFrame must fail with InvalidRange
        // without affecting the new allocation's revision, bytes, or exclusive write state.
        let new_rev_before = new_revision.load(Ordering::Relaxed);
        let old_rev_before = old_revision.load(Ordering::Relaxed);
        let mut expected = [0u8; 8];
        let excl_token = task.exclusive_read(base, &mut expected).unwrap();
        assert_eq!(expected, [0x40; 8]);
        for old_write in &old_writes {
            assert_eq!(
                task.mm().hosted_root().publish_dirty(old_write),
                Err(MemoryError::InvalidRange)
            );
        }
        assert_eq!(new_revision.load(Ordering::Relaxed), new_rev_before);
        assert_eq!(old_revision.load(Ordering::Relaxed), old_rev_before);
        for index in 0..pages {
            assert_eq!(
                task.read_array::<8>(base + index * PAGE_SIZE).unwrap(),
                [0x40 + index as u8; 8]
            );
        }
        assert!(task
            .exclusive_write(base, &expected, Some(excl_token))
            .unwrap());

        // 7. Simulated device writes to the cancelled old allocation after cleanup;
        // the new mapping must remain completely unaffected.
        for index in 0..pages {
            unsafe {
                old_device
                    .pointer()
                    .add(index as usize * PAGE_SIZE as usize)
                    .write_volatile(0xee);
            }
        }
        old_revision.fetch_add(1, Ordering::Relaxed);
        external_memory_changed();
        assert_eq!(new_revision.load(Ordering::Relaxed), new_rev_before);
        for index in 0..pages {
            assert_eq!(
                task.read_array::<8>(base + index * PAGE_SIZE).unwrap(),
                [0x40 + index as u8; 8]
            );
        }

        // 8. Verify release ordering: old allocation must never drop before the last
        // live holder releases it, and must drop exactly once afterward.
        match order {
            ReleaseOrder::DeviceFirst => {
                drop(old_device);
                assert_eq!(old_drops.load(Ordering::Relaxed), 0);
                assert!(!wait.ready());
                users.leave(0);
                assert_eq!(old_drops.load(Ordering::Relaxed), 0);
                assert!(!wait.ready());
                users.leave(1);
                assert!(wait.ready());
                assert_eq!(old_drops.load(Ordering::Relaxed), 1);
            }
            ReleaseOrder::CpusFirst => {
                users.leave(0);
                assert_eq!(old_drops.load(Ordering::Relaxed), 0);
                assert!(!wait.ready());
                users.leave(1);
                assert!(wait.ready());
                assert_eq!(old_drops.load(Ordering::Relaxed), 0);
                drop(old_device);
                assert_eq!(old_drops.load(Ordering::Relaxed), 1);
            }
            ReleaseOrder::WaitCancelledFirst => {
                struct NoopWake;
                impl trames_shared::IoWake for NoopWake {
                    fn wake_io(&self, _: &Arc<trames_shared::IoSignal>) {}
                }
                let target: Arc<dyn trames_shared::IoWake> = Arc::new(NoopWake);
                let signal = trames_shared::IoSignal::new(1, Arc::downgrade(&target));
                let subs = wait.subscribe(&signal);
                drop(subs);
                drop(wait);
                drop(signal);
                drop(target);
                assert_eq!(old_drops.load(Ordering::Relaxed), 0);
                users.leave(0);
                assert_eq!(old_drops.load(Ordering::Relaxed), 0);
                drop(old_device);
                assert_eq!(old_drops.load(Ordering::Relaxed), 0);
                users.leave(1);
                assert_eq!(old_drops.load(Ordering::Relaxed), 1);
            }
        }

        // 9. New mapping remains fully readable/writable and drops cleanly on unmap.
        task.write_array(base, [0x99u8; 4]).unwrap();
        assert_eq!(unsafe { new_owners[0].pointer().read_volatile() }, 0x99);
        task.mm()
            .hosted_root()
            .publish_dirty(&new_writes[0])
            .unwrap();
        assert_eq!(new_revision.load(Ordering::Relaxed), new_rev_before + 1);
        drop(new_owners);
        drop(task);
        memory.publish_joined().unwrap();
        assert_eq!(memory.read_array::<4>(base).unwrap(), [0x99u8; 4]);
        memory.write(base, &[0x77u8; 4]).unwrap();
        assert_eq!(memory.read_array::<4>(base).unwrap(), [0x77u8; 4]);
        assert_eq!(new_drops.load(Ordering::Relaxed), 0);
        memory.unmap(base, len).unwrap();
        assert!(memory.is_free(base, len));
        assert_eq!(new_drops.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn imported_lifecycle_withdrawal_reimport_and_release_orders() {
        for order in [
            ReleaseOrder::DeviceFirst,
            ReleaseOrder::CpusFirst,
            ReleaseOrder::WaitCancelledFirst,
        ] {
            check_imported_lifecycle(Memory::default(), order);
            check_imported_lifecycle(Memory::unprojected(DEFAULT_MEMORY_LIMIT), order);
        }
    }

    fn check_same_allocation_reimport_invalidates_old_grant(mut memory: Memory) {
        let base = 0x10000;
        let pages = 4;
        let len = pages * PAGE_SIZE;

        let drops = Arc::new(AtomicUsize::new(0));
        let revision = Arc::new(core::sync::atomic::AtomicU64::new(0));
        let shared = mapping(drops.clone()).with_external_revision(revision.clone());
        let device = shared.clone();
        // Retain the interned SharedPage so re-importing the same physical
        // allocation reuses the exact same SharedPage identity and pointer,
        // isolating mapping-identity (Charge) invalidation.
        let retained_page = shared.shared_page();

        let lease = memory
            .map_imported_resource(base, len, shared.clone())
            .unwrap();
        let task = memory.task_memory().unwrap();
        let (old_owners, old_writes) = resolve_imported_pages(&task, base, pages);
        let old_pointer = old_owners[0].pointer();
        let users = HardwareUsers::<Arc<dyn HardwareStorage>, 2>::default();
        users.enter(0);
        users.enter(1);
        let wait = users.withdraw(old_owners).unwrap();
        task.mm()
            .hosted_root()
            .publish_dirty(&old_writes[0])
            .unwrap();
        drop(task);
        memory.publish_joined().unwrap();

        memory.protect(base, PAGE_SIZE, Permissions::R).unwrap();
        memory
            .map_fixed(base + PAGE_SIZE, PAGE_SIZE, Permissions::RW)
            .unwrap();
        memory
            .remap(
                base + 2 * PAGE_SIZE,
                2 * PAGE_SIZE,
                0x20000,
                2 * PAGE_SIZE,
                false,
            )
            .unwrap();
        drop(lease);
        assert!(memory.reap_mapping_cleanup().unwrap());
        memory.unmap(base + PAGE_SIZE, PAGE_SIZE).unwrap();

        // Remap the exact same physical allocation at the exact same virtual address 0x10000.
        let new_lease = memory.map_imported_resource(base, len, shared).unwrap();
        new_lease.commit();
        memory.write(base, &[0x2a; 8]).unwrap();

        let mut task = memory.task_memory().unwrap();
        let (new_owners, new_writes) = resolve_imported_pages(&task, base, pages);
        assert_eq!(old_pointer, new_owners[0].pointer());
        assert_eq!(old_writes[0].base, new_writes[0].base);
        assert_eq!(old_writes[0].storage, new_writes[0].storage);
        assert!(old_writes[0].physical.ptr_eq(&new_writes[0].physical));
        assert!(old_writes[0].grant.same(&new_writes[0].grant));
        assert!(!old_writes[0].binding.ptr_eq(&new_writes[0].binding));

        let rev_before = revision.load(Ordering::Relaxed);
        let mut expected = [0u8; 8];
        let excl_token = task.exclusive_read(base, &mut expected).unwrap();
        assert_eq!(expected, [0x2a; 8]);
        for old_write in &old_writes {
            assert_eq!(
                task.mm().hosted_root().publish_dirty(old_write),
                Err(MemoryError::InvalidRange)
            );
        }
        assert_eq!(revision.load(Ordering::Relaxed), rev_before);
        assert!(task
            .exclusive_write(base, &expected, Some(excl_token))
            .unwrap());

        task.mm()
            .hosted_root()
            .publish_dirty(&new_writes[0])
            .unwrap();
        assert_eq!(revision.load(Ordering::Relaxed), rev_before + 1);

        drop(new_owners);
        drop(task);
        memory.publish_joined().unwrap();
        memory.unmap(base, len).unwrap();
        assert_eq!(drops.load(Ordering::Relaxed), 0);
        users.leave(0);
        assert_eq!(drops.load(Ordering::Relaxed), 0);
        users.leave(1);
        assert!(wait.ready());
        assert_eq!(drops.load(Ordering::Relaxed), 0);
        drop(retained_page);
        assert_eq!(drops.load(Ordering::Relaxed), 0);
        drop(device);
        assert_eq!(drops.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn reimporting_same_physical_allocation_at_same_va_invalidates_old_write_grant() {
        check_same_allocation_reimport_invalidates_old_grant(Memory::default());
        check_same_allocation_reimport_invalidates_old_grant(Memory::unprojected(
            DEFAULT_MEMORY_LIMIT,
        ));
    }
}
