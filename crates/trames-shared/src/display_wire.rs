// SPDX-License-Identifier: GPL-3.0-or-later
//! Display operations over a supervisor transfer window. Tokens refer to
//! objects within one device. No Linux fd numbers cross the boundary.
pub const VERSION: u64 = 0x54524d53444c3031;
pub const CONNECT: u64 = 1;
pub const CLOSE: u64 = 2;
pub const SEND: u64 = 3;
pub const RECEIVE: u64 = 4;
pub const PIPE: u64 = 5;
pub const MAP: u64 = 6;
pub const RETIRED: u64 = 7;
pub const SURFACE: u64 = 8;
pub const RESIZE: u64 = 9;
pub const FILE: u64 = 1;
pub const WRITER: u64 = 2;
/// Slot zero also notifies retirement. Slots coalesce, never identify a resource.
pub fn slot(id: u64, write: bool) -> usize {
    1 + ((id % 31) * 2) as usize + usize::from(write)
}
