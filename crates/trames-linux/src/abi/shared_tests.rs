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
    use trames_memory::{Permissions, PAGE_SIZE};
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

#[test]
fn legacy_time_entries_import_seconds_and_microseconds_without_touching_inputs() {
    let mut linux = Linux::new(0);
    let mut m = memory();
    linux.vfs.import_file(b"/file", vec![]).unwrap();
    m.write(0x1000, b"/file\0").unwrap();
    m.write_array(0x1100, 123i64.to_le_bytes()).unwrap();
    m.write_array(0x1108, 456i64.to_le_bytes()).unwrap();
    assert_eq!(
        session(&mut linux, &mut m, 132, [0x1000, 0x1100, 99, 99, 99, 99]),
        0
    );
    let stat = linux.vfs.stat_at(-100, b"/file").unwrap();
    assert_eq!(i64::from_le_bytes(stat[72..80].try_into().unwrap()), 123);
    assert_eq!(i64::from_le_bytes(stat[88..96].try_into().unwrap()), 456);
    let fd = linux.vfs.open_at(-100, b"/file", 0, 0).unwrap();
    for (n, a) in [
        (235, [0x1000, 0x1100, 99, 99, 99, 99]),
        (261, [fd as u64, 0, 0x1100, 99, 99, 99]),
    ] {
        for (i, value) in [123i64, 654321, 456, 999999].iter().enumerate() {
            m.write_array(0x1100 + i as u64 * 8, value.to_le_bytes())
                .unwrap();
        }
        assert_eq!(session(&mut linux, &mut m, n, a), 0);
        let stat = linux.vfs.stat_fd(fd).unwrap();
        assert_eq!(
            i64::from_le_bytes(stat[80..88].try_into().unwrap()),
            654321000
        );
        assert_eq!(
            i64::from_le_bytes(stat[96..104].try_into().unwrap()),
            999999000
        );
        assert_eq!(m.read_u64(0x1108).unwrap(), 654321);
        for invalid in [-1i64, 1000000, trames_vfs::UTIME_OMIT] {
            m.write_array(0x1108, invalid.to_le_bytes()).unwrap();
            assert_eq!(session(&mut linux, &mut m, n, a), error(22));
        }
    }
    assert_eq!(
        session(&mut linux, &mut m, 132, [0x1000, 0x3000 - 16, 0, 0, 0, 0]),
        0
    );
    assert_eq!(
        session(&mut linux, &mut m, 235, [0x1000, 0x3000 - 16, 0, 0, 0, 0]),
        error(14)
    );
}

#[test]
fn legacy_getdents_keeps_record_sizes_cookies_and_partial_fault_position() {
    let mut linux = Linux::new(0);
    let mut m = memory();
    linux.vfs.import_file(b"/abcd", vec![]).unwrap();
    linux.vfs.import_file(b"/abcde", vec![]).unwrap();
    let old = linux
        .vfs
        .open_at(-100, b"/", trames_vfs::O_DIRECTORY, 0)
        .unwrap();
    let new = linux
        .vfs
        .open_at(-100, b"/", trames_vfs::O_DIRECTORY, 0)
        .unwrap();
    let n = session(&mut linux, &mut m, 78, [old as u64, 0x1200, 512, 77, 0, 0]);
    assert!(n < 512);
    assert_eq!(
        session(&mut linux, &mut m, 217, [new as u64, 0x1800, 512, 1, 0, 0]),
        n
    );
    let mut at = 0;
    while at < n {
        let len = u16::from_le_bytes(m.read_array::<2>(0x1210 + at).unwrap()) as u64;
        assert_eq!(
            m.read_array::<18>(0x1200 + at).unwrap(),
            m.read_array::<18>(0x1800 + at).unwrap()
        );
        let a = m.read_array::<32>(0x1200 + at).unwrap();
        let b = m.read_array::<32>(0x1800 + at).unwrap();
        assert_eq!(a[len as usize - 1], b[18]);
        let end = b[19..len as usize].iter().position(|&x| x == 0).unwrap();
        assert_eq!(&a[18..18 + end + 1], &b[19..19 + end + 1]);
        at += len;
    }
    linux.vfs.seek(old, 0, 0).unwrap();
    assert_eq!(
        session(
            &mut linux,
            &mut m,
            78,
            [old as u64, 0x3000 - 24, 512, 0, 0, 0]
        ),
        24
    );
    assert_eq!(
        session(&mut linux, &mut m, 78, [old as u64, 0x1200, 24, 0, 0, 0]),
        24
    );
    assert_eq!(m.read_array::<3>(0x1212).unwrap(), *b"..\0");
}

