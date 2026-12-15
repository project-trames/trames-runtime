// SPDX-License-Identifier: GPL-3.0-or-later
//! Large private anonymous mappings. Ranges own permissions. A missing
//! L2 entry costs no L3 initialization. Invalid L3 entries may retain a
//! private frame while PROT_NONE hides it. Page-table accesses are volatile.
use super::*;
use crate::memory::{publish, FRAME, USER, ZERO};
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
const TABLE_COUNT: usize = (SIZE / BLOCK) as usize;

struct Space {
    ranges: Ranges<65536>,
    count: usize,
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
    mut f: impl FnMut(core::ops::Range<u64>, Permissions) -> Result<(), u32>,
) -> Result<(), u32> {
    // SAFETY: single dynamic CPU, no map edits during procfs formatting.
    for (range, rights) in unsafe { &*state(id) }.ranges.iter() {
        f(range, rights)?;
    }
    Ok(())
}

pub(super) fn footprint(id: usize) -> (u64, usize) {
    // SAFETY: single dynamic CPU, outside a mapping operation.
    let space = unsafe { &*state(id) };
    (space.ranges.mapped_bytes(), space.count)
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
        if s.count != 0 {
            for b in 0..TABLE_COUNT {
                if directory(id, b).read_volatile() == 0 {
                    continue;
                }
                for i in 0..512 {
                    let pa = table(id, b).add(i).read_volatile() & FRAME;
                    if pa != 0 && pa != ZERO {
                        frames::release(pa);
                        s.count -= 1;
                    }
                }
            }
            assert_eq!(s.count, 0);
        }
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
        assert_eq!(dst.count, 0);
        dst.count = src.count;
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
                if frame != 0 && frame != ZERO {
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

fn translation(frame: u64, mut rights: Permissions) -> u64 {
    if rights.write && frame != ZERO && frames::shared(frame) {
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
                        publish(va, translation(frame, p));
                    } else {
                        publish(va, 0);
                        if frame != ZERO {
                            frames::release(frame);
                            self.count -= 1;
                        }
                    }
                }
            }
            at = stop;
        }
    }
}

pub(super) fn admit(va: u64, access: Access) -> bool {
    active(|s| {
        let Some(rights) = s
            .ranges
            .rights(va)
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
        if old == 0 || old == ZERO {
            let frame = if access == Access::Write {
                if s.count == CAPACITY / PAGE_SIZE as usize {
                    return false;
                }
                s.count += 1;
                frames::allocate(&[])
            } else {
                ZERO
            };
            publish(aligned, translation(frame, rights));
        } else if access == Access::Write && pte & crate::memory::RO != 0 {
            if frames::shared(old) {
                let copy = frames::duplicate(old);
                publish(aligned, translation(copy, rights));
                frames::release(old);
            } else {
                publish(aligned, translation(old, rights));
            }
        }
        true
    })
}

pub(super) fn fault_signal(va: u64, access: Access) -> (u32, i32) {
    active(|s| match s.ranges.rights(va).map(effective) {
        None => (11, 1),
        Some(p) if !p.allows(access) => (11, 2),
        Some(_) => (7, 2),
    })
}

pub(super) fn map(args: [u64; 6], req: Request) -> Result<u64, u32> {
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
            s.ranges.top_down(START..END, req.len).ok_or(12u32)?
        };
        let end = start + req.len;
        let rights = Permissions {
            read: args[2] & 1 != 0,
            ..Aarch64Abi::permissions(args[2])
        };
        s.ranges.replace(start..end, Some(rights))?;
        if req.fixed {
            s.update(start, end, None);
        }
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
        let rights = match op {
            AnonymousEdit::Discard => None,
            AnonymousEdit::Unmap => {
                s.ranges.replace(start..end, None)?;
                None
            }
            AnonymousEdit::Protect(p) => {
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
        Ok(0)
    })
}
