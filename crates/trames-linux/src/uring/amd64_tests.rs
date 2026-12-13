// SPDX-License-Identifier: GPL-3.0-or-later
use super::tests::{add, cq, setup, sqe};
use super::*;
use crate::{SyscallEntry, SyscallReturn, X86_64Abi};
use trames_memory::{Permissions, X86_64UserMemory, PAGE_SIZE};

fn native(linux: &mut Linux, memory: &mut Memory, number: u64, args: [u64; 6]) -> SyscallReturn {
    let entry = SyscallEntry::<X86_64Abi>::new(number, args, 0x4000, 0x4002);
    linux.dispatch_session_entry_untraced(7, entry, memory, &mut crate::CapturedOutput::default())
}

#[test]
fn native_uring_setup_and_fixed_registration_keep_the_user_address_abi() {
    let mut linux = Linux::new(0);
    let mut memory = Memory::default();
    memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    let bad = 0xab00_0000_0000_1000;
    assert_eq!(
        native(&mut linux, &mut memory, 425, [4, bad, 0, 0, 0, 0]),
        SyscallReturn::Return(0u64.wrapping_sub(14))
    );
    assert!(linux.vfs.urings().is_empty());
    let SyscallReturn::Return(fd) = native(&mut linux, &mut memory, 425, [4, 0x1000, 0, 0, 0, 0])
    else {
        panic!("setup must complete")
    };
    let ring = linux.vfs.uring(fd as u32).unwrap();
    assert_eq!(memory.read_array::<4>(0x1000).unwrap(), 4u32.to_le_bytes());
    memory.write_array(0x1100, bad.to_le_bytes()).unwrap();
    memory.write_array(0x1108, 8u64.to_le_bytes()).unwrap();
    assert_eq!(
        native(&mut linux, &mut memory, 427, [fd, 0, 0x1100, 1, 0, 0]),
        SyscallReturn::Return(0u64.wrapping_sub(14))
    );
    assert!(ring.state.lock().unwrap().buffers.is_none());
    memory.write_array(0x1100, 0x1200u64.to_le_bytes()).unwrap();
    assert_eq!(
        native(&mut linux, &mut memory, 427, [fd, 0, 0x1100, 1, 0, 0]),
        SyscallReturn::Return(0)
    );
    assert!(ring.state.lock().unwrap().buffers.is_some());
    assert_eq!(
        native(&mut linux, &mut memory, 427, [fd, 1, 0, 0, 0, 0]),
        SyscallReturn::Return(0)
    );
    assert!(ring.state.lock().unwrap().buffers.is_none());
}

#[test]
fn native_uring_fixed_sqe_cannot_reintroduce_a_tag_through_a_valid_pin() {
    let (mut linux, mut memory, fd, ring) = setup(4);
    let file = linux.vfs.open_at(-100, b"/fixed", 0x42, 0o600).unwrap();
    memory.write(0x3000, b"original").unwrap();
    memory.write_array(0x2100, 0x3000u64.to_le_bytes()).unwrap();
    memory.write_array(0x2108, 8u64.to_le_bytes()).unwrap();
    assert_eq!(
        native(
            &mut linux,
            &mut memory,
            427,
            [fd as u64, 0, 0x2100, 1, 0, 0]
        ),
        SyscallReturn::Return(0)
    );
    for (address, result) in [(0xab00_0000_0000_3000u64, -14), (0x3000, 8)] {
        let mut entry = sqe(5, file, 0xfedc_ba98_7654_3210);
        entry[16..24].copy_from_slice(&address.to_le_bytes());
        entry[24..28].copy_from_slice(&8u32.to_le_bytes());
        add(&mut memory, &ring, entry);
        assert_eq!(
            native(&mut linux, &mut memory, 426, [fd as u64, 1, 0, 0, 0, 0]),
            SyscallReturn::Return(1)
        );
        assert_eq!(cq(&mut memory, &ring), (0xfedc_ba98_7654_3210, result));
        assert_eq!(
            linux.vfs.stat_fd(file).unwrap()[48..56],
            (if result < 0 { 0u64 } else { 8 }).to_le_bytes()
        );
    }
    assert_eq!(linux.vfs.pread(file, 8, 0).unwrap(), b"original");
}

