// SPDX-License-Identifier: GPL-3.0-or-later
//! Exercise the actual freestanding memory and image loader archives.
use trames_elf::{GuestAbi, LoaderFor};
use trames_memory::{Memory, MemoryError, Permissions, SharedPage, ADDRESS_LIMIT, PAGE_SIZE};
#[cfg(target_arch = "aarch64")]
type Abi = trames_elf::Aarch64Abi;
#[cfg(target_arch = "x86_64")]
type Abi = trames_elf::X86_64Abi;

pub fn shared_file() {
    use alloc::sync::Arc;
    use trames_shared::{SharedBudget, MAX_SHARED_LENGTH};
    let budget = SharedBudget::new(8192);
    let file = trames_memory::anonymous_file(budget.clone()).unwrap();
    file.set_len(MAX_SHARED_LENGTH).unwrap();
    assert_eq!(budget.available(), 8192);
    let base = 1usize << 40;
    assert_eq!(file.write_at((base - 2) as u64, b"abcd").unwrap(), 4);
    let map = || {
        // SAFETY: one aligned physical page of the retained memory provider.
        unsafe { SharedPage::from_file_mapping(file.map(base, 4096).unwrap()) }
    };
    let page = map();
    let alias = map();
    assert!(Arc::ptr_eq(&page, &alias));
    page.try_with_read(0, 2, |_| {
        let err = file.write_at((base - 1) as u64, b"!Z").unwrap_err();
        let pending = trames_shared::ResourcePending::detail(&err).unwrap();
        assert_eq!(pending.progress, 1);
        assert!(!pending.wait.ready());
        assert!(trames_shared::ResourcePending::from_io(
            &file.read_at(base as u64, 2).unwrap_err()
        )
        .is_some());
        assert!(
            trames_shared::ResourcePending::from_io(&file.set_len(base - 1).unwrap_err()).is_some()
        );
        assert_eq!(file.len(), MAX_SHARED_LENGTH);
        assert_eq!(file.read_at((base - 2) as u64, 2).unwrap(), b"a!");
        pending.wait.clone()
    })
    .map(|wait| assert!(wait.ready()))
    .unwrap();
    file.write_at((base - 1) as u64, b"b").unwrap();
    page.copy_write(0, b"XY");
    assert_eq!(file.read_at((base - 2) as u64, 4).unwrap(), b"abXY");
    file.set_len(base + 1).unwrap();
    let mut tail = [0; 2];
    alias.copy_read(0, &mut tail);
    assert_eq!(&tail, b"X\0");
    file.set_len(base).unwrap();
    file.set_len(base + 4096).unwrap();
    alias.copy_read(0, &mut tail);
    assert_eq!(tail, [0; 2]);
    alias.copy_write(0, b"old");
    assert_eq!(file.read_at(base as u64, 3).unwrap(), [0; 3]);
    // Truncation detached the old frame, but alias still owns its charge.
    // The other page and that pin exhaust the two-frame budget.
    assert_eq!(budget.available(), 0);
    assert!(file.map(base, 4096).is_err());
    file.punch_hole(base - 4096, 4096).unwrap();
    assert_eq!(budget.available(), 4096);
    assert!(!Arc::ptr_eq(&alias, &map()));
    assert_eq!(budget.available(), 0);
    drop(file);
    drop(page);
    assert_eq!(budget.available(), 4096);
    drop(alias);
    assert_eq!(budget.available(), 8192);
}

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
pub fn executable() -> alloc::vec::Vec<u8> {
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
    b
}
pub fn load() {
    let b = executable();
    let initial = trames_elf::load_for::<Abi>(&b, ADDRESS_LIMIT as usize).unwrap();
    assert_eq!(initial.start_entry, 0x1078);
    drop(initial);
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
    use trames_memory::{CpuMemory, SharedAnonymousPages};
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
    let mut view = mm.task_memory().unwrap();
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
    mm.publish_joined().unwrap();
    assert_eq!(mm.read_array::<1>(a + 3).unwrap(), [42]);
}

