// SPDX-License-Identifier: GPL-3.0-or-later
//! Sparse anonymous and file mappings. Ranges own permissions. A missing
//! L2 entry costs no L3 initialization. Invalid L3 entries may retain a
//! private frame while PROT_NONE hides it. Page-table accesses are volatile.
use super::*;
mod files;
use crate::files::Description;
use crate::memory::{publish, FRAME, USER, ZERO};
use alloc::vec::Vec;
use backing::Frame;
use files::{Files, Region};
use pages::Sharing;
use trames_execution::{
    memory::{
        mapping::{ranges::Ranges, AnonymousEdit, MappingAbi, Request},
        Access,
    },
    Aarch64Abi,
};

pub(super) const GRANT: u64 = 20 << 30;
pub(super) const STRIDE: u64 = 512 << 20;
pub(super) const BYTES: u64 = STRIDE * BANKS as u64;
const L2: u64 = 2 << 20;
// Per-bank permanent roots occupy the gap between sparse L2 and L3.
const ROOT: u64 = 3 << 20;
pub(super) const L3: u64 = 16 << 20;
// Bank zero reserves two MiB for optional EL1 stream rings.
pub(crate) const STREAMS: u64 = GRANT + (4 << 20);
// The dense map fits in each bank's supervisor gap, beyond all stream rings.
const METADATA: u64 = 6 << 20;
pub(super) fn metadata(id: usize) -> *mut pages::Map {
    (base(id) + METADATA) as *mut pages::Map
}
pub(super) const ROOT_ROOM: u64 = STREAMS - GRANT - ROOT;
pub(super) fn root(id: usize) -> u64 {
    base(id) + ROOT
}
pub(super) const DATA: u64 = 32 << 20;
pub(super) const CAPACITY: usize = (STRIDE - DATA) as usize;
pub(super) const CONTROL: u64 = 12 << 20;
const START: u64 = 4 << 30;
pub(crate) const SIZE: u64 = 8 << 30;
const END: u64 = START + SIZE;
pub(crate) const STACK_TOP: u64 = END;
const STACK_LOW: u64 = STACK_TOP - STACK_SIZE as u64;
const GUARD: u64 = 256 * PAGE_SIZE;
const TABLE_COUNT: usize = (SIZE / BLOCK) as usize;

struct Space {
    ranges: Ranges<65536>,
    files: Files,
    // Private frames consume this bank's COW allowance. Shared volume
    // translations retain their clean frame in the file interval instead.
    count: usize,
    volume: usize,
    stack: u64,
}

const _: () = assert!(
    END <= FIRST
        && BYTES.is_multiple_of(1 << 30)
        && GRANT + BYTES <= 1 << 36
        && size_of::<Space>() <= L2 as usize
        && L2 + TABLE_COUNT as u64 * 8 <= ROOT
        && STREAMS + (2 << 20) <= GRANT + METADATA
        && METADATA + size_of::<pages::Map>() as u64 <= CONTROL
        && L3 + TABLE_COUNT as u64 * PAGE_SIZE <= DATA
        && END <= 1 << 39
);

// Store the requested VMA permissions, including PROT_WRITE without
// PROT_READ. ARM data accesses still use the effective hardware rights.
fn effective(p: Permissions) -> Permissions {
    Permissions {
        read: p.read || p.write,
        ..p
    }
}

pub(super) fn visit(
    id: usize,
    mut f: impl FnMut(
        core::ops::Range<u64>,
        Permissions,
        Option<(&Description, u64, bool)>,
        bool,
    ) -> Result<(), u32>,
) -> Result<(), u32> {
    // SAFETY: single dynamic CPU, no map edits during procfs formatting.
    let s = unsafe { &*state(id) };
    for (range, rights) in s.ranges.iter() {
        let mut at = range.start;
        for file in s.files.overlaps(range.clone()) {
            if at < file.range.start {
                f(at..file.range.start, rights, None, false)?;
                at = file.range.start;
            }
            let end = file.range.end.min(range.end);
            f(
                at..end,
                rights,
                Some((
                    &file.open,
                    file.offset(at),
                    file.sharing != Sharing::Private,
                )),
                false,
            )?;
            at = end;
        }
        if at < range.end {
            let stack = s.stack != 0 && range.end == STACK_TOP;
            if stack && at < s.stack {
                f(at..s.stack, rights, None, false)?;
                at = s.stack;
            }
            f(at..range.end, rights, None, stack)?;
        }
    }
    Ok(())
}

