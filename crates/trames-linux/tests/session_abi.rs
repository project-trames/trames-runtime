// SPDX-License-Identifier: GPL-3.0-or-later
//! Resource dispatch must preserve native entry identity and wire arguments.
use trames_execution::{Aarch64Abi, SyscallEntry, X86_64Abi};
use trames_linux::{Linux, SessionSyscallAbi, SyscallReturn};

#[cfg(feature = "guest-amd64")]
#[test]
fn native_epoll_entries_keep_raw_identity_and_use_shared_waits() {
    use trames_linux::{DirectSyscalls, RetainedWait};
    let mut linux = Linux::new(0);
    let mut memory = trames_memory::Memory::default();
    memory
        .map(0x1000, 4096, trames_memory::Permissions::RW)
        .unwrap();
    let mut output = trames_linux::CapturedOutput::default();
    for size in [0, u32::MAX as u64, 0x8000_0000] {
        let entry = SyscallEntry::<X86_64Abi>::new(213, [size, 0, 0, 0, 0, 0], 0, 2);
        assert_eq!(
            linux.dispatch_session_entry_untraced(1, entry, &mut memory, &mut output),
            SyscallReturn::Return(0u64.wrapping_sub(22))
        );
    }
    for (number, flags) in [(213, 1), (213, 0x1_0000_0001), (291, 0x80000)] {
        let entry = SyscallEntry::<X86_64Abi>::new(number, [flags, 0, 0, 0, 0, 0], 0, 2);
        let SyscallReturn::Return(fd) =
            linux.dispatch_session_entry_untraced(1, entry, &mut memory, &mut output)
        else {
            panic!("create must complete")
        };
        assert!(fd < 1024);
        assert_eq!(
            linux.vfs.flags(fd as u32).unwrap() & 0x80000 != 0,
            number == 291
        );
        linux.vfs.close(fd as u32).unwrap();
    }
    let epoll = linux.vfs.epoll_create(0).unwrap();
    let direct = DirectSyscalls::new(linux.vfs.direct_descriptors());
    memory.write_array(0x1100, [0u8; 16]).unwrap();
    memory.write_array(0x1120, 0x1234u64.to_le_bytes()).unwrap();
    for number in [281, 441] {
        let args = [
            epoll as u64,
            0x1200,
            2,
            if number == 441 { 0x1100 } else { 0 },
            0x1120,
            8,
        ];
        let entry = SyscallEntry::<X86_64Abi>::new(number, args, 0x4000, 0x4002);
        let call = X86_64Abi::session_call(entry);
        assert_eq!(entry.number, number);
        assert_eq!(entry.args, args);
        assert_eq!(call.number, if number == 441 { 441 } else { 22 });
        let wait = RetainedWait::prepare_joined(&linux.vfs, &memory, call.number, call.args, None)
            .unwrap()
            .unwrap();
        assert_eq!(wait.mask, Some(0x1234));
        assert!(wait.deadline.is_some());
        assert_eq!(wait.check(&mut memory), Ok(0));
        let mut invalid = call.args;
        invalid[5] = 16;
        assert!(matches!(
            RetainedWait::prepare_joined(&linux.vfs, &memory, call.number, invalid, None),
            Some(Err(trames_vfs::Errno(22)))
        ));
    }
    let entry =
        SyscallEntry::<X86_64Abi>::new(232, [epoll as u64, 0x1200, 1, 30000, u64::MAX, 1], 0, 2);
    let call = X86_64Abi::session_call(entry);
    assert_eq!(call.args[4..], [0, 0]);
    assert_eq!(direct.invoke(call.number, call.args, &mut memory), None);
}

#[test]
fn clone_reorders_only_the_internal_operation() {
    let raw = SyscallEntry::<X86_64Abi>::new(56, [1, 2, 3, 4, 5, 6], 0x4000, 0x4002);
    let operation = X86_64Abi::session_call(raw);
    assert_eq!(operation.number, 220);
    assert_eq!(operation.args, [1, 2, 3, 5, 4, 0]);
    assert_eq!(raw.number, 56);
    assert_eq!(raw.args, [1, 2, 3, 4, 5, 6]);
    assert_eq!(raw.instruction_pc, 0x4000);
    assert_eq!(raw.resume_pc, 0x4002);
    let arm = SyscallEntry::<Aarch64Abi>::new(220, operation.args, 0x5000, 0x5004);
    assert_eq!(Aarch64Abi::session_call(arm), operation);
}