/// Exercise the same task-copy adapters with the real bare memory implementation.
pub fn task_copies() {
    use trames_execution::SyscallEntry;
    use trames_kernel::{clone::CloneFor, files::Errno, rseq::RseqFor, signal::AltStack};
    let mut mm = Memory::default();
    let base = 0x4000;
    mm.map(base, PAGE_SIZE, Permissions::RW).unwrap();
    let entry = |address| SyscallEntry::<Abi>::new(435, [address, 88, 0, 0, 0, 0], 0, 4);
    mm.write_array(base + 32, 17u64.to_le_bytes()).unwrap();
    let request = CloneFor::import(entry(base), &mut mm).unwrap().unwrap();
    assert_eq!(request.arguments.flags, 17);
    assert!(matches!(
        CloneFor::import(entry(base + PAGE_SIZE - 8), &mut mm),
        Some(Err(Errno(14)))
    ));

    let tls = base + 128;
    let task = RseqFor::<super::GuestLocks<super::BootCpu>>::default();
    let mut args = [tls, 32, 0, 0x53053053, 0, 0];
    assert_eq!(task.call(&mut mm, args), Ok(0));
    assert_eq!(task.resume(&mut mm, 0x1200, 3), Ok(0x1200));
    assert_eq!(mm.read_array::<4>(tls + 4).unwrap(), 3u32.to_le_bytes());
    args[2] = 1;
    assert_eq!(task.call(&mut mm, args), Ok(0));
    assert_eq!(mm.read_array::<4>(tls + 4).unwrap(), u32::MAX.to_le_bytes());

    let stack = AltStack {
        sp: 0x20000,
        size: 65536,
        flags: 0,
    };
    mm.write_array(base, stack.encode(0)).unwrap();
    assert_eq!(AltStack::restore(&mm, base), Ok(stack));

    #[cfg(target_arch = "x86_64")]
    {
        use trames_kernel::x86_64::ArchPrctl;
        let mut state = trames_execution::X86_64UserState::for_exec(0x400000, 0x700000);
        for (cmd, value) in [(0x1002, tls), (0x1003, base)] {
            let mut call =
                ArchPrctl::new(SyscallEntry::new(158, [cmd, value, 0, 0, 0, 0], 0, 2)).unwrap();
            assert_eq!(call.check(&mut state, &mut mm), Some(Ok(0)));
        }
        assert_eq!(mm.read_u64(base).unwrap(), tls);
    }
}

pub fn query_resume() {
    use trames_kernel::{
        query::{Call, Snapshot},
        time::Instant,
    };
    use trames_memory::{CpuMemory, SharedAnonymousPages};
    let mut mm = Memory::default();
    let base = 0x40000;
    let pages = SharedAnonymousPages::default();
    mm.map_backed(base, pages.mapping(1), true, Permissions::RW, false)
        .unwrap();
    mm.write(base, &[1]).unwrap();
    let page = pages.page(0).unwrap().shared_page().unwrap();
    let mut view = mm.task_memory().unwrap();
    let snapshot = Snapshot::new(
        100,
        [0, base, base + 128, 0, 0, 0],
        |_| Ok(0x1234),
        || panic!(),
        |_| panic!(),
    )
    .unwrap();
    let mut op = Call::from_snapshot(snapshot, Instant::now());
    page.try_with_read(0, 8, |_| {
        assert_eq!(op.check(&mut view), None);
        assert!(!op.ready());
        assert_eq!(op.fault().unwrap().address, base);
        assert_eq!(
            view.read_array::<8>(base + 128).unwrap(),
            24u64.to_le_bytes()
        );
        view.write_array(base + 128, 99u64.to_le_bytes()).unwrap();
    })
    .unwrap();
    assert!(op.ready());
    assert_eq!(op.check(&mut view), Some(Ok(0)));
    assert_eq!(view.read_array::<8>(base).unwrap(), 0x1234u64.to_le_bytes());
    assert_eq!(
        view.read_array::<8>(base + 128).unwrap(),
        99u64.to_le_bytes()
    );
    drop(view);
    mm.publish_joined().unwrap();
}