#[test]
fn native_uring_open_import_normalizes_only_metadata_and_preserves_raw_sqe_flags() {
    let (mut linux, mut memory, fd, ring) = setup(4);
    linux.vfs.import_file(b"/file", b"bytes".to_vec()).unwrap();
    memory.write(0x2000, b"/file\0").unwrap();
    let mut entry = sqe(18, (-100i32) as u32, 71);
    entry[16..24].copy_from_slice(&0x2000u64.to_le_bytes());
    entry[28..32].copy_from_slice(&0x10000u32.to_le_bytes()); // native O_DIRECTORY
    {
        let state = ring.state.lock().unwrap();
        let view = X86_64UserMemory::new(&mut memory);
        let imported = import_request(
            UringSqe(entry),
            0,
            &*state,
            &view,
            7,
            None,
            linux.uring_clock,
            |_| unreachable!(),
        )
        .unwrap();
        assert_eq!(imported.sqe.op_flags(), 0x10000);
        assert_eq!(
            imported.how,
            Some(trames_vfs::OpenHow::legacy(trames_vfs::O_DIRECTORY, 0).unwrap())
        );
    }
    add(&mut memory, &ring, entry);
    assert_eq!(
        native(&mut linux, &mut memory, 426, [fd as u64, 1, 0, 0, 0, 0]),
        SyscallReturn::Return(1)
    );
    assert_eq!(cq(&mut memory, &ring), (71, -20));
    memory.write(0x2000, b"/\0").unwrap();
    memory
        .write_array(0x2200, 0x210000u64.to_le_bytes())
        .unwrap(); // O_PATH | O_DIRECTORY
    memory.write_array(0x2208, [0u8; 16]).unwrap();
    let mut entry = sqe(28, (-100i32) as u32, 72);
    entry[8..16].copy_from_slice(&0x2200u64.to_le_bytes());
    entry[16..24].copy_from_slice(&0x2000u64.to_le_bytes());
    entry[24..28].copy_from_slice(&24u32.to_le_bytes());
    add(&mut memory, &ring, entry);
    assert_eq!(
        native(&mut linux, &mut memory, 426, [fd as u64, 1, 0, 0, 0, 0]),
        SyscallReturn::Return(1)
    );
    let (tag, opened) = cq(&mut memory, &ring);
    assert_eq!(tag, 72);
    assert!(
        opened >= 0,
        "native open_how must validate native directory flags"
    );
    assert_ne!(
        linux.vfs.flags(opened as u32).unwrap() & trames_vfs::O_DIRECTORY,
        0
    );
}

#[test]
fn native_uring_retained_vector_import_keeps_fragments_and_original_ofd() {
    for high_pointer in [false, true] {
        let (mut linux, mut memory, fd, ring) = setup(4);
        linux.vfs.import_file(b"/old", b"kept".to_vec()).unwrap();
        linux.vfs.import_file(b"/new", b"fake".to_vec()).unwrap();
        let file = linux.vfs.open_at(-100, b"/old", 0, 0).unwrap();
        memory.map(0x7000, PAGE_SIZE, Permissions::RW).unwrap();
        let high = 1u64 << 47;
        memory.map(high, PAGE_SIZE, Permissions::RW).unwrap();
        memory.write(0x3000, b"KEEP").unwrap();
        memory.write(high, b"HIGH").unwrap();
        memory
            .write_array(
                0x7ff8,
                (if high_pointer { high } else { 0x3000 }).to_le_bytes(),
            )
            .unwrap();
        let page = crate::direct::file::copyout_tests::install(&mut memory, 0x8000);
        let mut entry = sqe(1, file, 91);
        entry[16..24].copy_from_slice(&0x7ff8u64.to_le_bytes());
        entry[24..28].copy_from_slice(&1u32.to_le_bytes());
        add(&mut memory, &ring, entry);
        let args = [fd as u64, 1, 1, 1, 0, 0];
        let (submitted, ready) = linux
            .uring_enter(args, &mut X86_64UserMemory::new(&mut memory), None, 7)
            .unwrap();
        assert!(!ready);
        assert_eq!(submitted, 1);
        memory
            .write_array(
                0x7ff8,
                (if high_pointer { 0x3000u64 } else { high }).to_le_bytes(),
            )
            .unwrap();
        linux.vfs.close(file).unwrap();
        assert_eq!(linux.vfs.open_at(-100, b"/new", 0, 0).unwrap(), file);
        page.finish();
        memory.write_array(0x8000, 4u64.to_le_bytes()).unwrap();
        linux.progress_uring(&mut X86_64UserMemory::new(&mut memory), 7);
        assert_eq!(
            linux.uring_enter(
                args,
                &mut X86_64UserMemory::new(&mut memory),
                Some(submitted),
                7
            ),
            Ok((1, true))
        );
        assert_eq!(
            cq(&mut memory, &ring),
            (91, if high_pointer { -14 } else { 4 })
        );
        assert_eq!(
            memory.read_array::<4>(0x3000).unwrap(),
            if high_pointer { *b"KEEP" } else { *b"kept" }
        );
        assert_eq!(memory.read_array::<4>(high).unwrap(), *b"HIGH");
        assert_eq!(linux.vfs.read(file, 4).unwrap(), b"fake");
    }
}
