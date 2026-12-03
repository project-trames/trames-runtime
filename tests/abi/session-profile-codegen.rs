// SPDX-License-Identifier: GPL-3.0-or-later
//! Compile the actual private Session adapter, independently for each profile.
#![allow(dead_code)]
pub use trames_session::{RuntimeError, RuntimeOptions};
#[path = "../../crates/trames-session/src/profile.rs"]
mod profile;

#[no_mangle]
pub fn session_user_read(
    memory: &mut trames_memory::Memory,
    address: u64,
    out: &mut [u8],
) -> Result<(), trames_memory::MemoryError> {
    profile::user(memory, |memory| {
        trames_memory::CpuMemory::read(memory, address, out)
    })
}
#[no_mangle]
pub fn baseline_session_user_read(
    memory: &mut trames_memory::Memory,
    address: u64,
    out: &mut [u8],
) -> Result<(), trames_memory::MemoryError> {
    trames_memory::CpuMemory::read(memory, address, out)
}
#[no_mangle]
pub fn session_context_bytes() -> usize {
    std::mem::size_of::<profile::ContextCalls>()
}
#[no_mangle]
pub fn session_native_wire(number: u32) -> bool {
    profile::native_wire(number)
}
