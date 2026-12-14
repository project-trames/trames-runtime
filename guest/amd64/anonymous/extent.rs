// SPDX-License-Identifier: GPL-3.0-or-later
//! A 64-frame loan above the permanent pool. Only the boot CPU negotiates
//! with the provider. A zero bitmap permits neither allocation nor return.
use super::{AcqRel, Acquire, AtomicU64, Relaxed, Release, BASE, COUNT, END, NX, PAGE_SIZE};
use crate::smp;
use core::arch::asm;

pub(super) const FIRST: usize = COUNT - 64;
const ALIASES: usize = 0xb000;
const ALL: u64 = u64::MAX;
static FREE: AtomicU64 = AtomicU64::new(0);
// Boot-only. Odd sequence numbers request a grant, even numbers return it.
static SEQ: AtomicU64 = AtomicU64::new(0);

fn alias(i: usize) -> &'static AtomicU64 {
    // SAFETY: resident supervisor page, one aligned PTE per frame.
    unsafe { AtomicU64::from_ptr((ALIASES as *mut u64).add(i)) }
}

fn map(i: usize) {
    alias(i).store((BASE + i as u64 * PAGE_SIZE) | NX | 3, Relaxed);
}

pub(super) fn init() {
    for i in 0..FIRST {
        map(i);
    }
    // SAFETY: only boot writes the directory, before any anonymous access.
    unsafe { (0x3010 as *mut u64).write_volatile(ALIASES as u64 | 3) };
}

pub(super) fn take() -> Option<u64> {
    let mut bits = FREE.load(Acquire);
    while bits != 0 {
        let n = bits.trailing_zeros();
        match FREE.compare_exchange(bits, bits & (bits - 1), AcqRel, Acquire) {
            Ok(_) => {
                let offset = (FIRST as u64 + u64::from(n)) * PAGE_SIZE;
                // SAFETY: an unset bit pins the grant through publication or
                // rollback. The provider does not promise zero-filled pages.
                unsafe { ((END + offset) as *mut u8).write_bytes(0, PAGE_SIZE as usize) };
                return Some(BASE + offset);
            }
            Err(current) => bits = current,
        }
    }
    None
}

pub(super) fn release(i: usize) {
    let bit = 1 << (i - FIRST);
    assert_eq!(FREE.fetch_or(bit, Release) & bit, 0);
}

fn exchange() -> bool {
    assert!(!smp::secondary() && !crate::PREEMPT.disabled());
    // Reserve MAX for explicit refusal. Stop before reusing any sequence.
    let seq = u32::try_from(SEQ.load(Relaxed) + 1).unwrap();
    if seq == u32::MAX {
        return false;
    }
    // SAFETY: boot-only synchronous port. The runner writes the sequence
    // into a pinned supervisor word before resuming this instruction stream.
    let reply = unsafe {
        asm!("out 0xf6, eax", in("eax") seq, options(nostack, preserves_flags));
        (0xa280 as *const u32).read_volatile()
    };
    if reply != seq {
        // No access on denied/stale grants. Never recycle an unacknowledged
        // return or submit a duplicate request after a terminal failure.
        SEQ.store(u32::MAX as u64, Relaxed);
        return false;
    }
    SEQ.store(u64::from(seq), Relaxed);
    true
}

// Called after the last-frame rendezvous. A secondary fault can migrate to
// boot if replenishment is required. No scheduling guard crosses the OUT.
pub(super) fn retry() -> bool {
    if FREE.load(Acquire) != 0 {
        return true;
    }
    if smp::secondary() || SEQ.load(Relaxed) & 1 != 0 || !exchange() {
        return false;
    }
    for i in FIRST..COUNT {
        map(i);
    }
    FREE.store(ALL, Release);
    true
}

// This provider requests the entire extent back as soon as it is idle.
// User PTE retirement (including remote acknowledgement) precedes release.
// Closing admission and checking for outstanding fills are one operation.
pub(super) fn trim() {
    if FREE.load(Relaxed) != ALL || FREE.compare_exchange(ALL, 0, AcqRel, Relaxed).is_err() {
        return;
    }
    for i in FIRST..COUNT {
        alias(i).store(0, Relaxed);
        let address = END + i as u64 * PAGE_SIZE;
        // SAFETY: local supervisor alias, no PCID.
        unsafe { asm!("invlpg [{}]", in(reg) address, options(nostack, preserves_flags)) }
    }
    smp::shootdown(END + FIRST as u64 * PAGE_SIZE, COUNT - FIRST);
    assert!(exchange());
}