#[test]
fn legacy_select_normalizes_timeval_and_pselect_does_not_accept_its_marker() {
    let mut m = memory();
    let clock = trames_shared::monotonic::Monotonic::default();
    m.write_array(0x1100, (-1i64).to_le_bytes()).unwrap();
    m.write_array(0x1108, 1_250_000i64.to_le_bytes()).unwrap();
    let call = X86_64Abi::session_call(SyscallEntry::new(23, [0, 0, 0, 0, 0x1100, u64::MAX], 0, 0));
    let (deadline, write) =
        crate::event_wait::RetainedWait::timeout(&m, call.number, call.args, None, &clock).unwrap();
    assert!(write);
    assert!(
        deadline.unwrap().saturating_duration_since(clock.now())
            <= core::time::Duration::from_millis(250)
    );
    assert_eq!(
        crate::event_wait::wait_mask(&m, call.number, call.args),
        Ok(None)
    );
    let pselect = X86_64Abi::session_call(SyscallEntry::new(
        270,
        [(1 << 63), 0, 0, 0, 0x1100, 0],
        0,
        0,
    ));
    assert_eq!(pselect.args[0], 0);
    assert!(crate::event_wait::RetainedWait::timeout(
        &m,
        pselect.number,
        pselect.args,
        None,
        &clock
    )
    .is_err());
}

#[test]
fn legacy_fd_entries_ignore_unused_registers_and_keep_descriptor_flags_clear() {
    let mut linux = Linux::new(0);
    let mut m = memory();
    let fd = session(&mut linux, &mut m, 284, [7, u64::MAX, 0, 0, 0, 0]);
    assert!(fd < 100);
    assert_eq!(session(&mut linux, &mut m, 72, [fd, 1, 0, 0, 0, 0]), 0);
    assert_eq!(session(&mut linux, &mut m, 0, [fd, 0x1100, 8, 0, 0, 0]), 8);
    assert_eq!(m.read_u64(0x1100).unwrap(), 7);
    m.write_array(0x1100, (1u64 << 9).to_le_bytes()).unwrap();
    let fd = session(
        &mut linux,
        &mut m,
        282,
        [u64::MAX, 0x1100, 8, u64::MAX, 0, 0],
    );
    assert!(fd < 100);
    assert_eq!(session(&mut linux, &mut m, 72, [fd, 1, 0, 0, 0, 0]), 0);
}

#[test]
fn fcntl_native_controls_reach_shared_owners_pipes_and_error_validation() {
    for command in [
        0, 1, 2, 5, 6, 7, 8, 9, 10, 11, 15, 16, 36, 37, 38, 1030, 1031, 1032, 1033, 1034, 9999,
    ] {
        let call = X86_64Abi::session_call(SyscallEntry::new(
            72,
            [3, (1 << 32) | command, 0x1000, 0, 0, 0],
            0x8000,
            0x8002,
        ));
        assert_eq!(call.number, 25);
        assert_eq!(call.args[1], command);
    }
    let mut linux = Linux::new(0);
    let mut m = memory();
    for command in [8, 9, 10, 11, 15, 16, 1031, 1032, 9999] {
        assert_eq!(
            session(
                &mut linux,
                &mut m,
                72,
                [u32::MAX as u64, command, 0, 0, 0, 0]
            ),
            error(9)
        );
    }
    let fd = linux
        .vfs
        .open_at(-100, b"/", trames_vfs::O_PATH, 0)
        .unwrap();
    for command in [8, 9, 10, 11, 15, 16, 1031, 1032] {
        assert_eq!(
            session(&mut linux, &mut m, 72, [fd as u64, command, 0, 0, 0, 0]),
            error(9)
        );
    }
}

#[test]
fn copy_range_flags_truncate_to_native_unsigned_int_before_validation() {
    let call = X86_64Abi::session_call(SyscallEntry::new(
        326,
        [3, 0x1000, 4, 0x1010, 4, 0x431bde8200000000],
        0x8000,
        0x8002,
    ));
    assert_eq!(call.number, 285);
    assert_eq!(call.args, [3, 0x1000, 4, 0x1010, 4, 0]);
}

#[test]
fn x86_session_key_calls_route_native_numbers_and_keep_restart_distinct() {
    let mut linux = Linux::new(0);
    let mut m = memory();
    m.write(0x1000, b"user\0").unwrap();
    m.write(0x1100, b"probe\0").unwrap();
    m.write(0x1200, b"a\0b").unwrap();
    let root = session(&mut linux, &mut m, 250, [1, 0, 0, 0, 0, 0]);
    assert!((1..1 << 31).contains(&root));
    let id = session(
        &mut linux,
        &mut m,
        248,
        [0x1000, 0x1100, 0x1200, 3, root, 0],
    );
    assert!((1..1 << 31).contains(&id));
    assert_eq!(
        session(&mut linux, &mut m, 249, [0x1000, 0x1100, 0, 0, 0, 0]),
        id
    );
    assert_eq!(
        session(&mut linux, &mut m, 250, [11, id, 0x1300, 3, 0, 0]),
        3
    );
    assert_eq!(m.read_array::<3>(0x1300).unwrap(), *b"a\0b");
    assert_eq!(
        X86_64Abi::session_call(SyscallEntry::new(219, [0; 6], 0, 2)).number,
        128
    );
}
