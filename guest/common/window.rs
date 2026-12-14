// SPDX-License-Identifier: GPL-3.0-or-later
//! Anonymous placement and edit preflight for the fixed boot window.
//! Each architecture owns its leaf encoding and translation invalidation.
use core::ops::Range;
use trames_execution::{
    elf::PAGE_SIZE,
    memory::{
        mapping::{self, AnonymousEdit, MappingAbi, Request},
        Permissions,
    },
};

pub const COUNT: usize = 512;
pub const BASE: u64 = 2 << 20;
pub const END: u64 = BASE + COUNT as u64 * PAGE_SIZE;

pub fn start(address: u64, len: u64) -> Option<usize> {
    if address < BASE || address.checked_add(len)? > END {
        return None;
    }
    Some(((address - BASE) / PAGE_SIZE) as usize)
}

pub fn place<A: MappingAbi>(
    mapped: &[bool; COUNT],
    args: [u64; 6],
) -> Result<(Range<usize>, Permissions), u32> {
    let req = Request::parse::<A>(args, END - BASE)?;
    req.validate_fixed::<A>(args[0])?;
    // No file owner, sharing across address spaces, MAP_32BIT window,
    // locked memory or population policy in this boot profile yet.
    if req.shared || req.flags & 0x20 == 0 || req.flags & (0x40 | 0x2000 | 0x8000) != 0 {
        return Err(38);
    }
    placement::<A>(mapped, BASE, args, req, false)
}

/// Fixed and hinted addresses have the same validation in both launch
/// profiles. Dynamic images place unhinted mappings above the brk area.
pub fn placement<A: MappingAbi>(
    mapped: &[bool],
    base: u64,
    args: [u64; 6],
    req: Request,
    top_down: bool,
) -> Result<(Range<usize>, Permissions), u32> {
    let limit = base + mapped.len() as u64 * PAGE_SIZE;
    let index = |addr: u64| {
        if addr < base || addr.checked_add(req.len)? > limit {
            return None;
        }
        Some(((addr - base) / PAGE_SIZE) as usize)
    };
    if req.len > limit - base {
        return Err(12);
    }
    let count = (req.len / PAGE_SIZE) as usize;
    let free = |i: usize| mapped[i..i + count].iter().all(|p| !p);
    let first = if req.fixed {
        let i = index(args[0]).ok_or(12u32)?;
        if req.flags & 0x100000 != 0 && !free(i) {
            return Err(17);
        }
        i
    } else if let Some(i) = A::hint_address(args[0], req.flags)
        .and_then(index)
        .filter(|&i| free(i))
    {
        i
    } else {
        let mut run = 0;
        let mut fits = |p: &bool| {
            run = if *p { 0 } else { run + 1 };
            run == count
        };
        if top_down {
            mapped.iter().rposition(&mut fits).ok_or(12u32)?
        } else {
            mapped.iter().position(&mut fits).ok_or(12u32)? + 1 - count
        }
    };
    let rights = A::permissions(args[2]);
    Ok((first..first + count, rights))
}

pub fn edit<A: MappingAbi>(
    mapped: &[bool; COUNT],
    number: u32,
    args: [u64; 6],
) -> Result<Option<(Range<usize>, AnonymousEdit)>, u32> {
    let Some((addr, len, op)) = mapping::edit::<A>(number, args[0], args[1], args[2])? else {
        return Ok(None);
    };
    let first = start(addr, len).ok_or(12u32)?;
    let end = first + (len / PAGE_SIZE) as usize;
    if op != AnonymousEdit::Unmap && mapped[first..end].iter().any(|p| !p) {
        return Err(12);
    }
    Ok(Some((first..end, op)))
}
