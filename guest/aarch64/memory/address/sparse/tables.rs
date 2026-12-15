// SPDX-License-Identifier: GPL-3.0-or-later
//! Single dynamic CPU, interrupts masked. Only the root and its first
//! L1 (shared with supervisor addresses) are permanent. A vacant VMA
//! consumes no tables. Never follow a supervisor block as a table.
use super::*;

fn slot(base: u64, va: u64, shift: u32) -> *mut u64 {
    (base + ((va >> shift) & 511) * 8) as *mut u64
}

pub(super) fn find(id: usize, va: u64) -> Option<*mut u64> {
    assert!(contains(va));
    let mut page = root(id);
    for shift in [39, 30, 21] {
        // SAFETY: all present intermediate entries in either user
        // window name pinned, supervisor-only 4 KiB pages.
        page = unsafe { slot(page, va, shift).read_volatile() } & FRAME;
        if page == 0 {
            return None;
        }
    }
    Some(slot(page, va, 12))
}

// Reserve the whole missing path before publishing any new descriptor.
// The caller has already reserved space for any private data frame.
pub(super) fn ensure(id: usize, va: u64, tables: &mut usize, data: usize) -> Option<*mut u64> {
    assert!(contains(va));
    let mut page = root(id);
    for shift in [39, 30, 21] {
        let link = slot(page, va, shift);
        // SAFETY: as in find. Build the new path from the leaf up using
        // the direct map. Hardware cannot observe a recycled table until
        // its zeroing and all internal links are globally visible.
        unsafe {
            page = link.read_volatile() & FRAME;
            if page == 0 {
                let total = *tables + ((shift - 12) / 9) as usize;
                if !frames::room(total - *tables + data) {
                    return None;
                }
                let leaf = frames::allocate(&[]);
                page = leaf;
                let mut level = 21;
                while level < shift {
                    let parent = frames::allocate(&[]);
                    slot(parent, va, level).write_volatile(page | 3);
                    page = parent;
                    level += 9;
                }
                asm!("dsb ishst", options(nostack));
                link.write_volatile(page | 3);
                asm!("dsb ishst", "isb", options(nostack));
                *tables = total;
                return Some(slot(leaf, va, 12));
            }
        }
    }
    Some(slot(page, va, 12))
}

struct Detached {
    id: usize,
    pages: [u64; 32],
    pending: usize,
    total: usize,
}
impl Detached {
    fn push(&mut self, page: u64) {
        self.pages[self.pending] = page;
        self.pending += 1;
        self.total += 1;
        if self.pending == self.pages.len() {
            self.flush();
        }
    }
    fn flush(&mut self) {
        if self.pending != 0 {
            // Invalidate intermediate walk caches before recycling even
            // one of the detached frames, including for an inactive ASID.
            context::recycle(self.id);
            for &page in &self.pages[..self.pending] {
                frames::release(page);
            }
            self.pending = 0;
        }
    }
}

type Visit<'a> = dyn FnMut(u64, *mut u64, u64) + 'a;

fn descend(
    page: u64,
    shift: u32,
    mut va: u64,
    end: u64,
    prune: bool,
    retired: &mut Detached,
    visit: &mut Visit<'_>,
) {
    while va < end {
        let next = end.min((va + 1).next_multiple_of(1 << shift));
        let ptr = slot(page, va, shift);
        // SAFETY: bounded to one of the two sparse windows. Callbacks
        // may change the current leaf only, never its ancestor links.
        unsafe {
            let pte = ptr.read_volatile();
            if pte != 0 {
                if shift == 12 {
                    visit(va, ptr, pte);
                } else {
                    let child = pte & FRAME;
                    descend(child, shift - 9, va, next, prune, retired, visit);
                    let permanent = shift == 39 && va < (1 << 39);
                    if prune
                        && !permanent
                        && (0..512).all(|i| (child as *const u64).add(i).read_volatile() == 0)
                    {
                        ptr.write_volatile(0);
                        retired.push(child);
                    }
                }
            }
        }
        va = next;
    }
}

// Cost is bounded by the number of populated table pages, independent
// of the length of untouched reservations. Count PROT_NONE leaves too.
pub(super) fn walk(
    id: usize,
    range: core::ops::Range<u64>,
    prune: bool,
    mut visit: impl FnMut(u64, *mut u64, u64),
) -> usize {
    assert!(contains(range.start) && range.end <= window_end(range.start));
    let mut retired = Detached {
        id,
        pages: [0; 32],
        pending: 0,
        total: 0,
    };
    descend(
        root(id),
        39,
        range.start,
        range.end,
        prune,
        &mut retired,
        &mut visit,
    );
    retired.flush();
    retired.total
}
