// SPDX-License-Identifier: GPL-3.0-or-later
//! Absolute TSC deadlines with a one-shot, divisor-one xAPIC timer.
use super::DIRECT;
use core::{
    arch::asm,
    sync::atomic::{AtomicU64, Ordering::Relaxed},
};

const APIC: u64 = DIRECT + 0x110000;
static PROGRAMMED: AtomicU64 = AtomicU64::new(0);

fn write(reg: u64, n: u32) {
    // SAFETY: supervisor-only uncached local APIC page.
    unsafe { ((APIC + reg) as *mut u32).write_volatile(n) }
}
pub fn init() {
    write(0xf0, 0x1ff);
    write(0x3e0, 0xb);
    write(0x320, 64);
}
pub fn frequency() -> u64 {
    super::session::word(11)
}

pub fn counter() -> u64 {
    let (lo, hi): (u32, u32);
    // SAFETY: the monitor supplies an invariant TSC for this run. Order the
    // sample after preceding work, including timespec import.
    unsafe {
        asm!("lfence", "rdtsc", out("eax") lo, out("edx") hi, options(nostack, preserves_flags))
    }
    u64::from(hi) << 32 | u64::from(lo)
}

pub fn arm(at: u64) {
    if PROGRAMMED.load(Relaxed) == at {
        return;
    }
    let ticks = if at == 0 {
        0
    } else {
        let delta = u128::from(at.saturating_sub(counter()));
        (delta * u128::from(super::session::word(12)))
            .div_ceil(u128::from(frequency()))
            .clamp(1, u32::MAX.into()) as u32
    };
    write(0x380, ticks);
    PROGRAMMED.store(at, Relaxed);
}
pub fn wake() {
    PROGRAMMED.store(0, Relaxed);
    write(0xb0, 0);
}
pub fn sleep(at: u64) {
    arm(at);
    // SAFETY: STI's interrupt shadow covers HLT. Timer entry returns
    // to CLI when the interrupted context was already CPL0.
    unsafe { asm!("sti", "hlt", "cli", options(nostack)) }
    wake();
}
