// SPDX-License-Identifier: GPL-3.0-or-later
// Check Send and Sync through the shared root's physical write grants,
// including the original charge and budget graph, as in trames-memory.
#![recursion_limit = "512"]
//! x86-64 hardware control code and four-level page tables. No interpreter,
//! hypervisor handles, Linux syscall implementation or runtime ISA selection.
pub mod checkpoint;
pub use trames_execution::x86_64_native as native;
pub mod paging;
pub mod shared_paging;
pub mod monitor {
    include!(concat!(env!("OUT_DIR"), "/layout.rs"));
    pub const MAILBOX_ADDRESS: u64 = VIRTUAL_BASE + MAILBOX_OFFSET;
    pub const STACK_TOP: u64 = VIRTUAL_BASE + STACK_OFFSET;
    pub const IST_TOP: u64 = VIRTUAL_BASE + IST_OFFSET;
    pub fn image() -> &'static [u8] {
        include_bytes!(concat!(env!("OUT_DIR"), "/monitor.bin"))
    }
}
