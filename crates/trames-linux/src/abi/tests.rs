// SPDX-License-Identifier: GPL-3.0-or-later
//! Exercise guest wire calls against real shared Memory/VFS, without a CPU VM.
use super::*;
use crate::{CapturedOutput, SyscallReturn};
use trames_execution::{Aarch64State, Registers, X86_64Registers};
use trames_memory::{Permissions, PAGE_SIZE};

pub(super) fn memory() -> Memory {
    let mut memory = Memory::default();
    memory.map(0x1000, PAGE_SIZE * 2, Permissions::RW).unwrap();
    memory
}
fn entry(number: u64, args: [u64; 6]) -> SyscallEntry<X86_64Abi> {
    SyscallEntry::new(number, args, 0x8000, 0x8002)
}

pub(super) fn call(linux: &mut Linux, memory: &mut Memory, number: u64, args: [u64; 6]) -> u64 {
    match linux.dispatch_entry(
        7,
        entry(number, args),
        memory,
        &mut CapturedOutput::default(),
    ) {
        SyscallReturn::Return(value) => value,
        other => panic!("unexpected completion: {other:?}"),
    }
}
pub(super) fn error(errno: u64) -> u64 {
    0u64.wrapping_sub(errno)
}

#[test]
fn x86_register_entry_runs_shared_file_io_and_preserves_original_registers() {
    let mut linux = Linux::new(0);
    let mut memory = memory();
    memory.write(0x1000, b"/file\0").unwrap();
    let cpu = X86_64Registers {
        rax: 257,
        rdi: (-100i64) as u64,
        rsi: 0x1000,
        rdx: 0x242,
        r10: 0o640,
        rcx: 0x8002,
        r11: 0x246,
        rip: 0x8002,
        ..Default::default()
    };
    let original = cpu;
    let accepted = cpu.syscall_entry(0x8000);
    let SyscallReturn::Return(fd) =
        linux.dispatch_entry(7, accepted, &mut memory, &mut CapturedOutput::default())
    else {
        panic!("openat must return")
    };
    assert!(fd < 1024);
    assert_eq!(cpu, original);
    assert_eq!(accepted.number, 257);
    assert_eq!(accepted.args[3], 0o640);
    memory.write(0x1100, b"a\0b!").unwrap();
    assert_eq!(
        call(&mut linux, &mut memory, 1, [fd, 0x1100, 4, 0, 0, 0]),
        4
    );
    assert_eq!(call(&mut linux, &mut memory, 8, [fd, 0, 0, 0, 0, 0]), 0);
    assert_eq!(
        call(&mut linux, &mut memory, 0, [fd, 0x1200, 4, 0, 0, 0]),
        4
    );
    assert_eq!(memory.read_array::<4>(0x1200).unwrap(), *b"a\0b!");
    assert_eq!(
        call(&mut linux, &mut memory, 5, [fd, 0x1300, 0, 0, 0, 0]),
        0
    );
    assert_eq!(
        u32::from_le_bytes(memory.read_array(0x1318).unwrap()),
        0o100640
    );
    assert_eq!(memory.read_u64(0x1330).unwrap(), 4);
    assert_eq!(call(&mut linux, &mut memory, 3, [fd, 0, 0, 0, 0, 0]), 0);
    assert_eq!(
        call(&mut linux, &mut memory, 0, [fd, 0x1200, 1, 0, 0, 0]),
        error(9)
    );
}

#[test]
fn positioned_and_vector_io_use_lp64_arguments_without_changing_the_file_offset() {
    let mut linux = Linux::new(0);
    let mut memory = memory();
    linux.vfs.import_file(b"/file", b"abcdef".to_vec()).unwrap();
    let fd = linux.vfs.open_at(-100, b"/file", 2, 0).unwrap() as u64;
    memory.write(0x1100, b"XY").unwrap();
    assert_eq!(
        call(&mut linux, &mut memory, 18, [fd, 0x1100, 2, 2, 0, 0]),
        2
    );
    assert_eq!(
        call(&mut linux, &mut memory, 17, [fd, 0x1200, 3, 1, 0, 0]),
        3
    );
    assert_eq!(memory.read_array::<3>(0x1200).unwrap(), *b"bXY");
    assert_eq!(linux.vfs.seek(fd as u32, 0, 1).unwrap(), 0);
    for (address, value) in [
        (0x1000, 0x1300u64),
        (0x1008, 2),
        (0x1010, 0x1400),
        (0x1018, 4),
    ] {
        memory.write_array(address, value.to_le_bytes()).unwrap();
    }
    assert_eq!(
        call(&mut linux, &mut memory, 19, [fd, 0x1000, 2, 0, 0, 0]),
        6
    );
    assert_eq!(memory.read_array::<2>(0x1300).unwrap(), *b"ab");
    assert_eq!(memory.read_array::<4>(0x1400).unwrap(), *b"XYef");
    assert_eq!(
        call(&mut linux, &mut memory, 20, [fd, 0x1000, 2, 0, 0, 0]),
        6
    );
    assert_eq!(linux.vfs.pread(fd as u32, 12, 0).unwrap(), b"abXYefabXYef");
}