pub(super) fn footprint(id: usize) -> (u64, usize) {
    // SAFETY: single dynamic CPU, outside a mapping operation.
    let space = unsafe { &*state(id) };
    (space.ranges.mapped_bytes(), space.count + space.volume)
}

pub(super) fn contains(va: u64) -> bool {
    (START..END).contains(&va)
}

fn base(id: usize) -> u64 {
    GRANT + id as u64 * STRIDE
}

fn state(id: usize) -> *mut Space {
    base(id) as *mut Space
}

fn active<T>(f: impl FnOnce(&mut Space) -> T) -> T {
    // SAFETY: EL1 runs on one CPU with interrupts masked. No callback
    // schedules or reenters the map. All-zero Space is valid and empty.
    unsafe { f(&mut *state(owner_id())) }
}

fn directory(id: usize, block: usize) -> *mut u64 {
    ((base(id) + L2) as *mut u64).wrapping_add(block)
}

fn table(id: usize, block: usize) -> *mut u64 {
    (base(id) + L3 + block as u64 * PAGE_SIZE) as *mut u64
}

pub(super) fn entry(va: u64) -> *mut u64 {
    ((base(owner_id()) + L3) as *mut u64).wrapping_add(((va - START) / PAGE_SIZE) as usize)
}

pub(super) fn install(id: usize, l1: u64) {
    for n in 0..SIZE >> 30 {
        let slot = (l1 + ((START >> 30) + n) * 8) as *mut u64;
        // SAFETY: the bank's root is unpublished during construction.
        unsafe { slot.write((base(id) + L2 + n * PAGE_SIZE) | 3) }
    }
}

pub(super) fn reset(id: usize) {
    // SAFETY: the owner is detached and its ASID has been invalidated.
    // PROT_NONE entries also hold references, even though invalid.
    unsafe {
        let s = &mut *state(id);
        s.ranges.clear();
        s.stack = 0;
        if s.count != 0 || s.volume != 0 {
            for b in 0..TABLE_COUNT {
                if directory(id, b).read_volatile() == 0 {
                    continue;
                }
                for i in 0..512 {
                    let pa = table(id, b).add(i).read_volatile() & FRAME;
                    if pa != 0 && pa != ZERO {
                        s.retire(pa);
                    }
                }
            }
            assert_eq!((s.count, s.volume), (0, 0));
        }
        s.files = Files::default();
        directory(id, 0).write_bytes(0, TABLE_COUNT);
    }
}

pub(super) fn fork(child: usize) {
    let parent = owner_id();
    // SAFETY: the inactive child has a separate root and no live
    // references. Only the boot CPU can modify its parent's translations.
    unsafe {
        let src = &*state(parent);
        let dst = &mut *state(child);
        dst.ranges.copy_from(&src.ranges);
        dst.stack = src.stack;
        assert_eq!((dst.count, dst.volume), (0, 0));
        dst.files = src.files.clone();
        dst.count = src.count;
        dst.volume = src.volume;
        for b in 0..TABLE_COUNT {
            let dest = directory(child, b);
            if directory(parent, b).read_volatile() == 0 {
                dest.write_volatile(0);
                continue;
            }
            let target = table(child, b);
            for i in 0..512 {
                let mut pte = table(parent, b).add(i).read_volatile();
                let frame = pte & FRAME;
                if frame != 0 && frame != ZERO && !volume(frame) {
                    frames::retain(frame);
                    if pte & 1 != 0 && pte & crate::memory::RO == 0 {
                        pte |= crate::memory::RO;
                        table(parent, b).add(i).write_volatile(pte);
                    }
                }
                target.add(i).write_volatile(pte);
            }
            dest.write_volatile(target as u64 | 3);
        }
    }
}

