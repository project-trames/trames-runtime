// SPDX-License-Identifier: GPL-3.0-or-later
//! Open operands after conversion to the common flag layout. Validate them
//! before importing the path. No directory, file or user pointer lives here.
use crate::status::{O_APPEND, O_ASYNC, O_DIRECT, O_NOATIME, O_NONBLOCK, O_PATH};
use alloc::{collections::VecDeque, vec::Vec};

pub const O_CREAT: u32 = 0x40;
pub const O_TRUNC: u32 = 0x200;
pub const O_DIRECTORY: u32 = 0x4000;
pub const O_NOFOLLOW: u32 = 0x8000;
pub const O_LARGEFILE: u32 = 0x20000;
pub const O_CLOEXEC: u32 = 0x80000;
pub const TMPFILE_BIT: u32 = 0x400000;
pub const O_TMPFILE: u32 = TMPFILE_BIT | O_DIRECTORY;
const EXCL: u32 = 0x80;
/// Stored with the inode, independent of the open description. Consume
/// LINKABLE only after the first successful link. Subsequent ordinary
/// hard links are allowed while at least one name remains.
pub mod tmpfile {
    pub const ANONYMOUS: u8 = 1;
    pub const LINKABLE: u8 = 2;

    pub fn initial(flags: u32) -> u8 {
        ANONYMOUS
            | if flags & super::EXCL == 0 {
                LINKABLE
            } else {
                0
            }
    }

    pub fn may_link(state: u8, links: u32) -> bool {
        links != 0 || state & LINKABLE != 0
    }
}
const DSYNC: u32 = 0x1000;
const SYNC: u32 = 0x100000;
const CREATE: u32 = O_CREAT | TMPFILE_BIT;
const PATH_FLAGS: u32 = O_PATH | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC;
const ALLOWED: u32 = PATH_FLAGS
    | CREATE
    | 3
    | EXCL
    | 0x100
    | O_TRUNC
    | O_APPEND
    | O_NONBLOCK
    | DSYNC
    | O_ASYNC
    | O_DIRECT
    | O_LARGEFILE
    | O_NOATIME
    | SYNC;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Invalid,
    Again,
    CrossDevice,
    Loop,
    TooLong,
    NotFound,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpenHow {
    flags: u32,
    mode: u32,
    resolve: Resolve,
}
impl OpenHow {
    /// Check the extensible ABI length before touching the user pointer.
    pub fn size(size: u64) -> Result<usize, crate::Errno> {
        match size {
            0..=23 => Err(crate::Errno(22)),
            24..=4096 => Ok(size as usize),
            _ => Err(crate::Errno(7)),
        }
    }
    pub fn decode(bytes: &[u8], normalize: impl FnOnce(u32) -> u32) -> Result<Self, crate::Errno> {
        Self::size(bytes.len() as u64)?;
        if bytes[24..].iter().any(|&v| v != 0) {
            return Err(crate::Errno(7));
        }
        let word = |i: usize| u64::from_le_bytes(bytes[i..i + 8].try_into().unwrap());
        let raw = word(0);
        let flags = raw & !u64::from(u32::MAX) | u64::from(normalize(raw as u32));
        Self::strict(flags, word(8), word(16)).map_err(crate::Errno::open)
    }
    /// open/openat discard unknown bits and mode outside creation.
    pub fn legacy(flags: u32, mode: u32) -> Result<Self, Error> {
        let flags = flags
            & if flags & O_PATH != 0 {
                PATH_FLAGS
            } else {
                ALLOWED
            };
        let mode = if flags & CREATE != 0 {
            mode & 0o7777
        } else {
            0
        };
        Self::build(flags, mode, Resolve(0))
    }
    /// openat2 preserves all three 64-bit words until validation. ABI
    /// translation permutes only the low flag word.
    pub fn strict(flags: u64, mode: u64, policy: u64) -> Result<Self, Error> {
        if flags & !u64::from(ALLOWED) != 0 || mode & !0o7777 != 0 {
            return Err(Error::Invalid);
        }
        let flags = flags as u32;
        if flags & O_PATH != 0 && flags & !PATH_FLAGS != 0 || flags & CREATE == 0 && mode != 0 {
            return Err(Error::Invalid);
        }
        Self::build(flags, mode as u32, Resolve::new(policy)?)
    }
    fn build(mut flags: u32, mode: u32, resolve: Resolve) -> Result<Self, Error> {
        if flags & (O_CREAT | O_DIRECTORY) == O_CREAT | O_DIRECTORY
            || flags & TMPFILE_BIT != 0 && (flags & O_DIRECTORY == 0 || flags & 3 == 0)
        {
            return Err(Error::Invalid);
        }
        if resolve.cached() && flags & (CREATE | O_TRUNC) != 0 {
            return Err(Error::Again);
        }
        if flags & SYNC != 0 {
            flags |= DSYNC;
        }
        Ok(Self {
            flags,
            mode,
            resolve,
        })
    }
    pub fn flags(self) -> u32 {
        self.flags
    }
    pub fn mode(self) -> u32 {
        self.mode
    }
    pub fn resolve(self) -> Resolve {
        self.resolve
    }
    pub fn follow_final(self) -> bool {
        self.flags & O_NOFOLLOW == 0 && self.flags & (O_CREAT | EXCL) != O_CREAT | EXCL
    }
}