#[test]
fn open_flags_preserve_directory_symlink_and_fcntl_semantics() {
    let mut linux = Linux::new(0);
    let mut memory = memory();
    linux.vfs.import_file(b"/file", Vec::new()).unwrap();
    linux.vfs.symlink_at(b"/file", -100, b"/link").unwrap();
    memory.write(0x1000, b"/file\0").unwrap();
    memory.write(0x1100, b"/link\0").unwrap();
    memory.write(0x1200, b"/\0").unwrap();
    assert_eq!(
        call(&mut linux, &mut memory, 2, [0x1000, 0x10000, 0, 0, 0, 0]),
        error(20)
    );
    assert_eq!(
        call(&mut linux, &mut memory, 2, [0x1100, 0x20000, 0, 0, 0, 0]),
        error(40)
    );
    let path = call(&mut linux, &mut memory, 2, [0x1100, 0x220000, 0, 0, 0, 0]);
    assert!(path < 1024);
    assert_eq!(
        call(&mut linux, &mut memory, 72, [path, 3, 0, 0, 0, 0]),
        0x220000
    );
    assert_eq!(
        call(
            &mut linux,
            &mut memory,
            72,
            [path, 0x1_0000_0003, 0, 0, 0, 0]
        ),
        0x220000
    );
    let dir = call(
        &mut linux,
        &mut memory,
        257,
        [(-100i64) as u64, 0x1200, 0x90000, 0, 0, 0],
    );
    assert!(dir < 1024);
    assert_eq!(call(&mut linux, &mut memory, 72, [dir, 1, 0, 0, 0, 0]), 1);
    let flags = call(&mut linux, &mut memory, 72, [dir, 3, 0, 0, 0, 0]);
    assert_eq!(flags & 0x3c000, 0x18000);
    let fd = call(&mut linux, &mut memory, 2, [0x1000, 2, 0, 0, 0, 0]);
    assert_eq!(
        call(&mut linux, &mut memory, 72, [fd, 4, 0x400, 0, 0, 0]),
        0
    );
    assert_ne!(
        call(&mut linux, &mut memory, 72, [fd, 3, 0, 0, 0, 0]) & 0x400,
        0
    );
    assert_eq!(call(&mut linux, &mut memory, 72, [fd, 2, 1, 0, 0, 0]), 0);
    assert_eq!(call(&mut linux, &mut memory, 72, [fd, 1, 0, 0, 0, 0]), 1);
}

#[test]
fn native_fcntl_range_locks_keep_lp64_layout_and_reject_tagged_pointers() {
    let mut linux = Linux::new(0);
    let mut memory = Memory::default();
    memory
        .map(0x1000, 4096, trames_memory::Permissions::RW)
        .unwrap();
    let a = linux.vfs.open_at(-100, b"/locked", 0x42, 0o600).unwrap() as u64;
    let b = linux.vfs.open_at(-100, b"/locked", 2, 0).unwrap() as u64;
    let path = linux
        .vfs
        .open_at(-100, b"/locked", trames_vfs::O_PATH, 0)
        .unwrap() as u64;
    let mut lock = [0x5a; 32];
    lock[..2].copy_from_slice(&1u16.to_le_bytes());
    lock[2..4].copy_from_slice(&0u16.to_le_bytes());
    lock[8..16].copy_from_slice(&4i64.to_le_bytes());
    lock[16..24].copy_from_slice(&8i64.to_le_bytes());
    lock[24..28].fill(0);
    memory.write_array(0x1000, lock).unwrap();
    assert_eq!(
        call(&mut linux, &mut memory, 72, [a, 37, 0x1000, 0, 0, 0]),
        0
    );
    assert_eq!(
        call(&mut linux, &mut memory, 72, [b, 6, 0x1000, 0, 0, 0]),
        (-11i64) as u64
    );
    assert_eq!(
        call(&mut linux, &mut memory, 72, [b, 5, 0x1000, 0, 0, 0]),
        0
    );
    let result = memory.read_array::<32>(0x1000).unwrap();
    assert_eq!(&result[4..8], &[0x5a; 4]);
    assert_eq!(&result[28..32], &[0x5a; 4]);
    assert_eq!(&result[24..28], &u32::MAX.to_le_bytes());
    assert_eq!(&result[8..24], &lock[8..24]);
    for command in [5, 6, 7, 36, 37, 38] {
        let tagged = 0xab00_0000_0000_1000;
        assert_eq!(
            call(&mut linux, &mut memory, 72, [b, command, tagged, 0, 0, 0]),
            (-14i64) as u64
        );
        assert_eq!(
            call(
                &mut linux,
                &mut memory,
                72,
                [path, command, tagged, 0, 0, 0]
            ),
            (-9i64) as u64
        );
    }
    lock[..2].copy_from_slice(&2u16.to_le_bytes());
    memory.write_array(0x1000, lock).unwrap();
    assert_eq!(
        call(&mut linux, &mut memory, 72, [a, 37, 0x1000, 0, 0, 0]),
        0
    );
    lock[..2].copy_from_slice(&1u16.to_le_bytes());
    memory.write_array(0x1000, lock).unwrap();
    assert_eq!(
        call(
            &mut linux,
            &mut memory,
            72,
            [b, (1u64 << 32) | 7, 0x1000, 0, 0, 0]
        ),
        0
    );
}

