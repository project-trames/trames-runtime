// SPDX-License-Identifier: GPL-3.0-or-later
//! Contiguous supervisor VA for fragmented physical grants. Only used by
//! Session. The direct map, device rings and user page tables stay in place.
//! All metadata below the boot directories comes from individual physical
//! pages. No recursive GlobalAlloc calls or locks in the allocation path.
use super::{Arena, PAGE};
use crate::{
    arch::kernel_map as arch,
    session::{physical, word},
    DIRECT,
};
use core::sync::atomic::{
    AtomicU64, AtomicUsize,
    Ordering::{AcqRel, Acquire, Relaxed, Release},
};

// arm_session.pack places supervisor aliases of the shared L1 directories
// here. The last 3 GiB also contain the separately linked amd64 image.
const DIRS: usize = 0xffff_ffff_4000_0000;
const MASK: u64 = 0x000f_ffff_ffff_f000;
const HELD: u64 = 2;
const PRESENT: u64 = 1;
// Only interior, nonpresent task stack leaves carry this software bit.
// Guards, retired VAs, allocations in flight and user faults cannot match.
const STACK: u64 = HELD | (1 << 9);
static NEXT: AtomicUsize = AtomicUsize::new(0);
static MAPPED: AtomicUsize = AtomicUsize::new(0);
static UNMAPPED: AtomicUsize = AtomicUsize::new(0);
static TABLES: AtomicUsize = AtomicUsize::new(0);

#[inline]
fn first() -> usize {
    word(96) as usize
}
#[inline]
pub(super) fn contains(addr: usize) -> bool {
    let base = first();
    base != 0 && (base..DIRS).contains(&addr)
}

fn direct(pte: u64) -> usize {
    let pa = pte & MASK;
    let offset = super::ram::offset(pa).expect("scatter RAM");
    (DIRECT + offset) as usize
}

impl Arena {
    fn frame(&self) -> Option<usize> {
        self.pools()
            .find_map(|p| p.single(false).map(|i| p.base + i * PAGE))
    }
    fn release_frame(&self, addr: usize) {
        let pool = self.find(addr);
        pool.release((addr - pool.base) / PAGE, 1);
    }

    // The parent pages are permanent and initialized before publication.
    // Competing installers return the losing page immediately. Keeping the
    // sparse page-table spine avoids retiring a table under another walker.
    fn leaf(&self, va: usize, create: bool) -> Option<&AtomicU64> {
        let mut table = DIRS + ((va - first()) >> 39) * PAGE;
        for shift in [30, 21] {
            // SAFETY: upper tables are supervisor-only, page aligned and
            // permanent. The window excludes the aliases and kernel image.
            let slot = unsafe { &*(table as *const AtomicU64).add((va >> shift) & 511) };
            let mut pte = slot.load(Acquire);
            if pte == 0 && create {
                let page = self.frame()?;
                // SAFETY: exclusive, unpublished table page.
                unsafe { (page as *mut u8).write_bytes(0, PAGE) };
                let new = physical(page as *mut u8) | 3;
                arch::publish();
                pte = match slot.compare_exchange(0, new, AcqRel, Acquire) {
                    Ok(_) => {
                        TABLES.fetch_add(1, Relaxed);
                        new
                    }
                    Err(other) => {
                        self.release_frame(page);
                        other
                    }
                };
            }
            if pte == 0 {
                return None;
            }
            table = direct(pte);
        }
        // SAFETY: the leaf table shares the same lifetime as its parent.
        Some(unsafe { &*(table as *const AtomicU64).add((va >> 12) & 511) })
    }