fn volume(pa: u64) -> bool {
    (backing::BASE..backing::END).contains(&pa)
}
fn translation(frame: u64, mut rights: Permissions, shared_write: bool) -> u64 {
    if rights.write
        && frame != ZERO
        && (if volume(frame) {
            !shared_write
        } else {
            frames::protected(frame)
        })
    {
        rights.write = false;
    }
    if rights.execute && !rights.read {
        user_page(
            frame,
            Permissions {
                read: true,
                ..rights
            },
        ) & !USER
    } else if !rights.read && frame != ZERO {
        // An invalid descriptor cannot be accessed even from EL1 via EL0 VA.
        frame | UXN | PXN
    } else {
        user_page(frame, rights)
    }
}

impl Space {
    fn retire(&mut self, pa: u64) {
        if volume(pa) {
            self.volume -= 1;
        } else {
            frames::release(pa);
            self.count -= 1;
        }
    }

    fn update(&mut self, start: u64, end: u64, rights: Option<Permissions>) {
        let mut at = start;
        while at < end {
            let block = ((at - START) / BLOCK) as usize;
            let stop = end.min((at + 1).next_multiple_of(BLOCK));
            // SAFETY: only a populated block has initialized leaf entries.
            if unsafe { directory(owner_id(), block).read_volatile() } != 0 {
                for va in (at..stop).step_by(PAGE_SIZE as usize) {
                    let frame = unsafe { entry(va).read_volatile() } & FRAME;
                    if frame == 0 {
                        continue;
                    }
                    if let Some(p) = rights {
                        let writable = if volume(frame) {
                            let r = self.files.get(va).unwrap();
                            if p.execute {
                                r.frame(va).unwrap().address(true);
                            }
                            r.writable()
                        } else {
                            false
                        };
                        publish(va, translation(frame, p, writable));
                    } else {
                        publish(va, 0);
                        if frame != ZERO {
                            self.retire(frame);
                        }
                    }
                }
            }
            at = stop;
        }
    }
}

// Exec has committed a fresh address space. Only pages containing the
// initial argument vector need to be present for the EL1 copies. All
// subsequent growth and COW go through normal sparse faults.
pub(crate) fn prepare_stack(sp: u64) {
    active(|s| {
        assert_eq!(s.stack, 0);
        s.stack = STACK_TOP - 32 * PAGE_SIZE;
        assert!(sp >= s.stack && sp < STACK_TOP);
        s.ranges
            .replace(s.stack..STACK_TOP, Some(Permissions::RW))
            .unwrap();
    });
    for va in (sp & !(PAGE_SIZE - 1)..STACK_TOP).step_by(PAGE_SIZE as usize) {
        assert!(admit(va, Access::Write));
    }
}
impl Space {
    fn grow_stack(&mut self, va: u64, access: Access) -> Option<Permissions> {
        if va < STACK_LOW || va >= self.stack {
            return None;
        }
        let start = va & !(PAGE_SIZE - 1);
        let p = self.ranges.rights(self.stack)?;
        if !effective(p).allows(access) || !self.ranges.vacant(start - GUARD..self.stack) {
            return None;
        }
        self.ranges.replace(start..self.stack, Some(p)).ok()?;
        self.stack = start;
        Some(p)
    }
    fn cut_stack(&mut self, end: u64) {
        if self.stack != 0 && end > self.stack {
            self.stack = if end == STACK_TOP { 0 } else { end };
        }
    }
}

