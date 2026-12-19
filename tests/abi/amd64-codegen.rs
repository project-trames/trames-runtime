// SPDX-License-Identifier: GPL-3.0-or-later
//! Optimized amd64 consumer: must not reference the ARM frontend.
use trames_linux::{CapturedOutput, Linux, SyscallEntry, SyscallReturn, X86_64Abi};
use trames_memory::Memory;
#[cfg(feature = "guest-amd64")]
#[path = "../../crates/trames-linux/src/epoll_abi.rs"]
mod epoll_abi;

#[no_mangle]
pub fn dispatch_amd64(
    linux: &mut Linux,
    entry: SyscallEntry<X86_64Abi>,
    memory: &mut Memory,
    output: &mut CapturedOutput,
) -> SyscallReturn {
    linux.dispatch_entry(0, entry, memory, output)
}

#[no_mangle]
pub fn load_amd64(
    bytes: &[u8],
) -> Result<trames_elf::LoadedElfFor<X86_64Abi>, trames_elf::ElfError> {
    trames_elf::load_for::<X86_64Abi>(bytes, 8 * 1024 * 1024)
}
#[no_mangle]
pub fn vdso_amd64() -> Vec<u8> {
    trames_linux::vdso::image_for::<X86_64Abi>()
}

#[no_mangle]
pub fn mapping_address_amd64(address: u64) -> u64 {
    <X86_64Abi as trames_linux::LinuxMemoryAbi>::mapping_address(address)
}
#[no_mangle]
pub fn mapping_permissions_amd64(prot: u64) -> trames_memory::Permissions {
    <X86_64Abi as trames_execution::memory::mapping::MappingAbi>::permissions(prot)
}

#[no_mangle]
pub fn user_read_amd64(
    memory: &mut Memory,
    address: u64,
    out: &mut [u8],
) -> Result<(), trames_memory::MemoryError> {
    <X86_64Abi as trames_memory::UserAbi>::with_user(memory, |view| {
        trames_memory::CpuMemory::read(view, address, out)
    })
}

#[cfg(feature = "guest-amd64")]
#[no_mangle]
pub fn epoll_layout_amd64(base: u64, index: u64) -> [u64; 2] {
    let event = base + index * epoll_abi::SIZE;
    [event, event + epoll_abi::DATA]
}
#[cfg(feature = "guest-amd64")]
#[no_mangle]
pub fn baseline_epoll_layout_amd64(base: u64, index: u64) -> [u64; 2] {
    let event = base + index * 12;
    [event, event + 4]
}