    // Nonpresent entries are either reusable (0), held by a private
    // transaction (low bits 10), or waiting for a TLB epoch (low bits 00).
    fn reserve(
        &self,
        mut va: usize,
        stop: usize,
        bytes: usize,
        align: usize,
        safe: u64,
        advance: bool,
    ) -> Option<usize> {
        while va < stop {
            va = va.checked_next_multiple_of(align)?;
            if va >= stop {
                break;
            }
            let end = va + bytes;
            if advance {
                // Separate concurrent searches before they touch the first
                // leaf. Otherwise two large runs can repeatedly collide at
                // alternating ends, populating empty tables on every retry.
                // The cursor grants no ownership. A concurrent free may
                // rewind it; the per-PTE claims are still authoritative.
                if let Err(next) =
                    NEXT.try_update(Relaxed, Relaxed, |next| (next <= va).then_some(end))
                {
                    va = next;
                    continue;
                }
            }
            let mut at = va;
            while at < end {
                let Some(slot) = self.leaf(at, true) else {
                    self.rollback(va, at);
                    NEXT.fetch_min(va, Relaxed);
                    return None;
                };
                let old = slot.load(Acquire);
                if old & 3 != 0
                    || old > safe
                    || slot.compare_exchange(old, HELD, AcqRel, Relaxed).is_err()
                {
                    break;
                }
                at += PAGE;
            }
            if at == end {
                return Some(va);
            }
            self.rollback(va, at);
            va = at + PAGE;
        }
        None
    }
    fn rollback(&self, start: usize, end: usize) {
        for va in (start..end).step_by(PAGE) {
            let old = self.leaf(va, false).unwrap().swap(0, AcqRel);
            debug_assert_eq!(old & 3, HELD);
            if old & MASK != 0 {
                self.release_frame(direct(old));
            }
        }
    }
    pub(super) fn scatter(&self, bytes: usize, align: usize) -> Option<usize> {
        self.map_run(bytes, align, 0)
    }
    fn map_run(&self, bytes: usize, align: usize, guard: usize) -> Option<usize> {
        let base = first();
        let extent = bytes.checked_add(guard * 2)?;
        if base == 0 || extent > DIRS - base {
            return None;
        }
        let (capacity, reserved) = self.usage();
        // Admit a real top page before publishing the task. The remaining
        // address space is private and backed on its first actual access.
        let resident = if guard == 0 { bytes } else { PAGE };
        if resident > capacity.saturating_sub(reserved) {
            return None;
        }
        let safe = arch::reusable();
        let limit = DIRS - extent + PAGE;
        let hint = NEXT.load(Relaxed).max(base).min(limit);
        let align = align.max(PAGE);
        // On wrap or metadata exhaustion inspect the entire window,
        // including holes skipped by another CPU's tentative cursor.
        // A stack owns the two outer leaves for its full lifetime. They
        // remain HELD (nonpresent) and consume no physical frame.
        let claimed = self
            .reserve(hint, limit, extent, align, safe, true)
            .or_else(|| self.reserve(base, limit, extent, align, safe, false))?;
        let start = claimed + guard;
        let end = start + bytes;
        for va in (start..end - resident).step_by(PAGE) {
            self.leaf(va, false).unwrap().store(STACK, Relaxed);
        }
        // Prepare the whole run before making even one translation valid.
        // Failed attempts can therefore roll back without a shootdown.
        for va in (end - resident..end).step_by(PAGE) {
            let Some(frame) = self.frame() else {
                self.rollback(claimed, claimed + extent);
                NEXT.fetch_min(claimed, Relaxed);
                return None;
            };
            self.leaf(va, false)
                .unwrap()
                .store(physical(frame as *mut u8) | HELD, Relaxed);
        }
        for va in (end - resident..end).step_by(PAGE) {
            let slot = self.leaf(va, false).unwrap();
            slot.store((slot.load(Relaxed) & MASK) | arch::LEAF, Release);
        }
        arch::publish();
        MAPPED.fetch_add(resident / PAGE, Relaxed);
        Some(start)
    }
    pub(super) fn unmap(&self, start: usize, bytes: usize) -> usize {
        let end = start + bytes;
        for va in (start..end).step_by(PAGE) {
            // Exclusive ownership after the last borrow, including imports.
            self.leaf(va, false).unwrap().fetch_and(!PRESENT, AcqRel);
        }
        let retired = arch::invalidate(start, end);
        let mut released = 0;
        for va in (start..end).step_by(PAGE) {
            let old = self.leaf(va, false).unwrap().swap(retired, AcqRel);
            if old != STACK {
                self.release_frame(direct(old));
                released += PAGE;
            }
        }
        NEXT.fetch_min(start, Relaxed);
        UNMAPPED.fetch_add(released / PAGE, Relaxed);
        released
    }
}

