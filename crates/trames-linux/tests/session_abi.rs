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
