// SPDX-License-Identifier: GPL-3.0-or-later
//! Trusted single-CPU Session boot. No EL0 mappings or syscall services
//! are supplied by the monitor. The board provides a physical entropy page.
#![recursion_limit = "1024"]
#![no_std]
#![no_main]
extern crate alloc;
use core::arch::global_asm;

#[path = "../../common/entropy.rs"]
mod entropy;
const ENDPOINT: u64 = DIRECT + 0x10000000;
const ENTROPY: usize = DIRECT as usize + 0x101000;
#[unsafe(no_mangle)]
pub fn trames_guest_entropy(bytes: &mut [u8]) -> Result<(), trames_shared::entropy::Unavailable> {
    entropy::fill(trames_kernel::entropy::Supplement::EMPTY, bytes)
}

#[path = "../gic.rs"]
mod gic;
use session::finish;
#[path = "cpu.rs"]
mod arch;
#[path = "../../common/cpu.rs"]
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
    use super::{finish, gic, DIRECT};
    pub use gic::ticks as counter;
    pub fn init() {
        gic::enable();
        gic::distributor((DIRECT + 0x8000000) as usize);
        gic::local((DIRECT + 0xa000000) as usize, 1, 0);
    }
    // IRQs are masked throughout the single EL1 execution slot. Retain
    // one absolute deadline across short calls on the same assignment.
    pub fn arm(next: u64) {
        use core::sync::atomic::{AtomicU64, Ordering::Relaxed};
        static PROGRAMMED: AtomicU64 = AtomicU64::new(0);
        if PROGRAMMED.load(Relaxed) != next {
            gic::program(next);
            PROGRAMMED.store(next, Relaxed);
        }
    }
    pub fn wake() {
        let id = gic::acknowledge();
        arm(0);
        match id {
            gic::TIMER | gic::SGI => gic::complete(id),
            1020..=1023 => (),
            _ => finish(0xbada),
        }
    }
    pub fn sleep(at: u64) {
        arm(at);
        gic::idle();
        wake();
    }
    pub fn frequency() -> u64 {
        let hz;
        // SAFETY: read-only EL1 clock frequency.
        unsafe { core::arch::asm!("mrs {}, cntfrq_el0", out(reg) hz, options(nostack)) }
        hz
    }
}