#[test]
fn x32_and_unknown_entries_never_alias_shared_task_operations() {
    for number in [0x4000_0039, 0x4000_0038, 0xffff_ffff, 512] {
        let entry = SyscallEntry::<X86_64Abi>::new(number, [0; 6], 0x4000, 0x4002);
        let mut linux = Linux::new(0);
        let mut memory = trames_memory::Memory::default();
        let mut output = trames_linux::CapturedOutput::default();
        assert_eq!(
            linux.dispatch_session_entry_untraced(1, entry, &mut memory, &mut output),
            SyscallReturn::Return(0u64.wrapping_sub(38))
        );
    }
}

#[test]
fn session_copy_rejects_tagged_amd64_addresses() {
    let mut linux = Linux::new(0);
    let mut memory = trames_memory::Memory::default();
    memory
        .map(0x1000, 4096, trames_memory::Permissions::RW)
        .unwrap();
    let mut output = trames_linux::CapturedOutput::default();
    let entry = SyscallEntry::<X86_64Abi>::new(63, [0xab00_0000_0000_1000, 0, 0, 0, 0, 0], 0, 2);
    assert_eq!(
        linux.dispatch_session_entry_untraced(1, entry, &mut memory, &mut output),
        SyscallReturn::Return(0u64.wrapping_sub(14))
    );
    assert_eq!(memory.read_array::<8>(0x1000).unwrap(), [0; 8]);
}

#[cfg(feature = "guest-amd64")]
#[test]
fn native_poll_uses_scalar_timeouts_and_ppoll_ignores_the_sixth_register() {
    use trames_linux::{DirectSyscalls, RetainedWait};
    let mut linux = Linux::new(0);
    let [reader, writer] = linux.vfs.pipe(0).unwrap();
    linux.vfs.write(writer, b"ready").unwrap();
    let direct = DirectSyscalls::new(linux.vfs.direct_descriptors());
    let mut memory = trames_memory::Memory::default();
    memory
        .map(0x1000, 4096, trames_memory::Permissions::RW)
        .unwrap();
    memory.write_array(0x1000, reader.to_le_bytes()).unwrap();
    memory.write_array(0x1004, 1u32.to_le_bytes()).unwrap();
    for timeout in [0, 1, 1000, u32::MAX as u64, 0xffff_fffe] {
        let raw =
            SyscallEntry::<X86_64Abi>::new(7, [0x1000, 1, timeout, u64::MAX, u64::MAX, 1], 0, 2);
        let call = X86_64Abi::session_call(raw);
        assert_eq!(call.number, 73);
        assert_eq!(&call.args[3..5], &[0, 0]);
        assert_eq!(
            direct.invoke(call.number, call.args, &mut memory),
            Some(Ok(1))
        );
        assert_eq!(memory.read_array::<2>(0x1006).unwrap(), 1u16.to_le_bytes());
    }
    for (timeout, immediate) in [(0, true), (30000, false), (u32::MAX as u64, false)] {
        let raw = SyscallEntry::<X86_64Abi>::new(7, [u64::MAX, 0, timeout, 0, 0, 0], 0, 2);
        let call = X86_64Abi::session_call(raw);
        assert_eq!(
            direct.invoke(call.number, call.args, &mut memory),
            immediate.then_some(Ok(0))
        );
        let wait = RetainedWait::prepare_joined(&linux.vfs, &memory, call.number, call.args, None)
            .unwrap()
            .unwrap();
        assert_eq!(wait.deadline.is_some(), timeout != u32::MAX as u64);
    }
    memory.write_array(0x1100, [0u8; 16]).unwrap();
    let raw = SyscallEntry::<X86_64Abi>::new(271, [0x1000, 1, 0x1100, 0, 0, 1], 0, 2);
    let call = X86_64Abi::session_call(raw);
    assert_eq!(call.args[5], 0);
    assert_eq!(
        direct.invoke(call.number, call.args, &mut memory),
        Some(Ok(1))
    );
    let raw = SyscallEntry::<X86_64Abi>::new(7, [0xab00_0000_0000_1000, 1, 0, 0, 0, 0], 0, 2);
    let call = X86_64Abi::session_call(raw);
    assert_eq!(
        direct.invoke(
            call.number,
            call.args,
            &mut trames_memory::X86_64UserMemory::new(&mut memory)
        ),
        Some(Err(trames_vfs::Errno(14)))
    );
}

