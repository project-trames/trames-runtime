// SPDX-License-Identifier: GPL-3.0-or-later
//! The secondary executes one borrowed task at a time. Only the boot
//! CPU mutates the run queue, anonymous mappings and blocking objects.
use super::{anonymous, finish, schedule, PREEMPT};
use core::{
    arch::asm,
    sync::atomic::{
        AtomicBool, AtomicU32,
        Ordering::{Acquire, Relaxed, Release},
    },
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

pub fn secondary() -> bool {
    let index: usize;
    // SAFETY: kernel GS is installed before all scheduler entries.
    unsafe { asm!("mov {}, gs:[56]", out(reg) index, options(nostack, preserves_flags, readonly)) }
    index != 0
}

pub fn enabled() -> bool {
    rounds() != 0 && !super::image::probe()
}

fn interrupt(cpu: usize, vector: u32) {
    // SAFETY: supervisor-only UC xAPIC, physical destination. Only
    // this CPU writes its ICR, with local interrupts masked.
    unsafe {
        (0x5310 as *mut u32).write_volatile(CPUS[1 - cpu].apic.load(Relaxed));
        (0x5300 as *mut u32).write_volatile(0x4000 | vector);
    }
}

fn kick(cpu: usize) {
    let target = &CPUS[1 - cpu];
    if target.idle.notify() {
        let local = &CPUS[cpu];
        local.kicks.store(local.kicks.load(Relaxed) + 1, Relaxed);
        interrupt(cpu, 65);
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
    // Check the boundary between the TSS and the scheduler word before
    // enabling interrupts or entering user mode on either processor.
    // SAFETY: kernel GS points to a resident CPU block.
    let layout: u64;
    unsafe {
        asm!("mov {}, gs:[246]", out(reg) layout, options(nostack, preserves_flags, readonly))
    }
    assert!(layout == 104 | (1 << 16));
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
}

pub fn shutdown() {
    let n = rounds();
    if n != 0 {
        if schedule::remote_active() {
            // Break even a user loop without syscalls. The local check
            // and STI/HLT run with IF clear until the atomic sleep.
            STOPPING.store(true, Release);
            interrupt(0, 66);
            while !returned() {
                super::quantum::halt();
            }
        }
        submit(Request::Stop);
        report(0, n);
    }
}

enum Request {
    Run(schedule::Key),
    Read {
        base: u64,
        pages: usize,
        generation: u64,
    },
    Invalidate {
        base: u64,
        pages: usize,
    },
    Stop,
}

// One owner of the page tables, one remote reader. Only one transaction
// can be outstanding. The lock never spans an IPI, page access or halt.
static REQUEST: SpinLock<Option<Request>> = SpinLock::new(None);

fn submit(request: Request) {
    let mut slot = REQUEST.try_lock(&PREEMPT, 0).unwrap();
    assert!(slot.is_none());
    *slot = Some(request);
    drop(slot);
    kick(0);
}

pub fn invalidate(base: u64, pages: usize) {
    submit(Request::Invalidate { base, pages });
    wait(0);
}

// One outstanding loan. The boot CPU owns its key until acquire of
// RETURNED. No completion can cross the next publication of Request::Run.
static STOPPING: AtomicBool = AtomicBool::new(false);
static RETURNED: AtomicBool = AtomicBool::new(false);
static STARTS: AtomicU32 = AtomicU32::new(0);
static CALLS: AtomicU32 = AtomicU32::new(0);
static FAULTS: AtomicU32 = AtomicU32::new(0);
static HOT: AtomicU32 = AtomicU32::new(0);

pub fn launch(key: schedule::Key) {
    RETURNED.store(false, Relaxed);
    submit(Request::Run(key));
}

pub fn returned() -> bool {
    RETURNED.load(Acquire)
}

pub fn hot_call() {
    HOT.store(HOT.load(Relaxed) + 1, Relaxed);
}

pub fn complete(action: schedule::Action) {
    let counter = match action {
        schedule::Action::Forward => Some(&CALLS),
        schedule::Action::Fault => Some(&FAULTS),
        schedule::Action::Yield => None,
        _ => unreachable!(),
    };
    if let Some(c) = counter {
        c.store(c.load(Relaxed) + 1, Relaxed);
    }
    RETURNED.store(true, Release);
    // The boot CPU may be running a user loop with no timer armed.
    interrupt(1, 66);
}

pub fn service() -> schedule::Key {
    // All translation exercises finish before the first user task.
    let (mut reads, mut batches, mut invalidated) = (0u64, 0u64, 0u64);
    loop {
        wait(1);
        let request = REQUEST.try_lock(&SECONDARY, 0).unwrap().take().unwrap();
        match request {
            Request::Run(key) => {
                // The stop IPI can wake our idle HLT before we consume
                // Run. From this check through IRET interrupts are masked.
                if STOPPING.load(Acquire) {
                    complete(schedule::Action::Yield);
                    continue;
                }
                if STARTS.load(Relaxed) == 0 {
                    // SAFETY: switch to the pinned low 2 MiB only. The
                    // non-PCID CR3 write flushes all earlier translations,
                    // including any loans used by the boot test.
                    unsafe {
                        (0xa180 as *mut [u64; 3]).write_volatile([reads, batches, invalidated]);
                        asm!("mov cr3, {}", in(reg) 0xb000u64, options(nostack, preserves_flags));
                    }
                }
                STARTS.store(STARTS.load(Relaxed) + 1, Relaxed);
                return key;
            }
            Request::Read {
                base,
                pages,
                generation,
            } => {
                for i in 0..pages {
                    let address = base + i as u64 * 4096;
                    // SAFETY: the owner has published all leaves and will
                    // not modify them until the acknowledgment.
                    let observed = unsafe { (address as *const u64).read_volatile() };
                    assert!(observed == generation << 32 | i as u64);
                    reads += 1;
                }
            }
            Request::Invalidate { base, pages } => {
                for i in 0..pages {
                    let address = base + i as u64 * 4096;
                    // SAFETY: CPL0, shared address space, no PCID. The
                    // sender cannot recycle any frame before the release.
                    unsafe {
                        asm!("invlpg [{}]", in(reg) address, options(nostack, preserves_flags))
                    }
                    invalidated += 1;
                }
                batches += 1;
            }
            Request::Stop => break,
        }
        kick(1);
    }
    // SAFETY: the host reads the secondary's supervisor row after join.
    unsafe {
        if STARTS.load(Relaxed) == 0 {
            (0xa180 as *mut [u64; 3]).write_volatile([reads, batches, invalidated]);
        }
        (0xa1a0 as *mut [u32; 4]).write_volatile([
            STARTS.load(Relaxed),
            HOT.load(Relaxed),
            CALLS.load(Relaxed),
            FAULTS.load(Relaxed),
        ]);
    }
    report(1, rounds());
    finish(0x4d350100)
}

// Opt-in boot test. Use the same anonymous entry and pool as normal ELF
// programs. Releasing in ascending order and reclaiming LIFO swaps the
// physical backing on each round, exposing stale remote translations.
pub fn exercise_translations() {
    use trames_execution::memory::Access;
    // SAFETY: the supervisor boot record is immutable.
    let (cycles, pages) = unsafe {
        (
            (0x11f050 as *const u64).read(),
            (0x11f058 as *const usize).read(),
        )
    };
    if cycles == 0 {
        return;
    }
    assert!(rounds() != 0 && cycles <= 4096 && (1..=512).contains(&pages));
    let bytes = pages as u64 * 4096;
    let base = anonymous::syscall(9, [0, bytes, 3, 0x22, u64::MAX, 0]).unwrap();
    for generation in 1..=cycles {
        for i in 0..pages {
            let address = base + i as u64 * 4096;
            assert!(anonymous::admit(address, Access::Write, None));
            // SAFETY: each newly admitted private page belongs exclusively
            // to this CPU until the read request is published.
            unsafe {
                assert!((address as *const u64).read_volatile() == 0);
                (address as *mut u64).write_volatile(generation << 32 | i as u64);
            }
        }
        anonymous::lend(base, pages);
        submit(Request::Read {
            base,
            pages,
            generation,
        });
        wait(0);
        match generation % 4 {
            0 => {
                anonymous::syscall(11, [base, bytes, 0, 0, 0, 0]).unwrap();
                assert!(
                    anonymous::syscall(9, [base, bytes, 3, 0x100022, u64::MAX, 0]).unwrap() == base
                );
            }
            1 => {
                anonymous::syscall(28, [base, bytes, 4, 0, 0, 0]).unwrap();
            }
            2 => {
                assert!(
                    anonymous::syscall(9, [base, bytes, 3, 0x32, u64::MAX, 0]).unwrap() == base
                );
            }
            _ => {
                anonymous::syscall(10, [base, bytes, 0, 0, 0, 0]).unwrap();
                anonymous::syscall(10, [base, bytes, 3, 0, 0, 0]).unwrap();
                anonymous::syscall(28, [base, bytes, 4, 0, 0, 0]).unwrap();
            }
        }
    }
    anonymous::syscall(11, [base, bytes, 0, 0, 0, 0]).unwrap();
}
