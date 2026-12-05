// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

#[test]
fn arm_context_restarts_the_original_raw_entry_without_changing_other_state() {
    let mut state = Aarch64State {
        registers: [0xfeed; 31],
        pc: 0x1004,
        sp: 0x7000,
        tpidr_el0: 0x1234,
        tpidr2_el0: 0x5678,
        vectors: [0xab; 32],
        ..Default::default()
    };
    let entry = state.syscall_entry(0x1000);
    assert_eq!(entry, SyscallEntry::aarch64(&state));
    let original = state.clone();
    state.set_syscall_result(42);
    assert_eq!(state.registers[0], 42);
    state.restart_syscall(entry);
    let mut expected = original;
    expected.pc = 0x1000;
    assert_eq!(state, expected);
    assert_eq!(core::mem::size_of::<Aarch64State>(), 816);
}

#[test]
fn amd64_restart_keeps_raw_number_six_arguments_tls_fp_and_non_argument_registers() {
    let mut state = X86_64UserState::for_exec(0x400003, 0x700000);
    state.regs.rax = 0x1234_0000_0038;
    state.regs.rdi = 1;
    state.regs.rsi = 2;
    state.regs.rdx = 3;
    state.regs.r10 = 4;
    state.regs.r8 = 5;
    state.regs.r9 = 6;
    state.regs.rbx = 0xfeed;
    state.regs.rcx = 0x400003;
    state.regs.r11 = 0x246;
    state.fs_base = 0x10000;
    state.gs_base = 0x20000;
    state.fp.0[160..176].fill(0xab);
    let original = state.clone();
    let entry = state.syscall_entry(0x400000);
    assert_eq!(entry.args, [1, 2, 3, 4, 5, 6]);
    assert_eq!(
        (entry.number, entry.dispatch_number()),
        (0x1234_0000_0038, 56)
    );
    state.set_syscall_result(u64::MAX - 3);
    assert_eq!(state.regs.rax, u64::MAX - 3);
    state.restart_syscall(entry);
    let mut expected = original;
    expected.regs.rip = 0x400000;
    expected.orig_rax = entry.number;
    assert_eq!(state, expected);
}

#[test]
fn profile_initialization_and_thread_pointer_keep_native_layout_rules() {
    let mut arm = Aarch64Abi::initial_state(0x4000, 0x8000);
    assert_eq!(
        (arm.program_counter(), arm.stack_pointer()),
        (0x4000, 0x8000)
    );
    arm.set_thread_pointer(0xff00_0000_0000_1234);
    assert_eq!(arm.tpidr_el0, 0xff00_0000_0000_1234);
    let mut x86 = X86_64Abi::initial_state(0x400001, 0x9000);
    assert_eq!(x86, X86_64UserState::for_exec(0x400001, 0x9000));
    x86.fs_selector = 7;
    x86.gs_base = 0x2222;
    x86.set_thread_pointer(0x1234);
    assert_eq!(
        (x86.fs_base, x86.fs_selector, x86.gs_base),
        (0x1234, 0, 0x2222)
    );
    x86.set_program_counter(0x600003);
    x86.set_stack_pointer(0xa008);
    assert_eq!(
        (x86.program_counter(), x86.stack_pointer()),
        (0x600003, 0xa008)
    );
    assert_eq!(core::mem::size_of::<X86_64Features>(), 0);
}
