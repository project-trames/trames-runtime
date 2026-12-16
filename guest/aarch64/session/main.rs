// SPDX-License-Identifier: GPL-3.0-or-later
//! Trusted ARM64 Session boot. No EL0 mappings or syscall services
//! are supplied by the monitor. The board provides a physical entropy page.
#![recursion_limit = "1024"]
#![no_std]
#![no_main]
extern crate alloc;
use core::arch::global_asm;

#[path = "../../common/entropy.rs"]
mod entropy;
const ENDPOINT: u64 = DIRECT + 0x140000;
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
    use super::{
        finish, gic,
        session::{self, CPUS},
        DIRECT,
    };
    pub use gic::ticks as counter;
    pub fn init() {
        gic::enable();
        let cpu = session::trames_guest_cpu();
        if cpu == 0 {
            gic::distributor((DIRECT + 0x110000) as usize);
        }
        // The isolated redistributor window can grow independently
        // of RAM, the kernel stacks and the monitor endpoint.
        let base = if CPUS == 1 { 0x120000 } else { 1 << 46 };
        gic::local(DIRECT as usize + base, CPUS, affinity(cpu));
    }
    fn affinity(cpu: usize) -> usize {
        // One 16-bit SGI target list per Aff1 cluster.
        ((cpu / 16) << 8) | (cpu % 16)
    }
    pub fn interrupt(cpu: usize) {
        let command = (gic::SGI << 24) | ((cpu as u64 / 16) << 16) | (1 << (cpu % 16));
        // SAFETY: publish queued work before targeting the online CPU.
        unsafe {
            core::arch::asm!("dsb ishst", "msr ICC_SGI1R_EL1, {}", "isb", in(reg) command, options(nostack))
        }
    }
    pub fn offline() -> ! {
        // SAFETY: terminal device write after retiring this execution slot.
        unsafe {
            core::arch::asm!("dsb sy","str w0, [{port}]","b .", port=in(reg) super::ENDPOINT+8, in("w0") 1u32, options(noreturn))
        }
    }
    // IRQs stay masked in EL1. Cache only this CPU's absolute deadline.
    pub fn arm(next: u64) {
        use core::sync::atomic::Ordering::Relaxed;
        let programmed = &session::local().timer;
        if programmed.load(Relaxed) != next {
            gic::program(next);
            programmed.store(next, Relaxed);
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
