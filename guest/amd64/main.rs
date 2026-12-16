// SPDX-License-Identifier: GPL-3.0-or-later
//! Fixed-memory bring-up. Trusted static ELF programs in a fixed boot window.
#![no_std]
#![no_main]

use core::{
    arch::{asm, global_asm},
    panic::PanicInfo,
};
use trames_execution::{
    memory::residency::{Admission, Residency},
    SyscallEntry, X86_64Abi,
};
use trames_kernel::sync::guest::{Preemption, SingleCpu, SpinLock};

extern crate alloc;
mod anonymous;
#[path = "../common/arena.rs"]
mod arena;
// The same privileged CPU identity as scheduler and preemption state.
#[unsafe(no_mangle)]
pub fn trames_guest_cpu() -> usize {
    usize::from(smp::secondary())
}
#[unsafe(no_mangle)]
pub fn trames_guest_preemption() -> &'static Preemption {
    smp::pin()
}
// The same image can start a secondary. Treat donated RAM as uninitialized.
const PARALLEL_HEAP: bool = true;
const ZEROED_HEAP: bool = false;
fn boot_memory() -> core::ops::Range<usize> {
    #[repr(align(4096))]
    struct Boot([u8; 128 << 10]);
    static mut AREA: Boot = Boot([0; 128 << 10]);
    // SAFETY: only the boot allocator uses this static. No references escape.
    let base = unsafe { (&raw mut AREA.0) as usize };
    base..base + (128 << 10)
}
fn boot_cpu() -> bool {
    !smp::secondary()
}
#[path = "../common/image.rs"]
mod boot;
mod console;
mod futex;
mod image;
mod quantum;
mod schedule;
mod smp;
#[path = "../common/counter.rs"]
mod counter;
mod time;
mod user;
#[path = "../common/window.rs"]
mod window;
use schedule::Action;

global_asm!(
    ".set yield_action, {yield_action}",
    ".set fault_action, {fault_action}",
    ".set initial_sp, {initial_sp}",
    ".set user_avx, {avx}",
    ".set fp_bytes, {fp_bytes}",
    ".set kernel_simd, {enabled}",
    ".set lose_xmm14, {negative}",
    ".set overflow_probe, {overflow}",
    include_str!("entry.S"),
    yield_action = const Action::Yield as u32,
    fault_action = const Action::Fault as u32,
    avx = const cfg!(user_avx) as u8,
    fp_bytes = const size_of::<FpImage>(),
    overflow = const cfg!(overflow_probe) as u8,
    negative = const cfg!(lose_xmm14) as u8,
    initial_sp = const image::SP,
    enabled = const cfg!(kernel_simd) as u8,
);

#[cfg(not(user_avx))]
type FpImage = trames_execution::X86_64FpState;

// Internal hardware scratch only. XSAVE may leave bytes undefined, so keep
// the whole image in MaybeUninit until XRSTOR. Never expose it as user ABI.
#[cfg(user_avx)]
#[repr(C, align(64))]
struct FpImage([u8; trames_execution::X86_64AvxState::XSAVE_SIZE]);

#[derive(Clone, Copy, Default)]
#[repr(C)]
struct Frame {
    r15: u64,
    r14: u64,
    r13: u64,
    r12: u64,
    r11: u64,
    r10: u64,
    r9: u64,
    r8: u64,
    rbp: u64,
    rdi: u64,
    rsi: u64,
    rdx: u64,
    rcx: u64,
    rbx: u64,
    rax: u64,
    rip: u64,
    cs: u64,
    flags: u64,
    rsp: u64,
    ss: u64,
}
const _: () = assert!(size_of::<Frame>() == 160 && core::mem::offset_of!(Frame, rip) == 120);

struct Cpu;
impl SingleCpu for Cpu {
    fn preemption() -> &'static Preemption {
        &PREEMPT
    }
}

static PREEMPT: Preemption = Preemption::new();
static NESTED: SpinLock<Residency> = SpinLock::new(Residency::ABSENT);

