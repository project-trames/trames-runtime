// SPDX-License-Identifier: GPL-3.0-or-later
//! Single owner, single outstanding transfer. No guest-provided addresses.
//! Handles include a slot and a generation. Only unlinked grants without
//! live file descriptions may be retired and replaced. Word 8 bounds the retirement bitmap.
//! Word 9 carries creation ownership or the set-ID bits to drop and
//! group membership for an already authorized write or ownership edit.
pub const VERSION: u64 = u64::from_le_bytes(*b"TRMOBJ12");
pub const MAX: usize = GENERATION as usize - 1;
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
pub const MKDIR: u64 = 9;
pub const SYMLINK: u64 = 10;
pub const HARDLINK: u64 = 11;
pub const GENERATION: u64 = 1 << 16;
pub const READ: u64 = 12;
pub const LIMIT: u64 = i64::MAX as u64;
pub const LOOKUP: u64 = 13;
pub const LIST: u64 = 14;
pub const ROOT_STAT: u64 = 15;
pub const CAPACITY: u64 = 16;
pub const CHMOD: u64 = 17;
pub const CHOWN: u64 = 18;
pub const XSET: u64 = 19;
pub const XGET: u64 = 20;
pub const XLIST: u64 = 21;
pub const XREMOVE: u64 = 22;
pub const UTIMENS: u64 = 23;
// arg is the exclusive end. The payload is a single little-endian
// starting offset. No guest address is retained by the provider.
pub const ALLOCATE: u64 = 24;
pub const KEEP_SIZE: u64 = 25;
// Only the node persists. Endpoint admission and bytes stay in EL1.
pub const MAKE_FIFO: u64 = 26;
/// These operations have no ordinary reply bytes. Publish the resulting
/// inode times with the status in the same completion.
pub fn returns_times(op: u64) -> bool {
    matches!(
        op,
        CREATE
            | MKDIR
            | SYMLINK
            | SOCKET
            | MAKE_FIFO
            | HARDLINK
            | CHMOD
            | CHOWN
            | WRITE
            | RESIZE
            | ALLOCATE
            | KEEP_SIZE
            | XSET
            | XREMOVE
            | UTIMENS
            | RENAME
            | REMOVE
    )
}
// Only the storage owner accesses this fixed EL1 window. Unlike ordinary
// file blocks a binary xattr must be transferred as one atomic operation.
pub const XATTR: usize = 0x160000;
pub const XATTR_SIZE: usize = 65536;
pub fn pack(lo: u32, hi: u32) -> u64 {
    u64::from(lo) | (u64::from(hi) << 32)
}
pub fn unpack(value: u64) -> (u32, u32) {
    (value as u32, (value >> 32) as u32)
}
// Byte budget, available bytes, node budget, available nodes. Only
// the Guest knows the Linux ABI, mount flags and device number.
pub const CAPACITY_SIZE: usize = 4 * 8;
pub const PAGE: usize = 32;
pub const DIRECTORY_HANDLE: usize = MAX;
pub const CONTROL: usize = 0x134000;
// Completion words are separate from the immutable submitted request.
// The host stores the result before release-publishing the serial.
pub const COMPLETION: usize = 0x136100;
pub const RETIRED: usize = 0x138000;
pub const CONTENT: usize = 0x140000;
pub const BLOCKS: usize = 16;
pub const RESPONSE: usize = 0x13c000;
pub const HEADER: usize = 10 * 8;
const _: () = assert!(
    CONTROL + HEADER + SIZE <= COMPLETION
        && COMPLETION + 16 <= RETIRED
        && RETIRED + MAX.div_ceil(64) * 8 <= RESPONSE
        && RESPONSE + SIZE <= CONTENT
        && CONTENT + BLOCKS * SIZE <= XATTR
        && XATTR + XATTR_SIZE <= 0x170000
);
// Each metadata reply packs a bounded sequence of records: length,
// mode, nlink, canonical grant token, name length, uid, gid, the three
// canonical 16-byte stat timestamps, name and
// (only for symlinks) target. The final byte announces end of directory.
pub const RECORD: usize = 34 + 48;
pub const NAME: usize = 255;
const _: () = assert!(RECORD + NAME + 4095 < SIZE);

// Zero selects the top-level directory. A nested operation names its
// parent by the live generation-tagged handle, never by a path string.
pub fn location(parent: Option<u64>, value: u32) -> Option<u64> {
    let tag = match parent {
        None => 0,
        Some(id) if id < (u64::MAX >> 16) => id + 1,
        _ => return None,
    };
    Some((tag << 16) | u64::from(value))
}
pub fn split_location(arg: u64) -> (Option<u64>, u32) {
    ((arg >> 16).checked_sub(1), arg as u16 as u32)
}
pub fn entry(op: u64, bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let (name, extra) = if matches!(op, SYMLINK | HARDLINK) {
        let split = bytes.iter().position(|&c| c == 0)?;
        (&bytes[..split], &bytes[split + 1..])
    } else {
        (bytes, &[][..])
    };
    if !component(name)
        || op == HARDLINK && extra.len() != 8
        || op == SYMLINK && (extra.is_empty() || extra.len() >= 4096 || extra.contains(&0))
    {
        return None;
    }
    Some((name, extra))
}

pub fn component(name: &[u8]) -> bool {
    name.len() <= NAME
        && !matches!(name, b"" | b"." | b"..")
        && !name.contains(&0)
        && !name.contains(&b'/')
}
