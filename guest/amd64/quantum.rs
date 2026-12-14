// SPDX-License-Identifier: GPL-3.0-or-later
//! A local one-shot bounds user CPU monopolization while peers are ready.
//! Dispatch and switching mask interrupts. Only the boot CPU owns this state.
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use trames_kernel::placement::FAIR_QUANTUM_NS;

static TICKS: AtomicU32 = AtomicU32::new(0);
static APIC_HZ: AtomicU64 = AtomicU64::new(0);
static ARMED: AtomicU64 = AtomicU64::new(0);
static LONG: AtomicBool = AtomicBool::new(false);
static HALTS: AtomicU64 = AtomicU64::new(0);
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
    if hz == 0 {
        super::finish(0xbadc)
    }
    APIC_HZ.store(hz, Relaxed);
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

fn arm(at: u64, ticks: u32) {
    assert!(!super::PREEMPT.disabled());
    // SAFETY: supervisor UC xAPIC, one-shot vector 64, divisor 1.
    unsafe { (0x5380 as *mut u32).write_volatile(ticks) }
    ARMED.store(at.max(1), Relaxed);
    LONG.store(ticks > TICKS.load(Relaxed), Relaxed);
}

pub fn competing() {
    let armed = ARMED.load(Relaxed);
    let ticks = TICKS.load(Relaxed);
    if ticks == 0 || (armed != 0 && !LONG.load(Relaxed)) {
        return;
    }
    let at = super::time::now() + FAIR_QUANTUM_NS;
    if armed == 0 || at < armed {
        arm(at, ticks);
    }
}

// Select the earlier event before touching the APIC. A long sleeper
// must not cause two MMIO writes at every time slice of competing tasks.
pub fn schedule(competes: bool) {
    let Some(at) = super::time::next() else {
        if competes {
            competing();
        }
        return;
    };
    if competes && TICKS.load(Relaxed) != 0 && at > super::time::now() + FAIR_QUANTUM_NS {
        competing();
    } else {
        by(at);
    }
}

fn by(at: u64) {
    let armed = ARMED.load(Relaxed);
    if armed != 0 && armed <= at {
        return;
    }
    let ns = at.saturating_sub(super::time::now());
    let ticks = ns
        .saturating_mul(APIC_HZ.load(Relaxed))
        .div_ceil(1_000_000_000);
    // A long timeout can span multiple countdowns. Expiration always
    // rechecks the original absolute deadline before publishing.
    arm(at, ticks.clamp(1, u64::from(u32::MAX)) as u32);
}

// Both latches belong to this CPU. Interrupts stay masked until the
// next explicit rendezvous, idle wait or IRET.
fn take_events() -> (bool, bool) {
    let (timer, reschedule): (u8, u8);
    // SAFETY: boot CPU kernel GS and IF clear, private pending bytes.
    unsafe {
        core::arch::asm!(
            "mov {}, gs:[32]", "mov {}, gs:[256]",
            "mov byte ptr gs:[32], 0", "mov byte ptr gs:[256], 0",
            out(reg_byte) timer, out(reg_byte) reschedule, options(nostack, preserves_flags));
    }
    (timer != 0, reschedule != 0)
}

// A scheduling point already collects returned frames and remote wakes.
// Retire any expired one-shot before selecting the next deadline.
pub fn deferred() {
    if take_events().0 {
        expired();
        super::time::expire();
    }
}

// A transferred syscall runs inside switch_task, below the normal entry
// assembly's pending-event checks. Check again after dispatch unwinds.
// Only a completed Return can be converted into a scheduling request.
pub fn after_forward() -> super::schedule::Action {
    use super::schedule::Action;
    match take_events() {
        (true, _) => super::preempt(),
        (false, true) => Action::Yield,
        _ => Action::Return,
    }
}

pub fn expired() {
    if ARMED.load(Relaxed) != 0 {
        ARMED.store(0, Relaxed);
        FIRED.store(FIRED.load(Relaxed) + 1, Relaxed);
    }
}

unsafe extern "C" {
    fn sleep_until_irq() -> u32;
}

pub fn halt() {
    HALTS.store(HALTS.load(Relaxed) + 1, Relaxed);
    // SAFETY: IF is clear, with no object borrow or scheduler guard.
    // An IPI leaves the local one-shot armed.
    if unsafe { sleep_until_irq() } != 0 {
        expired();
    }
}

pub fn idle(remote: bool) -> bool {
    assert!(!super::PREEMPT.disabled());
    loop {
        #[cfg(elastic)]
        super::anonymous::extent::service(true);
        if super::time::expire() {
            return true;
        }
        if (remote && super::smp::returned()) || super::futex::pending() {
            return true;
        }
        if let Some(at) = super::time::next() {
            by(at);
        } else if !remote {
            return false;
        }
        halt();
    }
}

pub fn report() {
    // SAFETY: private supervisor result page following the heap counters.
    unsafe {
        (0xa020 as *mut [u64; 3]).write_volatile([
            u64::from(TICKS.load(Relaxed)),
            FIRED.load(Relaxed),
            HALTS.load(Relaxed),
        ]);
    }
}
