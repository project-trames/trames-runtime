// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::{CapturedOutput, SyscallEntry, SyscallReturn, X86_64Abi};
use trames_memory::{Permissions, PAGE_SIZE};

fn setup() -> (Linux, Memory, [u32; 2]) {
    let mut linux = Linux::new(0);
    let sockets = linux
        .vfs
        .socketpair(1, 2 | trames_vfs::O_NONBLOCK, 0)
        .unwrap();
    let mut memory = Memory::default();
    memory.map(0x1000, PAGE_SIZE * 2, Permissions::RW).unwrap();
    for index in 0..2u64 {
        let header = 0x1000 + index * 64;
        memory.write_array(header, [0u8; 64]).unwrap();
        memory
            .write_array(header + 16, (0x2000 + index * 16).to_le_bytes())
            .unwrap();
        memory.write_array(header + 24, 1u64.to_le_bytes()).unwrap();
        memory
            .write_array(header + 56, 0xface_cafeu32.to_le_bytes())
            .unwrap();
        memory.write_array(header + 60, *b"KEEP").unwrap();
        memory
            .write_array(0x2000 + index * 16, (0x2100 + index * 16).to_le_bytes())
            .unwrap();
        memory
            .write_array(0x2008 + index * 16, 3u64.to_le_bytes())
            .unwrap();
    }
    memory.write(0x2100, b"one").unwrap();
    memory.write(0x2110, b"two").unwrap();
    (linux, memory, sockets)
}
fn native(linux: &mut Linux, memory: &mut Memory, number: u64, args: [u64; 6]) -> SyscallReturn {
    linux.dispatch_session_entry_untraced(
        7,
        SyscallEntry::<X86_64Abi>::new(number, args, 0x4000, 0x4002),
        memory,
        &mut CapturedOutput::default(),
    )
}

#[test]
fn native_mmsg_solo_rejects_tagged_timeout_before_receiving_any_packet() {
    let (mut linux, mut memory, sockets) = setup();
    memory.write_array(0x1300, [0u8; 16]).unwrap();
    linux.vfs.write(sockets[0], b"new").unwrap();
    let args = [
        sockets[1] as u64,
        0x1000,
        1,
        0x40,
        0xab00_0000_0000_1300,
        u64::MAX,
    ];
    assert_eq!(
        native(&mut linux, &mut memory, 299, args),
        SyscallReturn::Return(0u64.wrapping_sub(14))
    );
    assert_eq!(memory.read_array::<3>(0x2100).unwrap(), *b"one");
    assert_eq!(
        memory.read_array::<4>(0x1038).unwrap(),
        0xface_cafeu32.to_le_bytes()
    );
    assert_eq!(linux.vfs.read(sockets[1], 3).unwrap(), b"new");
    linux.vfs.write(sockets[0], b"new").unwrap();
    let mut valid = args;
    valid[4] = 0x1300;
    assert_eq!(
        native(&mut linux, &mut memory, 299, valid),
        SyscallReturn::Return(1)
    );
    assert_eq!(memory.read_array::<3>(0x2100).unwrap(), *b"new");
    assert_eq!(memory.read_array::<4>(0x1038).unwrap(), 3u32.to_le_bytes());
    assert_eq!(memory.read_array::<4>(0x103c).unwrap(), *b"KEEP");
}

#[test]
fn native_mmsg_solo_returns_only_completed_messages_before_a_high_buffer() {
    let (mut linux, mut memory, sockets) = setup();
    let high = 1u64 << 47;
    memory.map(high, PAGE_SIZE, Permissions::RW).unwrap();
    memory.write(high, b"bad").unwrap();
    memory.write_array(0x2010, high.to_le_bytes()).unwrap();
    // vlen and flags have unsigned-int semantics, independently of pointer ABI.
    let args = [
        sockets[0] as u64,
        0x1000,
        (1u64 << 32) | 2,
        (1u64 << 32) | 0x4000,
        0,
        u64::MAX,
    ];
    assert_eq!(
        native(&mut linux, &mut memory, 307, args),
        SyscallReturn::Return(1)
    );
    assert_eq!(memory.read_array::<4>(0x1038).unwrap(), 3u32.to_le_bytes());
    assert_eq!(
        memory.read_array::<4>(0x1078).unwrap(),
        0xface_cafeu32.to_le_bytes()
    );
    assert_eq!(memory.read_array::<4>(0x103c).unwrap(), *b"KEEP");
    assert_eq!(memory.read_array::<4>(0x107c).unwrap(), *b"KEEP");
    assert_eq!(linux.vfs.read(sockets[1], 3).unwrap(), b"one");
    assert_eq!(linux.vfs.read(sockets[1], 3), Err(Errno(11)));
}