// A fault may interrupt the allocator itself. Only touch the raw page
// bitmap and permanent supervisor page tables here. No cache, allocation
// callback, object guard, user fault handling or monitor operation is safe.
// Keep one stack of last-resort backing per executor, shared across CPUs.
// Stop admitting new tasks while that reserve cannot be restored.
const SPARE_PAGES: usize = (trames_shared::kernel_stack::RESERVE / PAGE - 1) * crate::session::CPUS;
static SPARES: [AtomicUsize; SPARE_PAGES] = [const { AtomicUsize::new(0) }; SPARE_PAGES];
static DEBT: AtomicUsize = AtomicUsize::new(SPARES.len());

pub(in crate::session) fn reserve_stacks() -> bool {
    if DEBT.load(Relaxed) != 0 {
        let arena = &super::HEAP;
        if arena.first.load(Acquire).is_null() {
            arena.prepare();
        }
        for spare in &SPARES {
            if spare.load(Relaxed) != 0 {
                continue;
            }
            let Some(page) = arena.frame() else { break };
            if spare.compare_exchange(0, page, Release, Relaxed).is_ok() {
                DEBT.fetch_sub(1, Relaxed);
            } else {
                arena.release_frame(page);
            }
        }
    }
    DEBT.load(Relaxed) == 0
}

fn emergency_frame() -> Option<usize> {
    DEBT.fetch_add(1, Relaxed);
    for spare in &SPARES {
        let page = spare.swap(0, Acquire);
        if page != 0 {
            return Some(page);
        }
    }
    DEBT.fetch_sub(1, Relaxed);
    None
}

#[unsafe(no_mangle)]
extern "C" fn trames_stack_fault(address: usize) -> usize {
    if !contains(address) {
        return 0;
    }
    let arena = &super::HEAP;
    let Some(slot) = arena.leaf(address, false) else {
        return 0;
    };
    if slot.load(Acquire) != STACK {
        return 0;
    }
    let Some(page) = arena.frame().or_else(emergency_frame) else {
        return 0;
    };
    #[cfg(session_scatter_probe)]
    super::scatter_probe::prepare_page(page);
    // The task has a single execution right and no exported stack
    // references. The leaf cannot be concurrently installed or retired.
    slot.store(physical(page as *mut u8) | arch::LEAF, Release);
    arch::publish();
    MAPPED.fetch_add(1, Relaxed);
    arena.adjust(PAGE as isize);
    1
}

#[unsafe(no_mangle)]
pub fn trames_kernel_stack_allocate(bytes: usize) -> usize {
    let arena = &super::HEAP;
    arena.prepare();
    if !reserve_stacks() {
        return 0;
    }
    let Some(base) = arena.map_run(bytes, PAGE, PAGE).or_else(|| {
        if super::growth::shortage(PAGE) {
            arena.map_run(bytes, PAGE, PAGE)
        } else {
            None
        }
    }) else {
        return 0;
    };
    #[cfg(session_scatter_probe)]
    {
        for va in [base - PAGE, base + bytes] {
            assert_eq!(arena.leaf(va, false).unwrap().load(Acquire), HELD);
            assert!(backing(va).is_none());
        }
        for va in (base..base + bytes).step_by(PAGE) {
            assert_eq!(backing(va).is_some(), va == base + bytes - PAGE);
        }
        super::scatter_probe::prepare_stack(base, bytes);
    }
    arena.adjust(PAGE as isize);
    base
}

#[unsafe(no_mangle)]
pub fn trames_kernel_stack_release(base: usize, bytes: usize) {
    let arena = &super::HEAP;
    #[cfg(session_scatter_probe)]
    super::scatter_probe::measure_stack(base, bytes);
    let released = arena.unmap(base, bytes);
    // Neither guard had a valid translation. The interior remains retired
    // until every CPU has crossed the existing supervisor TLB epoch.
    arena.rollback(base - PAGE, base);
    arena.rollback(base + bytes, base + bytes + PAGE);
    NEXT.fetch_min(base - PAGE, Relaxed);
    arena.adjust(-(released as isize));
    if DEBT.load(Relaxed) != 0 {
        reserve_stacks();
    }
}

pub(super) fn backing(addr: usize) -> Option<usize> {
    if !contains(addr) {
        return None;
    }
    let pte = super::HEAP.leaf(addr, false)?.load(Acquire);
    (pte & PRESENT != 0).then(|| direct(pte) + addr % PAGE)
}

pub(super) fn stats() -> [usize; 3] {
    [
        MAPPED.load(Relaxed),
        UNMAPPED.load(Relaxed),
        TABLES.load(Relaxed),
    ]
}
