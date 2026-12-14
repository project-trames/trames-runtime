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
const STRIDE: u64 = 512 << 20;
pub(super) const BYTES: u64 = STRIDE * BANKS as u64;
const L2: u64 = 2 << 20;
// Per-bank permanent roots occupy the gap between sparse L2 and L3.
const ROOT: u64 = 3 << 20;
const L3: u64 = 16 << 20;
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
const DATA: u64 = 32 << 20;
pub(super) const CAPACITY: usize = (STRIDE - DATA) as usize;
const WORDS: usize = CAPACITY / PAGE_SIZE as usize / 64;
const START: u64 = 4 << 30;
pub(crate) const SIZE: u64 = 8 << 30;
const END: u64 = START + SIZE;
const TABLE_COUNT: usize = (SIZE / BLOCK) as usize;

struct Space {
    ranges: Ranges<65536>,
    used: [u64; WORDS],
    next: usize,
    count: usize,
}

const _: () = assert!(
    END <= FIRST
        && BYTES.is_multiple_of(1 << 30)
        && GRANT + BYTES <= 1 << 36
        && size_of::<Space>() <= L2 as usize
        && L2 + TABLE_COUNT as u64 * 8 <= ROOT
        && STREAMS + (2 << 20) <= GRANT + METADATA
        && METADATA + size_of::<pages::Map>() as u64 <= L3
        && L3 + TABLE_COUNT as u64 * PAGE_SIZE <= DATA
        && END <= 1 << 39
);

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

pub(super) fn private_bytes() -> usize {
    // SAFETY: no live map borrow while collecting statistics.
    (0..BANKS)
        .map(|id| unsafe { (*state(id)).count } * PAGE_SIZE as usize)
        .sum()
}

pub(super) fn retire() {
    // No further user execution. Leave hardware tables alone until detach.
    active(|s| s.count = 0);
}

pub(super) fn reset(id: usize) {
    // SAFETY: detached. Old leaves are unreachable and will be zeroed
    // before reuse. No resource ownership outside the per-bank grant.
    unsafe {
        let s = &mut *state(id);
        s.ranges.clear();
        s.used.fill(0);
        s.count = 0;
        s.next = 0;
        directory(id, 0).write_bytes(0, TABLE_COUNT);
    }
}

pub(super) fn fork(child: usize) {
    let parent = owner_id();
    // SAFETY: child is inactive, never aliases the parent grant. Reuse
    // frame indices, copying only private resident pages, including
    // frames hidden behind PROT_NONE. Caller synchronizes code before EL0.
    unsafe {
        let src = &*state(parent);
        let dst = &mut *state(child);
        dst.ranges.copy_from(&src.ranges);
        dst.used.copy_from_slice(&src.used);
        dst.next = src.next;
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
                    let copy = base(child) + (frame - base(parent));
                    (copy as *mut u8)
                        .copy_from_nonoverlapping(frame as *const u8, PAGE_SIZE as usize);
                    if pte & UXN == 0 {
                        clean_code(copy);
                    }
                    pte = (pte & !FRAME) | copy;
                }
                target.add(i).write_volatile(pte);
            }
            dest.write_volatile(target as u64 | 3);
        }
    }
}

fn translation(frame: u64, rights: Permissions) -> u64 {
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
    fn allocate(&mut self) -> Option<u64> {
        if self.count == WORDS * 64 {
            return None;
        }
        while self.used[self.next] == u64::MAX {
            self.next = (self.next + 1) % WORDS;
        }
        let bit = self.used[self.next].trailing_ones();
        self.used[self.next] |= 1 << bit;
        self.count += 1;
        let frame = base(owner_id()) + DATA + (self.next as u64 * 64 + bit as u64) * PAGE_SIZE;
        // SAFETY: unpublished and exclusively owned by this mapping.
        unsafe { (frame as *mut u8).write_bytes(0, PAGE_SIZE as usize) }
        Some(frame)
    }

    fn release(&mut self, frame: u64) {
        let i = ((frame - base(owner_id()) - DATA) / PAGE_SIZE) as usize;
        self.next = i / 64;
        self.used[self.next] &= !(1 << (i % 64));
        self.count -= 1;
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
                        publish(va, translation(frame, p));
                    } else {
                        publish(va, 0);
                        if frame != ZERO {
                            self.release(frame);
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
        let Some(rights) = s.ranges.rights(va).filter(|p| p.allows(access)) else {
            return false;
        };
        let block = ((va - START) / BLOCK) as usize;
        let id = owner_id();
        // SAFETY: descriptor is initially invalid. Publish only initialized
        // tables. Intermediate translation faults are retried inside EL1.
        let mut frame = unsafe {
            let dir = directory(id, block);
            if dir.read_volatile() == 0 {
                let leaf = table(id, block);
                leaf.write_bytes(0, 512);
                asm!("dsb ishst", options(nostack));
                dir.write_volatile(leaf as u64 | 3);
            }
            entry(va).read_volatile() & FRAME
        };
        if frame == 0 || frame == ZERO {
            frame = if access == Access::Write {
                let Some(pa) = s.allocate() else {
                    return false;
                };
                pa
            } else {
                ZERO
            };
            publish(va & !(PAGE_SIZE - 1), translation(frame, rights));
        }
        true
    })
}

pub(super) fn fault_signal(va: u64, access: Access) -> (u32, i32) {
    active(|s| match s.ranges.rights(va) {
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
        let rights = Aarch64Abi::permissions(args[2]);
        s.ranges.replace(start..end, Some(rights))?;
        if req.fixed {
            s.update(start, end, None);
        }
        Ok(start)
    })
}

pub(super) fn edit(start: u64, len: u64, op: AnonymousEdit, advice: bool) -> Result<u64, u32> {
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
                s.ranges.replace(start..end, Some(p))?;
                Some(p)
            }
        };
        s.update(start, end, rights);
        Ok(0)
    })
}
