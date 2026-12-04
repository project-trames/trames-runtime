// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::{Permissions, PAGE_SIZE};
#[test]
fn amd64_pin_keeps_original_pages_and_rejects_tagged_or_high_ranges() {
    let mut memory = Memory::default();
    memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    memory.map(1 << 47, PAGE_SIZE, Permissions::RW).unwrap();
    memory.write(0x1000, b"original").unwrap();
    let pin = X86_64Abi::with_user(&mut memory, |view| {
        for address in [0xab00_0000_0000_1000, 1 << 47, u64::MAX] {
            assert!(view.pin_buffer_rw(address, 8).unwrap().is_err());
        }
        view.pin_buffer_rw(0x1000, 8).unwrap().unwrap()
    });
    memory.unmap(0x1000, PAGE_SIZE).unwrap();
    assert_eq!(pin.read(0, 8).unwrap(), b"original");
    memory.map(0x1000, PAGE_SIZE, Permissions::R).unwrap();
    assert!(X86_64UserMemory::new(&mut memory)
        .pin_buffer_rw(0x1000, 8)
        .unwrap()
        .is_err());
}
#[test]
fn arm_factory_is_the_original_type_and_amd64_cannot_alias_tagged_or_high_mappings() {
    let mut memory = Memory::default();
    memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    let high = 1u64 << 47;
    memory.map(high, PAGE_SIZE, Permissions::RW).unwrap();
    memory.write(0x1000, b"LOW\0").unwrap();
    memory.write(high, b"HIGH").unwrap();
    Aarch64Abi::with_user(&mut memory, |original: &mut Memory| {
        assert_eq!(
            original.read_array::<4>(0xab00_0000_0000_1000).unwrap(),
            *b"LOW\0"
        );
    });
    X86_64Abi::with_user(&mut memory, |view| {
        for bad in [high, 0xab00_0000_0000_1000, u64::MAX] {
            assert!(view.read_array::<4>(bad).is_err());
            assert!(view.write(bad, b"BAD!").is_err());
            assert!(view.read_c_string(bad, 16).is_err());
        }
        assert_eq!(view.read_c_string(0x1000, 16).unwrap(), b"LOW");
    });
    assert_eq!(memory.read_array::<4>(0x1000).unwrap(), *b"LOW\0");
    assert_eq!(memory.read_array::<4>(high).unwrap(), *b"HIGH");
}
#[test]
fn bounds_checks_do_not_reinterpret_permissions_or_modify_storage_on_failure() {
    let mut memory = Memory::default();
    let last = X86_64Abi::ADDRESS_LIMIT - PAGE_SIZE;
    memory.map(last, PAGE_SIZE, Permissions::RW).unwrap();
    memory.write(last + PAGE_SIZE - 4, b"KEEP").unwrap();
    let mut view = X86_64UserMemory::new(&mut memory);
    assert!(view.write(last + PAGE_SIZE - 4, b"CROSSING").is_err());
    assert_eq!(
        view.read_array::<4>(last + PAGE_SIZE - 4).unwrap(),
        *b"KEEP"
    );
    assert!(view.check_user_range(u64::MAX, 2).is_err());
    assert!(view.check_user_range(X86_64Abi::ADDRESS_LIMIT, 0).is_ok());
    let mut ran = false;
    assert!(view
        .cpu_store_chunk(1 << 47, 1, |_| {
            ran = true;
        })
        .is_err());
    assert!(!ran);
}
#[test]
fn valid_cross_page_c_string_and_copy_use_the_same_backing_and_permissions() {
    let mut memory = Memory::default();
    memory.map(0x1000, 2 * PAGE_SIZE, Permissions::RW).unwrap();
    memory.write(0x1ffe, b"cross\0").unwrap();
    X86_64Abi::with_user(&mut memory, |view| {
        assert_eq!(view.read_c_string(0x1ffe, 64).unwrap(), b"cross");
        assert!(view.read_c_string(0x1ffe, 2).is_err());
        view.write(0x1ffe, b"same\0").unwrap();
    });
    assert_eq!(memory.read_array::<5>(0x1ffe).unwrap(), *b"same\0");
    memory.protect(0x1000, PAGE_SIZE, Permissions::R).unwrap();
    assert!(X86_64UserMemory::new(&mut memory)
        .write(0x1000, b"x")
        .is_err());
}

