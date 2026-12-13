// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::signal::frame_copy_tests::Faults;
use trames_memory::{Memory, Permissions, PAGE_SIZE};
use trames_vfs::Errno;
fn entry(command: u64, operand: u64) -> SyscallEntry<X86_64Abi> {
    SyscallEntry::new(158, [command, operand, 0, 0, 0, 0], 0x1000, 0x1002)
}
fn call(
    state: &mut X86_64UserState,
    memory: &mut Memory,
    command: u64,
    operand: u64,
) -> Result<u64, Errno> {
    ArchPrctl::new(entry(command, operand))
        .unwrap()
        .check(state, memory)
        .unwrap()
}
#[test]
fn tls_set_get_accept_unmapped_bases_clear_selectors_and_isolate_tasks() {
    let mut memory = Memory::default();
    memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    let mut state = X86_64UserState {
        fs_selector: 7,
        gs_selector: 8,
        ..Default::default()
    };
    assert_eq!(call(&mut state, &mut memory, 0x1002, 0x123456), Ok(0));
    assert_eq!(call(&mut state, &mut memory, 0x1001, 0x987654), Ok(0));
    assert_eq!((state.fs_selector, state.gs_selector), (0, 0));
    assert_eq!(call(&mut state, &mut memory, 0x1003, 0x1000), Ok(0));
    assert_eq!(call(&mut state, &mut memory, 0x1004, 0x1008), Ok(0));
    assert_eq!(memory.read_u64(0x1000).unwrap(), 0x123456);
    assert_eq!(memory.read_u64(0x1008).unwrap(), 0x987654);
    let mut child = state.clone();
    assert_eq!(call(&mut child, &mut memory, 0x1002, 0), Ok(0));
    assert_eq!(state.fs_base, 0x123456);
    assert_eq!(child.fs_base, 0);
    let exec = X86_64UserState::for_exec(0x400001, 0x700000);
    assert_eq!((exec.fs_base, exec.gs_base), (0, 0));
    assert_eq!(
        (exec.regs.rip, exec.regs.rsp, exec.regs.rflags),
        (0x400001, 0x700000, 0x202)
    );
}
#[test]
fn tls_bounds_errors_do_not_change_saved_state_or_alias_tagged_outputs() {
    let mut memory = Memory::default();
    memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    let mut state = X86_64UserState::default();
    assert_eq!(
        call(
            &mut state,
            &mut memory,
            0x1002,
            X86_64Abi::ADDRESS_LIMIT - 1
        ),
        Ok(0)
    );
    let old = state.clone();
    for base in [
        X86_64Abi::ADDRESS_LIMIT,
        1 << 47,
        0xff00_0000_0000_1000,
        u64::MAX,
    ] {
        assert_eq!(call(&mut state, &mut memory, 0x1002, base), Err(Errno(1)));
        assert_eq!(state, old);
    }
    for address in [
        0,
        0xff00_0000_0000_1000,
        X86_64Abi::ADDRESS_LIMIT - 7,
        u64::MAX,
    ] {
        assert_eq!(
            call(&mut state, &mut memory, 0x1003, address),
            Err(Errno(14))
        );
    }
    assert_eq!(memory.read_u64(0x1000).unwrap(), 0);
    assert_eq!(call(&mut state, &mut memory, 0x5001, 0), Err(Errno(22)));
    assert_eq!(call(&mut state, &mut memory, 0x1_0000_1004, 0x1000), Ok(0));
    assert!(ArchPrctl::new(SyscallEntry::new(0x4000_009e, [0; 6], 0, 0)).is_none());
}
#[test]
fn tls_get_retains_original_value_and_set_is_applied_once() {
    let mut memory = Faults::new(0x2000);
    let mut state = X86_64UserState {
        fs_base: 0x1111,
        ..Default::default()
    };
    let mut get = ArchPrctl::new(entry(0x1003, 0x2000)).unwrap();
    assert_eq!(get.check(&mut state, &mut memory), None);
    assert!(!get.ready());
    assert!(get.fault().is_some());
    state.fs_base = 0x2222;
    memory.wait.finish();
    assert_eq!(get.check(&mut state, &mut memory), Some(Ok(0)));
    assert_eq!(memory.memory.read_u64(0x2000).unwrap(), 0x1111);
    let mut set = ArchPrctl::new(entry(0x1002, 0x3333)).unwrap();
    assert_eq!(set.check(&mut state, &mut memory), Some(Ok(0)));
    state.fs_base = 0x4444;
    assert_eq!(set.check(&mut state, &mut memory), Some(Ok(0)));
    assert_eq!(state.fs_base, 0x4444);
}