#[cfg(feature = "guest-amd64")]
#[test]
fn native_poll_wait_retains_the_original_ofd_and_never_copies_a_scalar_timeout() {
    let mut linux = Linux::new(0);
    let [reader, writer] = linux.vfs.pipe(0).unwrap();
    let mut memory = trames_memory::Memory::default();
    memory
        .map(0x1000, 4096, trames_memory::Permissions::RW)
        .unwrap();
    memory.write_array(0x1000, reader.to_le_bytes()).unwrap();
    memory.write_array(0x1004, 1u32.to_le_bytes()).unwrap();
    let raw = SyscallEntry::<X86_64Abi>::new(7, [0x1000, 1, 30000, 0, 0, 0], 0, 2);
    let call = X86_64Abi::session_call(raw);
    let wait = trames_linux::RetainedWait::prepare_joined(
        &linux.vfs,
        &memory,
        call.number,
        call.args,
        None,
    )
    .unwrap()
    .unwrap();
    assert!(wait.deadline.is_some());
    assert_eq!(wait.check(&mut memory), Err(trames_vfs::Errno(11)));
    linux.vfs.close(reader).unwrap();
    let [replacement, new_writer] = linux.vfs.pipe(0).unwrap();
    assert_eq!(replacement, reader);
    linux.vfs.write(new_writer, b"new").unwrap();
    memory.write_array(0x1004, 0u32.to_le_bytes()).unwrap();
    assert_eq!(wait.check(&mut memory), Err(trames_vfs::Errno(11)));
    linux.vfs.write(writer, b"old").unwrap();
    assert_eq!(wait.check(&mut memory), Ok(1));
    assert_eq!(memory.read_array::<2>(0x1006).unwrap(), 1u16.to_le_bytes());
    assert_eq!(linux.vfs.read(replacement, 3).unwrap(), b"new");
    drop(wait);
    assert_eq!(linux.vfs.write(writer, b"x"), Err(trames_vfs::Errno(32)));
}

#[cfg(not(feature = "guest-amd64"))]
#[test]
fn arm_ppoll_keeps_ignoring_the_unused_sixth_register() {
    let linux = Linux::new(0);
    let direct = trames_linux::DirectSyscalls::new(linux.vfs.direct_descriptors());
    let mut memory = trames_memory::Memory::default();
    let raw = SyscallEntry::<Aarch64Abi>::new(73, [0, 0, 0, 0, 0, 1], 0, 4);
    let call = Aarch64Abi::session_call(raw);
    assert_eq!(direct.invoke(call.number, call.args, &mut memory), None);
}

#[test]
fn native_stat_fallback_keeps_native_layout_and_empty_path_errors() {
    let mut linux = Linux::new(0);
    linux.vfs.import_file(b"/file", b"native".to_vec()).unwrap();
    let fd = linux.vfs.open_at(-100, b"/file", 0, 0).unwrap();
    let mut memory = trames_memory::Memory::default();
    memory
        .map(0x1000, 4096, trames_memory::Permissions::RW)
        .unwrap();
    let mut output = trames_linux::CapturedOutput::default();
    for args in [
        [fd as u64, 0, 0x1000, 0x1000, 0, 0],
        [(-100i64) as u64, 0, 0x1000, 0x1000, 0, 0],
    ] {
        let entry = SyscallEntry::<X86_64Abi>::new(262, args, 0x4000, 0x4002);
        assert_eq!(
            linux.dispatch_session_entry_untraced(1, entry, &mut memory, &mut output),
            SyscallReturn::Return(0)
        );
        if args[0] == fd as u64 {
            assert_eq!(memory.read_u64(0x1030).unwrap(), 6);
        }
    }
    let entry = SyscallEntry::<X86_64Abi>::new(262, [fd as u64, 0, 0x1000, 0, 0, 0], 0, 2);
    assert_eq!(
        linux.dispatch_session_entry_untraced(1, entry, &mut memory, &mut output),
        SyscallReturn::Return(0u64.wrapping_sub(14))
    );
}

