// SPDX-License-Identifier: GPL-3.0-or-later
//! GICv3 and architectural timer. The caller supplies supervisor MMIO aliases
//! and owns local interrupt masking. No scheduling or task state lives here.
use super::finish;
use core::arch::asm;
pub const TIMER: u64 = 27;
pub const SGI: u64 = 1;
pub fn write(addr: usize, value: u32) {
    // SAFETY: fixed GIC device windows, 32-bit aligned register.
    unsafe { (addr as *mut u32).write_volatile(value) }
}

fn read(addr: usize) -> u32 {
    // SAFETY: fixed GIC device windows, 32-bit aligned register.
    unsafe { (addr as *const u32).read_volatile() }
}

pub fn wait_clear(addr: usize, mask: u32) {
    for _ in 0..10000 {
        if read(addr) & mask == 0 {
            return;
        }
        core::hint::spin_loop();
    }
    finish(0xbad7)
}

pub fn enable() -> u64 {
    // SAFETY: initial EL1 setup. Disable the local source before enabling
    // Group 1 delivery. CPU IDs use only Aff0 in this boot topology.
    let hz: u64;
    unsafe {
        asm!("msr cntv_ctl_el0, xzr", "msr ICC_SRE_EL1, {one}", "isb",
             "mrs {hz}, cntfrq_el0", one=in(reg) 1u64, hz=out(reg) hz, options(nostack));
    }
    hz
}
pub fn distributor(base: usize) {
    write(base, 0x12);
    wait_clear(base, 1 << 31);
}
pub fn local(base: usize, n: usize, cpu: usize) {
    let redist = (0..n)
        .map(|i| base + i * 0x20000)
        .find(|r| {
            // SAFETY: GICR_TYPER is an aligned 64-bit device register.
            let ty = unsafe { ((*r + 8) as *const u64).read_volatile() };
            ty >> 32 == cpu as u64
        })
        .unwrap_or_else(|| finish(0xbad8));
    write(redist + 0x14, 0);
    wait_clear(redist + 0x14, 4);
    let local = redist + 0x10000;
    let lines = (1 << TIMER) | (1 << SGI);
    write(local + 0x80, lines);
    write(local + 0x400, 0x80808080);
    write(local + 0x418, 0x80808080);
    write(local + 0x100, lines);
    wait_clear(redist, 8);
    // SAFETY: EL1 owns PMR, EOI mode and the Group 1 enable.
    unsafe {
        asm!("dsb sy", "msr ICC_PMR_EL1, {mask}", "msr ICC_CTLR_EL1, xzr",
             "msr ICC_IGRPEN1_EL1, {one}", "isb",
             mask=in(reg) 255u64, one=in(reg) 1u64, options(nostack));
    }
}

pub fn ticks() -> u64 {
    let value;
    // SAFETY: synchronized read of the Guest virtual counter.
    unsafe { asm!("isb", "mrs {}, cntvct_el0", out(reg) value, options(nostack)) }
    value
}

pub fn program(next: u64) {
    // SAFETY: this CPU owns CNTV. An overdue absolute deadline raises
    // the PPI immediately on return to EL0 or on entry to WFI.
    unsafe {
        if next == 0 {
            asm!("msr cntv_ctl_el0, xzr", "isb", options(nostack));
        } else {
            asm!("msr cntv_cval_el0, {}", "msr cntv_ctl_el0, {}", "isb",
                 in(reg) next, in(reg) 1u64, options(nostack));
        }
    }
}

pub fn idle() {
    // SAFETY: IRQ masked. A pending enabled interrupt wakes WFI.
    unsafe { asm!("dsb sy", "wfi", "isb", options(nostack)) }
}
pub fn acknowledge() -> u64 {
    let id;
    // SAFETY: one read for one claimed interrupt.
    unsafe { asm!("mrs {}, ICC_IAR1_EL1", out(reg) id, options(nostack)) }
    id
}
pub fn complete(id: u64) {
    // SAFETY: source is inactive; EOImode=0 also deactivates the PPI.
    unsafe { asm!("msr ICC_EOIR1_EL1, {}", "isb", in(reg) id, options(nostack)) }
}
