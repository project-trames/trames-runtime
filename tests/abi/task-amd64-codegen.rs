// SPDX-License-Identifier: GPL-3.0-or-later
use trames_execution::{SyscallEntry, X86_64Abi, X86_64UserState};
use trames_kernel::clone::{ChildStartFor, CloneAbi, CloneFor};
use trames_memory::Memory;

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
    ChildStartFor::<X86_64Abi>::new(stack, tls)?.apply(state);
    Ok(())
}
