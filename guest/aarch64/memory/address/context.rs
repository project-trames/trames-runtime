// SPDX-License-Identifier: GPL-3.0-or-later
//! ASID 0 belongs to the bootstrap. Reuse nonzero hardware tags only
//! after invalidating the previous owner's translations. A vfork borrower
//! runs under its parent's TTBR until exec.
use super::*;

// TCR_EL1.A1=0, AS=0. Use only the low eight bits of TTBR0_EL1.ASID.
// Each root copies L0, L1, low L2 and the low supervisor L3.
// Supervisor blocks and the read-only signal trampoline are identical
// everywhere. Only bank-private mappings need nG.
const BOOT: u64 = 0x1000;
const ROOT_BYTES: u64 = 4 * PAGE_SIZE;
const _: () = assert!(ROOT_BYTES + 3 * PAGE_SIZE <= sparse::ROOT_ROOM);

const TAGS: usize = 255;
static RESIDENT: [AtomicUsize; TAGS] = [const { AtomicUsize::new(usize::MAX) }; TAGS];
fn asid(id: usize) -> u64 {
    ((id % TAGS + 1) as u64) << 48
}
fn low(root: u64, va: u64) -> *mut u64 {
    (root + 3 * PAGE_SIZE + (va / PAGE_SIZE) * 8) as *mut u64
}
pub(in crate::memory) fn low_entry(va: u64) -> *mut u64 {
    low(sparse::root(owner_id()), va)
}

// All roots share the same read-only, non-executable supervisor blocks.
// A final partial GiB uses one fresh L2 page after bank zero's root.
// Leave every entry beyond the provider grant invalid.
unsafe fn map_archive(window: core::ops::Range<usize>) {
    const RO: u64 = PXN | UXN | 0x781;
    // A disjoint, writable supervisor L2 backs the weak sector index.
    let index = sparse::root(0) + ROOT_BYTES + PAGE_SIZE;
    for off in (0..index_bytes(window.len())).step_by(BLOCK as usize) {
        unsafe {
            (index as *mut u64)
                .add(off / BLOCK as usize)
                .write_volatile((INDEX + off) as u64 | PXN | UXN | 0x701)
        };
    }
    unsafe {
        ((BOOT + PAGE_SIZE) as *mut u64)
            .add(INDEX >> 30)
            .write_volatile(index | 3)
    };
    unsafe {
        map_blocks(window, RO, sparse::root(0) + ROOT_BYTES);
        if backing::enabled() {
            let base = backing::base() as usize;
            map_blocks(
                base..base + backing::bytes() as usize,
                PXN | UXN | 0x701,
                sparse::root(0) + ROOT_BYTES + 2 * PAGE_SIZE,
            );
        }
    }
}
unsafe fn map_blocks(window: core::ops::Range<usize>, rights: u64, tail: u64) {
    const GIB: usize = 1 << 30;
    let end = window.end;
    for base in window.step_by(GIB) {
        let l1 = (BOOT + PAGE_SIZE + 8 * (base >> 30) as u64) as *mut u64;
        let descriptor = if end - base >= GIB {
            base as u64 | rights
        } else {
            for (i, addr) in (base..end).step_by(BLOCK as usize).enumerate() {
                unsafe {
                    (tail as *mut u64)
                        .add(i)
                        .write_volatile(addr as u64 | rights)
                };
            }
            tail | 3
        };
        unsafe { l1.write_volatile(descriptor) };
    }
}

pub(super) fn init(archive: core::ops::Range<usize>) {
    assert!(!irq::pair());
    // SAFETY: no user access has occurred. Remove the static boot
    // stack's global leaves before installing dynamic non-global aliases.
    // The EL1 stack and all supervisor mappings stay unchanged.
    unsafe {
        for va in (0x1e0000..0x1f0000).step_by(PAGE_SIZE as usize) {
            low(BOOT, va).write_volatile(0);
        }
        asm!(
            "dsb ishst",
            "tlbi vmalle1",
            "dsb ish",
            "isb",
            options(nostack)
        );
        map_archive(archive);
    }
    create(0);
    select(0);
}
pub(super) fn create(id: usize) {
    // SAFETY: unpublished root, disjoint from the boot translation tables.
    unsafe {
        let root = sparse::root(id);
        (root as *mut u8).copy_from_nonoverlapping(BOOT as *const u8, ROOT_BYTES as usize);
        let l1 = root + PAGE_SIZE;
        let l2 = l1 + PAGE_SIZE;
        (root as *mut u64).write(l1 | 3);
        (l1 as *mut u64).write(l2 | 3);
        (l2 as *mut u64).write((l2 + PAGE_SIZE) | 3);
        for offset in (0..SIZE).step_by(BLOCK as usize) {
            let slot = (l2 + 8 * ((BASE + offset) / BLOCK)) as *mut u64;
            slot.write((table(id) as u64 + offset / PAGE_SIZE * 8) | 3);
        }
    }
}

fn switch(ttbr: u64) {
    // SAFETY: IRQs are masked throughout the switch. Every root has
    // identical mappings for the executing code, EL1 stack and grants.
    unsafe { asm!("dsb ishst", "msr ttbr0_el1, {}", "isb", in(reg) ttbr, options(nostack)) }
}
pub(super) fn select(id: usize) {
    let tag = &RESIDENT[id % TAGS];
    if tag.load(Relaxed) != id {
        // A direct handoff between owners of the same ASID must stop
        // walks against the old root *before* TLBI. Otherwise speculation
        // between TLBI and the TTBR write can repopulate the old tag,
        // including a read-only translation for EL1 rseq copyout.
        if owner_id() % TAGS == id % TAGS {
            detach();
        }
        recycle(id);
        tag.store(id, Relaxed);
    }
    switch(sparse::root(id) | asid(id))
}
pub(super) fn detach() {
    switch(BOOT)
}

// Invalidate a detached root before reusing its tables, or the active
// parent after fork has tightened its permissions, before returning to EL0.
pub(super) fn recycle(id: usize) {
    // SAFETY: the single dynamic vCPU is the only possible observer.
    unsafe {
        asm!("dsb ishst", "tlbi aside1, {}", "dsb ish", "isb",
            in(reg) asid(id), options(nostack))
    }
}

// The old entry has already been cleared. In particular, shrinking a
// file can revoke translations in an inactive but still cached ASID.
pub(in crate::memory) fn invalidate(id: usize, va: u64) {
    // SAFETY: all private leaves, including execute-only pages, carry
    // nG. No other CPU executes this launch or aliases its page tables.
    unsafe {
        asm!("dsb ishst", "tlbi vae1, {}", "dsb ish", "isb",
            in(reg) asid(id) | (va >> 12), options(nostack))
    }
}
