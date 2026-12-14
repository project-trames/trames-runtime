// SPDX-License-Identifier: GPL-3.0-or-later
//! EL1 virtual timer and GICv3 CPU interface. Exceptions from EL0 arrive
//! with IRQs masked. Neither an object guard nor a syscall is preempted.
use super::{finish, schedule::Action, smp};
use core::arch::asm;
use trames_kernel::placement::FAIR_QUANTUM_NS;

const DIST: usize = 0x8000000;
const REDIST: usize = 0xa000000;
const TIMER: u64 = 27;
const SGI: u64 = 1;

fn cores() -> usize {
    // SAFETY: immutable supervisor-only boot record.
    unsafe { (0x11f018 as *const u64).read() as usize }
}

fn report(index: usize) -> *mut u64 {
    (0xa0b0 + smp::cpu() * 512 + 8 * index) as *mut u64
}

fn record(index: usize) {
    let p = report(index);
    // SAFETY: per-CPU report area, no nested interrupts.
    unsafe { p.write_volatile(p.read_volatile() + 1) }
}

fn write(addr: usize, value: u32) {
    // SAFETY: fixed GIC device windows, 32-bit aligned register.
    unsafe { (addr as *mut u32).write_volatile(value) }
}

fn read(addr: usize) -> u32 {
    // SAFETY: fixed GIC device windows, 32-bit aligned register.
    unsafe { (addr as *const u32).read_volatile() }
}

fn wait_clear(addr: usize, mask: u32) {
    for _ in 0..10000 {
        if read(addr) & mask == 0 {
            return;
        }
        core::hint::spin_loop();
    }
    finish(0xbad7)
}

#[no_mangle]
extern "C" fn init_irq() {
    let n = cores();
    if n == 0 {
        return;
    }
    assert!(n <= 2 && smp::cpu() < n);
    // SAFETY: initial EL1 setup. Disable the local source before enabling
    // Group 1 delivery. CPU IDs use only Aff0 in this boot topology.
    let hz: u64;
    unsafe {
        asm!("msr cntv_ctl_el0, xzr", "msr ICC_SRE_EL1, {one}", "isb",
             "mrs {hz}, cntfrq_el0", one=in(reg) 1u64, hz=out(reg) hz, options(nostack));
    }
    let ticks = (hz * FAIR_QUANTUM_NS).div_ceil(1_000_000_000);
    assert!(ticks != 0 && ticks <= i32::MAX as u64);
    // SAFETY: per-CPU clock values, immutable after this point.
    unsafe {
        report(0).write(ticks);
        report(1).write(hz);
    }
    if smp::cpu() == 0 {
        write(DIST, 0x12);
        wait_clear(DIST, 1 << 31);
    }
    let redist = (0..n)
        .map(|i| REDIST + i * 0x20000)
        .find(|r| {
            // SAFETY: GICR_TYPER is an aligned 64-bit device register.
            let ty = unsafe { ((*r + 8) as *const u64).read_volatile() };
            ty >> 32 == smp::cpu() as u64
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

pub fn competing() {
    if cores() == 0 {
        return;
    }
    assert!(!smp::pin().disabled());
    let ctl: u64;
    // SAFETY: this CPU owns CNTV. Further arrivals must never extend
    // the current slice, even when the interrupt is already pending.
    unsafe {
        asm!("mrs {}, cntv_ctl_el0", out(reg) ctl, options(nostack));
        if ctl & 1 != 0 {
            return;
        }
        asm!("msr cntv_tval_el0, {ticks}", "msr cntv_ctl_el0, {one}", "isb",
            ticks=in(reg) report(0).read(), one=in(reg) 1u64, options(nostack));
    }
    record(2);
}

#[cfg(pause_probe)]
pub fn check_deferred() {
    if cores() == 0 {
        return;
    }
    let ctl: u64;
    // SAFETY: sample the local timer and its prior dispatch count while
    // the page lock is still held. Only this CPU writes its report.
    unsafe {
        asm!("isb", "mrs {}, cntv_ctl_el0", out(reg) ctl, options(nostack));
        report(8).write_volatile(ctl);
        report(9).write_volatile(report(3).read_volatile());
        report(10).write_volatile(report(4).read_volatile());
    }
    assert!(smp::pin().disabled() && ctl & 7 == 5);
}

pub fn stop() {
    if cores() != 0 {
        // SAFETY: cancel only this CPU's one-shot while IRQs are masked.
        unsafe { asm!("msr cntv_ctl_el0, xzr", "isb", options(nostack)) }
    }
}

pub fn pair() -> bool {
    cores() == 2
}

pub fn notify() {
    assert!(pair() && !smp::pin().disabled());
    let target = 1u64 << (1 - smp::cpu());
    let command = (SGI << 24) | target;
    // SAFETY: the distributor routes by Aff0. Publish the queued work
    // before signaling the peer, including when it has not reached WFI.
    unsafe { asm!("dsb ishst", "msr ICC_SGI1R_EL1, {}", "isb", in(reg) command, options(nostack)) }
}

pub fn sleep() {
    assert!(pair() && !smp::pin().disabled());
    stop();
    record(7);
    // SAFETY: PSTATE.I stays set. A pending enabled interrupt wakes WFI
    // even if sent between publishing idle and entering this instruction.
    // A stale PPI or unrelated wake simply rechecks the run queue.
    unsafe { asm!("dsb sy", "wfi", "isb", options(nostack)) }
    acknowledge(false);
}

// An outstanding physical grant is completed by the peer. Preserve
// the absolute deadline across WFI, including an already expired slice.
pub fn wait_for_memory() {
    let (ctl, deadline): (u64, u64);
    // SAFETY: local timer, IRQs masked throughout the EL1 fault.
    unsafe {
        asm!("mrs {}, cntv_ctl_el0", "mrs {}, cntv_cval_el0",
             out(reg) ctl, out(reg) deadline, options(nostack));
    }
    sleep();
    if ctl & 1 != 0 {
        // SAFETY: restoring CVAL also reasserts an elapsed timer.
        unsafe {
            asm!("msr cntv_cval_el0, {}", "msr cntv_ctl_el0, {}", "isb",
                 in(reg) deadline, in(reg) 1u64, options(nostack));
        }
    } else {
        // A coalesced reschedule SGI may also have been consumed.
        competing();
    }
}

pub fn rotation() {
    record(4);
}

#[no_mangle]
extern "C" fn dispatch_irq() -> Action {
    acknowledge(true)
}

fn acknowledge(user: bool) -> Action {
    assert!(cores() != 0 && !smp::pin().disabled());
    let id: u64;
    // SAFETY: read the Group 1 acknowledge register exactly once.
    unsafe { asm!("mrs {}, ICC_IAR1_EL1", out(reg) id, options(nostack)) }
    let action = match id {
        TIMER => {
            stop();
            record(3);
            Action::Slice
        }
        SGI => {
            // The CPU may already be executing an unopposed task when
            // the other CPU publishes a new competitor.
            if user {
                competing();
            }
            record(5);
            Action::Return
        }
        1020..=1023 => {
            record(6);
            return Action::Return;
        }
        _ => finish(0xbada),
    };
    // SAFETY: source is inactive; EOImode=0 also deactivates the PPI.
    unsafe { asm!("msr ICC_EOIR1_EL1, {}", "isb", in(reg) id, options(nostack)) }
    action
}
