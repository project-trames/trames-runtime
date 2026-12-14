// SPDX-License-Identifier: GPL-3.0-or-later
//! Fixed, single-vCPU bring-up. Only the paired static ABI probe is supported.
#![no_std]
#![no_main]

use core::{
    alloc::{GlobalAlloc, Layout},
    arch::{asm, global_asm},
    panic::PanicInfo,
};
use trames_execution::{
    memory::residency::{Admission, Residency},
    SyscallEntry, X86_64Abi,
};
use trames_kernel::{
    identity::TaskIds,
    placement::assign_into,
    sync::guest::{Preemption, SpinLock},
};

global_asm!(
    ".set kernel_simd, {enabled}",
    include_str!("entry.S"),
    enabled = const cfg!(kernel_simd) as u8,
);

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

static PREEMPT: Preemption = Preemption::new();
static NESTED: SpinLock<Residency> = SpinLock::new(Residency::ABSENT);
static PAGE: SpinLock<Residency> = SpinLock::new(Residency::ABSENT);
const INIT: TaskIds = TaskIds { tgid: 1, tid: 1 };
static READY: SpinLock<TaskIds> = SpinLock::new(INIT);

#[no_mangle]
extern "C" fn dispatch(frame: &mut Frame) {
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
    frame.rax = match call {
        39 | 186 => u64::from(INIT.query(if call == 39 { 172 } else { 178 }).unwrap()),
        24 => {
            nested_fault();
            let current = READY.try_lock(&PREEMPT, 0).unwrap();
            let mut slots = [(0, 0)];
            let chosen = assign_into([(current.tid, 1)], 1, &mut slots);
            assert!(chosen == [(current.tid, 0)]);
            drop(current);
            0
        }
        60 => {
            let resident = *PAGE.try_lock(&PREEMPT, 0).unwrap() == Residency::RESIDENT;
            let nested = *NESTED.try_lock(&PREEMPT, 0).unwrap() == Residency::RESIDENT;
            finish(
                if entry.args[0] == 0 && resident && nested && !PREEMPT.disabled() {
                    0x4d340001
                } else {
                    0xbad1
                },
            )
        }
        _ => (-38i64) as u64,
    };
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
    // Accept only separate pre-zeroed frames for user and nested faults.
    // Reject fetches, protection, reserved bits and wrong privilege.
    let base = address & !4095;
    let (page, flags) = match (base, error) {
        (0x1a0000, 4 | 6) => (&PAGE, 7),
        (0x1b0000, 0) => (&NESTED, 3),
        _ => finish(0xbad20000 | error as u32),
    };
    let mut state = page.try_lock(&PREEMPT, 0).unwrap();
    if state.admission(error == 6) != Admission::FirstTouch {
        finish(0xbad3)
    }
    // SAFETY: one resident supervisor-only page table. No other CPU or
    // writer can own this PTE. User access begins after the local invalidation.
    unsafe {
        let leaf = (0x4000 + base / 4096 * 8) as *mut u64;
        leaf.write_volatile(base | (1 << 63) | flags);
        asm!("invlpg [{}]", in(reg) base, options(nostack, preserves_flags));
    }
    *state = Residency::RESIDENT;
}

fn finish(code: u32) -> ! {
    // SAFETY: terminating test port. Only CPL0 can reach it.
    unsafe { asm!("out 0xf4, eax", "ud2", in("eax") code, options(noreturn, nostack)) }
}

#[panic_handler]
fn panic(_: &PanicInfo<'_>) -> ! {
    finish(0xbad4)
}

// No dynamic allocations are permitted during the fixed-memory probe.
struct NoHeap;
#[global_allocator]
static HEAP: NoHeap = NoHeap;
// SAFETY: no allocation ever succeeds.
unsafe impl GlobalAlloc for NoHeap {
    unsafe fn alloc(&self, _: Layout) -> *mut u8 {
        core::ptr::null_mut()
    }
    unsafe fn dealloc(&self, _: *mut u8, _: Layout) {
        finish(0xbad5)
    }
}
