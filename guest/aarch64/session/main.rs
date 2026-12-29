// SPDX-License-Identifier: GPL-3.0-or-later
//! Trusted ARM64 Session boot. No EL0 mappings or syscall services
//! are supplied by the monitor. The board provides a physical entropy page.
#![recursion_limit = "1024"]
#![no_std]
#![no_main]
extern crate alloc;
use core::arch::global_asm;

const ENDPOINT: u64 = DIRECT + 0x140000;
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
    ".set boot_cpus, {count}",
    ".set kernel_simd, 0",
    ".set state_vectors, {vectors}",
    ".set state_control, {control}",
    ".set state_status, {status}",
    ".set register_probe, {probe}",
    include_str!("../registers.S"),
    ".set state_tpidr2, {tpidr2}",
    include_str!("sme.S"),
    include_str!("entry.S"),
    tpidr2 = const core::mem::offset_of!(trames_execution::Aarch64State, tpidr2_el0),
    count = const session::CPUS,
    vectors = const core::mem::offset_of!(trames_execution::Aarch64State, vectors),
    control = const core::mem::offset_of!(trames_execution::Aarch64State, fpcr),
    status = const core::mem::offset_of!(trames_execution::Aarch64State, fpsr),
    probe = const cfg!(session_register_probe) as u8,
);
mod time {
    use super::{
        finish, gic,
        session::{self, CPUS},
        DIRECT,
    };
    pub use gic::ticks as counter;
    pub fn init() {
        super::arch::register_features();
        gic::enable();
        let cpu = session::trames_guest_cpu();
        if cpu == 0 {
            let dist = (DIRECT + 0x110000) as usize;
            gic::distributor(dist);
            if session::devices_enabled() {
                // SPI 32, Group 1, edge triggered, target affinity 0.
                gic::write(dist + 0x84, 1);
                gic::write(dist + 0x420, 0x80808080);
                gic::write(dist + 0xc08, 2);
                // SAFETY: aligned GICD_IROUTER32, CPU 0 alone sets up the distributor.
                unsafe { ((dist + 0x6100) as *mut u64).write_volatile(0) };
                gic::write(dist + 0x104, 1);
                gic::wait_clear(dist, 1 << 31);
            }
        }
        // The isolated redistributor window can grow independently
        // of RAM, the kernel stacks and the monitor endpoint.
        let base = if CPUS == 1 { 0x120000 } else { 1 << 46 };
        gic::local(
            DIRECT as usize + base,
            session::active_cpus(),
            affinity(cpu),
        );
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
    pub fn reseed() {
        // SAFETY: the monitor completes this CPU's refill before resuming.
        unsafe {
            core::arch::asm!("dsb ish", "str {value:w}, [{port}]", "dmb ish",
                value=in(reg) 1u32, port=in(reg) super::ENDPOINT + 0x30, options(nostack))
        }
    }
    pub fn notify_gpu(window: *mut u8) {
        // SAFETY: the board completes this ordered write before EL1 resumes.
        unsafe {
            core::arch::asm!("dsb oshst","str wzr, [{}]", "dsb osh",in(reg) super::ENDPOINT+0x110, in("x9") window, options(nostack))
        }
    }
    pub fn release_ram() {
        // SAFETY: the monitor owns this synchronous board endpoint.
        unsafe {
            core::arch::asm!("dsb oshst", "str wzr, [{}]", "dsb osh",
            in(reg) super::ENDPOINT + 0x114, options(nostack))
        }
    }
    pub fn notify_disk() {
        // SAFETY: the board completes this ordered write before EL1 resumes.
        unsafe {
            core::arch::asm!("dsb oshst","str wzr, [{}]", "dsb osh",in(reg) super::ENDPOINT+0x108,options(nostack))
        }
    }
    pub fn notify_console() {
        // SAFETY: write-only board doorbell for the shared console.
        unsafe {
            core::arch::asm!("dsb oshst","str wzr, [{}]", in(reg) super::ENDPOINT+0x10c,options(nostack))
        }
    }
    pub fn notify_net(queue: u16) {
        // The original pair precedes the disk and console registers.
        let port = super::ENDPOINT
            + if queue < 2 {
                0x100 + 4 * u64::from(queue)
            } else {
                0x200 + 4 * u64::from(queue - 2)
            };
        // SAFETY: the grant bounds the index within this device page.
        unsafe { core::arch::asm!("dsb oshst","str wzr, [{}]", in(reg) port,options(nostack)) }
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
            if next == 0 {
                session::exit_timer_cancel();
            } else {
                session::exit_timer_write();
            }
            gic::program(next);
            programmed.store(next, Relaxed);
        }
    }
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub enum UserIrq {
        Timer,
        Ipi,
        Device,
        Spurious,
    }
    pub fn user_irq() -> UserIrq {
        wake(true)
    }
    fn wake(user: bool) -> UserIrq {
        let id = gic::acknowledge();
        match id {
            gic::TIMER => {
                arm(0);
                session::exit_timer_fire();
                session::exit_eoi();
                gic::complete(id);
                UserIrq::Timer
            }
            gic::SGI => {
                if !user {
                    arm(0);
                }
                session::exit_ipi_recv();
                session::exit_eoi();
                gic::complete(id);
                if user {
                    session::user_ipi();
                }
                UserIrq::Ipi
            }
            32 if session::devices_enabled() => {
                if !user {
                    arm(0);
                }
                session::exit_eoi();
                gic::complete(id);
                if user {
                    session::user_device();
                }
                session::device_interrupt();
                UserIrq::Device
            }
            1020..=1023 => {
                if !user {
                    arm(0);
                }
                UserIrq::Spurious
            }
            _ => finish(0xbada),
        }
    }
    pub fn sleep(at: u64) {
        arm(at);
        #[cfg(session_exit_probe)]
        let start = counter();
        gic::idle();
        #[cfg(session_exit_probe)]
        session::exit_idle_ticks(counter().saturating_sub(start));
        wake(false);
    }
    pub fn frequency() -> u64 {
        let hz;
        // SAFETY: read-only EL1 clock frequency.
        unsafe { core::arch::asm!("mrs {}, cntfrq_el0", out(reg) hz, options(nostack)) }
        hz
    }
}
