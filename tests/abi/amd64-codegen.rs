// SPDX-License-Identifier: GPL-3.0-or-later
//! Optimized amd64 consumer: must not reference the ARM frontend.
use trames_linux::{CapturedOutput, Linux, SyscallEntry, SyscallReturn, X86_64Abi};
use trames_memory::Memory;

#[no_mangle]
pub fn dispatch_amd64(
    linux: &mut Linux,
    entry: SyscallEntry<X86_64Abi>,
    memory: &mut Memory,
    output: &mut CapturedOutput,
) -> SyscallReturn {
    linux.dispatch_entry(0, entry, memory, output)
}
