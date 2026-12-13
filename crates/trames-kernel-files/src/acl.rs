// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux POSIX ACL xattrs. The filesystem owns the bytes and maps IDs only
//! at the operation boundary. A daemon reply needs structural decoding,
//! whereas a setter must also enforce the complete entry grammar.
use crate::permission::{Inode, Subject};
use alloc::vec::Vec;
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Invalid,
    Unsupported,
    Incomplete,
}

pub const ACCESS: &[u8] = b"system.posix_acl_access";
pub const DEFAULT: &[u8] = b"system.posix_acl_default";
pub fn name(name: &[u8]) -> bool {
    name == ACCESS || name == DEFAULT
}
fn entries(bytes: &[u8]) -> impl Iterator<Item = (u16, u32, u32)> + '_ {
    bytes.get(4..).unwrap_or_default().chunks_exact(8).map(|e| {
        (
            u16::from_le_bytes(e[..2].try_into().unwrap()),
            u16::from_le_bytes(e[2..4].try_into().unwrap()) as u32,
            u32::from_le_bytes(e[4..8].try_into().unwrap()),
        )
    })
}
/// Backing-store conversion, before setter-only semantic validation.
pub fn decode(bytes: &[u8]) -> Result<(), Error> {
    if bytes.len() < 4 {
        return Err(Error::Invalid);
    }
    if bytes[..4] != 2u32.to_le_bytes() {
        return Err(Error::Unsupported);
    }
    if (bytes.len() - 4) % 8 != 0 {
        return Err(Error::Invalid);
    }
    for (tag, _, id) in entries(bytes) {
        match tag {
            1 | 4 | 16 | 32 => {}
            2 | 8 if id != u32::MAX => {}
            _ => return Err(Error::Invalid),
        }
    }
    Ok(())
}
pub fn validate(bytes: &[u8]) -> Result<(), Error> {
    decode(bytes)?;
    if bytes.len() == 4 {
        return Ok(());
    }
    let (mut state, mut named, mut mask) = (0, false, false);
    for (tag, perm, id) in entries(bytes) {
        if perm > 7 {
            return Err(Error::Invalid);
        }
        match tag {
            1 if state == 0 => state = 1,
            2 if state == 1 && id != u32::MAX => named = true,
            4 if state == 1 => state = 2,
            8 if state == 2 && id != u32::MAX => named = true,
            16 if state == 2 => {
                state = 3;
                mask = true;
            }
            32 if state == 3 || state == 2 && !named => state = 4,
            _ => return Err(Error::Invalid),
        }
    }
    if state != 4 || named && !mask {
        return Err(Error::Invalid);
    }
    Ok(())
}
pub fn normalize(bytes: &mut [u8]) {
    for e in bytes.get_mut(4..).unwrap_or_default().chunks_exact_mut(8) {
        if !matches!(u16::from_le_bytes(e[..2].try_into().unwrap()), 2 | 8) {
            e[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        }
    }
}
/// Apply caller-supplied ID translation in wire order to a decoded private
/// buffer. On error discard the scratch copy, never publish a partial result.
pub fn translate<E>(
    bytes: &mut [u8],
    mut map: impl FnMut(bool, u32) -> Result<u32, E>,
) -> Result<(), E> {
    for entry in bytes.get_mut(4..).unwrap_or_default().chunks_exact_mut(8) {
        let tag = u16::from_le_bytes(entry[..2].try_into().unwrap());
        if matches!(tag, 2 | 8) {
            let id = u32::from_le_bytes(entry[4..8].try_into().unwrap());
            entry[4..8].copy_from_slice(&map(tag == 8, id)?.to_le_bytes());
        }
    }
    Ok(())
}
pub fn mode(bytes: &[u8], mode: u32) -> u32 {
    let mut bits = 0;
    for (tag, p, _) in entries(bytes) {
        match tag {
            1 => bits |= p << 6,
            4 => bits |= p << 3,
            16 => bits = (bits & !0o70) | (p << 3),
            32 => bits |= p,
            _ => {}
        }
    }
    (mode & !0o777) | bits
}
pub fn extended(bytes: &[u8]) -> bool {
    entries(bytes).any(|(tag, _, _)| matches!(tag, 2 | 8 | 16))
}
fn update_mode(bytes: &mut [u8], mode: u32, intersect: bool) {
    let has_mask = entries(bytes).any(|(tag, _, _)| tag == 16);
    for e in bytes.get_mut(4..).unwrap_or_default().chunks_exact_mut(8) {
        let tag = u16::from_le_bytes(e[..2].try_into().unwrap());
        let p = match tag {
            1 => mode >> 6,
            4 if !has_mask => mode >> 3,
            16 => mode >> 3,
            32 => mode,
            _ => continue,
        } & 7;
        let old = u16::from_le_bytes(e[2..4].try_into().unwrap()) as u32;
        e[2..4].copy_from_slice(&(if intersect { old & p } else { p } as u16).to_le_bytes());
    }
}

/// Only the two known xattr flags can reach this point. Linux ACL setters
/// accept both regardless of whether an extended ACL is currently stored.
pub fn xattr_flags(name: &[u8], flags: u32) -> Result<u32, Error> {
    if flags & !3 != 0 {
        return Err(Error::Invalid);
    }
    Ok(if self::name(name) { 0 } else { flags })
}

pub fn chmod(bytes: &mut [u8], mode: u32) {
    update_mode(bytes, mode, false)
}

/// The default ACL on a child directory is inherited without applying
/// the requested mode. Only its access ACL is intersected with that mode.
#[derive(Default)]
pub struct Inherited<'a> {
    pub access: Option<Vec<u8>>,
    pub default: Option<&'a [u8]>,
}

pub fn inherit<'a>(
    parent: Option<&'a [u8]>,
    directory: bool,
    mode: &mut u32,
    umask: u32,
) -> Inherited<'a> {
    let Some(default) = parent else {
        *mode &= !umask;
        return Inherited::default();
    };
    // There is no need to clone or store a mode-equivalent access ACL.
    let projected = self::mode(default, *mode);
    *mode &= projected;
    let access = extended(default).then(|| {
        let mut bytes = default.to_vec();
        update_mode(&mut bytes, *mode, true);
        bytes
    });
    Inherited {
        access,
        default: directory.then_some(default),
    }
}

/// The inode owner and owning group already carry their mount projection.
/// Translate only named entries. Do not union distinct matching groups, or
/// fall through to OTHER after a group match. For decoded daemon replies
/// only a mask following the matched entry can restrict its permissions.
pub(super) fn permits(
    bytes: &[u8],
    inode: Inode,
    caller: &impl Subject,
    want: u32,
    visible: impl Fn(bool, u32) -> u32,
) -> Result<bool, Error> {
    let mut group = false;
    let mut rest = entries(bytes);
    while let Some((tag, perm, id)) = rest.next() {
        match tag {
            1 if caller.fsuid() == inode.uid => return Ok(perm & want == want),
            2 if caller.fsuid() == visible(false, id) => {}
            4 | 8
                if caller.in_group(if tag == 4 {
                    inode.gid
                } else {
                    visible(true, id)
                }) =>
            {
                group = true;
                if perm & want != want {
                    continue;
                }
            }
            32 => return Ok(!group && perm & want == want),
            _ => continue,
        }
        let mask = rest.find(|(tag, _, _)| *tag == 16).map_or(7, |(_, p, _)| p);
        return Ok(perm & mask & want == want);
    }
    Err(Error::Incomplete)
}

#[cfg(test)]
mod tests;
