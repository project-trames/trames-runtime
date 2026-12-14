// SPDX-License-Identifier: GPL-3.0-or-later
//! EL1 CPU-local state and the idle doorbell. Active vCPUs share Guest
//! objects directly. Use SGIs when available and MMIO for cooperative idle.
use core::arch::asm;
use trames_kernel::sync::guest::{Guard, Preemption, SpinLock};

static PEER: Preemption = Preemption::new();

#[inline]
pub fn cpu() -> usize {
    let index;
    // SAFETY: EL1 writes this once before entering Rust, never from EL0.
    unsafe { asm!("mrs {}, tpidr_el1", out(reg) index, options(nostack,nomem,preserves_flags)) }
    index
}

pub fn pin() -> &'static Preemption {
    if cpu() == 0 {
        &super::PREEMPT
    } else {
        &PEER
    }
}

pub fn lock<T>(object: &'static SpinLock<T>) -> Guard<'static, T> {
    let owner = pin();
    assert!(!owner.disabled());
    loop {
        if let Some(guard) = object.try_lock(owner, 12) {
            return guard;
        }
        // No outer guard or preemption pin across retries.
        core::hint::spin_loop();
    }
}

fn doorbell(value: u32) {
    assert!(!pin().disabled());
    // SAFETY: this supervisor-only device accepts a 32-bit store. The
    // host retains a kick even if it precedes the matching sleep exit.
    unsafe {
        asm!("dsb ish", "str w0, [x1]", in("w0") value, in("x1") crate::ENDPOINT + 0x08, options(nostack));
    }
}

pub fn sleep() {
    if super::irq::enabled() {
        super::irq::sleep()
    } else {
        doorbell(1)
    }
}
pub fn notify() {
    if super::irq::pair() {
        super::irq::notify()
    } else {
        doorbell(2)
    }
}