#[test]
fn legacy_native_paths_share_real_namespace_and_metadata_effects() {
    let mut linux = Linux::new(0);
    let mut memory = trames_memory::Memory::default();
    memory
        .map(0x1000, 4096, trames_memory::Permissions::RW)
        .unwrap();
    for (at, path) in [
        (0x1000, b"/d\0".as_slice()),
        (0x1010, b"/d/a\0"),
        (0x1020, b"/d/h\0"),
        (0x1030, b"/d/s\0"),
        (0x1040, b"/d/r\0"),
        (0x1050, b"a\0"),
    ] {
        memory.write(at, path).unwrap();
    }
    let mut output = trames_linux::CapturedOutput::default();
    let mut call = |number, args| {
        let entry = SyscallEntry::<X86_64Abi>::new(number, args, 0x4000, 0x4002);
        linux.dispatch_session_entry_untraced(1, entry, &mut memory, &mut output)
    };
    assert_eq!(
        call(83, [0x1000, 0o755, 0, 0, 0, 0]),
        SyscallReturn::Return(0)
    );
    assert_eq!(
        call(2, [0x1010, 0x42, 0o600, 0, 0, 0]),
        SyscallReturn::Return(3)
    );
    assert_eq!(
        call(86, [0x1010, 0x1020, 0, 0, 0, 0]),
        SyscallReturn::Return(0)
    );
    assert_eq!(
        call(88, [0x1050, 0x1030, 0, 0, 0, 0]),
        SyscallReturn::Return(0)
    );
    assert_eq!(
        call(89, [0x1030, 0x1100, 8, 0, 0, 0]),
        SyscallReturn::Return(1)
    );
    assert_eq!(
        call(82, [0x1010, 0x1040, 0, 0, 0, 0]),
        SyscallReturn::Return(0)
    );
    assert_eq!(call(21, [0x1040, 0, 0, 0, 0, 0]), SyscallReturn::Return(0));
    assert_eq!(
        call(90, [0x1040, 0o400, 0, 0, 0, 0]),
        SyscallReturn::Return(0)
    );
    assert_eq!(call(5, [3, 0x1200, 0, 0, 0, 0]), SyscallReturn::Return(0));
    assert_eq!(memory.read_array::<1>(0x1100).unwrap(), *b"a");
    assert_eq!(memory.read_u64(0x1210).unwrap(), 2);
    assert_eq!(
        u32::from_le_bytes(memory.read_array::<4>(0x1218).unwrap()) & 0o777,
        0o400
    );
    for at in [0x1040, 0x1020, 0x1030] {
        let entry = SyscallEntry::<X86_64Abi>::new(87, [at, 0, 0, 0, 0, 0], 0, 2);
        assert_eq!(
            linux.dispatch_session_entry_untraced(1, entry, &mut memory, &mut output),
            SyscallReturn::Return(0)
        );
    }
    let entry = SyscallEntry::<X86_64Abi>::new(84, [0x1000, 0, 0, 0, 0, 0], 0, 2);
    assert_eq!(
        linux.dispatch_session_entry_untraced(1, entry, &mut memory, &mut output),
        SyscallReturn::Return(0)
    );
    assert!(linux.vfs.stat_at(-100, b"/d").is_err());
}

