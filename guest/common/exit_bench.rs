// SPDX-License-Identifier: GPL-3.0-or-later
//! P0a microbenchmark for implicit VM exit operations (timer, IPI, EOI, TLB, MSR).
//! Compiled only under `--cfg session_exit_bench`.
use super::{arena, finish, report_cpu, time, trames_guest_cpu, CPUS, DIRECT, HEADER};
use alloc::string::String;
use core::{
    fmt::Write,
    sync::atomic::{
        AtomicU32, AtomicUsize,
        Ordering::{AcqRel, Acquire, Release},
    },
};

static READY: AtomicUsize = AtomicUsize::new(1);
static PHASE: AtomicU32 = AtomicU32::new(0);
static TURN: AtomicU32 = AtomicU32::new(0);

const PINGPONG_ITERS: u32 = 500;

fn ticks_to_ns_x10(ticks: u64, ops: u64, freq: u64) -> (u64, u64) {
    let total_ns_x10 = (ticks as u128 * 10_000_000_000) / (freq.max(1) as u128 * ops.max(1) as u128);
    ((total_ns_x10 / 10) as u64, (total_ns_x10 % 10) as u64)
}

fn record(out: &mut String, name: &str, ticks: u64, ops: u64, freq: u64) {
    let (ns, frac) = ticks_to_ns_x10(ticks, ops, freq);
    let _ = writeln!(out, "BENCH {name} ops={ops} ticks={ticks} ns_per_op={ns}.{frac}");
}

pub(super) fn secondary() {
    let cpu = trames_guest_cpu();
    READY.fetch_add(1, AcqRel);
    if cpu == 1 {
        while PHASE.load(Acquire) == 0 {
            core::hint::spin_loop();
        }
        // Participate in cross-CPU WFI/HLT <-> IPI ping-pong with CPU 0.
        for round in 1..=PINGPONG_ITERS {
            while TURN.load(Acquire) != round * 2 - 1 {
                time::sleep(0);
            }
            TURN.store(round * 2, Release);
            time::interrupt(0);
        }
    }
    while PHASE.load(Acquire) < 2 {
        time::sleep(0);
    }
    // SAFETY: no session tasks ran; retire cleanly for monitor join.
    unsafe { trames_shared::local::retire() };
    report_cpu();
    time::offline()
}

pub(super) fn primary() {
    if CPUS > 1 {
        while READY.load(Acquire) < CPUS {
            core::hint::spin_loop();
        }
    }
    let freq = time::frequency();
    let mut out = String::new();
    let _ = writeln!(out, "BENCH_META cpus={CPUS} freq={freq}");

    #[cfg(target_arch = "aarch64")]
    run_aarch64(&mut out, freq);
    #[cfg(target_arch = "x86_64")]
    run_amd64(&mut out, freq);

    if CPUS > 1 {
        PHASE.store(1, Release);
        // Warmup + measure cross-CPU WFI/HLT <-> IPI round-trip (2 hops per iter).
        let t0 = time::counter();
        for round in 1..=PINGPONG_ITERS {
            TURN.store(round * 2 - 1, Release);
            time::interrupt(1);
            while TURN.load(Acquire) != round * 2 {
                time::sleep(0);
            }
        }
        let dt = time::counter().saturating_sub(t0);
        record(&mut out, "idle_ipi_oneway", dt, u64::from(PINGPONG_ITERS) * 2, freq);
        PHASE.store(2, Release);
        for cpu in 1..CPUS {
            time::interrupt(cpu);
        }
    }

    let bytes = out.as_bytes();
    let address = arena::terminal(bytes).unwrap_or_else(|| finish(0xbad7)) as u64 - DIRECT;
    // SAFETY: boot CPU owns HEADER through terminal exit.
    unsafe {
        (HEADER as *mut u64).add(7).write(bytes.len() as u64);
        (HEADER as *mut u64).add(8).write(address);
        (HEADER as *mut u64).add(9).write(0);
        (HEADER as *mut u64).add(10).write(0);
    }
    if CPUS > 1 {
        report_cpu();
    }
    finish(0)
}