// Called only after moving the complete user frame off the interrupt
// stack or after unwinding dispatch. Never consume while a guard is live.
#[no_mangle]
extern "C" fn preempt() -> Action {
    quantum::expired();
    time::expire();
    PREEMPT.request();
    assert!(PREEMPT.take_request());
    Action::Slice
}

#[no_mangle]
extern "C" fn dispatch(frame: &mut Frame, image: *const core::mem::MaybeUninit<FpImage>) -> Action {
    // The fixture contains only unprefixed SYSCALL instructions.
    let entry = SyscallEntry::<X86_64Abi>::new(
        frame.rax,
        [
            frame.rdi, frame.rsi, frame.rdx, frame.r10, frame.r8, frame.r9,
        ],
        frame.rip - 2,
        frame.rip,
    );
    let call = entry.dispatch_number();
    if smp::secondary() {
        // Stay local for CPU-owned state. Forward before any side
        // effect or allocation, with the original syscall frame intact.
        if !matches!(call, 35 | 39 | 186 | 202 | 218 | 228 | 230) {
            return Action::Forward;
        }
        // clock_gettime is the only local call with a user output span.
        // Resolve both pages before copying anything. If a missing frame
        // requires a grant, boot must retry with the original arguments.
        #[cfg(elastic)]
        if call == 228
            && matches!(entry.args[0] as u32, 0 | 1 | 7)
            && !user::prepare_output(entry.args[1], 16)
        {
            return Action::Forward;
        }
        smp::hot_call();
    }
    // Force the timer gate during a transferred dup. No automatic
    // quantum can rescue a missed scheduling point in this test.
    #[cfg(deferred_probe)]
    if call == 32 {
        // SAFETY: boot CPU, CPL0 and a complete syscall frame.
        unsafe { asm!("int 64") }
    }
    if (0x7fff0000..=0x7fff0004).contains(&call) && !image::probe() {
        frame.rax = (-38i64) as u64;
        return Action::Return;
    }
    frame.rax = match call {
        1 | 3 | 32 => return console::run(call, frame, false),
        0x7fff0004 => return console::run(32, frame, true),
        9 | 10 | 11 | 28 => {
            anonymous::syscall(call, entry.args).unwrap_or_else(|n| 0u64.wrapping_sub(u64::from(n)))
        }
        39 | 186 => u64::from(
            schedule::current()
                .query(if call == 39 { 172 } else { 178 })
                .unwrap(),
        ),
        0x7fff0001 => {
            // Fixture-only one-shot. The interrupt chooses the next job
            // locally and is not delivered to the host scheduler.
            // SAFETY: the boot image maps the UC APIC page supervisor-only.
            unsafe { (0x5380 as *mut u32).write_volatile(1_000_000) };
            0
        }
        0x7fff0002 => {
            // Deterministically enter the same IST gate while pinned. A
            // CPL0 interrupt must not replace this partially completed call.
            let guard = NESTED.try_lock(&PREEMPT, 0).unwrap();
            let tid = schedule::current().tid;
            // SAFETY: synchronous gate 64 uses IST1. The APIC one-shot has
            // completed. No interrupt is in service when issuing this EOI.
            unsafe { asm!("int 64") }
            assert!(PREEMPT.disabled() && tid == schedule::current().tid);
            drop(guard);
            0x1234
        }
        0x7fff0003 => {
            // SAFETY: interrupt delivery is masked while inspecting the
            // boot CPU's private samples, written only by the IST gate.
            let (pc, count): (u64, u64);
            unsafe {
                asm!("mov {}, gs:[16]", "mov {}, gs:[24]", out(reg) pc, out(reg) count, options(nostack, preserves_flags));
            }
            if count != 1 || !(entry.args[0]..entry.args[1]).contains(&pc) {
                finish(0xbada)
            }
            pc
        }
        35 => return time::sleep(101, entry.args, frame),
        230 => return time::sleep(115, entry.args, frame),
        228 => time::get(entry.args[0] as u32, entry.args[1])
            .unwrap_or_else(|n| 0u64.wrapping_sub(u64::from(n))),
        24 => {
            if image::probe() {
                nested_fault();
            }
            frame.rax = 0;
            return Action::Yield;
        }
        56 => schedule::clone_thread(entry, frame, image)
            .unwrap_or_else(|n| 0u64.wrapping_sub(u64::from(n))),
        218 => schedule::set_tid_address(entry.args[0]),
        202 => return futex::dispatch(entry.args, frame),
        231 if !image::probe() => finish_program(entry.args[0]),
        60 if !image::probe() => {
            schedule::retire();
            return Action::Exit;
        }
        60 => {
            let nested = *NESTED.try_lock(&PREEMPT, 0).unwrap() == Residency::RESIDENT;
            if entry.args[0] != 0 || !nested || PREEMPT.disabled() {
                finish(0xbad1)
            }
            schedule::retire();
            return Action::Exit;
        }
        _ => (-38i64) as u64,
    };
    Action::Return
}

