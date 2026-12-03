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

#[no_mangle]
pub fn load_aarch64(
    bytes: &[u8],
) -> Result<trames_elf::LoadedElfFor<Aarch64Abi>, trames_elf::ElfError> {
    trames_elf::load_for::<Aarch64Abi>(bytes, 8 * 1024 * 1024)
}
#[no_mangle]
pub fn vdso_aarch64() -> Vec<u8> {
    trames_linux::vdso::image_for::<Aarch64Abi>()
}

#[no_mangle]
pub fn mapping_address_aarch64(address: u64) -> u64 {
    <Aarch64Abi as trames_linux::LinuxMemoryAbi>::mapping_address(address)
}
#[no_mangle]
pub fn mapping_permissions_aarch64(prot: u64) -> trames_memory::Permissions {
    <Aarch64Abi as trames_linux::LinuxMemoryAbi>::permissions(prot)
}
