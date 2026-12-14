// SPDX-License-Identifier: GPL-3.0-or-later
//! Two processors share only the SMP handoff and immutable boot data.
//! The boot CPU remains the exclusive owner of the user execution profile.
use super::{finish, PREEMPT};
use core::{
    arch::asm,
    sync::atomic::{AtomicU32, Ordering::Relaxed},
};
use trames_kernel::sync::guest::{Idle, Preemption, SpinLock};

#[repr(align(64))]
struct Local {
    idle: Idle,
    apic: AtomicU32,
    kicks: AtomicU32,
    halts: AtomicU32,
}
static CPUS: [Local; 2] = [const {
    Local {
        idle: Idle::new(),
        apic: AtomicU32::new(0),
        kicks: AtomicU32::new(0),
        halts: AtomicU32::new(0),
    }
}; 2];
static SECONDARY: Preemption = Preemption::new();
static TURN: SpinLock<u64> = SpinLock::new(0);

fn rounds() -> u64 {
    // SAFETY: the immutable boot record is shared between CPUs.
    unsafe { (0x11f048 as *const u64).read() }
}

fn kick(cpu: usize) {
    let target = &CPUS[1 - cpu];
    if target.idle.notify() {
        let local = &CPUS[cpu];
        local.kicks.store(local.kicks.load(Relaxed) + 1, Relaxed);
        // SAFETY: supervisor-only UC xAPIC, physical destination. Only
        // this CPU writes its ICR, with local interrupts masked. Each
        // successive request follows the peer's acknowledgment.
        unsafe {
            (0x5310 as *mut u32).write_volatile(target.apic.load(Relaxed));
            (0x5300 as *mut u32).write_volatile(0x4000 | 65);
        }
    }
}

fn wait(cpu: usize) {
    let local = &CPUS[cpu];
    while !local.idle.wait(|| {
        local.halts.store(local.halts.load(Relaxed) + 1, Relaxed);
        // SAFETY: IF clear, no live guards. The IPI gate uses IST1 and
        // restores the interrupted GPRs and flags. No FP is used there.
        unsafe { asm!("sti", "hlt", "cli", options(nostack)) }
    }) {}
}

fn advance(cpu: usize, expected: u64) {
    let pin = if cpu == 0 { &PREEMPT } else { &SECONDARY };
    let mut turn = TURN.try_lock(pin, 0).unwrap();
    assert!(pin.disabled() && *turn == expected);
    *turn += 1;
}

fn report(cpu: usize, count: u64) {
    let local = &CPUS[cpu];
    let (irq, top, index): (u64, u64, u64);
    // SAFETY: IF clear. Each CPU owns its own GS block and output row.
    unsafe {
        asm!("mov {}, gs:[40]", "mov {}, gs:[0]", "mov {}, gs:[56]",
            out(reg) irq, out(reg) top, out(reg) index, options(nostack, preserves_flags));
        assert!(index == cpu as u64);
        (0xa100 as *mut [u64; 6]).add(cpu).write_volatile([
            top,
            (local.apic.load(Relaxed) >> 24) as u64,
            count,
            local.kicks.load(Relaxed) as u64,
            irq,
            local.halts.load(Relaxed) as u64,
        ]);
    }
}

#[no_mangle]
extern "C" fn start_cpu(cpu: usize) {
    let n = rounds();
    if n == 0 {
        assert!(cpu == 0);
        return;
    }
    assert!(cpu < 2 && n <= 65536);
    // SAFETY: xAPIC enabled locally. Idle publication precedes the
    // sender's first use of this ID, even if the peer boots much later.
    let id = unsafe { (0x5020 as *const u32).read_volatile() } & 0xff00_0000;
    CPUS[cpu].apic.store(id, Relaxed);
    if cpu == 0 {
        for i in 0..n {
            advance(cpu, 2 * i);
            kick(cpu);
            wait(cpu);
        }
        assert!(*TURN.try_lock(&PREEMPT, 0).unwrap() == 2 * n);
        return;
    }
    for i in 0..n {
        wait(cpu);
        advance(cpu, 2 * i + 1);
        kick(cpu);
    }
    // Remain parked while the boot CPU owns the heap and user mapping.
    wait(cpu);
    report(cpu, n);
    finish(0x4d350100)
}

pub fn shutdown() {
    let n = rounds();
    if n != 0 {
        kick(0);
        report(0, n);
    }
}