#[cfg(target_arch = "aarch64")]
fn run_aarch64(out: &mut String, freq: u64) {
    use core::arch::asm;

    // 1. cntv_cval + cntv_ctl arm/disarm pair
    let n = 50_000u64;
    let far = time::counter().saturating_add(freq * 60);
    let t0 = time::counter();
    for i in 0..n {
        let d = far.wrapping_add(i);
        unsafe {
            asm!(
                "msr cntv_cval_el0, {d}",
                "msr cntv_ctl_el0, {one}",
                "isb",
                "msr cntv_ctl_el0, xzr",
                "isb",
                d = in(reg) d,
                one = in(reg) 1u64,
                options(nostack)
            );
        }
    }
    record(out, "cntv_arm_disarm", time::counter().saturating_sub(t0), n, freq);

    // 2. cntv_cval update while armed (re-arm)
    unsafe {
        asm!("msr cntv_cval_el0, {d}", "msr cntv_ctl_el0, {one}", "isb",
             d = in(reg) far, one = in(reg) 1u64, options(nostack));
    }
    let t0 = time::counter();
    for i in 0..n {
        let d = far.wrapping_add(i + 1);
        unsafe { asm!("msr cntv_cval_el0, {d}", "isb", d = in(reg) d, options(nostack)) };
    }
    let dt = time::counter().saturating_sub(t0);
    unsafe { asm!("msr cntv_ctl_el0, xzr", "isb", options(nostack)) };
    record(out, "cntv_rearm", dt, n, freq);

    // 3. tlbi vae1 vs tlbi vae1is (local vs inner-shareable broadcast)
    let va_arg = (1u64 << 48) | (0x10000u64 >> 12);
    let t0 = time::counter();
    for _ in 0..n {
        unsafe { asm!("dsb ishst", "tlbi vae1, {x}", "dsb ish", "isb", x = in(reg) va_arg, options(nostack)) };
    }
    record(out, "tlbi_vae1", time::counter().saturating_sub(t0), n, freq);

    let t0 = time::counter();
    for _ in 0..n {
        unsafe { asm!("dsb ishst", "tlbi vae1is, {x}", "dsb ish", "isb", x = in(reg) va_arg, options(nostack)) };
    }
    record(out, "tlbi_vae1is", time::counter().saturating_sub(t0), n, freq);

    // 4. tlbi aside1 vs tlbi aside1is
    let asid = 1u64 << 48;
    let t0 = time::counter();
    for _ in 0..n {
        unsafe { asm!("dsb ishst", "tlbi aside1, {x}", "dsb ish", "isb", x = in(reg) asid, options(nostack)) };
    }
    record(out, "tlbi_aside1", time::counter().saturating_sub(t0), n, freq);

    let t0 = time::counter();
    for _ in 0..n {
        unsafe { asm!("dsb ishst", "tlbi aside1is, {x}", "dsb ish", "isb", x = in(reg) asid, options(nostack)) };
    }
    record(out, "tlbi_aside1is", time::counter().saturating_sub(t0), n, freq);

    // 5. Self SGI + WFI + IAR + EOI round-trip
    let sgi_n = 2_000u64;
    let t0 = time::counter();
    for _ in 0..sgi_n {
        time::interrupt(0);
        time::sleep(0);
    }
    record(out, "sgi_self_wfi_eoi", time::counter().saturating_sub(t0), sgi_n, freq);

    // 6. Real timer expiry (target = now + 1 tick, immediate expiry through WFI + IAR + EOI)
    let fire_n = 1_000u64;
    let t0 = time::counter();
    for _ in 0..fire_n {
        let due = time::counter().saturating_add(1);
        time::sleep(due);
    }
    record(out, "timer_expire_wfi_eoi", time::counter().saturating_sub(t0), fire_n, freq);
}

