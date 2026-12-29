// SPDX-License-Identifier: GPL-3.0-or-later
//! Absolute TSC deadlines with lazy reprogramming and optional x2APIC / TSC-deadline mode.
//! Capability bits in monitor-supplied HEADER word 110:
//!   bit 1 (2): x2APIC MSR interface available
//!   bit 2 (4): IA32_TSC_DEADLINE (MSR 0x6e0) timer mode available
use super::{
    session::{self, CPUS},
    DIRECT,
};
use core::{
    arch::asm,
    sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed},
};

const APIC: u64 = DIRECT + 0x110000;
const MSR_IA32_APIC_BASE: u32 = 0x1b;
const MSR_IA32_TSC_DEADLINE: u32 = 0x6e0;
const MSR_X2APIC_ID: u32 = 0x802;
const MSR_X2APIC_EOI: u32 = 0x80b;
const MSR_X2APIC_SVR: u32 = 0x80f;
#[cfg(session_scatter_probe)]
const MSR_X2APIC_ISR2: u32 = 0x812;
const MSR_X2APIC_ICR: u32 = 0x830;
const MSR_X2APIC_LVT_TIMER: u32 = 0x832;
const MSR_X2APIC_INIT_COUNT: u32 = 0x838;
const MSR_X2APIC_DIV_CONF: u32 = 0x83e;

static USE_X2APIC: AtomicBool = AtomicBool::new(false);
static USE_TSC_DEADLINE: AtomicBool = AtomicBool::new(false);

fn write(reg: u64, n: u32) {
    // SAFETY: supervisor-only uncached local APIC page.
    unsafe { ((APIC + reg) as *mut u32).write_volatile(n) }
}
#[inline(always)]
fn wrmsr(msr: u32, value: u64) {
    // SAFETY: validated x2APIC / TSC-deadline MSRs in CPL0.
    unsafe {
        asm!(
            "wrmsr",
            in("ecx") msr,
            in("eax") value as u32,
            in("edx") (value >> 32) as u32,
            options(nostack),
        )
    }
}
#[inline(always)]
fn rdmsr(msr: u32) -> u64 {
    let (lo, hi): (u32, u32);
    // SAFETY: validated APIC MSRs in CPL0.
    unsafe { asm!("rdmsr", in("ecx") msr, out("eax") lo, out("edx") hi, options(nostack)) }
    (u64::from(hi) << 32) | u64::from(lo)
}

// Capture hardware APIC IDs before the common online rendezvous.
// Neither KVM nor WHPX needs to deliver scheduler events on our behalf.
static DESTINATION: [AtomicU32; CPUS] = [const { AtomicU32::new(0) }; CPUS];
// Cache the last ICR-high destination programmed on each CPU so repeated IPIs
// to the same target skip the 0x310 xAPIC MMIO trap (unused in x2APIC mode).
static LAST_DEST: [AtomicU32; CPUS] = [const { AtomicU32::new(u32::MAX) }; CPUS];
// Actual hardware timer deadline currently ticking on each CPU (0 = stopped).
// Decoupled from `session::local().timer` (desired deadline) so `arm(0)` on
// slice exit can skip hardware disarm traps and reprogram lazily.
static ARMED: [AtomicU64; CPUS] = [const { AtomicU64::new(0) }; CPUS];

