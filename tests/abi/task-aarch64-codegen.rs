// SPDX-License-Identifier: GPL-3.0-or-later
use trames_execution::{Aarch64Abi, Aarch64State, SyscallEntry};
use trames_kernel::clone::{ChildStartFor, CloneAbi, CloneFor};
use trames_kernel::signal::{Actions, Fault, Inbox};
use trames_memory::Memory;

#[no_mangle]
pub fn fault_queue_aarch64(fault: Fault, actions: &Actions, mask: u64, inbox: &Inbox) -> bool {
    fault.queue(actions, mask, inbox)
}
#[no_mangle]
pub fn baseline_fault_queue_aarch64(
    fault: Fault,
    actions: &Actions,
    mask: u64,
    inbox: &Inbox,
) -> bool {
    fault.queue_for::<Aarch64Abi>(actions, mask, inbox)
}

#[no_mangle]
pub fn clone_import_aarch64(
    entry: SyscallEntry<Aarch64Abi>,
    memory: &mut Memory,
) -> Option<Result<CloneFor<Aarch64Abi>, trames_vfs::Errno>> {
    CloneFor::import(entry, memory)
}
#[no_mangle]
pub fn clone_tls_aarch64(args: [u64; 6]) -> u64 {
    Aarch64Abi::legacy_arguments(args).tls
}
#[no_mangle]
pub fn child_start_aarch64(state: &mut Aarch64State, stack: u64, tls: Option<u64>) {
    ChildStartFor::<Aarch64Abi>::new(stack, tls)
        .unwrap()
        .apply(state);
}
#[no_mangle]
pub fn baseline_child_start_aarch64(state: &mut Aarch64State, stack: u64, tls: Option<u64>) {
    state.registers[0] = 0;
    if stack != 0 {
        state.sp = stack;
    }
    if let Some(tls) = tls {
        state.tpidr_el0 = tls;
    }
}
