// SPDX-License-Identifier: GPL-3.0-or-later
//! Optimized ARM consumer: must not reference the amd64 frontend.
use trames_linux::{Aarch64Abi, CapturedOutput, Linux, SyscallEntry, SyscallReturn};
use trames_memory::Memory;

#[no_mangle]
pub fn dispatch_arm(
    linux: &mut Linux,
    entry: SyscallEntry<Aarch64Abi>,
    memory: &mut Memory,
    output: &mut CapturedOutput,
) -> SyscallReturn {
    linux.dispatch_entry(0, entry, memory, output)
}

#[no_mangle]
pub fn dispatch_arm_registers(
    linux: &mut Linux,
    cpu: &mut trames_execution::Aarch64State,
    memory: &mut Memory,
    output: &mut CapturedOutput,
) -> trames_linux::SyscallOutcome {
    linux.dispatch(cpu, memory, output)
}