// Deliberate CPL0 fault before taking any queue guard. The nested frame
// must not overwrite either the outer syscall frame or its FP image.
fn nested_fault() {
    // SAFETY: this supervisor-only page is reserved specifically for the probe.
    unsafe {
        #[cfg(kernel_simd)]
        {
            let value: u64;
            asm!("pcmpeqd xmm15, xmm15", "mov {tmp}, [0x1b0000]", "movq {tmp}, xmm15",
                 tmp = out(reg) value, out("xmm15") _, options(nostack));
            assert_eq!(value, u64::MAX);
        }
        #[cfg(not(kernel_simd))]
        asm!("mov {}, [0x1b0000]", out(reg) _, options(nostack));
    }
}

#[no_mangle]
extern "C" fn page_fault(address: u64, error: u64) {
    use trames_execution::memory::Access;
    let access = match error {
        4 => Some(Access::Read),
        6 | 7 => Some(Access::Write),
        20 => Some(Access::Execute),
        _ => None,
    };
    if access.is_some_and(|a| anonymous::admit(address, a, Some(error & 1 != 0))) {
        return;
    }
    // A denied user access may be retried here after migration. Both
    // processors must leave the VM even on failure. No kernel object is
    // borrowed at CPL3. Keep the original hardware error for the runner.
    if error & 4 != 0 && smp::enabled() {
        shutdown(0xbad20000 | error as u32)
    }
    // The only permitted supervisor fault is the nested-entry test.
    let base = address & !4095;
    if error != 0 || base != 0x1b0000 || !image::probe() {
        finish(0xbad20000 | error as u32)
    }
    let mut state = NESTED.try_lock(&PREEMPT, 0).unwrap();
    if state.admission(false) != Admission::FirstTouch {
        finish(0xbad3)
    }
    // SAFETY: one resident supervisor-only page table. No other CPU or
    // writer can own this PTE. User access begins after the local invalidation.
    unsafe {
        let leaf = (0x4000 + base / 4096 * 8) as *mut u64;
        leaf.write_volatile(base | (1 << 63) | 3);
        asm!("invlpg [{}]", in(reg) base, options(nostack, preserves_flags));
    }
    *state = Residency::RESIDENT;
}

fn shutdown(code: u32) -> ! {
    // No task can run after this point. Release registrations and file
    // ownership before checking that the heap fully coalesced.
    smp::shutdown();
    schedule::shutdown();
    time::shutdown();
    futex::shutdown();
    console::shutdown();
    arena::report();
    quantum::report();
    finish(code)
}

fn finish_program(status: u64) -> ! {
    shutdown(0x4d350000 | (status as u32 & 255))
}

fn finish(code: u32) -> ! {
    // SAFETY: terminating test port. Only CPL0 can reach it.
    unsafe { asm!("out 0xf4, eax", "ud2", in("eax") code, options(noreturn, nostack)) }
}

#[panic_handler]
fn panic(_: &PanicInfo<'_>) -> ! {
    finish(0xbad4)
}
