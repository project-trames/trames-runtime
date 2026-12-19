// SPDX-License-Identifier: GPL-3.0-or-later
//! Absolute TSC deadlines with a one-shot, divisor-one xAPIC timer.
use super::{
    session::{self, CPUS},
    DIRECT,
};
use core::{
    arch::asm,
    sync::atomic::{AtomicU32, Ordering::Relaxed},
};

const APIC: u64 = DIRECT + 0x110000;

fn write(reg: u64, n: u32) {
    // SAFETY: supervisor-only uncached local APIC page.
    unsafe { ((APIC + reg) as *mut u32).write_volatile(n) }
}
// Capture hardware APIC IDs before the common online rendezvous.
// Neither KVM nor WHPX needs to deliver scheduler events on our behalf.
static DESTINATION: [AtomicU32; CPUS] = [const { AtomicU32::new(0) }; CPUS];
// Cache the last ICR-high destination programmed on each CPU so repeated IPIs
// to the same target skip the 0x310 xAPIC MMIO trap.
static LAST_DEST: [AtomicU32; CPUS] = [const { AtomicU32::new(u32::MAX) }; CPUS];

pub fn interrupt(cpu: usize) {
    // Only this vCPU programs its ICR, with local interrupts masked.
    // Both supported virtual xAPICs accept the ICR write synchronously.
    let dest = DESTINATION[cpu].load(Relaxed);
    let me = session::trames_guest_cpu();
    if LAST_DEST[me].load(Relaxed) != dest {
        write(0x310, dest);
        LAST_DEST[me].store(dest, Relaxed);
    }
    write(0x300, 0x4000 | 65);
}
pub fn reseed() {
    // SAFETY: synchronous per-CPU entropy input. The monitor either
    // replaces the private seed or fails the run.
    unsafe { asm!("out 0xf7, eax", in("eax") 1u32, options(nostack)) }
}
pub fn notify_gpu(window: *mut u8) {
    // SAFETY: this board reserves the port for a synchronous device exit.
    unsafe { asm!("out 0xfa, eax",in("eax") 1u32, in("rdi") window, options(nostack)) }
}
pub fn notify_disk() {
    // SAFETY: this board reserves the port for a synchronous device exit.
    unsafe { asm!("out 0xf8, eax",in("eax") 1u32, options(nostack)) }
}
pub fn notify_console() {
    // SAFETY: write-only board doorbell for the shared console.
    unsafe { asm!("out 0xf9,eax",in("eax") 1u32,options(nostack)) }
}
pub fn notify_net(queue: u16) {
    // SAFETY: board-owned 32-bit queue doorbells, outside user I/O access.
    unsafe { asm!("out dx, eax",in("dx") 0xe0u16+4*queue, in("eax") 0u32, options(nostack)) }
}
pub fn offline() -> ! {
    crate::arch::kernel_map::park();
    let result = 0x41500000 | session::trames_guest_cpu() as u32;
    // SAFETY: terminal peer acknowledgement after retiring the local bank.
    unsafe { asm!("out 0xf4, eax", "ud2", in("eax") result, options(noreturn)) }
}
pub fn init() {
    if CPUS > 1 {
        // SAFETY: local APIC ID is in the high byte of the read-only ID register.
        let id = unsafe { ((APIC + 0x20) as *const u32).read_volatile() };
        DESTINATION[session::trames_guest_cpu()].store(id & 0xff00_0000, Relaxed);
    }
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
    if super::session::local().timer.load(Relaxed) == at {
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
    super::session::local().timer.store(at, Relaxed);
}
pub fn wake() {
    super::session::local().timer.store(0, Relaxed);
    acknowledge();
}
pub fn acknowledge() {
    write(0xb0, 0);
}
pub fn sleep(at: u64) {
    arm(at);
    let previous = crate::arch::kernel_map::park();
    // Clear the per-CPU idle-vector bitmask in the GS bank (offset 224),
    // wait with interrupts enabled, then collect which vector(s) woke us
    // without trapping to read xAPIC ISR (0x120).
    let fired: u32;
    // SAFETY: STI's interrupt shadow covers HLT. Vectors 64/65/66 set bits
    // 0/1/2 in gs:[224] and return via IRETQ to CLI when CPL0 was interrupted.
    unsafe {
        asm!(
            "mov dword ptr gs:[224], 0",
            "sti",
            "hlt",
            "cli",
            "mov {fired:e}, dword ptr gs:[224]",
            fired = out(reg) fired,
            options(nostack),
        )
    }
    crate::arch::kernel_map::resume(previous);
    // If vector 64 (one-shot timer) fired, the APIC timer count is already 0,
    // so skip the redundant 0x380 MMIO disarm trap. Only disarm when a peer
    // IPI or device beat an armed deadline.
    if fired & 1 != 0 {
        super::session::local().timer.store(0, Relaxed);
    } else if at != 0 && (CPUS > 1 || session::devices_enabled()) {
        arm(0);
    } else {
        super::session::local().timer.store(0, Relaxed);
    }
    for _ in 0..fired.count_ones() {
        acknowledge();
    }
    if session::devices_enabled() && (fired & 4 != 0) {
        session::device_interrupt();
    }
}
