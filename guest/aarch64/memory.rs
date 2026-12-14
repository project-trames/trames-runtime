// SPDX-License-Identifier: GPL-3.0-or-later
//! Single-writer 4 KiB translation tables. All user edits complete before
//! another instruction can run at EL0. Kernel aliases stay supervisor-only.
use super::window::{self, BASE, COUNT, END};
use core::{arch::asm, cell::RefCell};
use trames_execution::{
    elf::PAGE_SIZE,
    memory::{extent::Extents, mapping::AnonymousEdit, Access, Permissions},
    Aarch64Abi,
};

const PXN: u64 = 1 << 53;
const UXN: u64 = 1 << 54;
const ZERO: u64 = 0x8000;
const FRAME: u64 = 0x3ff000;
const USER: u64 = 64;
const RO: u64 = 128;
static POOL: Extents<8> = Extents::new();
struct Space {
    mapped: [bool; COUNT],
    rights: [Permissions; COUNT],
    frame: [u64; COUNT],
}
struct Local(RefCell<Space>);
// SAFETY: this boot has one processor. No synchronous kernel faults
// reenter the mapping path. IRQs remain masked throughout dispatch.
unsafe impl Sync for Local {}
static SPACE: Local = Local(RefCell::new(Space {
    mapped: [false; COUNT],
    rights: [Permissions::NONE; COUNT],
    frame: [0; COUNT],
}));

pub fn init() {
    for slot in 0..8 {
        POOL.publish(slot);
    }
}

pub fn user_page(frame: u64, p: Permissions) -> u64 {
    if frame == 0 || !p.read {
        return 0;
    }
    frame
        | 0x703
        | USER
        | PXN
        | if p.write && frame != ZERO { 0 } else { RO }
        | if p.execute { 0 } else { UXN }
}

fn leaf(va: u64) -> *mut u64 {
    assert!(va < END);
    let table = if va < BASE { 0x4000 } else { 0x7000 };
    (table + ((va >> 12) & 511) * 8) as *mut u64
}

pub fn publish(va: u64, next: u64) {
    let slot = leaf(va);
    // SAFETY: EL1 owns the pinned leaf table. Break before make, and
    // complete the invalidation before the old frame can be reused.
    unsafe {
        let old = slot.read_volatile();
        if old == next {
            return;
        }
        if next != 0 && next & UXN == 0 {
            // Publish newly copied code through the kernel alias.
            let frame = next & FRAME;
            let base = if frame >= BASE {
                END + frame - BASE
            } else {
                frame
            };
            let ctr: u64;
            asm!("mrs {}, ctr_el0", out(reg) ctr, options(nostack));
            for a in (base..base + PAGE_SIZE).step_by(4 << ((ctr >> 16) & 15)) {
                asm!("dc cvau, {}", in(reg) a, options(nostack));
            }
            asm!("dsb ish", "ic iallu", "dsb ish", "isb", options(nostack));
        }
        if old & 1 != 0 {
            slot.write_volatile(0);
            asm!("dsb ishst", "tlbi vaae1is, {}", "dsb ish", "isb",
                in(reg) va >> 12, options(nostack));
        }
        if next != 0 {
            slot.write_volatile(next);
            asm!("dsb ishst", "isb", options(nostack));
        }
    }
}

impl Space {
    fn update(&mut self, i: usize, p: Permissions, frame: u64) {
        let old = self.frame[i];
        publish(BASE + i as u64 * PAGE_SIZE, user_page(frame, p));
        self.frame[i] = frame;
        self.rights[i] = p;
        if old >= BASE && old != frame {
            POOL.release(((old - BASE) / PAGE_SIZE) as usize);
        }
    }

    fn admit(&mut self, i: usize, access: Access) -> bool {
        let p = self.rights[i];
        if !p.allows(access) || !p.read {
            return false;
        }
        let old = self.frame[i];
        if old >= BASE || (old == ZERO && access != Access::Write) {
            return true;
        }
        let frame = if access == Access::Write {
            let Some(index) = POOL.take() else {
                return false;
            };
            let offset = index as u64 * PAGE_SIZE;
            // SAFETY: private, unpublished frame in the EL1-only direct map.
            unsafe { ((END + offset) as *mut u8).write_bytes(0, PAGE_SIZE as usize) }
            BASE + offset
        } else {
            ZERO
        };
        self.update(i, p, frame);
        true
    }
}