#[cfg(target_arch = "x86_64")]
fn run_amd64(out: &mut String, freq: u64) {
    use core::arch::asm;
    const APIC: u64 = DIRECT + 0x110000;
    let caps = super::word(110);
    let x2apic = (caps & 2) != 0;
    let tsc_dl = (caps & 4) != 0;
    let _ = writeln!(out, "BENCH_AMD64_CAPS x2apic={} tsc_deadline={}", x2apic as u8, tsc_dl as u8);

    let n = 10_000u64;
    if tsc_dl {
        let far = time::counter().saturating_add(freq * 60);
        let t0 = time::counter();
        for i in 0..n {
            let v = far.wrapping_add(i);
            unsafe {
                asm!("wrmsr", in("ecx") 0x6e0u32, in("eax") v as u32, in("edx") (v >> 32) as u32, options(nostack));
            }
        }
        let dt = time::counter().saturating_sub(t0);
        unsafe { asm!("wrmsr", in("ecx") 0x6e0u32, in("eax") 0u32, in("edx") 0u32, options(nostack)) };
        record(out, "tsc_deadline_wrmsr", dt, n, freq);
    }
    if x2apic {
        if !tsc_dl {
            let t0 = time::counter();
            for _ in 0..n {
                unsafe { asm!("wrmsr", in("ecx") 0x838u32, in("eax") 0xffff_ffffu32, in("edx") 0u32, options(nostack)) };
            }
            let dt = time::counter().saturating_sub(t0);
            unsafe { asm!("wrmsr", in("ecx") 0x838u32, in("eax") 0u32, in("edx") 0u32, options(nostack)) };
            record(out, "x2apic_timer_wrmsr", dt, n, freq);
        }
        let t0 = time::counter();
        for _ in 0..n {
            unsafe { asm!("wrmsr", in("ecx") 0x80bu32, in("eax") 0u32, in("edx") 0u32, options(nostack)) };
        }
        record(out, "x2apic_eoi_wrmsr", time::counter().saturating_sub(t0), n, freq);
    } else {
        if !tsc_dl {
            let t0 = time::counter();
            for _ in 0..n {
                unsafe { ((APIC + 0x380) as *mut u32).write_volatile(0xffff_ffff) };
            }
            let dt = time::counter().saturating_sub(t0);
            unsafe { ((APIC + 0x380) as *mut u32).write_volatile(0) };
            record(out, "xapic_timer_wr", dt, n, freq);
        }
        let t0 = time::counter();
        for _ in 0..n {
            unsafe { ((APIC + 0xb0) as *mut u32).write_volatile(0) };
        }
        record(out, "xapic_eoi_wr", time::counter().saturating_sub(t0), n, freq);

        let t0 = time::counter();
        for _ in 0..n {
            let _ = unsafe { ((APIC + 0x120) as *const u32).read_volatile() };
        }
        record(out, "xapic_isr_rd", time::counter().saturating_sub(t0), n, freq);

        let t0 = time::counter();
        for _ in 0..n {
            unsafe { ((APIC + 0x310) as *mut u32).write_volatile(0) };
        }
        record(out, "xapic_icr_hi_wr", time::counter().saturating_sub(t0), n, freq);
    }

    // 5. rdmsr / wrmsr FS_BASE (0xc0000100)
    let (mut lo, mut hi): (u32, u32) = (0, 0);
    let t0 = time::counter();
    for _ in 0..n {
        unsafe { asm!("rdmsr", in("ecx") 0xc000_0100u32, out("eax") lo, out("edx") hi, options(nostack)) };
    }
    record(out, "rdmsr_fs_base", time::counter().saturating_sub(t0), n, freq);

    let t0 = time::counter();
    for _ in 0..n {
        unsafe { asm!("wrmsr", in("ecx") 0xc000_0100u32, in("eax") lo, in("edx") hi, options(nostack)) };
    }
    record(out, "wrmsr_fs_base", time::counter().saturating_sub(t0), n, freq);

    // 6. invlpg & CR3 reload
    let t0 = time::counter();
    for _ in 0..n {
        unsafe { asm!("invlpg [{}]", in(reg) 0x10000u64, options(nostack)) };
    }
    record(out, "invlpg", time::counter().saturating_sub(t0), n, freq);

    let t0 = time::counter();
    for _ in 0..n {
        unsafe { asm!("mov {0}, cr3", "mov cr3, {0}", out(reg) _, options(nostack)) };
    }
    record(out, "cr3_reload", time::counter().saturating_sub(t0), n, freq);

    // 7. Real timer expire through HLT + EOI
    let fire_n = 500u64;
    let t0 = time::counter();
    for _ in 0..fire_n {
        let due = time::counter().saturating_add(1);
        time::sleep(due);
    }
    record(out, "timer_expire_hlt_eoi", time::counter().saturating_sub(t0), fire_n, freq);
}
