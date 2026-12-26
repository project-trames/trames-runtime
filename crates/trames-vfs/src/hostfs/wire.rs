// SPDX-License-Identifier: GPL-3.0-or-later
//! Session directory/file grants use their own opcode space. A handle belongs
//! to one mounted grant, never to the invoking process's descriptor table.
use crate::{Errno, Result};
pub const LOOKUP: u32 = 0x100;
pub const OPEN: u32 = 0x101;
pub const CLOSE: u32 = 0x102;
pub const STAT: u32 = 0x103;
pub const KEY: u32 = 0x104;
pub const STATFS: u32 = 0x105;
pub const RESIZE: u32 = 0x106;
pub const SYNC: u32 = 0x107;
pub const RESERVE: u32 = 0x108;
pub const SYNC_RANGE: u32 = 0x109;
pub const APPEND: u32 = 0x10a;
pub const CHMOD: u32 = 0x10b;
pub const CHOWN: u32 = 0x10c;
pub const TIMES: u32 = 0x10d;
pub const CREATE: u32 = 0x10e;
pub const REMOVE: u32 = 0x10f;
pub const RENAME: u32 = 0x110;
pub const LINK: u32 = 0x111;
pub const LIST: u32 = 0x112;
pub const READ: u32 = 0x113;
pub const WRITE: u32 = 0x114;
pub const READDIR: u32 = 0x115;
pub const PAGE: usize = 64 * 1024;

pub fn take<'a>(b: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (part, rest) = b.split_at_checked(n).ok_or(Errno(22))?;
    *b = rest;
    Ok(part)
}
pub fn word(b: &mut &[u8]) -> Result<u64> {
    Ok(u64::from_le_bytes(take(b, 8)?.try_into().unwrap()))
}
pub fn short(b: &mut &[u8]) -> Result<u32> {
    Ok(u32::from_le_bytes(take(b, 4)?.try_into().unwrap()))
}
pub fn bytes<'a>(b: &mut &'a [u8]) -> Result<&'a [u8]> {
    let n = short(b)? as usize;
    take(b, n)
}
