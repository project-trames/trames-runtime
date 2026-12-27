// SPDX-License-Identifier: GPL-3.0-or-later
//! Retained contiguous native aliases of canonical pinned anonymous pages.
//! First registration may migrate private bytes once; subsequent CPU/GPU access
//! always observes the same physical pages. No polling or copyback is involved.
use crate::*;
use trames_platform::{fd::AsRawFd, FileAliasMapping};

pub struct NativeBuffer {
    pointer: usize,
    length: usize,
    _pin: PinnedBuffer,
    _mappings: Vec<SharedMapping>,
    _aliases: Option<FileAliasMapping>,
}
impl NativeBuffer {
    /// Stable real CPU address; the original native API's synchronization and
    /// ownership contract governs foreign raw access. This grants no Rust refs.
    pub fn pointer(&self) -> *mut u8 {
        self.pointer as *mut u8
    }
    pub fn len(&self) -> usize {
        self.length
    }
    pub fn is_empty(&self) -> bool {
        false
    }
}
impl Memory {
    /// Pin an actual writable anonymous range and retain a contiguous host view.
    /// Original-mm admission must first stop execution and release all Views.
    /// Registered pages retain their pin/charge and cannot be reused on unmap.
    pub fn pin_native_rw(
        &mut self,
        address: u64,
        length: usize,
    ) -> Result<NativeBuffer, MemoryError> {
        if let Some(root) = self.owner.shared() {
            return root.borrow_mut().pin_native_rw(address, length);
        }
        if !self.tasks_idle() {
            return Err(MemoryError::InvalidRange);
        }
        self.publish_joined()?;
        let pin = self.pin_device_pages(address, length)?;
        let pages: Vec<_> = pin.native_pages().collect();
        if pages.iter().any(|page| !page.device_promotable()) {
            return Err(MemoryError::BackingIo(95));
        }
        // Retire existing software CPU aliases before any canonical bytes move.
        // Hardware providers must additionally retire their original GPA below.
        #[cfg(any(feature = "software-execution", test))]
        self.retire_cpu_aliases();
        let mut mappings = Vec::with_capacity(pages.len());
        let mut cursor = 0;
        // Bound one native promotion run, independently of the file budget.
        // Larger ranges retain as many runs as required.
        const RUN_BYTES: usize = 128 * 1024 * 1024;
        while cursor < pages.len() {
            if let Some(mapping) = pages[cursor].file_mapping() {
                mappings.push(mapping);
                cursor += 1;
                continue;
            }
            let begin = cursor;
            while cursor < pages.len()
                && pages[cursor].file_mapping().is_none()
                && (cursor - begin) < RUN_BYTES / PAGE_SIZE as usize
            {
                cursor += 1;
            }
            let file = trames_shared::SharedFile::anonymous().map_err(native_error)?;
            let bytes = (cursor - begin) * PAGE_SIZE as usize;
            file.set_len(bytes).map_err(native_error)?;
            let physical = file.map(0, bytes).map_err(native_error)?;
            // SAFETY: SharedFile owns initialized stable physical storage and
            // cannot shrink it while these mappings remain retained.
            let mapping = unsafe { SharedMapping::from_shared_file(physical) };
            for (index, page) in pages[begin..cursor].iter().enumerate() {
                let target = mapping
                    .with_offset(mapping.allocation_offset() + index * PAGE_SIZE as usize)
                    .ok_or(MemoryError::InvalidRange)?;
                // SAFETY: original execution is stopped; each target is a fresh
                // disjoint page. Old pins retain the original SharedPage object.
                mappings.push(unsafe { page.promote_device_mapping(target)? });
            }
        }
        let first = mappings[0].pointer() as usize;
        let contiguous = mappings
            .iter()
            .enumerate()
            .all(|(i, m)| m.pointer() as usize == first + i * PAGE_SIZE as usize);
        let aliases = if contiguous {
            None
        } else {
            // A 4K guest page cannot replace half of a larger host granule.
            // Native Windows uses 4K pages; Unix direct-contiguous pins above
            // also work on 16K Apple hosts without building such split aliases.
            if trames_platform::page_size() != PAGE_SIZE as usize {
                return Err(MemoryError::BackingIo(95));
            }
            let mut alias = FileAliasMapping::reserve(pages.len() * PAGE_SIZE as usize)
                .map_err(native_error)?;
            let mut at = 0;
            while at < mappings.len() {
                let m = &mappings[at];
                if !m.file_geometry_owned() {
                    return Err(MemoryError::BackingIo(95));
                }
                let fd = m.file_descriptor().ok_or(MemoryError::BackingIo(95))?;
                let offset = m
                    .file_offset()
                    .and_then(|n| n.checked_add(m.allocation_offset() as u64))
                    .ok_or(MemoryError::InvalidRange)?;
                let begin = at;
                at += 1;
                while at < mappings.len() {
                    let next = &mappings[at];
                    if next.file_descriptor().map(|f| f.as_raw_fd()) != Some(fd.as_raw_fd())
                        || next
                            .file_offset()
                            .and_then(|n| n.checked_add(next.allocation_offset() as u64))
                            != Some(offset + ((at - begin) * PAGE_SIZE as usize) as u64)
                    {
                        break;
                    }
                    at += 1;
                }
                alias
                    .map_descriptor(
                        fd,
                        offset,
                        begin * PAGE_SIZE as usize,
                        (at - begin) * PAGE_SIZE as usize,
                    )
                    .map_err(native_error)?;
            }
            Some(alias)
        };
        let base = aliases
            .as_ref()
            .map_or(first, |a| a.pointer().as_ptr() as usize);
        // Same pin identity and mapping journal invalidate only affected CPU
        // bindings. Ordinary loads do not acquire new counters or barriers.
        let start = (address & 0x00ff_ffff_ffff_ffff) & !(PAGE_SIZE - 1);
        for i in 0..pages.len() {
            self.owner
                .edits
                .explicit
                .insert(start + i as u64 * PAGE_SIZE);
        }
        self.owner.revision = self.owner.revision.wrapping_add(1);
        self.owner.discard_projection();
        #[cfg(any(feature = "software-execution", test))]
        self.refresh_mapping_mmu(start, pages.len() as u64 * PAGE_SIZE);
        self.invalidate_translations();
        Ok(NativeBuffer {
            pointer: base + (address & (PAGE_SIZE - 1)) as usize,
            length,
            _pin: pin,
            _mappings: mappings,
            _aliases: aliases,
        })
    }
}
fn native_error(error: trames_shared::io::Error) -> MemoryError {
    // Windows native error numbers are not Linux errno values.
    match error.kind() {
        trames_shared::io::ErrorKind::OutOfMemory => MemoryError::BackingIo(12),
        trames_shared::io::ErrorKind::Unsupported => MemoryError::BackingIo(95),
        _ => MemoryError::BackingIo(5),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::sync::Arc;
    use core::{
        sync::atomic::AtomicBool, sync::atomic::AtomicUsize, sync::atomic::Ordering::Relaxed,
    };

    #[test]
    fn native_alias_keeps_registered_bytes_live_through_cpu_views_fork_and_unmap() {
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE * 3, Permissions::RW).unwrap();
        memory.write(0x1ffe, b"abcd").unwrap();
        let original = memory.pin_rw(0x1000, (PAGE_SIZE * 3) as usize).unwrap();
        let native = memory.pin_native_rw(0x1ffe, 8).unwrap();
        assert_eq!(native.len(), 8);
        unsafe {
            core::ptr::copy_nonoverlapping(b"native!!".as_ptr(), native.pointer(), 8);
        }
        assert_eq!(memory.read_array::<8>(0x1ffe).unwrap(), *b"native!!");
        assert_eq!(original.read(4094, 8).unwrap(), b"native!!");
        let mut registry = parallel::Registry::default();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.write(0x1ffe, b"view!!!!").unwrap();
        assert_eq!(
            unsafe { core::slice::from_raw_parts(native.pointer(), 8) },
            b"view!!!!"
        );
        drop(view);
        memory.publish_joined().unwrap();
        let mut child = memory.clone();
        child.write(0x1ffe, b"child!!!").unwrap();
        assert_eq!(original.read(4094, 8).unwrap(), b"view!!!!");
        memory.unmap(0x1000, PAGE_SIZE * 3).unwrap();
        memory.map(0x1000, PAGE_SIZE * 3, Permissions::RW).unwrap();
        memory.write(0x1ffe, b"new!!!!!").unwrap();
        assert_eq!(
            unsafe { core::slice::from_raw_parts(native.pointer(), 8) },
            b"view!!!!"
        );
        original.write(4094, b"retained").unwrap();
        assert_eq!(
            unsafe { core::slice::from_raw_parts(native.pointer(), 8) },
            b"retained"
        );
        assert_eq!(memory.read_array::<8>(0x1ffe).unwrap(), *b"new!!!!!");
    }

    #[test]
    fn dxg_shared_anonymous_alias_survives_fork_and_address_reuse() {
        let mut memory = Memory::default();
        memory
            .map_shared_anonymous(0x1000, 2 * PAGE_SIZE, Permissions::RW, false)
            .unwrap();
        memory.write(0x1ffe, b"cuda").unwrap();
        assert!(memory.pin_rw(0x1000, 4096).is_err());
        let native = memory.pin_native_rw(0x1000, 8192).unwrap();
        let mut child = memory.clone();
        let at = native.pointer().wrapping_add(4094);
        // SAFETY: the native pin retains these four contiguous bytes. All
        // CPU access is ordered before or after this simulated device store.
        unsafe { core::ptr::copy_nonoverlapping(b"gpu!".as_ptr(), at, 4) };
        assert_eq!(memory.read_array::<4>(0x1ffe).unwrap(), *b"gpu!");
        assert_eq!(child.read_array::<4>(0x1ffe).unwrap(), *b"gpu!");
        memory.unmap(0x1000, 2 * PAGE_SIZE).unwrap();
        memory.map(0x1000, 2 * PAGE_SIZE, Permissions::RW).unwrap();
        child.write(0x1ffe, b"cpu!").unwrap();
        assert_eq!(memory.read_array::<4>(0x1ffe).unwrap(), [0; 4]);
        // SAFETY: child store completed and the original alias is retained.
        assert_eq!(unsafe { core::slice::from_raw_parts(at, 4) }, b"cpu!");
    }

    #[test]
    fn dxg_resident_offer_becomes_the_original_shared_cpu_storage() {
        let mut memory = Memory::default();
        memory
            .map_shared_anonymous(0x1000, 2 * PAGE_SIZE, Permissions::RW, false)
            .unwrap();
        memory.write(0x1ffe, b"abcd").unwrap();
        #[repr(align(4096))]
        struct Pages([u8; 8192]);
        let mut pages = Box::new(Pages([0; 8192]));
        // SAFETY: the retained allocation is aligned, initialized and exclusive.
        let mapping = unsafe { SharedMapping::from_allocation(pages.0.as_mut_ptr(), 8192, pages) };
        // SAFETY: newly allocated disjoint whole pages at a joined boundary.
        let (pin, _) =
            unsafe { memory.pin_device_ram(0x1000, 8192, || Some(mapping.clone())) }.unwrap();
        assert_eq!(pin.read(4094, 4).unwrap(), b"abcd");
        memory.write(0x1ffe, b"live").unwrap();
        // SAFETY: the shared mapping remains retained, no concurrent writes.
        assert_eq!(
            unsafe { core::slice::from_raw_parts(mapping.pointer().add(4094), 4) },
            b"live"
        );
        let child = memory.clone();
        pin.write(4094, b"back").unwrap();
        assert_eq!(child.read_array::<4>(0x1ffe).unwrap(), *b"back");
        drop(pin);
        // A second live shared-mm owner still blocks a new registration.
        assert!(matches!(
            unsafe { memory.pin_device_ram(0x2000, 4096, || None) },
            Err(MemoryError::BackingIo(95))
        ));
        drop(child);
        let (_, sub) =
            unsafe { memory.pin_device_ram(0x2000, 4096, || panic!("reallocated")) }.unwrap();
        assert_eq!(sub.pointer(), mapping.pointer().wrapping_add(4096));
        assert!(unsafe { memory.pin_device_ram(0x1000, 8192, || None) }.is_ok());
        memory.map(0x3000, PAGE_SIZE, Permissions::RW).unwrap();
        assert!(matches!(
            unsafe { memory.pin_device_ram(0x2000, 8192, || panic!("shared relocation")) },
            Err(MemoryError::BackingIo(95))
        ));
    }

    #[test]
    fn dxg_resident_reregistration_reuses_ram_and_only_moves_idle_private_bytes() {
        #[repr(align(4096))]
        struct Pages<const N: usize>([u8; N]);
        fn fresh<const N: usize>() -> Option<SharedMapping> {
            let mut pages = Box::new(Pages([0; N]));
            // SAFETY: the retained allocation is aligned, initialized and exclusive.
            Some(unsafe { SharedMapping::from_allocation(pages.0.as_mut_ptr(), N, pages) })
        }
        let mut memory = Memory::default();
        // Resident registration runs on hardware. Once the last pin is
        // dropped a software CPU is free to regroup bytes in its arena.
        memory.prepare_hardware().unwrap();
        memory.map(0x1000, 5 * PAGE_SIZE, Permissions::RW).unwrap();
        memory.write(0x2ffe, b"data").unwrap();
        memory.write(0x4fff, &[0x42, 0x43]).unwrap();
        // SAFETY: joined original and fresh disjoint whole pages each time.
        let (pin, original) =
            unsafe { memory.pin_device_ram(0x2000, 8192, fresh::<8192>) }.unwrap();
        assert_eq!(pin.read(4094, 4).unwrap(), b"data");
        assert!(matches!(
            unsafe { memory.pin_device_ram(0x1000, 16384, fresh::<16384>) },
            Err(MemoryError::BackingIo(95))
        ));
        drop(pin);
        let (sub, subset) =
            unsafe { memory.pin_device_ram(0x3000, 4096, || panic!("reallocated")) }.unwrap();
        assert_eq!(subset.pointer(), original.pointer().wrapping_add(4096));
        sub.write(0, b"ne").unwrap();
        drop(sub);
        let guard = memory.pin_rw(0x2123, 1).unwrap();
        assert!(matches!(
            unsafe { memory.pin_device_ram(0x1000, 16384, fresh::<16384>) },
            Err(MemoryError::BackingIo(95))
        ));
        drop(guard);
        let (expanded, new) =
            unsafe { memory.pin_device_ram(0x1000, 16384, fresh::<16384>) }.unwrap();
        assert_ne!(new.pointer(), original.pointer());
        assert_eq!(expanded.read(8190, 4).unwrap(), b"dane");
        expanded.write(8190, b"live").unwrap();
        assert_eq!(memory.read_array::<4>(0x2ffe).unwrap(), *b"live");
        assert_eq!(memory.read_array::<2>(0x4fff).unwrap(), [0x42, 0x43]);
        drop(expanded);
        let (_, exact) =
            unsafe { memory.pin_device_ram(0x1000, 16384, || panic!("reallocated")) }.unwrap();
        assert_eq!(exact.pointer(), new.pointer());
    }

    #[test]
    fn overlapping_native_pins_alias_existing_distinct_physical_files() {
        if trames_platform::page_size() != 4096 {
            return;
        }
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE * 3, Permissions::RW).unwrap();
        let first = memory.pin_native_rw(0x1000, 4096).unwrap();
        let last = memory.pin_native_rw(0x3000, 4096).unwrap();
        let whole = memory.pin_native_rw(0x1000, 3 * 4096).unwrap();
        unsafe {
            first.pointer().write_volatile(17);
            whole.pointer().add(8192).write_volatile(29);
        }
        assert_eq!(unsafe { whole.pointer().read_volatile() }, 17);
        assert_eq!(unsafe { last.pointer().read_volatile() }, 29);
        assert_eq!(memory.read_array::<1>(0x1000).unwrap(), [17]);
        assert_eq!(memory.read_array::<1>(0x3000).unwrap(), [29]);
        let original = first._pin.native_pages().next().unwrap();
        assert!(Arc::ptr_eq(
            &original,
            &whole._pin.native_pages().next().unwrap()
        ));
        assert!(Arc::ptr_eq(&original, &first._mappings[0].shared_page()));
        assert!(Arc::ptr_eq(&original, &whole._mappings[0].shared_page()));
    }

    #[repr(align(4096))]
    struct Bytes(core::cell::UnsafeCell<[u8; 4096]>);
    struct Private {
        bytes: Box<Bytes>,
        retired: AtomicBool,
        hosts: AtomicUsize,
        movable: bool,
    }
    // SAFETY: tests stop hardware; byte actors follow the original page guards.
    unsafe impl Send for Private {}
    unsafe impl Sync for Private {}
    unsafe impl HardwareStorage for Private {
        fn pointer(&self) -> *mut u8 {
            self.bytes.0.get().cast()
        }
        fn physical_address(&self) -> u64 {
            0x4000_0000
        }
        fn is_live(&self) -> bool {
            !self.retired.load(Relaxed)
        }
        fn relocatable(&self) -> bool {
            self.movable
        }
        unsafe fn retire_for_relocation(&self) -> bool {
            assert!(self.hosts.load(Relaxed) > 0);
            self.retired.store(true, Relaxed);
            true
        }
        fn begin_host_access(&self) {
            self.hosts.fetch_add(1, Relaxed);
        }
        fn end_host_access(&self) {
            assert!(self.hosts.fetch_sub(1, Relaxed) > 0);
        }
    }
    #[test]
    fn first_native_registration_retires_only_explicitly_movable_private_hardware() {
        for movable in [false, true] {
            let storage = Arc::new(Private {
                bytes: Box::new(Bytes(core::cell::UnsafeCell::new([41; 4096]))),
                retired: AtomicBool::new(false),
                hosts: AtomicUsize::new(0),
                movable,
            });
            let mut memory = Memory::default();
            memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
            memory.write(0x1000, &[41; 4096]).unwrap();
            // Exercise hardware relocation, as real hardware executors do.
            // A Linux 4K software-MMU alias would otherwise rehome the page
            // during pinning before reaching the hardware retirement contract.
            memory.prepare_hardware().unwrap();
            let page = Arc::new(SharedPage::from_hardware(storage.clone()));
            unsafe {
                memory
                    .bind_hardware_page(0x1000, page, false, false)
                    .unwrap();
            }
            let result = memory.pin_native_rw(0x1000, 4096);
            assert_eq!(result.is_ok(), movable);
            assert_eq!(storage.is_live(), !movable);
            assert_eq!(storage.hosts.load(Relaxed), 0);
            assert_eq!(memory.read_array::<1>(0x1000).unwrap(), [41]);
            if let Ok(pin) = result {
                assert_ne!(pin.pointer(), storage.pointer());
                unsafe {
                    pin.pointer().write_volatile(73);
                }
                assert_eq!(memory.read_array::<1>(0x1000).unwrap(), [73]);
            }
        }
    }
}