pub const MAX_PATH: usize = 4096;
const NO_XDEV: u64 = 1;
const NO_MAGICLINKS: u64 = 2;
const NO_SYMLINKS: u64 = 4;
const BENEATH: u64 = 8;
const IN_ROOT: u64 = 16;
const CACHED: u64 = 32;
const SCOPED: u64 = BENEATH | IN_ROOT;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Resolve(u64);
impl Resolve {
    pub fn new(bits: u64) -> Result<Self, Error> {
        if bits & !(NO_XDEV | NO_MAGICLINKS | NO_SYMLINKS | SCOPED | CACHED) != 0
            || bits & SCOPED == SCOPED
        {
            return Err(Error::Invalid);
        }
        Ok(Self(bits))
    }
    pub fn bits(self) -> u64 {
        self.0
    }
    pub fn cached(self) -> bool {
        self.0 & CACHED != 0
    }
    pub fn scoped(self) -> bool {
        self.0 & SCOPED != 0
    }
    pub fn in_root(self) -> bool {
        self.0 & IN_ROOT != 0
    }
    pub fn needs_base(self, absolute: bool) -> bool {
        !absolute || self.scoped()
    }
    pub fn no_xdev(self) -> bool {
        self.0 & NO_XDEV != 0
    }
    /// Absolute names, absolute link targets and ".." at the boundary.
    pub fn leave_base(self) -> Result<(), Error> {
        if self.0 & BENEATH != 0 {
            Err(Error::CrossDevice)
        } else {
            Ok(())
        }
    }
    pub fn magic_error(self) -> Option<Error> {
        if self.0 & (NO_MAGICLINKS | NO_SYMLINKS) != 0 {
            Some(Error::Loop)
        } else {
            self.scoped().then_some(Error::CrossDevice)
        }
    }
    pub fn check_link(self, followed: usize, mount_forbids: bool) -> Result<(), Error> {
        if self.0 & NO_SYMLINKS != 0 || mount_forbids || followed >= 40 {
            Err(Error::Loop)
        } else {
            Ok(())
        }
    }
}

fn components(path: &[u8]) -> impl DoubleEndedIterator<Item = &[u8]> {
    path.split(|&b| b == b'/').filter(|part| !part.is_empty())
}

pub fn validate_path(path: &[u8]) -> Result<(), Error> {
    if path.is_empty() {
        return Err(Error::NotFound);
    }
    if path.len() >= MAX_PATH || path.contains(&0) {
        return Err(Error::TooLong);
    }
    Ok(())
}

pub fn split_path(path: &[u8]) -> VecDeque<Vec<u8>> {
    components(path).map(<[u8]>::to_vec).collect()
}

/// Append the pending suffix to a link target without copying the suffix.
/// A trailing slash forces directory lookup even with no suffix.
pub fn prepend_link(parts: &mut VecDeque<Vec<u8>>, target: &[u8]) -> Result<(), Error> {
    let trailing = target.ends_with(b"/");
    let length = parts.iter().map(|p| p.len() + 1).sum::<usize>()
        + components(target).map(|p| p.len() + 1).sum::<usize>()
        + if trailing { 2 } else { 0 };
    if length >= MAX_PATH {
        return Err(Error::TooLong);
    }
    if trailing {
        parts.push_front(b".".to_vec());
    }
    for part in components(target).rev() {
        parts.push_front(part.to_vec());
    }
    Ok(())
}

#[cfg(test)]
mod tests;
