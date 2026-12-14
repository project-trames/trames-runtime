// SPDX-License-Identifier: GPL-3.0-or-later
//! A local one-shot bounds user CPU monopolization while peers are ready.
//! Dispatch and switching mask interrupts. Only the boot CPU owns this state.
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use trames_kernel::placement::FAIR_QUANTUM_NS;

static TICKS: AtomicU32 = AtomicU32::new(0);
static ARMED: AtomicBool = AtomicBool::new(false);
static FIRED: AtomicU64 = AtomicU64::new(0);

pub fn init() {
    // SAFETY: the VM owner supplied the immutable interrupt clock in Hz.
    // The register probe controls its own timer. Deterministic stress tests
    // can also request cooperative handoff to reproduce exact wake counts.
    let (hz, cooperative) = unsafe {
        (
            (0x11f028 as *const u64).read(),
            (0x11f030 as *const u64).read(),
        )
    };
    if super::image::probe() || cooperative == 1 {
        return;
    }
    let ticks = hz
        .checked_mul(FAIR_QUANTUM_NS)
        .and_then(|v| u32::try_from(v.div_ceil(1_000_000_000)).ok())
        .filter(|v| *v != 0)
        .unwrap_or_else(|| super::finish(0xbadc));
    TICKS.store(ticks, Relaxed);
}

pub fn competing() {
    if ARMED.load(Relaxed) {
        return;
    }
    let ticks = TICKS.load(Relaxed);
    if ticks == 0 {
        return;
    }
    assert!(!super::PREEMPT.disabled());
    // SAFETY: supervisor UC xAPIC, one-shot vector 64, divisor 1. Do not
    // reset a live deadline on each clone, wake or voluntary handoff.
    unsafe { (0x5380 as *mut u32).write_volatile(ticks) }
    ARMED.store(true, Relaxed);
}

pub fn expired() {
    if ARMED.load(Relaxed) {
        ARMED.store(false, Relaxed);
        FIRED.store(FIRED.load(Relaxed) + 1, Relaxed);
    }
}

pub fn report() {
    // SAFETY: private supervisor result page following the heap counters.
    unsafe {
        (0xa020 as *mut [u64; 2])
            .write_volatile([u64::from(TICKS.load(Relaxed)), FIRED.load(Relaxed)]);
    }
}