pub fn mapping(number: u32, args: [u64; 6]) -> Result<u64, u32> {
    let mut space = SPACE.0.borrow_mut();
    if number == 222 {
        let (range, p) = window::place::<Aarch64Abi>(&space.mapped, args)?;
        let first = range.start;
        for i in range {
            space.update(i, p, 0);
            space.mapped[i] = true;
        }
        return Ok(BASE + first as u64 * PAGE_SIZE);
    }
    if let Some((range, edit)) = window::edit::<Aarch64Abi>(&space.mapped, number, args)? {
        for i in range {
            let (p, frame) = match edit {
                AnonymousEdit::Unmap => {
                    space.mapped[i] = false;
                    (Permissions::NONE, 0)
                }
                AnonymousEdit::Protect(p) => (p, space.frame[i]),
                AnonymousEdit::Discard => (space.rights[i], 0),
            };
            space.update(i, p, frame);
        }
    }
    Ok(0)
}

pub fn fault(va: u64, esr: u64) -> bool {
    let Some(i) = window::start(va, 1) else {
        return false;
    };
    let access = if esr >> 26 == 0x20 {
        Access::Execute
    } else if esr & 64 != 0 {
        Access::Write
    } else {
        Access::Read
    };
    let mut space = SPACE.0.borrow_mut();
    match (esr & 63, space.frame[i]) {
        (7, 0) => space.admit(i, access), // translation fault, level 3
        (15, ZERO) if access == Access::Write => space.admit(i, access),
        _ => false,
    }
}

// The console is a bounded output record shared with the test runner.
// Never borrow user memory beyond the page whose access was just admitted.
pub fn write(args: [u64; 6]) -> Result<u64, u32> {
    if !matches!(args[0], 1 | 2) {
        return Err(9);
    }
    let console = 0x6000 as *mut u32;
    // SAFETY: this EL1-only output page has exactly one writer.
    let used = unsafe { console.read() } as usize;
    let len = (args[2] as usize).min(4092 - used);
    let mut copied = 0;
    while copied < len {
        let va = args[1].checked_add(copied as u64).ok_or(14u32)?;
        if let Some(i) = window::start(va, 1) {
            SPACE.0.borrow_mut().admit(i, Access::Read);
        }
        // SAFETY: low leaves are pinned, no other writer during this copy.
        if va >= END || unsafe { leaf(va).read_volatile() } & (USER | 1) != USER | 1 {
            if copied == 0 {
                return Err(14);
            }
            break;
        }
        let n = (len - copied).min(4096 - (va as usize & 4095));
        // SAFETY: user readable identity mapping or admitted anonymous page.
        // No aliases to the supervisor-only console are exposed to EL0.
        unsafe {
            core::ptr::copy_nonoverlapping(va as *const u8, (0x6004 + used + copied) as *mut u8, n);
        }
        copied += n;
    }
    // SAFETY: count is bounded by the output page.
    unsafe {
        console.write((used + copied) as u32);
    }
    Ok(copied as u64)
}

// The single vCPU cannot revoke a mapping between this check and the
// word access. Resolve zero-page promotion before taking a wait bucket.
fn word(va: u64, write: bool) -> Option<*mut u32> {
    if va & 3 != 0 || va >= END {
        return None;
    }
    if let Some(i) = window::start(va, 4) {
        let access = if write { Access::Write } else { Access::Read };
        if !SPACE.0.borrow_mut().admit(i, access) {
            return None;
        }
    }
    // SAFETY: leaf is pinned and only EL1 mutates this translation.
    let pte = unsafe { leaf(va).read_volatile() };
    (pte & (USER | 1) == USER | 1 && (!write || pte & RO == 0)).then_some(va as *mut u32)
}

pub fn load_word(va: u64) -> Result<u32, u32> {
    let p = word(va, false).ok_or(14u32)?;
    // SAFETY: aligned readable user word, sole vCPU in EL1.
    Ok(unsafe { p.read_volatile() })
}

pub fn store_tid(va: u64, tid: u32) -> bool {
    let Some(p) = word(va, true) else {
        return false;
    };
    // SAFETY: aligned writable user word, sole vCPU in EL1.
    unsafe { p.write_volatile(tid) }
    true
}