pub(super) fn admit(va: u64, access: Access) -> bool {
    active(|s| {
        let Some(rights) = s
            .ranges
            .rights(va)
            .or_else(|| s.grow_stack(va, access))
            .map(effective)
            .filter(|p| p.allows(access))
        else {
            return false;
        };
        let block = ((va - START) / BLOCK) as usize;
        let id = owner_id();
        // SAFETY: descriptor is initially invalid. Publish only initialized
        // tables. Intermediate translation faults are retried inside EL1.
        let pte = unsafe {
            let dir = directory(id, block);
            if dir.read_volatile() == 0 {
                let leaf = table(id, block);
                leaf.write_bytes(0, 512);
                asm!("dsb ishst", options(nostack));
                dir.write_volatile(leaf as u64 | 3);
            }
            entry(va).read_volatile()
        };
        let old = pte & FRAME;
        let aligned = va & !(PAGE_SIZE - 1);
        let write = access == Access::Write;
        if old != 0 && (!write || pte & crate::memory::RO == 0) {
            return true;
        }
        if old != 0 && old != ZERO && !volume(old) {
            if frames::shared(old) {
                let copy = frames::duplicate(old);
                publish(aligned, translation(copy, rights, false));
                frames::release(old);
            } else {
                frames::forget(old);
                publish(aligned, translation(old, rights, false));
            }
            return true;
        }
        let full = s.count == CAPACITY / PAGE_SIZE as usize;
        let mut writable = false;
        let frame = if let Some(file) = s.files.get(aligned) {
            if file.beyond(aligned) {
                return false;
            }
            if let Some(clean) = file.frame(aligned) {
                if clean.cold() {
                    return false;
                }
                writable = file.writable();
                if write && !writable {
                    if full {
                        return false;
                    }
                    frames::duplicate(clean.address(false))
                } else {
                    clean.address(rights.execute)
                }
            } else {
                if full {
                    return false;
                }
                let bytes = file.archive_page(aligned);
                if write {
                    frames::allocate(bytes)
                } else {
                    frames::Private::archive(bytes).into_leaf()
                }
            }
        } else if write {
            if full {
                return false;
            }
            frames::allocate(&[])
        } else {
            ZERO
        };
        if volume(old) {
            s.volume -= 1;
        }
        if volume(frame) {
            s.volume += 1;
        } else if frame != ZERO {
            s.count += 1;
        }
        publish(aligned, translation(frame, rights, writable));
        true
    })
}

pub(super) fn has_volume(id: usize) -> bool {
    // SAFETY: no active interval edit on this CPU.
    unsafe { &*state(id) }
        .files
        .all()
        .iter()
        .any(|r| r.frame(r.range.start).is_some())
}
pub(super) fn has_writer(id: usize, includes: &impl Fn(&Description) -> bool) -> bool {
    unsafe { &*state(id) }
        .files
        .all()
        .iter()
        .any(|r| r.writable() && includes(&r.open))
}

pub(super) fn missing(at: u64, len: u64, access: Access) -> Option<(u64, Frame)> {
    active(|s| {
        let end = at.saturating_add(len).min(END);
        let mut from = at;
        for file in s.files.overlaps(at..end) {
            let base = from.max(file.range.start);
            let stop = end.min(file.range.end);
            if from < base
                && !s
                    .ranges
                    .covers_with(from..base, |p| effective(p).allows(access))
            {
                return None;
            }
            let mut va = base;
            while va < stop {
                if !effective(s.ranges.rights(va)?).allows(access)
                    || file.beyond(va & !(PAGE_SIZE - 1))
                {
                    return None;
                }
                if let Some(frame) = file.frame(va) {
                    if frame.cold() {
                        return Some((va, frame.clone()));
                    }
                }
                va = (va + 1).next_multiple_of(PAGE_SIZE);
            }
            from = stop;
        }
        None
    })
}

