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
/// Optional CONNECT, PIPE and RECEIVE handshake. A host that does not
/// implement the hint leaves the request unchanged. Only READ_ARMED
/// promises a new notification before an empty reader needs servicing.
pub const READ_HINT: usize = 15;
pub const WATCH_READ: u64 = 1;
pub const READ_ARMED: u64 = 2;
pub const PORT_SLOTS: usize = 31;
/// Slot zero also notifies retirement. Slots coalesce, never identify a resource.
pub fn slot(id: u64, write: bool) -> usize {
    1 + ((id % PORT_SLOTS as u64) * 2) as usize + usize::from(write)
}
