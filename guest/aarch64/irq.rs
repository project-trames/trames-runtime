// SPDX-License-Identifier: GPL-3.0-or-later
//! EL1 virtual timer and GICv3 CPU interface. Exceptions from EL0 arrive
//! with IRQs masked. Neither an object guard nor a syscall is preempted.
use super::{finish, memory, schedule::Action, smp};
use core::arch::asm;
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};
use trames_kernel::placement::FAIR_QUANTUM_NS;

const DIST: usize = 0x28000000;
pub(super) const REDIST: usize = 0x2a000000;
const RECALL: u64 = 32;
const STORE: u64 = 35;
const TTY: u64 = 36;
const NETWORK: u64 = 37;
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
        let previous = report(1).read();
        assert!(previous == 0 || previous == hz);
        report(0).write(ticks);
        report(1).write(hz);
    }
    if smp::cpu() == 0 {
        write(DIST, 0x12);
        wait_clear(DIST, 1 << 31);
        // SAFETY: optional edge-triggered SPI, routed by Aff0. The
        // provider sends only after both CPUs have entered the guest.
        unsafe {
            if super::exec::enabled() {
                // Edge-triggered SPI 35 (disk) and optional 36 (console), 37 (streams).
                let tty = super::files::interactive();
                let net = super::files::forwarding();
                let lines = 8 | (u32::from(tty) << 4) | (u32::from(net) << 5);
                write(DIST + 0x84, lines);
                if tty || net {
                    write(DIST + 0x424, 0x80808080);
                    ((DIST + 0x6120) as *mut u64).write_volatile(0);
                }
                write(DIST + 0x420, 0x80808080);
                if net {
                    ((DIST + 0x6128) as *mut u64).write_volatile(0);
                }
                write(
                    DIST + 0xc08,
                    0x80 | (u32::from(tty) << 9) | (u32::from(net) << 11),
                );
                ((DIST + 0x6118) as *mut u64).write_volatile(0);
                write(DIST + 0x104, lines);
                wait_clear(DIST, 1 << 31);
            } else if (0x11f020 as *const u64).read() == 1 {
                let target = (0x11f030 as *const u64).read();
                assert!(target < n as u64);
                // SPI 32 carries recalls, 33 and 34 request a safe
                // checkpoint on each CPU. Give the latter lower priority.
                write(DIST + 0x84, 7);
                write(DIST + 0x420, 0x80a0a080);
                write(DIST + 0xc08, 0x2a);
                ((DIST + 0x6100) as *mut u64).write_volatile(target);
                ((DIST + 0x6108) as *mut u64).write_volatile(0);
                ((DIST + 0x6110) as *mut u64).write_volatile(1);
                write(DIST + 0x104, 7);
                wait_clear(DIST, 1 << 31);
            }
        }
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

// Only the local CPU updates its deadlines. IRQs are masked at EL1.
// A memory recall must neither postpone a slice nor switch tasks early.
#[repr(align(128))]
struct Deadlines {
    slice: AtomicU64,
    memory: AtomicU64,
    task: AtomicU64,
    interval: AtomicU64,
}
static CLOCK: [Deadlines; 2] = [const {
    Deadlines {
        slice: AtomicU64::new(0),
        memory: AtomicU64::new(0),
        task: AtomicU64::new(0),
        interval: AtomicU64::new(0),
    }
}; 2];

pub fn ticks() -> u64 {
    let value;
    // SAFETY: synchronized read of the Guest virtual counter.
    unsafe { asm!("isb", "mrs {}, cntvct_el0", out(reg) value, options(nostack)) }
    value
}

pub fn hz() -> u64 {
    // SAFETY: constant after local GIC initialization.
    unsafe { report(1).read() }
}

fn program(cpu: usize) {
    let slice = CLOCK[cpu].slice.load(Relaxed);
    let recall = CLOCK[cpu].memory.load(Relaxed);
    let task = CLOCK[cpu].task.load(Relaxed);
    let next = [slice, recall, task, CLOCK[cpu].interval.load(Relaxed)]
        .into_iter()
        .filter(|&at| at != 0)
        .min()
        .unwrap_or(0);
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

pub fn interval_deadline(due: u64) {
    let clock = &CLOCK[0].interval;
    if clock.load(Relaxed) != due {
        clock.store(due, Relaxed);
        program(0);
    }
}

pub fn task_deadline(due: u64) {
    let cpu = smp::cpu();
    CLOCK[cpu].task.store(due, Relaxed);
    program(cpu);
}

pub fn memory_deadline(due: u64) {
    let cpu = smp::cpu();
    CLOCK[cpu].memory.store(due, Relaxed);
    program(cpu);
}

pub fn competing() {
    competing_for(FAIR_QUANTUM_NS)
}

pub fn competing_for(ns: u64) {
    if cores() == 0 {
        return;
    }
    assert!(!smp::pin().disabled());
    let cpu = smp::cpu();
    if CLOCK[cpu].slice.load(Relaxed) != 0 {
        return;
    }
    // SAFETY: constant after local GIC initialization.
    let quantum = if ns == FAIR_QUANTUM_NS {
        unsafe { report(0).read() }
    } else {
        (hz() * ns).div_ceil(1_000_000_000)
    };
    CLOCK[cpu].slice.store(ticks() + quantum, Relaxed);
    program(cpu);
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
        let cpu = smp::cpu();
        CLOCK[cpu].slice.store(0, Relaxed);
        program(cpu);
    }
}

pub fn enabled() -> bool {
    cores() != 0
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
    wait(true);
}

fn wait(idle: bool) {
    assert!(enabled() && !smp::pin().disabled());
    stop();
    record(7);
    // SAFETY: PSTATE.I stays set. A pending enabled interrupt wakes WFI
    // even if sent between publishing idle and entering this instruction.
    // A stale PPI or unrelated wake simply rechecks the run queue.
    unsafe { asm!("dsb sy", "wfi", "isb", options(nostack)) }
    if acknowledge(false, idle) == Action::Freeze {
        assert!(idle);
        super::schedule::freeze_idle();
    }
}

// An outstanding physical grant is completed by the peer. Preserve
// the absolute deadline across WFI, including an already expired slice.
pub fn wait_for_memory() {
    let cpu = smp::cpu();
    let deadline = CLOCK[cpu].slice.load(Relaxed);
    // SAFETY: this WFI is inside a fault, unlike scheduler idle.
    // Defer checkpoint SPIs until the fault has unwound. SGI, recall
    // and timer interrupts remain enabled in the CPU interface.
    unsafe {
        asm!("msr ICC_PMR_EL1, {}", "isb", in(reg) 0xa0u64, options(nostack));
        wait(false);
        asm!("msr ICC_PMR_EL1, {}", "isb", in(reg) 255u64, options(nostack));
    }
    if deadline != 0 {
        CLOCK[cpu].slice.store(deadline, Relaxed);
        program(cpu);
    } else {
        // A coalesced reschedule SGI may also have been consumed.
        competing();
    }
}

pub fn resume_clock() {
    program(smp::cpu());
}

pub fn rotation() {
    record(4);
}

pub fn rotations() -> u64 {
    // SAFETY: per-CPU counter, no concurrent writers.
    unsafe { report(4).read_volatile() }
}

#[no_mangle]
extern "C" fn dispatch_irq() -> Action {
    super::interval::enter();
    acknowledge(true, false)
}

fn acknowledge(user: bool, idle: bool) -> Action {
    assert!(cores() != 0 && !smp::pin().disabled());
    let id: u64;
    // SAFETY: read the Group 1 acknowledge register exactly once.
    unsafe { asm!("mrs {}, ICC_IAR1_EL1", out(reg) id, options(nostack)) }
    let mut expired = false;
    let mut task_due = false;
    let mut interval_due = false;
    let action = match id {
        TIMER => {
            let cpu = smp::cpu();
            let now = ticks();
            let slice = CLOCK[cpu].slice.load(Relaxed);
            let due = CLOCK[cpu].memory.load(Relaxed);
            expired = due != 0 && now >= due;
            if expired {
                CLOCK[cpu].memory.store(0, Relaxed);
            }
            let interval = CLOCK[cpu].interval.load(Relaxed);
            interval_due = (user || idle) && interval != 0 && now >= interval;
            if interval_due {
                CLOCK[cpu].interval.store(0, Relaxed);
            }
            let alarm = CLOCK[cpu].task.load(Relaxed);
            task_due = alarm != 0 && now >= alarm;
            if task_due {
                CLOCK[cpu].task.store(0, Relaxed);
            }
            let rotate = slice != 0 && now >= slice;
            if rotate {
                CLOCK[cpu].slice.store(0, Relaxed);
            }
            program(cpu);
            record(3);
            if rotate {
                Action::Slice
            } else {
                Action::Return
            }
        }
        RECALL => Action::Return,
        NETWORK if super::exec::enabled() && super::files::forwarding() => Action::Return,
        TTY if super::files::interactive() => Action::Return,
        STORE if super::exec::enabled() => Action::Return,
        33 | 34 if id == 33 + smp::cpu() as u64 => Action::Freeze,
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
    // No active GIC interrupt, preemption pin or scheduler guard may
    // span an external return. The memory owner rechecks under SPACE.
    if id == TTY || id == NETWORK {
        if id == TTY {
            super::files::receive();
        } else {
            super::files::network_event();
        }
        if user {
            return if super::process::interruptible() {
                Action::Deliver
            } else {
                Action::Slice
            };
        }
    } else if id == STORE {
        if super::schedule::complete_io() && user {
            return Action::Slice;
        }
    } else if id == RECALL {
        memory::recall(user);
    } else if expired {
        memory::expire();
    }
    if interval_due {
        super::interval::expire();
    }
    let wake = task_due && super::schedule::expire();
    if interval_due && user && super::process::interruptible() {
        competing();
        return Action::Deliver;
    }
    if (wake || interval_due) && user {
        return Action::Slice;
    }
    action
}
