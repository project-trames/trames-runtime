// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::{Aarch64State, ArchitecturalState};

#[test]
fn arm_roles_keep_original_register_locations_and_result_alias() {
    let mut state = Aarch64State {
        pc: 0x1004,
        ..Default::default()
    };
    state.registers[8] = 0x1234_0000_0040;
    state.registers[19] = 0xfeed;
    for i in 0..6 {
        SyscallRegisters::<Aarch64Abi>::set_syscall_argument(&mut state, i, 10 + i as u64);
    }
    let entry = SyscallRegisters::<Aarch64Abi>::captured_syscall(&state, 0x1000);
    assert_eq!(
        (
            entry.number,
            entry.args,
            entry.instruction_pc,
            entry.resume_pc
        ),
        (0x1234_0000_0040, [10, 11, 12, 13, 14, 15], 0x1000, 0x1004)
    );
    SyscallRegisters::<Aarch64Abi>::set_syscall_result(&mut state, 42);
    assert_eq!(state.registers[0], 42);
    assert_eq!(state.registers[8], entry.number);
    assert_eq!(state.registers[19], 0xfeed);
}
#[test]
fn amd64_roles_keep_original_identity_after_result_and_preserve_rcx_r11() {
    let mut state = X86_64UserState::for_exec(0x2003, 0x8000);
    SyscallRegisters::<X86_64Abi>::set_syscall_number(&mut state, 0x1234_0000_0001);
    state.regs.rcx = 0x2003;
    state.regs.r11 = 0x246;
    state.regs.rbx = 0xfeed;
    state.fs_base = 0x4000;
    for i in 0..6 {
        SyscallRegisters::<X86_64Abi>::set_syscall_argument(&mut state, i, 10 + i as u64);
    }
    let entry = SyscallRegisters::<X86_64Abi>::captured_syscall(&state, 0x2001);
    assert_eq!(entry.args, [10, 11, 12, 13, 14, 15]);
    assert_eq!(state.regs.r10, 13);
    SyscallRegisters::<X86_64Abi>::set_syscall_result(&mut state, 42);
    assert_eq!(
        (
            SyscallRegisters::<X86_64Abi>::syscall_number(&state),
            state.regs.rax
        ),
        (entry.number, 42)
    );
    assert_eq!(
        SyscallRegisters::<X86_64Abi>::captured_syscall(&state, 0x2001),
        entry
    );
    assert_eq!(
        (
            state.regs.rcx,
            state.regs.r11,
            state.regs.rbx,
            state.fs_base
        ),
        (0x2003, 0x246, 0xfeed, 0x4000)
    );
    state.restart_syscall(entry);
    assert_eq!(
        (state.orig_rax, state.regs.rax, state.regs.rip),
        (entry.number, entry.number, entry.instruction_pc)
    );
    assert_eq!(X86_64UserState::default().orig_rax, u64::MAX);
}