#[test]
fn amd64_mapping_capabilities_preserve_provider_custody_and_residency() {
    let mut memory = Memory::default();
    memory.map(0x1000, 2 * PAGE_SIZE, Permissions::RW).unwrap();
    memory.write(0x1000, b"original").unwrap();
    memory.reserve(0x4000, PAGE_SIZE, false).unwrap();
    memory.bind_numa_policy(0x1000, PAGE_SIZE, 2).unwrap();
    memory
        .set_range_lock(0x1000, PAGE_SIZE, Some(true))
        .unwrap();
    let before = memory.resident_bytes();
    fn observe(m: &mut impl CpuMemory) {
        X86_64Abi::with_user(m, |user| {
            assert_eq!(user.validate_mapped(0x4000, PAGE_SIZE), Some(Ok(())));
            assert_eq!(user.resident(0x1000, 2 * PAGE_SIZE), Some(Ok(vec![1, 0])));
            assert_eq!(user.resident(0x4000, PAGE_SIZE), Some(Ok(vec![0])));
            assert!(user
                .prepare_sync(0x1000, PAGE_SIZE)
                .unwrap()
                .unwrap()
                .is_empty());
            assert_eq!(user.numa_mode_at(0x1000), 2);
            assert!(user.range_locked(0x1000, PAGE_SIZE));
            assert!(!user.range_locked(0x2000, PAGE_SIZE));
            for bad in [0xab00_0000_0000_1000, 1 << 47, u64::MAX - PAGE_SIZE + 1] {
                assert_eq!(
                    user.validate_mapped(bad, PAGE_SIZE),
                    Some(Err(MemoryError::Unmapped(bad)))
                );
                assert_eq!(
                    user.resident(bad, PAGE_SIZE),
                    Some(Err(MemoryError::Unmapped(bad)))
                );
                assert!(matches!(
                    user.prepare_sync(bad, PAGE_SIZE),
                    Some(Err(MemoryError::Unmapped(_)))
                ));
                assert_eq!(
                    user.advise_fork(bad, PAGE_SIZE, 16),
                    Some(Err(MemoryError::Unmapped(bad)))
                );
            }
        });
    }
    observe(&mut memory);
    let mut registry = crate::parallel::Registry::default();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    observe(&mut view);
    X86_64Abi::with_user(&mut view, |user| {
        assert!(user.mapping_owner().is_none());
        assert_eq!(user.advise_fork(0x1000, PAGE_SIZE, 16), None);
    });
    drop(view);
    X86_64Abi::with_owner(&mut memory, |user| {
        assert!(user.mapping_owner().is_some());
        assert_eq!(user.advise_fork(0x1000, PAGE_SIZE, 16), Some(Ok(())));
    });
    assert!(!memory.mapping_dumpable(0x1000));
    assert_eq!(
        memory.resident_bytes(),
        before,
        "observations do not fault pages in"
    );
    assert_eq!(memory.read_array::<8>(0x1000).unwrap(), *b"original");
}

#[test]
fn amd64_gpu_import_preserves_checkpoint_custody_and_shared_bytes() {
    use std::alloc::{Layout, alloc_zeroed, dealloc};
    struct Allocation(usize, Layout);
    impl Drop for Allocation {
        fn drop(&mut self) {
            unsafe { dealloc(self.0 as *mut u8, self.1) };
        }
    }
    let size = crate::host_mapping_granule();
    let layout = Layout::from_size_align(size, size).unwrap();
    let pointer = unsafe { alloc_zeroed(layout) };
    assert!(!pointer.is_null());
    // SAFETY: the mapping retains initialized, aligned storage until all aliases
    // are gone. This test observes it only through the shared memory providers.
    let mapping = unsafe {
        crate::SharedMapping::from_allocation(pointer, size, Allocation(pointer as usize, layout))
    };
    let address = 0x10000;
    let mut memory = Memory::default();
    memory.map(address, size as u64, Permissions::RW).unwrap();
    memory.write(address, b"before").unwrap();
    let mut registry = crate::parallel::Registry::default();
    let mut worker = memory.parallel_view(&mut registry).unwrap();
    X86_64Abi::with_user(&mut worker, |user| {
        assert!(!user.can_import_mapping());
        assert!(
            user.import_mapping(address, size as u64, mapping.clone())
                .is_err()
        );
        assert_eq!(user.read_array::<6>(address).unwrap(), *b"before");
    });
    drop(worker);
    X86_64Abi::with_user(&mut memory, |user| {
        assert!(user.can_import_mapping());
        for bad in [0xab00_0000_0001_0000, 1 << 47, u64::MAX - PAGE_SIZE + 1] {
            assert!(
                user.import_mapping(bad, size as u64, mapping.clone())
                    .is_err()
            );
        }
        assert_eq!(user.read_array::<6>(address).unwrap(), *b"before");
        user.import_mapping(address, size as u64, mapping.clone())
            .unwrap();
        user.write(address, b"shared").unwrap();
    });
    let mut alias = Memory::default();
    alias.map(address, size as u64, Permissions::RW).unwrap();
    alias.import_mapping(address, size as u64, mapping).unwrap();
    assert_eq!(alias.read_array::<6>(address).unwrap(), *b"shared");
    alias.write(address, b"device").unwrap();
    assert_eq!(memory.read_array::<6>(address).unwrap(), *b"device");
    memory
        .protect(address, size as u64, Permissions::R)
        .unwrap();
    assert!(
        X86_64UserMemory::new(&mut memory)
            .write(address, b"bad")
            .is_err()
    );
}
