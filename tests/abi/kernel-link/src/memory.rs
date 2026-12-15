// SPDX-License-Identifier: GPL-3.0-or-later
//! Exercise the actual freestanding memory and image loader archives.
use trames_elf::{GuestAbi, LoaderFor};
use trames_memory::{Memory, MemoryError, Permissions, SharedPage, ADDRESS_LIMIT, PAGE_SIZE};
#[cfg(target_arch = "aarch64")]
type Abi = trames_elf::Aarch64Abi;
#[cfg(target_arch = "x86_64")]
type Abi = trames_elf::X86_64Abi;

pub fn regions() {
    let page = SharedPage::zero();
    let wait = page
        .try_with_write(0, 8, |bytes| {
            bytes[0] = 17;
            let Err(MemoryError::Pending(fault)) = page.try_with_read(0, 1, |_| panic!()) else {
                panic!()
            };
            assert!(!fault.wait.ready());
            page.try_with_write(64, 1, |out| out[0] = 42).unwrap();
            assert!(!fault.wait.ready());
            fault.wait
        })
        .unwrap();
    assert!(wait.ready());
    assert_eq!(
        page.try_with_read(0, 65, |b| (b[0], b[64])).unwrap(),
        (17, 42)
    );
}
pub fn load() {
    let mut b = alloc::vec![0u8;124];
    b[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    for (offset, value) in [
        (16, 2u16),
        (18, Abi::ELF_MACHINE),
        (52, 64),
        (54, 56),
        (56, 1),
    ] {
        b[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }
    for (offset, value) in [(20, 1u32), (64, 1), (68, 5), (120, 0x1234abcd)] {
        b[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    for (offset, value) in [
        (24, 0x1078u64),
        (32, 64),
        (80, 0x1000),
        (96, 124),
        (104, 256),
        (112, PAGE_SIZE),
    ] {
        b[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }
    let mut loader = LoaderFor::<Abi>::new(b, ADDRESS_LIMIT as usize, None, None).unwrap();
    let mut image = loader.run().unwrap().unwrap();
    assert_eq!(image.phdr, Some(0x1040));
    assert_eq!(image.start_entry, 0x1078);
    assert_eq!(
        image.memory.fetch_u32(image.start_entry).unwrap(),
        0x1234abcd
    );
    assert_eq!(image.memory.read_u64(0x1080).unwrap(), 0);
    assert!(matches!(
        image.memory.write(image.entry, &[0]),
        Err(MemoryError::Permission { .. })
    ));
}
pub fn fork() {
    let mut parent = Memory::default();
    let base = 0x40000;
    parent.map(base, 2 * PAGE_SIZE, Permissions::RW).unwrap();
    assert_eq!(parent.resident_bytes(), 0);
    parent.write(base, &[17]).unwrap();
    assert_eq!(parent.resident_bytes(), PAGE_SIZE as usize);
    let mut child = parent.clone();
    child.write(base, &[42]).unwrap();
    assert_eq!(parent.read_array::<1>(base).unwrap(), [17]);
    assert_eq!(child.read_array::<1>(base).unwrap(), [42]);
    child.unmap(base, PAGE_SIZE).unwrap();
    assert_eq!(child.resident_bytes(), 0);
    assert_eq!(parent.read_array::<1>(base).unwrap(), [17]);
}

pub fn alias() {
    use trames_memory::{parallel::Registry, CpuMemory, SharedAnonymousPages};
    let mut mm = Memory::default();
    let a = 0x80000;
    let b = 0xa0000;
    let pages = SharedAnonymousPages::default();
    mm.map_backed(a, pages.mapping(1), true, Permissions::RW, false)
        .unwrap();
    mm.map_backed(b, pages.mapping(1), true, Permissions::RW, false)
        .unwrap();
    mm.write(a + 3, &[17]).unwrap();
    let page = pages.page(0).unwrap().shared_page().unwrap();
    let mut registry = Registry::default();
    let mut view = mm.parallel_view(&mut registry).unwrap();
    assert_eq!(view.read_array::<1>(b + 3).unwrap(), [17]);
    let wait = page
        .try_with_read(3, 1, |bytes| {
            let Err(MemoryError::Pending(fault)) = view.write_array(b + 3, [42]) else {
                panic!()
            };
            assert_eq!(fault.address, b + 3);
            assert_eq!(bytes, [17]);
            assert!(!fault.wait.ready());
            fault.wait
        })
        .unwrap();
    assert!(wait.ready());
    view.write_array(b + 3, [42]).unwrap();
    assert_eq!(view.read_array::<1>(a + 3).unwrap(), [42]);
    drop(view);
    mm.commit_parallel().unwrap();
    assert_eq!(mm.read_array::<1>(a + 3).unwrap(), [42]);
}
