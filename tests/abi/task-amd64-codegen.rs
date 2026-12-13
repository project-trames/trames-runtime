// SPDX-License-Identifier: GPL-3.0-or-later
use trames_execution::{SyscallEntry, X86_64Abi, X86_64UserState};
use trames_kernel::clone::{ChildStartFor, CloneAbi, CloneFor};
use trames_memory::Memory;

#[no_mangle]
pub fn syscall_roles_amd64(
    state: &mut X86_64UserState,
    number: u64,
    args: [u64; 6],
    result: u64,
) -> u64 {
    use trames_execution::SyscallRegisters;
    state.set_syscall_number(number);
    state.set_syscall_argument(0, args[0]);
    state.set_syscall_argument(1, args[1]);
    state.set_syscall_argument(2, args[2]);
    state.set_syscall_argument(3, args[3]);
    state.set_syscall_argument(4, args[4]);
    state.set_syscall_argument(5, args[5]);
    state.set_syscall_result(result);
    state.syscall_number()
}
#[no_mangle]
pub fn baseline_syscall_roles_amd64(
    state: &mut X86_64UserState,
    number: u64,
    args: [u64; 6],
    result: u64,
) -> u64 {
    state.orig_rax = number;
    state.regs.rdi = args[0];
    state.regs.rsi = args[1];
    state.regs.rdx = args[2];
    state.regs.r10 = args[3];
    state.regs.r8 = args[4];
    state.regs.r9 = args[5];
    state.regs.rax = result;
    state.orig_rax
}

#[no_mangle]
pub fn clone_import_amd64(
    entry: SyscallEntry<X86_64Abi>,
    memory: &mut Memory,
) -> Option<Result<CloneFor<X86_64Abi>, trames_vfs::Errno>> {
    CloneFor::import(entry, memory)
}
#[no_mangle]
pub fn clone_tls_amd64(args: [u64; 6]) -> u64 {
    X86_64Abi::legacy_arguments(args).tls
}
#[no_mangle]
pub fn child_start_amd64(
    state: &mut X86_64UserState,
    stack: u64,
    tls: Option<u64>,
) -> Result<(), trames_vfs::Errno> {
    ChildStartFor::<X86_64Abi>::new(stack, tls)
        .map_err(trames_vfs::Errno)?
        .apply(state);
    Ok(())
}
