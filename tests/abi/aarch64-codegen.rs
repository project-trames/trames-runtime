// SPDX-License-Identifier: GPL-3.0-or-later
//! Optimized ARM consumer: must not reference the amd64 frontend.
use trames_linux::{Aarch64Abi, CapturedOutput, Linux, SyscallEntry, SyscallReturn};
use trames_memory::Memory;
#[cfg(not(feature = "guest-amd64"))]
#[path = "../../crates/trames-linux/src/stat_abi.rs"]
mod stat_abi;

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
    <Aarch64Abi as trames_execution::memory::mapping::MappingAbi>::permissions(prot)
}

#[no_mangle]
pub fn user_read_aarch64(
    memory: &mut Memory,
    address: u64,
    out: &mut [u8],
) -> Result<(), trames_memory::MemoryError> {
    <Aarch64Abi as trames_memory::UserAbi>::with_user(memory, |view| {
        trames_memory::CpuMemory::read(view, address, out)
    })
}

#[no_mangle]
pub fn baseline_user_read_aarch64(
    memory: &mut Memory,
    address: u64,
    out: &mut [u8],
) -> Result<(), trames_memory::MemoryError> {
    trames_memory::CpuMemory::read(memory, address, out)
}

#[no_mangle]
pub fn session_call_aarch64(entry: SyscallEntry<Aarch64Abi>) -> trames_linux::SessionCall {
    <Aarch64Abi as trames_linux::SessionSyscallAbi>::session_call(entry)
}

#[no_mangle]
pub fn baseline_session_call_aarch64(entry: SyscallEntry<Aarch64Abi>) -> trames_linux::SessionCall {
    trames_linux::SessionCall {
        number: entry.dispatch_number(),
        args: entry.args,
    }
}

#[cfg(not(feature = "guest-amd64"))]
#[no_mangle]
pub fn retained_stat_aarch64(source: [u8; 128]) -> [u8; 128] {
    stat_abi::encode(source)
}
#[cfg(not(feature = "guest-amd64"))]
#[no_mangle]
pub fn baseline_retained_stat_aarch64(source: [u8; 128]) -> [u8; 128] {
    source
}

#[cfg(not(feature = "guest-amd64"))]
#[path = "../../crates/trames-linux/src/epoll_abi.rs"]
mod epoll_abi;
#[cfg(not(feature = "guest-amd64"))]
#[no_mangle]
pub fn epoll_layout_aarch64(base: u64, index: u64) -> [u64; 2] {
    let event = base + index * epoll_abi::SIZE;
    [event, event + epoll_abi::DATA]
}
#[cfg(not(feature = "guest-amd64"))]
#[no_mangle]
pub fn baseline_epoll_layout_aarch64(base: u64, index: u64) -> [u64; 2] {
    let event = base + index * 16;
    [event, event + 8]
}
