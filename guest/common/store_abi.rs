// SPDX-License-Identifier: GPL-3.0-or-later
//! Single owner, single outstanding transfer. No guest-provided addresses.
//! Handles include a slot and a generation. Only unlinked grants without
//! live file descriptions may be retired and replaced. The high 16 bits
//! of the operation carry the retirement bitmap for the previous state.
pub const VERSION: u64 = u64::from_le_bytes(*b"TRMOBJ03");
pub const MAX: usize = 16;
pub const SIZE: usize = 8192;
pub const PREFIX: &[u8] = b"/tmp/";
pub const CREATE: u64 = 1;
pub const WRITE: u64 = 2;
pub const RESIZE: u64 = 3;
pub const FLUSH: u64 = 4;
pub const SYNC_VOLUME: u64 = 5;
pub const SOCKET: u64 = 6;
pub const REMOVE: u64 = 7;
pub const RENAME: u64 = 8;
pub const GENERATION: u64 = 1 << 16;
pub const RETIRE_SHIFT: u32 = 48;
const _: () = assert!(MAX <= 64 - RETIRE_SHIFT as usize);
pub const DIRECTORY_HANDLE: usize = MAX;
pub const CONTROL: usize = 0x134000;
// Completion words are separate from the immutable submitted request.
// The host stores the result before release-publishing the serial.
pub const COMPLETION: usize = 0x136100;
pub const INDEX: usize = 0x138000;
pub const CONTENT: usize = 0x140000;
pub const HEADER: usize = 64;
pub const RECORD: usize = 128;
pub const NAME: usize = 100 - PREFIX.len();

pub fn component(name: &[u8]) -> bool {
    name.len() <= NAME
        && !matches!(name, b"" | b"." | b"..")
        && !name.contains(&0)
        && !name.contains(&b'/')
}