pub fn interrupt(cpu: usize) {
    // Only this vCPU programs its ICR, with local interrupts masked.
    // Both supported virtual local APICs accept the ICR write synchronously.
    let dest = DESTINATION[cpu].load(Relaxed);
    if USE_X2APIC.load(Relaxed) {
        wrmsr(MSR_X2APIC_ICR, (u64::from(dest) << 32) | 0x4000 | 65);
        return;
    }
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
    unsafe { asm!("out 0xfa, eax", in("eax") 1u32, in("rdi") window, options(nostack)) }
}
#[inline(never)]
pub fn release_ram() {
    // SAFETY: a physical grant request made with the supervisor CPU stopped.
    unsafe { asm!("out 0xfb, eax", in("eax") 1u32, options(nostack)) }
}
pub fn notify_disk() {
    // SAFETY: this board reserves the port for a synchronous device exit.
    unsafe { asm!("out 0xf8, eax", in("eax") 1u32, options(nostack)) }
}
pub fn notify_console() {
    // SAFETY: write-only board doorbell for the shared console.
    unsafe { asm!("out 0xf9,eax", in("eax") 1u32, options(nostack)) }
}
pub fn notify_net(queue: u16) {
    let port = if queue < 2 {
        0xe0 + 4 * queue
    } else {
        0x1000 + 4 * (queue - 2)
    };
    // SAFETY: board-owned 32-bit queue doorbells, outside user I/O access.
    unsafe { asm!("out dx, eax", in("dx") port, in("eax") 0u32, options(nostack)) }
}
pub fn offline() -> ! {
    crate::arch::kernel_map::park();
    let result = 0x41500000 | session::trames_guest_cpu() as u32;
    // SAFETY: terminal peer acknowledgement after retiring the local bank.
    unsafe { asm!("out 0xf4, eax", "ud2", in("eax") result, options(noreturn)) }
}
pub fn init() {
    let caps = super::session::word(110);
    let x2apic = (caps & 2) != 0;
    let tsc_dl = (caps & 4) != 0;
    let cpu = session::trames_guest_cpu();
    if cpu == 0 {
        USE_X2APIC.store(x2apic, Relaxed);
        USE_TSC_DEADLINE.store(tsc_dl, Relaxed);
    }
    if x2apic {
        let base = rdmsr(MSR_IA32_APIC_BASE);
        if base & 0xc00 != 0xc00 {
            wrmsr(MSR_IA32_APIC_BASE, base | 0xc00);
        }
        if CPUS > 1 {
            DESTINATION[cpu].store(rdmsr(MSR_X2APIC_ID) as u32, Relaxed);
        }
        wrmsr(MSR_X2APIC_SVR, 0x1ff);
        if tsc_dl {
            wrmsr(MSR_X2APIC_LVT_TIMER, 0x40000 | 64);
            // SAFETY: serialize LVT Timer mode switch before any TSC_DEADLINE write.
            unsafe { asm!("mfence", options(nostack)) };
        } else {
            wrmsr(MSR_X2APIC_DIV_CONF, 0xb);
            wrmsr(MSR_X2APIC_LVT_TIMER, 64);
        }
    } else {
        if CPUS > 1 {
            // SAFETY: local APIC ID is in the high byte of the read-only ID register.
            let id = unsafe { ((APIC + 0x20) as *const u32).read_volatile() };
            DESTINATION[cpu].store(id & 0xff00_0000, Relaxed);
        }
        write(0xf0, 0x1ff);
        if tsc_dl {
            write(0x320, 0x40000 | 64);
            // SAFETY: serialize LVT Timer mode switch before any TSC_DEADLINE write.
            unsafe { asm!("mfence", options(nostack)) };
        } else {
            write(0x3e0, 0xb);
            write(0x320, 64);
        }
    }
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

fn program_hw(cpu: usize, at: u64) {
    if at == 0 {
        super::session::exit_timer_cancel();
    } else {
        super::session::exit_timer_write();
    }
    if USE_TSC_DEADLINE.load(Relaxed) {
        wrmsr(MSR_IA32_TSC_DEADLINE, at);
    } else {
        let ticks = if at == 0 {
            0
        } else {
            let delta = u128::from(at.saturating_sub(counter()));
            (delta * u128::from(super::session::word(12)))
                .div_ceil(u128::from(frequency()))
                .clamp(1, u32::MAX.into()) as u32
        };
        if USE_X2APIC.load(Relaxed) {
            wrmsr(MSR_X2APIC_INIT_COUNT, u64::from(ticks));
        } else {
            write(0x380, ticks);
        }
    }
    ARMED[cpu].store(at, Relaxed);
}

fn lazy_slack_ticks() -> u64 {
    // Allow keeping an existing hardware deadline up to 1 fair quantum early
    // to avoid a write on rapid task switches; longer sleeps reprogram cleanly.
    ((u128::from(frequency()) * u128::from(trames_kernel::placement::FAIR_QUANTUM_NS))
        / 1_000_000_000) as u64
}

pub fn arm(at: u64) {
    let cpu = session::trames_guest_cpu();
    super::session::local().timer.store(at, Relaxed);
    if at == 0 {
        // Lazy disarm: leave any in-flight hardware deadline ticking rather
        // than taking an immediate APIC trap. Stale expirations are filtered
        // in handle_user_timer() / sleep().
        return;
    }
    let hw = ARMED[cpu].load(Relaxed);
    if hw != 0 && hw <= at && at.saturating_sub(hw) <= lazy_slack_ticks() {
        return;
    }
    program_hw(cpu, at);
}

pub fn acknowledge() {
    super::session::exit_eoi();
    if USE_X2APIC.load(Relaxed) {
        wrmsr(MSR_X2APIC_EOI, 0);
    } else {
        write(0xb0, 0);
    }
}

/// Handle a vector-64 timer interrupt delivered in user mode.
/// Returns `true` for a genuine deadline expiration, or `false` if the
/// hardware interrupt was a lazy-disarm leftover (reprogrammed if needed).
pub fn handle_user_timer() -> bool {
    let cpu = session::trames_guest_cpu();
    ARMED[cpu].store(0, Relaxed);
    acknowledge();
    let desired = super::session::local().timer.load(Relaxed);
    if desired == 0 {
        super::session::exit_timer_stale();
        return false;
    }
    if counter() < desired {
        super::session::exit_timer_stale();
        program_hw(cpu, desired);
        return false;
    }
    super::session::local().timer.store(0, Relaxed);
    super::session::exit_timer_fire();
    true
}

unsafe extern "C" {
    fn idle_wait() -> u32;
}

pub fn sleep(at: u64) {
    let cpu = session::trames_guest_cpu();
    if at == 0 {
        super::session::local().timer.store(0, Relaxed);
        // Before indefinite HLT, disarm any leftover hardware timer so an
        // idle vCPU is not woken needlessly. Under tickless-alone, ARMED is
        // usually already 0 so this rarely traps.
        if ARMED[cpu].load(Relaxed) != 0 {
            program_hw(cpu, 0);
        }
    } else {
        arm(at);
    }
    let previous = crate::arch::kernel_map::park();
    loop {
        #[cfg(session_exit_probe)]
        let start = counter();
        // Clear the per-CPU idle-vector bitmask in the GS bank (offset 224)
        // and execute STI; HLT; CLI on the permanently mapped per-CPU idle
        // stack so interrupt frame pushes never fault on an on-demand task
        // stack page boundary. Collect which vector(s) woke us without
        // trapping to read xAPIC ISR (0x120).
        // SAFETY: STI's interrupt shadow covers HLT. Vectors 64/65/66 set bits
        // 0/1/2 in gs:[224] on the permanent per-CPU idle stack and return via
        // IRETQ to CLI, after which idle_wait restores the caller's task stack.
        let fired = unsafe { idle_wait() };
        #[cfg(session_exit_probe)]
        super::session::exit_idle_ticks(counter().saturating_sub(start));
        for _ in 0..fired.count_ones() {
            acknowledge();
        }
        if fired & 1 != 0 {
            ARMED[cpu].store(0, Relaxed);
        }
        // Filter stale or early lazy timer wakes without leaving HLT unless
        // an IPI/device also arrived or the requested deadline actually elapsed.
        if fired == 1 {
            if at == 0 {
                super::session::exit_timer_stale();
                continue;
            }
            if counter() < at {
                super::session::exit_timer_stale();
                program_hw(cpu, at);
                continue;
            }
            super::session::exit_timer_fire();
            super::session::local().timer.store(0, Relaxed);
            break;
        }
        if fired & 1 != 0 {
            super::session::exit_timer_fire();
        }
        if fired & 2 != 0 {
            super::session::exit_ipi_recv();
        }
        // Peer IPI or device beat an armed deadline: keep the hardware timer
        // lazily armed (zero disarm trap) and clear only the logical deadline.
        super::session::local().timer.store(0, Relaxed);
        // The device completion may touch a freshly reused supervisor alias.
        // Rejoin the kernel mapping epoch before accessing any such object.
        crate::arch::kernel_map::resume(previous);
        if session::devices_enabled() && (fired & 4 != 0) {
            session::device_interrupt();
        }
        return;
    }
    crate::arch::kernel_map::resume(previous);
}

#[cfg(session_scatter_probe)]
pub(crate) fn probe_idle_stack_boundary(base: usize, bytes: usize, resident: impl Fn(usize) -> bool) {
    let cpu = session::trames_guest_cpu();
    let isr = || {
        if USE_X2APIC.load(Relaxed) {
            rdmsr(MSR_X2APIC_ISR2) as u32
        } else {
            // SAFETY: supervisor-only uncached local APIC ISR register for vectors 64..95.
            unsafe { ((APIC + 0x120) as *const u32).read_volatile() }
        }
    };
    let top_page = base + bytes - 4096;
    assert!(resident(top_page));
    assert!(!resident(top_page - 4096));
    // Test 48 bytes (fits 40B frame), 32 bytes (crosses page boundary, matching
    // the WHPX watchdog capture), and 8 bytes (exact CALL return slot above an
    // unmapped page) repeatedly to verify APIC ISR never wedges.
    for offset in [48usize, 32, 8, 32] {
        let stack = top_page + offset;
        assert_eq!(isr(), 0);
        interrupt(cpu);
        let fired: u32;
        // SAFETY: `stack` lies inside the resident top page of our private test
        // task stack with >= 8 bytes available for `call idle_wait`. `idle_wait`
        // switches to the permanently mapped per-CPU idle stack before STI/HLT,
        // so the unmapped lower page is never touched and `r12` is callee-saved.
        unsafe {
            asm!(
                "mov r12, rsp",
                "mov rsp, {top}",
                "call {idle_wait}",
                "mov rsp, r12",
                top = in(reg) stack,
                idle_wait = sym idle_wait,
                out("eax") fired,
                out("r12") _,
                clobber_abi("C"),
            );
        }
        assert_eq!(fired, 2, "missed vector 65 at page offset {offset}");
        assert_eq!(isr(), 2, "unexpected APIC ISR at page offset {offset}");
        acknowledge();
        assert_eq!(isr(), 0, "APIC ISR remained set after EOI at offset {offset}");
        assert!(
            !resident(top_page - 4096),
            "idle_wait faulted in unmapped task stack page at offset {offset}"
        );
    }
}