#[test]
fn native_file_transfers_preserve_explicit_offsets_and_reject_tagged_pointers() {
    let mut linux = Linux::new(0);
    linux.vfs.import_file(b"/src", b"abcdef".to_vec()).unwrap();
    let input = linux.vfs.open_at(-100, b"/src", 0, 0).unwrap();
    let output_fd = linux.vfs.open_at(-100, b"/dst", 0x42, 0o600).unwrap();
    let mut memory = trames_memory::Memory::default();
    memory
        .map(0x1000, 4096, trames_memory::Permissions::RW)
        .unwrap();
    memory
        .map(1 << 47, 4096, trames_memory::Permissions::RW)
        .unwrap();
    memory.write_array(0x1000, 2u64.to_le_bytes()).unwrap();
    let mut output = trames_linux::CapturedOutput::default();
    let mut call = |number, args| {
        linux.dispatch_session_entry_untraced(
            1,
            SyscallEntry::<X86_64Abi>::new(number, args, 0, 2),
            &mut memory,
            &mut output,
        )
    };
    assert_eq!(
        call(40, [output_fd as u64, input as u64, 0x1000, 3, 0, 0]),
        SyscallReturn::Return(3)
    );
    assert_eq!(
        call(
            40,
            [
                output_fd as u64,
                input as u64,
                0xab00_0000_0000_1000,
                1,
                0,
                0
            ]
        ),
        SyscallReturn::Return(0u64.wrapping_sub(14))
    );
    assert_eq!(
        call(40, [output_fd as u64, input as u64, 1 << 47, 1, 0, 0]),
        SyscallReturn::Return(0u64.wrapping_sub(14))
    );
    assert_eq!(
        call(326, [input as u64, 0x1000, output_fd as u64, 0x1010, 1, 0]),
        SyscallReturn::Return(1)
    );
    assert_eq!(
        call(
            326,
            [
                input as u64,
                0x1000,
                output_fd as u64,
                0xab00_0000_0000_1010,
                1,
                0
            ]
        ),
        SyscallReturn::Return(0u64.wrapping_sub(14))
    );
    assert_eq!(
        call(326, [input as u64, 0x1000, output_fd as u64, 1 << 47, 1, 0]),
        SyscallReturn::Return(0u64.wrapping_sub(14))
    );
    assert_eq!(memory.read_u64(0x1000).unwrap(), 6);
    assert_eq!(memory.read_u64(0x1010).unwrap(), 1);
    assert_eq!(linux.vfs.seek(input, 0, 1).unwrap(), 0);
    assert_eq!(linux.vfs.seek(output_fd, 0, 1).unwrap(), 3);
    assert_eq!(linux.vfs.pread(output_fd, 8, 0).unwrap(), b"fde");
}

#[test]
fn mmap_keeps_accepted_file_when_live_root_needs_publication() {
    let mut linux = Linux::new(0);
    let mut memory = trames_memory::Memory::default();
    let mut output = trames_linux::CapturedOutput::default();
    let fd = linux
        .vfs
        .open_at(trames_vfs::AT_FDCWD, b"/old", 0x42, 0o600)
        .unwrap();
    linux.vfs.write(fd, b"old").unwrap();
    drop(memory.task_memory().unwrap());
    memory
        .map(0x1000, 4096, trames_memory::Permissions::RW)
        .unwrap();
    assert!(memory.hardware_mappings());
    let args = [0, 4096, 1, 2, u64::from(fd), 0];
    assert!(linux
        .mapping_live_for::<Aarch64Abi>(222, args, &mut memory)
        .is_none());
    assert!(linux.has_pending_mmap());
    linux.vfs.close(fd).unwrap();
    let new = linux
        .vfs
        .open_at(trames_vfs::AT_FDCWD, b"/new", 0x42, 0o600)
        .unwrap();
    assert_eq!(new, fd);
    linux.vfs.write(new, b"new").unwrap();
    memory.publish_joined().unwrap();
    assert!(linux.admit_mmap(args, &memory).is_ok());
    let entry = SyscallEntry::<Aarch64Abi>::new(222, args, 0, 4);
    let SyscallReturn::Return(base) =
        linux.dispatch_session_entry_untraced(1, entry, &mut memory, &mut output)
    else {
        panic!("original mapping must complete");
    };
    assert_eq!(memory.read_array::<3>(base), Ok(*b"old"));
    assert!(!linux.has_pending_mmap());
}