pub(super) fn revoke_eof(id: usize) {
    // SAFETY: file mutation has finished. All tasks are stopped on the
    // single dynamic CPU. Ignore old L3 contents behind absent directories.
    let s = unsafe { &mut *state(id) };
    if s.volume == 0 && s.count == 0 {
        return;
    }
    for file in s.files.all() {
        if file.frame(file.range.start).is_none() {
            continue;
        }
        for va in file.range.clone().step_by(PAGE_SIZE as usize) {
            let b = ((va - START) / BLOCK) as usize;
            if unsafe { directory(id, b).read_volatile() } == 0 || !file.beyond(va) {
                continue;
            }
            let slot = table(id, b).wrapping_add(((va % BLOCK) / PAGE_SIZE) as usize);
            let pa = unsafe { slot.read_volatile() } & FRAME;
            if pa == 0 {
                continue;
            }
            if id == owner_id() {
                publish(va, 0);
            } else {
                unsafe {
                    slot.write_volatile(0);
                }
                invalidate(id, va);
            }
            if volume(pa) {
                s.volume -= 1;
            } else {
                frames::release(pa);
                s.count -= 1;
            }
        }
    }
}

pub(super) fn fault_signal(va: u64, access: Access) -> (u32, i32) {
    active(|s| match s.ranges.rights(va).map(effective) {
        None => (11, 1),
        Some(p) if !p.allows(access) => (11, 2),
        Some(_) => (7, 2),
    })
}

pub(super) fn placement(args: [u64; 6], req: Request) -> Result<u64, u32> {
    if req.len > SIZE {
        return Err(12);
    }
    active(|s| {
        let hint = args[0] & !(PAGE_SIZE - 1);
        let fits = contains(hint) && req.len <= END - hint;
        let start = if req.fixed {
            if !fits {
                return Err(12);
            }
            if req.flags & 0x100000 != 0 && !s.ranges.vacant(hint..hint + req.len) {
                return Err(17);
            }
            hint
        } else if fits && s.ranges.vacant(hint..hint + req.len) {
            hint
        } else {
            let ceiling = if s.stack == 0 { END } else { STACK_LOW - GUARD };
            s.ranges.top_down(START..ceiling, req.len).ok_or(12u32)?
        };
        Ok(start)
    })
}

pub(super) fn map(
    start: u64,
    args: [u64; 6],
    req: Request,
    source: &pages::Source,
    frames: &mut Vec<Frame>,
) -> Result<u64, u32> {
    active(|s| {
        let end = start + req.len;
        let next = Region::new(start..end, args[5], source, req.shared, frames);
        let change = s.files.prepare(start..end, next)?;
        let rights = Permissions {
            read: args[2] & 1 != 0,
            ..Aarch64Abi::permissions(args[2])
        };
        s.ranges.replace(start..end, Some(rights))?;
        if req.fixed {
            s.cut_stack(end);
            s.update(start, end, None);
        }
        s.files.apply(change);
        Ok(start)
    })
}

pub(super) fn edit(
    start: u64,
    len: u64,
    op: AnonymousEdit,
    prot: u64,
    advice: bool,
) -> Result<u64, u32> {
    if len > END - start {
        return Err(12);
    }
    active(|s| {
        let end = start + len;
        if op != AnonymousEdit::Unmap && !s.ranges.covers(start..end) {
            return Err(12);
        }
        if advice {
            return Ok(0);
        }
        let mut change = None;
        let rights = match op {
            AnonymousEdit::Discard => None,
            AnonymousEdit::Unmap => {
                change = s.files.prepare(start..end, None)?;
                s.ranges.replace(start..end, None)?;
                s.cut_stack(end);
                None
            }
            AnonymousEdit::Protect(p) => {
                if s.files.overlaps(start..end).iter().any(|r| !r.allows(p)) {
                    return Err(13);
                }
                let gate = pages::policy();
                if gate.restricted()
                    && p.execute
                    && !s
                        .ranges
                        .covers_with(start..end, |old| gate.allows_change(effective(old), p))
                {
                    return Err(13);
                }
                s.ranges.replace(
                    start..end,
                    Some(Permissions {
                        read: prot & 1 != 0,
                        ..p
                    }),
                )?;
                Some(p)
            }
        };
        s.update(start, end, rights);
        s.files.apply(change);
        Ok(0)
    })
}
