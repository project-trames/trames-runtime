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

global_asm!(include_str!("entry.S"));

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
static PAGE: SpinLock<Residency> = SpinLock::new(Residency::ABSENT);
static READY: SpinLock<TaskIds> = SpinLock::new(TaskIds { tgid: 1, tid: 1 });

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
        39 | 186 => {
            let task = *READY.try_lock(&PREEMPT, 0).unwrap();
            u64::from(task.query(if call == 39 { 172 } else { 178 }).unwrap())
        }
        24 => {
            let current = READY.try_lock(&PREEMPT, 0).unwrap();
            let mut slots = [(0, 0)];
            let chosen = assign_into([(current.tid, 1)], 1, &mut slots);
            assert!(chosen == [(current.tid, 0)]);
            drop(current);
            0
        }
        60 => {
            let resident = *PAGE.try_lock(&PREEMPT, 0).unwrap() == Residency::RESIDENT;
            finish(if entry.args[0] == 0 && resident && !PREEMPT.disabled() {
                0x4d340001
            } else {
                0xbad1
            })
        }
        _ => (-38i64) as u64,
    };
}

#[no_mangle]
extern "C" fn page_fault(address: u64, error: u64) {
    // Only this private, reserved and pre-zeroed frame is eligible. Reject
    // kernel faults, instruction fetch, protection and reserved-bit faults.
    const BASE: u64 = 0x1a0000;
    if address & !4095 != BASE || !matches!(error, 4 | 6) {
        finish(0xbad20000 | error as u32)
    }
    let mut state = PAGE.try_lock(&PREEMPT, 0).unwrap();
    if state.admission(error == 6) != Admission::FirstTouch {
        finish(0xbad3)
    }
    // SAFETY: one resident supervisor-only page table. No other CPU or
    // writer can own this PTE. User access begins after the local invalidation.
    unsafe {
        let leaf = (0x4000 + BASE / 4096 * 8) as *mut u64;
        leaf.write_volatile(BASE | (1 << 63) | 7);
        asm!("invlpg [{}]", in(reg) BASE, options(nostack, preserves_flags));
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
