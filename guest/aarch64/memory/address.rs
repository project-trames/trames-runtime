// SPDX-License-Identifier: GPL-3.0-or-later
//! The fixed, one-CPU launch has three additional 2 MiB frame ranges.
//! Child frames are indexed by virtual page. Only the selected process's
//! private table and stack can be reached by EL0. The root pool remains
//! available to the regular two-CPU and elastic profiles.
use super::*;
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};

pub const BANKS: usize = 4;
const FIRST: u64 = 20 << 20;
const TABLES: u64 = 26 << 20;
// Dynamic BusyBox line editing exceeds the static fixture's 64 KiB.
// Leave a guard page above the read-only rt_sigreturn trampoline.
const STACK: u64 = 0x1d2000;
const STACK_SIZE: usize = 0x1f0000 - STACK as usize;
static ACTIVE: AtomicUsize = AtomicUsize::new(0);
static CHILDREN: [SpinLock<Space>; BANKS - 1] = [const { SpinLock::new(EMPTY) }; BANKS - 1];

pub(super) fn init() {
    // SAFETY: before CPU 0 starts the first program. No EL0 permission
    // in the direct map. Instructions use separate final user mappings.
    unsafe {
        for addr in (FIRST..28 << 20).step_by(2 << 20) {
            ((0x3000 as *mut u64).add((addr >> 21) as usize))
                .write_volatile(addr | PXN | UXN | 0x701);
        }
        for addr in (STACK..0x1e0000).step_by(PAGE_SIZE as usize) {
            assert_eq!(leaf(addr).read_volatile(), 0);
            leaf(addr).write_volatile(user_page(addr, Permissions::RW));
        }
        asm!("dsb ishst", "isb", options(nostack));
        // Child L3s and stacks end below this exclusive supervisor range.
        crate::arena::extend(
            (TABLES as usize + BANKS * STACK_SIZE).next_multiple_of(65536),
            28 << 20,
        );
    }
}

pub fn bank() -> usize {
    ACTIVE.load(Relaxed)
}
fn space(id: usize) -> &'static SpinLock<Space> {
    if id == 0 {
        &SPACE
    } else {
        &CHILDREN[id - 1]
    }
}
pub(super) fn owner() -> &'static SpinLock<Space> {
    space(bank())
}
pub(super) fn table(id: usize) -> u64 {
    if id == 0 {
        0x7000
    } else {
        TABLES + (id as u64 - 1) * PAGE_SIZE
    }
}
fn stack(id: usize) -> u64 {
    if id == 0 {
        STACK
    } else {
        TABLES + id as u64 * STACK_SIZE as u64
    }
}
fn private(id: usize, i: usize) -> u64 {
    FIRST + (id as u64 - 1) * (END - BASE) + i as u64 * PAGE_SIZE
}
pub(super) fn fresh(i: usize) -> Option<(u64, u64)> {
    let id = bank();
    if id == 0 {
        let off = POOL.take()? as u64 * PAGE_SIZE;
        Some((BASE + off, END + off))
    } else {
        let page = private(id, i);
        Some((page, page))
    }
}

#[inline(never)]
pub fn fork(id: usize) {
    assert!(id != 0 && id != bank() && super::super::exec::enabled() && !irq::pair());
    let mut child = {
        let parent = smp::lock(owner());
        Space {
            heap: parent.heap,
            current: parent.current,
            mapped: parent.mapped,
            rights: parent.rights,
            frame: parent.frame,
            ..EMPTY
        }
    };
    // SAFETY: no peer or scheduling point. Destination is an inactive
    // process slot. Only resident pages need copying. Absent and shared
    // zero pages keep their original fault behavior.
    unsafe {
        core::ptr::copy_nonoverlapping(STACK as *const u8, stack(id) as *mut u8, STACK_SIZE);
        for (i, p) in child.frame.iter_mut().enumerate() {
            if *p >= BASE {
                let from = if *p < END { *p + END - BASE } else { *p };
                *p = private(id, i);
                core::ptr::copy_nonoverlapping(
                    from as *const u8,
                    *p as *mut u8,
                    PAGE_SIZE as usize,
                );
                if child.rights[i].execute {
                    clean_code(*p)
                }
            }
            (table(id) as *mut u64)
                .add(i)
                .write_volatile(user_page(*p, child.rights[i]));
        }
    }
    sync_code();
    *smp::lock(space(id)) = child;
}

// Break before make, with a single local invalidation for the entire
// process change. No other CPU can hold this launch's translations.
fn detach() {
    // SAFETY: only the boot CPU can edit these supervisor tables.
    unsafe {
        (0x3008 as *mut u64).write_volatile(0);
        for offset in (0..STACK_SIZE).step_by(PAGE_SIZE as usize) {
            leaf(STACK + offset as u64).write_volatile(0);
        }
        asm!(
            "dsb ishst",
            "tlbi vmalle1",
            "dsb ish",
            "isb",
            options(nostack)
        );
    }
}

fn attach(id: usize) {
    // SAFETY: detach retired all stale entries before this installation.
    unsafe {
        (0x3008 as *mut u64).write_volatile(table(id) | 3);
        for offset in (0..STACK_SIZE).step_by(PAGE_SIZE as usize) {
            leaf(STACK + offset as u64)
                .write_volatile(user_page(stack(id) + offset as u64, Permissions::RW));
        }
        asm!("dsb ishst", "isb", options(nostack));
    }
}

pub fn activate(id: usize) {
    if bank() == id {
        return;
    }
    // The finite stdin description, unlike the mappings, is shared.
    let input = core::mem::take(&mut smp::lock(owner()).input);
    detach();
    ACTIVE.store(id, Relaxed);
    attach(id);
    smp::lock(owner()).input = input;
}

pub fn replace(heap: u64) {
    let id = bank();
    detach();
    // SAFETY: all old translations are retired before frame reuse.
    unsafe { (table(id) as *mut u64).write_bytes(0, COUNT) }
    let mut old = {
        let mut space = smp::lock(owner());
        let input = core::mem::take(&mut space.input);
        core::mem::replace(
            &mut *space,
            Space {
                input,
                heap,
                current: heap,
                ..EMPTY
            },
        )
    };
    if id == 0 {
        for p in &mut old.frame {
            if *p >= BASE {
                POOL.release(((*p - BASE) / PAGE_SIZE) as usize)
            }
        }
    }
    attach(id);
    // SAFETY: the new empty image owns the entire active user stack.
    unsafe { (STACK as *mut u8).write_bytes(0, STACK_SIZE) }
}
