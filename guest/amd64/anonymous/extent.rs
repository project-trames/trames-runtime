// SPDX-License-Identifier: GPL-3.0-or-later
//! Physical loans above the permanent pool. Only boot talks to the
//! provider. Both CPUs can fill and roll back candidate frames.
use super::{AtomicU64, Relaxed, BASE, COUNT, END, NX, PAGE_SIZE};
use crate::{smp, time};
use core::{arch::asm, sync::atomic::AtomicBool};
use trames_execution::memory::extent::{Extents, FRAMES};

const LIMIT: usize = 4;
const ALIASES: usize = 0xb000;
static POOL: Extents<LIMIT> = Extents::new();
// The remaining state belongs to the boot CPU with interrupts masked.
static SEQ: AtomicU64 = AtomicU64::new(0);
static DENIED: AtomicBool = AtomicBool::new(false);
static PRESSURE: AtomicU64 = AtomicU64::new(0);
static DEADLINE: AtomicU64 = AtomicU64::new(0);

fn slots() -> usize {
    // SAFETY: immutable supervisor record checked at boot.
    unsafe { (0x11f070 as *const usize).read() }
}

pub(super) fn first() -> usize {
    COUNT - slots() * FRAMES
}

fn alias(i: usize) -> &'static AtomicU64 {
    // SAFETY: resident supervisor page, one aligned PTE per frame.
    unsafe { AtomicU64::from_ptr((ALIASES as *mut u64).add(i)) }
}

fn map(i: usize) {
    alias(i).store((BASE + i as u64 * PAGE_SIZE) | NX | 3, Relaxed);
}

pub(super) fn init() {
    assert!((1..=LIMIT).contains(&slots()));
    for i in 0..first() {
        map(i);
    }
    // SAFETY: only boot writes the directory, before any anonymous access.
    unsafe { (0x3010 as *mut u64).write_volatile(ALIASES as u64 | 3) };
}

pub(super) fn take() -> Option<u64> {
    let offset = (first() + POOL.take()?) as u64 * PAGE_SIZE;
    // SAFETY: the frame pins its range through publication or rollback.
    // The provider does not promise zero-filled pages.
    unsafe { ((END + offset) as *mut u8).write_bytes(0, PAGE_SIZE as usize) };
    Some(BASE + offset)
}

pub(super) fn release(i: usize) {
    POOL.release(i - first());
}

fn exchange(slot: usize, grow: bool) -> bool {
    assert!(!smp::secondary() && !crate::PREEMPT.disabled() && slot < slots());
    let seq = SEQ.load(Relaxed) + 1;
    // Leave room for all outstanding returns. Never recycle an old ID.
    if grow && seq + LIMIT as u64 >= 1 << 28 {
        return false;
    }
    assert!(seq < 1 << 28);
    let request = (seq as u32) << 4 | (slot as u32) << 1 | u32::from(grow);
    SEQ.store(seq, Relaxed);
    // SAFETY: boot-only synchronous port. The runner writes a completion
    // to a pinned supervisor word before resuming this instruction stream.
    let reply = unsafe {
        asm!("out 0xf6, eax", in("eax") request, options(nostack, preserves_flags));
        (0xa280 as *const u32).read_volatile()
    };
    reply == request
}

// The host publishes {serial, budget in microseconds, desired live ranges}
// before an interrupt or a transport completion. A single aligned word
// carries the whole command. Duplicate delivery cannot extend a deadline.
fn observe() -> bool {
    // SAFETY: aligned, pinned supervisor word shared with the provider.
    let word = unsafe { AtomicU64::from_ptr(0xa288 as *mut u64) }.load(Relaxed);
    if word >> 32 <= PRESSURE.load(Relaxed) >> 32 || word as u8 as usize > slots() {
        return false;
    }
    PRESSURE.store(word, Relaxed);
    let budget = (word >> 8) & 0xff_ffff;
    DEADLINE.store(time::now().saturating_add(budget * 1000).max(1), Relaxed);
    report();
    if deadline().is_some() {
        crate::quantum::schedule(false);
    }
    true
}

// An interrupt is only a doorbell. The interrupted kernel may hold a
// guard or be halfway through retiring a translation. Only examine the
// command at boot scheduling boundaries or on return from idle.
pub(crate) fn service(idle: bool) {
    if observe() {
        // SAFETY: boot-only receipt record for the test runner.
        unsafe { (0xa2a0 as *mut u64).write_volatile(if idle { 1 } else { 2 }) };
        trim();
    }
}

pub(crate) fn deadline() -> Option<u64> {
    let at = DEADLINE.load(Relaxed);
    (at != 0).then_some(at)
}

pub(crate) fn expire() {
    if deadline().is_some_and(|at| time::now() >= at) {
        report();
    }
}

fn target() -> u32 {
    PRESSURE.load(Relaxed) as u8 as u32
}

// The current sample can advance after a timeout. Preserve a separate
// snapshot of the missed target so late recovery cannot erase it.
fn report() {
    let command = PRESSURE.load(Relaxed);
    if command == 0 {
        return;
    }
    let live = POOL.live();
    let reached = live.count_ones() <= target();
    let late = deadline().is_some_and(|at| time::now() >= at);
    let sample = (command & !0xffff_ffff) | (live << 16) | u64::from(POOL.occupied());
    // SAFETY: dedicated boot-only records inspected at provider exits.
    unsafe {
        (0xa290 as *mut u64).write_volatile(sample);
        if late && !reached {
            (0xa298 as *mut u64).write_volatile(sample);
        }
    }
    if reached || late {
        DEADLINE.store(0, Relaxed);
    }
}

// A secondary fault migrates to boot if replenishment is required. No
// guard crosses the OUT. A refusal blocks further grants but not returns.
pub(super) fn retry() -> bool {
    if POOL.available() {
        return true;
    }
    if smp::secondary() || DENIED.load(Relaxed) {
        return false;
    }
    let slot = POOL.live().trailing_ones() as usize;
    if slot >= slots() {
        return false;
    }
    if !exchange(slot, true) {
        DENIED.store(true, Relaxed);
        observe();
        return false;
    }
    let start = first() + slot * FRAMES;
    for i in start..start + FRAMES {
        map(i);
    }
    POOL.publish(slot);
    observe();
    true
}

// User retirement including remote acknowledgement precedes frame release.
// Close each empty range first. A pinned neighbour never blocks its return.
pub(super) fn trim() {
    for slot in (0..slots()).rev() {
        if POOL.live().count_ones() <= target() {
            break;
        }
        if !POOL.withdraw(slot) {
            continue;
        }
        let start = first() + slot * FRAMES;
        for i in start..start + FRAMES {
            alias(i).store(0, Relaxed);
            let address = END + i as u64 * PAGE_SIZE;
            // SAFETY: local supervisor alias, no PCID.
            unsafe { asm!("invlpg [{}]", in(reg) address, options(nostack, preserves_flags)) }
        }
        smp::shootdown(END + start as u64 * PAGE_SIZE, FRAMES);
        assert!(exchange(slot, false));
        observe();
    }
    report();
}
