// SPDX-License-Identifier: GPL-3.0-or-later
//! Actual resource effects and native wire boundaries for the shared batch.
use super::tests::{error, memory};
use super::*;

fn session(linux: &mut Linux, memory: &mut Memory, n: u64, a: [u64; 6]) -> u64 {
    match X86_64Abi::dispatch_session(
        linux,
        1,
        SyscallEntry::new(n, a, 0x8000, 0x8002),
        memory,
        &mut crate::CapturedOutput::default(),
    ) {
        SyscallReturn::Return(value) => value,
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn openat2_uses_x86_flags_without_editing_the_original_how() {
    let mut linux = Linux::new(0);
    let mut m = memory();
    linux.vfs.import_file(b"/file", vec![1, 2, 3]).unwrap();
    m.write(0x1000, b"/file\0").unwrap();
    m.write_array(0x1100, 0x10000u64.to_le_bytes()).unwrap(); // x86 O_DIRECTORY
    assert_eq!(
        session(
            &mut linux,
            &mut m,
            437,
            [(-100i64) as u64, 0x1000, 0x1100, 24, 0, 0]
        ),
        error(20)
    );
    m.write_array(0x1100, 0x200000u64.to_le_bytes()).unwrap(); // O_PATH
    let fd = session(
        &mut linux,
        &mut m,
        437,
        [(-100i64) as u64, 0x1000, 0x1100, 24, 0, 0],
    );
    assert!(fd < 100);
    assert_eq!(linux.vfs.stat_fd(fd as u32).unwrap()[48], 3);
    assert_eq!(m.read_u64(0x1100).unwrap(), 0x200000);
}

#[test]
fn semaphore_stat_and_set_use_the_104_byte_x86_record() {
    let mut linux = Linux::new(0);
    let mut m = memory();
    let id = session(&mut linux, &mut m, 64, [0, 3, 0o1600, 0, 0, 0]);
    assert!(id < 1 << 31);
    m.write(0x1200, &[0xa5; 112]).unwrap();
    assert_eq!(session(&mut linux, &mut m, 66, [id, 0, 2, 0x1200, 0, 0]), 0);
    assert_eq!(m.read_u64(0x1250).unwrap(), 3); // sem_nsems at 80, not 64
    assert_eq!(m.read_u64(0x1238).unwrap(), 0); // reserved after sem_otime
    assert_eq!(m.read_u64(0x1268).unwrap(), 0xa5a5a5a5a5a5a5a5);
    m.write_array(0x1214, 0o640u32.to_le_bytes()).unwrap();
    assert_eq!(session(&mut linux, &mut m, 66, [id, 0, 1, 0x1200, 0, 0]), 0);
    assert_eq!(session(&mut linux, &mut m, 66, [id, 0, 2, 0x1200, 0, 0]), 0);
    assert_eq!(m.read_array::<4>(0x1214).unwrap(), 0o640u32.to_le_bytes());
    // Exactly 88 mapped bytes used to incorrectly admit IPC_SET on amd64.
    assert_eq!(
        session(&mut linux, &mut m, 66, [id, 0, 1, 0x3000 - 88, 0, 0]),
        error(14)
    );
    assert_eq!(session(&mut linux, &mut m, 66, [id, 0, 0, 0, 0, 0]), 0);
}

#[test]
fn newly_exposed_owner_calls_cannot_strip_tags_or_use_high_guest_mappings() {
    use trames_memory::{PAGE_SIZE, Permissions};
    let mut linux = Linux::new(0);
    let mut m = memory();
    m.map(1 << 47, PAGE_SIZE, Permissions::RW).unwrap();
    m.write_array(0x1000, 1u64.to_le_bytes()).unwrap();
    for bad in [0xab00_0000_0000_1000, 1 << 47] {
        assert_eq!(
            session(&mut linux, &mut m, 237, [0x2000, PAGE_SIZE, 2, bad, 2, 0]),
            error(14)
        );
        assert_eq!(
            session(&mut linux, &mut m, 321, [5, bad, 48, 0, 0, 0]),
            error(14)
        );
        assert_eq!(
            session(&mut linux, &mut m, 325, [bad, PAGE_SIZE, 0, 0, 0, 0]),
            error(12)
        );
    }
    let id = session(&mut linux, &mut m, 29, [0, PAGE_SIZE, 0o1600, 0, 0, 0]);
    for bad in [0xab00_0000_0000_1000, 1 << 47] {
        assert_eq!(
            session(&mut linux, &mut m, 30, [id, bad, 0, 0, 0, 0]),
            error(22)
        );
    }
    assert_eq!(session(&mut linux, &mut m, 31, [id, 0, 0, 0, 0, 0]), 0);
}
