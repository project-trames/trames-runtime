// SPDX-License-Identifier: GPL-3.0-or-later
//! Resource dispatch must preserve native entry identity and wire arguments.
use trames_execution::{Aarch64Abi, SyscallEntry, X86_64Abi};
use trames_linux::{Linux, SessionSyscallAbi, SyscallReturn};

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
