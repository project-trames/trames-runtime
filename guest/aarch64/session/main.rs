// SPDX-License-Identifier: GPL-3.0-or-later
//! Trusted single-CPU Session boot. No EL0 mappings or syscall services
//! are supplied by the monitor. The only MMIO is the terminal result.
#![recursion_limit = "1024"]
#![no_std]
#![no_main]
extern crate alloc;
use core::arch::global_asm;

mod cpu;
#[path = "../../common/session.rs"]
mod session;

const DIRECT: u64 = 0xffff_0000_0000_0000;
global_asm!(
    ".set kernel_simd, 0",
    include_str!("../registers.S"),
    include_str!("entry.S")
);
mod time {
    pub fn frequency() -> u64 {
        let hz;
        // SAFETY: read-only EL1 clock frequency.
        unsafe { core::arch::asm!("mrs {}, cntfrq_el0", out(reg) hz, options(nostack)) }
        hz
    }

    pub fn counter() -> u64 {
        let ticks;
        // SAFETY: EL1 architectural virtual counter.
        unsafe { core::arch::asm!("mrs {}, cntvct_el0",out(reg)ticks,options(nostack)) }
        ticks
    }
}