#[test]
fn stat_serialization_matches_x86_uapi_offsets_and_zeroes_padding() {
    let mut source = [0xa5; 128];
    for (offset, value) in [
        (0, 11u64),
        (8, 12),
        (32, 13),
        (48, 14),
        (64, 15),
        (72, 16),
        (80, 17),
        (88, 18),
        (96, 19),
        (104, 20),
        (112, 21),
    ] {
        source[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }
    for (offset, value) in [
        (16, 0o100640u32),
        (20, 0xffff_fffe),
        (24, 23),
        (28, 24),
        (56, 4096),
    ] {
        source[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    let bytes = x86_stat(&source);
    for (offset, value) in [
        (0, 11u64),
        (8, 12),
        (16, 0xffff_fffe),
        (40, 13),
        (48, 14),
        (56, 4096),
        (64, 15),
        (72, 16),
        (80, 17),
        (88, 18),
        (96, 19),
        (104, 20),
        (112, 21),
    ] {
        assert_eq!(
            u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap()),
            value
        );
    }
    for (offset, value) in [(24, 0o100640u32), (28, 23), (32, 24)] {
        assert_eq!(
            u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap()),
            value
        );
    }
    assert_eq!(&bytes[36..40], &[0; 4]);
    assert_eq!(&bytes[120..], &[0; 24]);
}

#[test]
fn stat_variants_follow_links_and_require_the_full_144_byte_buffer() {
    let mut linux = Linux::new(0);
    let mut memory = memory();
    linux.vfs.import_file(b"/file", b"data".to_vec()).unwrap();
    linux.vfs.symlink_at(b"/file", -100, b"/link").unwrap();
    memory.write(0x1000, b"/link\0").unwrap();
    for (number, kind) in [(4, 0o100000), (6, 0o120000)] {
        assert_eq!(
            call(
                &mut linux,
                &mut memory,
                number,
                [0x1000, 0x1200, 0, 0, 0, 0]
            ),
            0
        );
        assert_eq!(
            u32::from_le_bytes(memory.read_array(0x1218).unwrap()) & 0o170000,
            kind
        );
    }
    let fd = linux.vfs.open_at(-100, b"/file", 0, 0).unwrap() as u64;
    assert_eq!(
        call(&mut linux, &mut memory, 262, [fd, 0, 0x1200, 0x1000, 0, 0]),
        0
    );
    assert_eq!(memory.read_u64(0x1230).unwrap(), 4);
    assert_eq!(
        call(
            &mut linux,
            &mut memory,
            262,
            [(-100i64) as u64, 0, 0x1200, 0x1000, 0, 0]
        ),
        0
    );
    assert_eq!(
        u32::from_le_bytes(memory.read_array(0x1218).unwrap()) & 0o170000,
        0o040000
    );
    let short = 0x3000 - 128;
    memory.write(short, &[0xa5; 128]).unwrap();
    assert_eq!(
        call(&mut linux, &mut memory, 5, [fd, short, 0, 0, 0, 0]),
        error(14)
    );
    assert_eq!(memory.read_array::<128>(short).unwrap(), [0xa5; 128]);
    assert_eq!(
        call(&mut linux, &mut memory, 5, [9999, u64::MAX, 0, 0, 0, 0]),
        error(9)
    );
    assert_eq!(
        call(
            &mut linux,
            &mut memory,
            262,
            [fd, u64::MAX, u64::MAX, 0x8000, 0, 0]
        ),
        error(22)
    );
}

#[test]
fn dup2_same_fd_keeps_cloexec_and_replacement_shares_the_original_offset() {
    let mut linux = Linux::new(0);
    let mut memory = memory();
    linux.vfs.import_file(b"/file", b"abc".to_vec()).unwrap();
    let fd = linux
        .vfs
        .open_at(-100, b"/file", trames_vfs::O_CLOEXEC, 0)
        .unwrap() as u64;
    assert_eq!(call(&mut linux, &mut memory, 33, [fd, fd, 0, 0, 0, 0]), fd);
    assert_eq!(call(&mut linux, &mut memory, 72, [fd, 1, 0, 0, 0, 0]), 1);
    assert_eq!(
        call(&mut linux, &mut memory, 33, [9999, 9999, 0, 0, 0, 0]),
        error(9)
    );
    assert_eq!(
        call(&mut linux, &mut memory, 292, [fd, fd, 0, 0, 0, 0]),
        error(22)
    );
    assert_eq!(call(&mut linux, &mut memory, 33, [fd, 42, 0, 0, 0, 0]), 42);
    assert_eq!(call(&mut linux, &mut memory, 72, [42, 1, 0, 0, 0, 0]), 0);
    assert_eq!(
        call(&mut linux, &mut memory, 0, [42, 0x1100, 1, 0, 0, 0]),
        1
    );
    assert_eq!(
        call(&mut linux, &mut memory, 0, [fd, 0x1200, 1, 0, 0, 0]),
        1
    );
    assert_eq!(memory.read_array::<1>(0x1100).unwrap(), *b"a");
    assert_eq!(memory.read_array::<1>(0x1200).unwrap(), *b"b");
}

#[test]
fn legacy_pipe_ignores_unused_registers_and_pipe2_preserves_supported_flags() {
    let mut linux = Linux::new(0);
    let mut memory = memory();
    for (number, flags) in [(22, u64::MAX), (293, 0x80800), (293, 0x84800)] {
        assert_eq!(
            call(&mut linux, &mut memory, number, [0x1000, flags, 0, 0, 0, 0]),
            0
        );
        let read = u32::from_le_bytes(memory.read_array(0x1000).unwrap()) as u64;
        let write = u32::from_le_bytes(memory.read_array(0x1004).unwrap()) as u64;
        memory.write(0x1100, b"pipe").unwrap();
        assert_eq!(
            call(&mut linux, &mut memory, 1, [write, 0x1100, 4, 0, 0, 0]),
            4
        );
        assert_eq!(
            call(&mut linux, &mut memory, 0, [read, 0x1200, 4, 0, 0, 0]),
            4
        );
        assert_eq!(memory.read_array::<4>(0x1200).unwrap(), *b"pipe");
        if number == 293 {
            assert_eq!(call(&mut linux, &mut memory, 72, [write, 1, 0, 0, 0, 0]), 1);
            assert_eq!(
                call(&mut linux, &mut memory, 72, [write, 3, 0, 0, 0, 0]) & 0x4800,
                flags & 0x4800
            );
        }
    }
}

#[test]
fn unsupported_calls_never_alias_arm_numbers_or_x32_and_log_original_identity() {
    let mut linux = Linux::new(0);
    let mut memory = memory();
    for number in [13, 16, 29, 59, 64, 93, 94, 158, 0x4000_0001, u64::MAX] {
        assert_eq!(
            call(&mut linux, &mut memory, number, [1, 0x1000, 0, 0, 0, 0]),
            error(38)
        );
    }
    let log = linux.vfs.kernel_log_capability().syslog(3, 16384).unwrap();
    let log = String::from_utf8(log).unwrap();
    assert!(log.contains("abi=x86_64 arch=0xc000003e syscall=93 pc=0x8000"));
    assert!(!log.contains("syscall=93(exit)"));
    // Linux truncates the syscall-number register to int; retain high bits in
    // the entry while dispatching this as a zero-length write to stderr.
    assert_eq!(
        call(
            &mut linux,
            &mut memory,
            0x1234_0000_0001,
            [2, 0x1000, 0, 0, 0, 0]
        ),
        0
    );
}

#[test]
fn arm_register_dispatch_and_new_entry_share_completion_and_errno() {
    let mut linux = Linux::new(0);
    let mut memory = memory();
    let mut output = CapturedOutput::default();
    let mut cpu = Aarch64State {
        pc: 0x9004,
        ..Default::default()
    };
    cpu.set_x(8, 57);
    cpu.set_x(0, 9999);
    let entry = SyscallEntry::aarch64(&cpu);
    assert_eq!(
        linux.dispatch_entry(0, entry, &mut memory, &mut output),
        SyscallReturn::Return(error(9))
    );
    assert_eq!(
        linux.dispatch(&mut cpu, &mut memory, &mut output),
        crate::SyscallOutcome::Continue
    );
    assert_eq!(cpu.x(0), error(9));
    assert_eq!(cpu.x(8), 57);
    assert_eq!(cpu.pc, 0x9004);
}

#[test]
fn exit_has_no_return_register_and_clears_the_shared_tid_registration() {
    for number in [60, 231] {
        let mut linux = Linux::new(0);
        let mut memory = memory();
        memory.write_array(0x1000, 42u32.to_le_bytes()).unwrap();
        linux.fork_tid(0x1000);
        let accepted = entry(number, [0x123, 0, 0, 0, 0, 0]);
        assert_eq!(
            linux.dispatch_entry(7, accepted, &mut memory, &mut CapturedOutput::default()),
            SyscallReturn::Exit(0x23)
        );
        assert_eq!(memory.read_array::<4>(0x1000).unwrap(), [0; 4]);
        assert_eq!(accepted.args[0], 0x123);
    }
}

#[test]
fn amd64_vdso_syscalls_use_lp64_time_and_original_clock_errors() {
    let mut linux = Linux::new(0);
    let mut m = memory();
    assert_eq!(call(&mut linux, &mut m, 228, [0, 0x1100, 0, 0, 0, 0]), 0);
    let seconds = m.read_u64(0x1100).unwrap();
    assert!(seconds > 1_000_000_000);
    assert!(m.read_u64(0x1108).unwrap() < 1_000_000_000);
    assert_eq!(call(&mut linux, &mut m, 229, [1, 0, 0, 0, 0, 0]), 0);
    assert_eq!(
        call(&mut linux, &mut m, 229, [99, 0, 0, 0, 0, 0]),
        error(22)
    );
    assert_eq!(call(&mut linux, &mut m, 228, [0, 0, 0, 0, 0, 0]), error(14));
    assert_eq!(
        call(&mut linux, &mut m, 96, [0x1120, 0x1130, 0, 0, 0, 0]),
        0
    );
    assert!(m.read_u64(0x1128).unwrap() < 1_000_000);
    assert_eq!(m.read_u64(0x1130).unwrap(), 0);
    let time = call(&mut linux, &mut m, 201, [0x1140, 0, 0, 0, 0, 0]);
    assert_eq!(m.read_u64(0x1140).unwrap(), time);
    assert!(time >= seconds);
    assert_eq!(call(&mut linux, &mut m, 201, [1, 0, 0, 0, 0, 0]), error(14));
    assert_eq!(call(&mut linux, &mut m, 0x4000_00e4, [0; 6]), error(38));
}

#[test]
fn amd64_quota_has_distinct_path_and_descriptor_numbers() {
    let mut linux = Linux::new(0);
    let mut m = memory();
    m.write(0x1000, b"/file\0").unwrap();
    linux.vfs.import_file(b"/file", vec![]).unwrap();
    let fd = linux.vfs.open_at(-100, b"/file", 0, 0).unwrap() as u64;
    for (raw, shared, a, b, want) in [
        (179, 60, 0x80000100, 0, 0),
        (179, 60, 0x80000400, 0x1000, error(15)),
        (179, 60, 0x80000400, 0xab00_0000_0000_1000, error(14)),
        (443, 443, fd, 0x80000403, error(22)),
        (443, 443, u64::MAX, 0x80000403, error(9)),
        (443, 443, fd, 0x80000400, error(38)),
    ] {
        let args = [a, b, 0, 1, 0, 0];
        assert_eq!(
            X86_64Abi::session_call(entry(raw, args)),
            SessionCall {
                number: shared,
                args
            }
        );
        assert_eq!(call(&mut linux, &mut m, raw, args), want);
    }
}

#[test]
fn amd64_statfs_uses_original_lp64_snapshot_and_native_pointer_checks() {
    let mut linux = Linux::new(0);
    let mut memory = memory();
    memory.write(0x1000, b"/file\0").unwrap();
    linux.vfs.import_file(b"/file", vec![1; 4096]).unwrap();
    let fd = linux.vfs.open_at(-100, b"/file", 0, 0).unwrap();
    let expected = linux.vfs.statfs_at(b"/file").unwrap();
    for (raw, shared, first) in [(137, 43, 0x1000), (138, 44, u64::from(fd))] {
        let args = [first, 0x1200, 0, 0, 0, 0];
        let accepted = entry(raw, args);
        let routed = X86_64Abi::session_call(accepted);
        assert_eq!(
            routed,
            SessionCall {
                number: shared,
                args
            }
        );
        assert_eq!(accepted.number, raw);
        memory.write(0x11f8, &[0xa5; 136]).unwrap();
        assert_eq!(call(&mut linux, &mut memory, raw, args), 0);
        assert_eq!(memory.read_array::<120>(0x1200).unwrap(), expected);
        assert_eq!(memory.read_array::<8>(0x11f8).unwrap(), [0xa5; 8]);
        assert_eq!(memory.read_array::<8>(0x1278).unwrap(), [0xa5; 8]);
        assert_eq!(
            call(
                &mut linux,
                &mut memory,
                raw,
                [first, 0xab00_0000_0000_1200, 0, 0, 0, 0]
            ),
            error(14)
        );
    }
    assert_eq!(
        call(
            &mut linux,
            &mut memory,
            137,
            [0xab00_0000_0000_1000, 0x1200, 0, 0, 0, 0]
        ),
        error(14)
    );
    assert_eq!(
        call(&mut linux, &mut memory, 138, [u64::MAX, 0x1200, 0, 0, 0, 0]),
        error(9)
    );
    memory.write(0x1000, b"/absent\0").unwrap();
    assert_eq!(
        call(&mut linux, &mut memory, 137, [0x1000, 0x1200, 0, 0, 0, 0]),
        error(2)
    );
}

#[test]
fn amd64_system_statistics_route_uses_live_provider_and_native_pointer_checks() {
    struct Statistics;
    impl crate::SystemStatistics for Statistics {
        fn observe(&self) -> Option<crate::SystemInfo> {
            Some(crate::SystemInfo {
                uptime: core::time::Duration::from_secs(12),
                total: 1 << 29,
                free: 1 << 28,
                tasks: 9,
                ..Default::default()
            })
        }
    }
    let source =
        crate::DirectSyscalls::default().with_statistics(Some(alloc::sync::Arc::new(Statistics)));
    let mut memory = memory();
    memory.write(0x11f8, &[0xa5; 128]).unwrap();
    let raw = entry(99, [0x1200, 0, 0, 0, 0, 0]);
    let call = X86_64Abi::session_call(raw);
    let result = X86_64Abi::with_owner(&mut memory, |view| {
        source.invoke_system(call.number, call.args, view)
    });
    assert_eq!(result, Some(Ok(0)));
    assert_eq!(raw.number, 99);
    assert_eq!(
        u64::from_le_bytes(memory.read_array(0x1200 + 32).unwrap()),
        1 << 29
    );
    assert_eq!(
        u64::from_le_bytes(memory.read_array(0x1200 + 40).unwrap()),
        1 << 28
    );
    assert_eq!(
        u16::from_le_bytes(memory.read_array(0x1200 + 80).unwrap()),
        9
    );
    assert_eq!(
        u32::from_le_bytes(memory.read_array(0x1200 + 104).unwrap()),
        1
    );
    assert_eq!(memory.read_array::<8>(0x11f8).unwrap(), [0xa5; 8]);
    assert_eq!(memory.read_array::<8>(0x1270).unwrap(), [0xa5; 8]);
    let bad = X86_64Abi::session_call(entry(99, [0xab00_0000_0000_1200, 0, 0, 0, 0, 0]));
    assert_eq!(
        X86_64Abi::with_owner(&mut memory, |view| source
            .invoke_system(bad.number, bad.args, view)),
        Some(Err(Errno(14)))
    );
}

#[test]
fn amd64_uts_updates_original_names_with_shared_length_and_fault_rules() {
    let mut linux = Linux::new(0);
    let mut memory = memory();
    memory.write(0x1000, b"amd64-name").unwrap();
    for (raw, shared) in [(170, 161), (171, 162)] {
        let accepted = entry(raw, [0x1000, (1 << 32) | 10, 0, 0, 0, 0]);
        let routed = X86_64Abi::session_call(accepted);
        assert_eq!(routed.number, shared);
        assert_eq!(routed.args, accepted.args);
        assert_eq!(accepted.number, raw);
        assert_eq!(call(&mut linux, &mut memory, raw, accepted.args), 0);
        assert_eq!(
            call(&mut linux, &mut memory, raw, [0x1000, 65, 0, 0, 0, 0]),
            error(22)
        );
        assert_eq!(
            call(
                &mut linux,
                &mut memory,
                raw,
                [0xab00_0000_0000_1000, 10, 0, 0, 0, 0]
            ),
            error(14)
        );
    }
    assert_eq!(
        linux.vfs.uts_capability().names(),
        [b"amd64-name".to_vec(), b"amd64-name".to_vec()]
    );
}

#[test]
fn amd64_inotify_wire_calls_share_original_watch_events_and_descriptor_flags() {
    let mut linux = Linux::new(0);
    let mut memory = memory();
    let legacy = call(&mut linux, &mut memory, 253, [u64::MAX; 6]);
    assert!(legacy < 1024);
    assert_eq!(
        call(&mut linux, &mut memory, 72, [legacy, 1, 0, 0, 0, 0]),
        0
    );
    assert_eq!(call(&mut linux, &mut memory, 3, [legacy, 0, 0, 0, 0, 0]), 0);
    let fd = call(
        &mut linux,
        &mut memory,
        294,
        [(1 << 32) | 0x80800, 0, 0, 0, 0, 0],
    );
    assert!(fd < 1024);
    assert_eq!(call(&mut linux, &mut memory, 72, [fd, 1, 0, 0, 0, 0]), 1);
    assert_eq!(
        call(&mut linux, &mut memory, 294, [1, 0, 0, 0, 0, 0]),
        error(22)
    );
    memory.write(0x1000, b"/\0").unwrap();
    let watch = call(&mut linux, &mut memory, 254, [fd, 0x1000, 0x100, 0, 0, 0]);
    assert!(watch < 1024);
    memory.write(0x1100, b"/watched\0").unwrap();
    let file = call(
        &mut linux,
        &mut memory,
        257,
        [(-100i64) as u64, 0x1100, 0x42, 0o600, 0, 0],
    );
    assert!(file < 1024);
    assert_eq!(call(&mut linux, &mut memory, 3, [file, 0, 0, 0, 0, 0]), 0);
    let count = call(&mut linux, &mut memory, 0, [fd, 0x1200, 256, 0, 0, 0]);
    assert!((24..=256).contains(&count));
    assert_eq!(
        u32::from_le_bytes(memory.read_array(0x1200).unwrap()),
        watch as u32
    );
    assert_eq!(
        u32::from_le_bytes(memory.read_array(0x1204).unwrap()),
        0x100
    );
    assert_eq!(memory.read_array::<8>(0x1210).unwrap(), *b"watched\0");
    assert_eq!(
        call(&mut linux, &mut memory, 255, [fd, watch, 0, 0, 0, 0]),
        0
    );
    assert_eq!(
        call(&mut linux, &mut memory, 0, [fd, 0x1200, 256, 0, 0, 0]),
        16
    );
    assert_eq!(
        u32::from_le_bytes(memory.read_array(0x1204).unwrap()),
        0x8000
    );
    assert_eq!(call(&mut linux, &mut memory, 3, [fd, 0, 0, 0, 0, 0]), 0);
}

#[test]
fn amd64_capabilities_use_original_credentials_and_validate_user_pointers() {
    let mut linux = Linux::new(0);
    let mut memory = memory();
    memory
        .write_array(0x1000, 0x20080522u32.to_le_bytes())
        .unwrap();
    memory.write(0x1100, &[0xa5; 32]).unwrap();
    assert_eq!(
        call(&mut linux, &mut memory, 125, [0x1000, 0x1104, 0, 0, 0, 0]),
        0
    );
    assert_eq!(memory.read_array::<4>(0x1100).unwrap(), [0xa5; 4]);
    assert_eq!(memory.read_array::<4>(0x111c).unwrap(), [0xa5; 4]);
    let before = linux.vfs.credentials.caps.effective;
    assert_ne!(before & (1 << 21), 0);
    memory
        .write_array(0x1104, ((before as u32) & !(1 << 21)).to_le_bytes())
        .unwrap();
    assert_eq!(
        call(&mut linux, &mut memory, 126, [0x1000, 0x1104, 0, 0, 0, 0]),
        0
    );
    assert_eq!(linux.vfs.credentials.caps.effective, before & !(1 << 21));
    for raw in [125, 126] {
        assert_eq!(
            call(
                &mut linux,
                &mut memory,
                raw,
                [0xab00_0000_0000_1000, 0x1104, 0, 0, 0, 0]
            ),
            error(14)
        );
    }
}

#[test]
fn amd64_mount_entries_retain_vfs_mount_lifetime_and_int_umount_flags() {
    let mut linux = Linux::new(0);
    let mut memory = memory();
    linux.vfs.mkdir_at(-100, b"/mount-test", 0o700).unwrap();
    memory.write(0x1000, b"tmpfs\0").unwrap();
    memory.write(0x1100, b"/mount-test\0").unwrap();
    assert_eq!(
        call(
            &mut linux,
            &mut memory,
            165,
            [0x1000, 0x1100, 0x1000, 6, 0, 0]
        ),
        0
    );
    assert_eq!(
        call(
            &mut linux,
            &mut memory,
            165,
            [0, 0xab00_0000_0000_1100, 0, 1 << 18, 0, 0]
        ),
        error(14)
    );
    assert_eq!(
        call(
            &mut linux,
            &mut memory,
            165,
            [0, 0x1100, 0, (1 << 18) | (1 << 14), 0, 0]
        ),
        0
    );
    assert_eq!(
        call(
            &mut linux,
            &mut memory,
            166,
            [0x1100, (1 << 32) | 2, 0, 0, 0, 0]
        ),
        0
    );
    assert_eq!(
        call(&mut linux, &mut memory, 166, [0x1100, 2, 0, 0, 0, 0]),
        error(22)
    );
}

#[test]
fn amd64_personality_uses_task_state_and_preserves_it_on_rejected_modes() {
    let mut linux = Linux::new(0);
    let mut memory = memory();
    assert_eq!(
        call(
            &mut linux,
            &mut memory,
            135,
            [u32::MAX as u64, 0, 0, 0, 0, 0]
        ),
        0
    );
    assert_eq!(
        call(
            &mut linux,
            &mut memory,
            135,
            [(1 << 32) | 0x20000, 0, 0, 0, 0, 0]
        ),
        0
    );
    assert_eq!(linux.personality.call(u32::MAX as u64), Ok(0x20000));
    assert_eq!(
        call(&mut linux, &mut memory, 135, [8, 0, 0, 0, 0, 0]),
        error(22)
    );
    assert_eq!(
        call(&mut linux, &mut memory, 135, [u64::MAX, 0, 0, 0, 0, 0]),
        0x20000
    );
    assert_eq!(
        call(&mut linux, &mut memory, 135, [0, 0, 0, 0, 0, 0]),
        0x20000
    );
    let power = entry(
        169,
        [
            0xaaaa_0000_fee1_dead,
            0x28121969,
            0x4321fedc,
            u64::MAX,
            0,
            0,
        ],
    );
    let routed = X86_64Abi::session_call(power);
    assert_eq!(routed.number, 142);
    assert_eq!(routed.args, power.args);
    assert_eq!(power.number, 169);
}

#[test]
fn amd64_fallocate_preserves_file_bytes_position_and_shared_unsupported_modes() {
    let mut linux = Linux::new(0);
    let mut memory = memory();
    linux
        .vfs
        .import_file(b"/allocation", b"seed".to_vec())
        .unwrap();
    let fd = linux.vfs.open_at(-100, b"/allocation", 2, 0).unwrap() as u64;
    assert_eq!(call(&mut linux, &mut memory, 8, [fd, 2, 0, 0, 0, 0]), 2);
    assert_eq!(
        call(&mut linux, &mut memory, 285, [fd, 1 << 32, 0, 4096, 0, 0]),
        0
    );
    assert_eq!(call(&mut linux, &mut memory, 8, [fd, 0, 1, 0, 0, 0]), 2);
    assert_eq!(
        call(&mut linux, &mut memory, 17, [fd, 0x1000, 8, 0, 0, 0]),
        8
    );
    assert_eq!(memory.read_array::<8>(0x1000).unwrap(), *b"seed\0\0\0\0");
    assert_eq!(
        call(
            &mut linux,
            &mut memory,
            285,
            [fd, (1 << 32) | 1, 4096, 4096, 0, 0]
        ),
        0
    );
    assert_eq!(call(&mut linux, &mut memory, 8, [fd, 0, 2, 0, 0, 0]), 4096);
    for (mode, offset, length, errno) in [
        (0, 0, 0, 22),
        (0, u64::MAX, 1, 22),
        (0, i64::MAX as u64, 1, 27),
        (3, 0, 4096, 95),
    ] {
        assert_eq!(
            call(
                &mut linux,
                &mut memory,
                285,
                [fd, mode, offset, length, 0, 0]
            ),
            error(errno)
        );
    }
    assert_eq!(
        call(&mut linux, &mut memory, 17, [fd, 0x1000, 4, 0, 0, 0]),
        4
    );
    assert_eq!(memory.read_array::<4>(0x1000).unwrap(), *b"seed");
}

#[test]
fn amd64_mknod_entries_create_original_fifo_and_virtual_device_nodes() {
    let mut linux = Linux::new(0);
    let mut memory = memory();
    memory.write(0x1000, b"/fifo\0").unwrap();
    assert_eq!(
        call(
            &mut linux,
            &mut memory,
            133,
            [0x1000, (1 << 32) | 0o10600, u64::MAX, 0, 0, 0]
        ),
        0
    );
    let fd = linux
        .vfs
        .open_at(-100, b"/fifo", 2 | trames_vfs::O_NONBLOCK, 0)
        .unwrap() as u64;
    assert_eq!(
        call(&mut linux, &mut memory, 0, [fd, 0x1200, 1, 0, 0, 0]),
        error(11)
    );
    memory.write(0x1100, b"F").unwrap();
    assert_eq!(
        call(&mut linux, &mut memory, 1, [fd, 0x1100, 1, 0, 0, 0]),
        1
    );
    assert_eq!(
        call(&mut linux, &mut memory, 0, [fd, 0x1200, 1, 0, 0, 0]),
        1
    );
    assert_eq!(memory.read_array::<1>(0x1200).unwrap(), *b"F");
    memory.write(0x1000, b"/zero\0").unwrap();
    assert_eq!(
        call(
            &mut linux,
            &mut memory,
            259,
            [(-100i64) as u64, 0x1000, 0o20600, (1 << 32) | 0x105, 0, 0]
        ),
        0
    );
    let zero = linux.vfs.open_at(-100, b"/zero", 0, 0).unwrap() as u64;
    assert_eq!(
        call(&mut linux, &mut memory, 0, [zero, 0x1200, 4, 0, 0, 0]),
        4
    );
    assert_eq!(memory.read_array::<4>(0x1200).unwrap(), [0; 4]);
    assert_eq!(
        call(
            &mut linux,
            &mut memory,
            133,
            [0xab00_0000_0000_1000, 0o10600, 0, 0, 0, 0]
        ),
        error(14)
    );
    assert_eq!(
        call(
            &mut linux,
            &mut memory,
            259,
            [(-100i64) as u64, 0xab00_0000_0000_1000, 0o10600, 0, 0, 0]
        ),
        error(14)
    );
}

#[test]
fn amd64_xattrs_preserve_binary_values_sizes_and_all_twelve_entry_variants() {
    let mut linux = Linux::new(0);
    let mut memory = memory();
    linux.vfs.import_file(b"/file", Vec::new()).unwrap();
    let fd = linux.vfs.open_at(-100, b"/file", 2, 0).unwrap() as u64;
    memory.write(0x1000, b"/file\0").unwrap();
    memory.write(0x1100, b"user.test\0").unwrap();
    memory.write(0x1200, b"a\0b").unwrap();
    for variant in 0..3 {
        let target = if variant == 2 { fd | (1 << 32) } else { 0x1000 };
        let set = [target, 0x1100, 0x1200, 3, (1 << 32) | 1, 0];
        assert_eq!(call(&mut linux, &mut memory, 188 + variant, set), 0);
        assert_eq!(call(&mut linux, &mut memory, 188 + variant, set), error(17));
        for (address, size, expected) in [(0, 0, 3), (0x1300, 2, error(34)), (0x1300, 3, 3)] {
            assert_eq!(
                call(
                    &mut linux,
                    &mut memory,
                    191 + variant,
                    [target, 0x1100, address, size, 0, 0]
                ),
                expected
            );
        }
        assert_eq!(memory.read_array::<3>(0x1300).unwrap(), *b"a\0b");
        assert_eq!(
            call(
                &mut linux,
                &mut memory,
                194 + variant,
                [target, 0, 0, 0, 0, 0]
            ),
            10
        );
        assert_eq!(
            call(
                &mut linux,
                &mut memory,
                194 + variant,
                [target, 0x1400, 10, 0, 0, 0]
            ),
            10
        );
        assert_eq!(memory.read_array::<10>(0x1400).unwrap(), *b"user.test\0");
        // An oversized size_t must not wrap to a small accepted value.
        assert_eq!(
            call(
                &mut linux,
                &mut memory,
                188 + variant,
                [target, 0x1100, 0x1200, (1 << 32) | 3, 0, 0]
            ),
            error(7)
        );
        assert_eq!(
            call(
                &mut linux,
                &mut memory,
                197 + variant,
                [target, 0x1100, 0, 0, 0, 0]
            ),
            0
        );
        assert_eq!(
            call(
                &mut linux,
                &mut memory,
                191 + variant,
                [target, 0x1100, 0, 0, 0, 0]
            ),
            error(61)
        );
    }
    assert_eq!(
        call(
            &mut linux,
            &mut memory,
            188,
            [0x1000, 0x1100, 0xab00_0000_0000_1200, 3, 0, 0]
        ),
        error(14)
    );
    assert_eq!(
        call(
            &mut linux,
            &mut memory,
            191,
            [0xab00_0000_0000_1000, 0x1100, 0, 0, 0, 0]
        ),
        error(14)
    );
}

#[test]
fn amd64_splice_and_tee_share_offsets_and_pipe_ownership() {
    let mut linux = Linux::new(0);
    let mut memory = memory();
    linux
        .vfs
        .import_file(b"/source", b"abcdef".to_vec())
        .unwrap();
    let input = linux.vfs.open_at(-100, b"/source", 0, 0).unwrap() as u64;
    let output = linux.vfs.open_at(-100, b"/dest", 0x42, 0o600).unwrap() as u64;
    let [read, write] = linux.vfs.pipe(0).unwrap().map(u64::from);
    let [copy_read, copy_write] = linux.vfs.pipe(0).unwrap().map(u64::from);
    memory.write_array(0x1000, 1u64.to_le_bytes()).unwrap();
    assert_eq!(
        call(
            &mut linux,
            &mut memory,
            275,
            [input, 0x1000, write, 0, 3, (1 << 32) | 2]
        ),
        3
    );
    assert_eq!(memory.read_u64(0x1000).unwrap(), 4);
    assert_eq!(linux.vfs.seek(input as u32, 0, 1).unwrap(), 0);
    assert_eq!(
        call(
            &mut linux,
            &mut memory,
            276,
            [read, copy_write, 3, (1 << 32) | 2, 0, 0]
        ),
        3
    );
    assert_eq!(linux.vfs.read(copy_read as u32, 3).unwrap(), b"bcd");
    memory.write_array(0x1010, 2u64.to_le_bytes()).unwrap();
    assert_eq!(
        call(
            &mut linux,
            &mut memory,
            275,
            [read, 0, output, 0x1010, 3, 0]
        ),
        3
    );
    assert_eq!(memory.read_u64(0x1010).unwrap(), 5);
    assert_eq!(linux.vfs.seek(output as u32, 0, 1).unwrap(), 0);
    assert_eq!(linux.vfs.pread(output as u32, 8, 0).unwrap(), b"\0\0bcd");
    assert_eq!(linux.vfs.read(read as u32, 1), Err(Errno(11)));
    assert_eq!(
        call(
            &mut linux,
            &mut memory,
            275,
            [input, 0xab00_0000_0000_1000, write, 0, 1, 0]
        ),
        error(14)
    );
    assert_eq!(
        call(
            &mut linux,
            &mut memory,
            275,
            [read, 0xab00_0000_0000_1000, output, 0, 1, 0]
        ),
        error(29)
    );
    assert_eq!(
        call(&mut linux, &mut memory, 275, [input, 0, write, 0, 1, 16]),
        error(22)
    );
    assert_eq!(
        call(
            &mut linux,
            &mut memory,
            276,
            [read, copy_write, 1, 16, 0, 0]
        ),
        error(22)
    );
}
#[test]
fn amd64_alarm_routes_scalar_arguments_without_changing_raw_identity() {
    let args = [0x1_0000_0007, u64::MAX, 3, 4, 5, 6];
    let accepted = entry(37, args);
    assert_eq!(
        X86_64Abi::session_call(accepted),
        SessionCall {
            number: SessionCall::ALARM,
            args
        }
    );
    assert_eq!(accepted.number, 37);
}

#[test]
fn wire_status_converts_only_successful_status_flags_and_preserves_the_entry() {
    let flags = 0x4000 | 0x20000 | 0x800;
    let native = 0x10000 | 0x8000 | 0x800;
    for command in [3, 4] {
        let raw = entry(72, [7, (1 << 32) | command, flags, 0, 0, 0]);
        let before = raw.args;
        assert_eq!(
            X86_64Abi::wire_status(raw, |args| {
                assert_eq!(args[1], command);
                assert_eq!(args[2], if command == 4 { native } else { flags });
                Some(Ok(if command == 3 { native } else { 0 }))
            }),
            Some(Ok(if command == 3 { flags } else { 0 }))
        );
        assert_eq!(raw.args, before);
        assert_eq!(
            X86_64Abi::wire_status(raw, |_| Some(Err(Errno(9)))),
            Some(Err(Errno(9)))
        );
        assert_eq!(X86_64Abi::wire_status(raw, |_| None), None);
    }
    for (nr, cmd) in [(72, 1), (72, 2), (72, 5), (3, 4)] {
        assert_eq!(
            X86_64Abi::wire_status(entry(nr, [0, cmd, 0, 0, 0, 0]), |_| unreachable!()),
            None
        );
    }
}
