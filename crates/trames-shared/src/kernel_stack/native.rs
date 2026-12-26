// SPDX-License-Identifier: GPL-3.0-or-later
//! Cooperative kernel context switches at a compiler call boundary. The user
//! register bank, IRQ state and address space are owned by the CPU backend.
use core::cell::Cell;
use core::ffi::c_void;

pub(super) struct Context {
    task: Cell<usize>,
    caller: Cell<usize>,
    memory: mapping::Mapping,
}
type Entry = unsafe extern "C" fn(*const c_void) -> !;

#[cfg(feature = "stack-bounds")]
crate::thread_local! {
    static TOP: Cell<usize> = const { Cell::new(0) };
}

/// Usable task stack (excluding both guards) for this execution turn.
/// A caller running on a signal or foreign stack must also check its SP.
#[cfg(feature = "stack-bounds")]
pub fn current_bounds() -> Option<core::ops::Range<usize>> {
    let top = TOP.get();
    top.checked_sub(super::RESERVE).map(|base| base..top)
}

impl Context {
    pub(super) fn allocate() -> Option<Self> {
        Some(Self {
            task: Cell::new(0),
            caller: Cell::new(0),
            memory: mapping::Mapping::allocate()?,
        })
    }
    pub(super) unsafe fn resume(&self, entry: Entry, arg: *const c_void) {
        let top = self.memory.top();
        // Bind on the caller side of each swap, never in a suspendable
        // frame. A parked task can next run on a different worker. The
        // trampoline returns here even for cancellation and caught panics.
        #[cfg(feature = "stack-bounds")]
        let previous = TOP.replace(top);
        // SAFETY: the exclusive owner hands over a fresh stack or exactly the
        // SP saved by leave(). No scheduler-stack address is reused on reentry.
        unsafe { swap(self.caller.as_ptr(), self.task.replace(0), top, arg, entry) };
        #[cfg(feature = "stack-bounds")]
        TOP.set(previous);
    }
    pub(super) unsafe fn leave(&self) {
        // SAFETY: caller is live for this turn and cannot be scheduled twice.
        unsafe {
            swap(
                self.task.as_ptr(),
                self.caller.replace(0),
                0,
                core::ptr::null(),
                super::entry,
            )
        };
    }
    #[cfg(all(test, feature = "hosted"))]
    pub(super) fn contains(&self, address: usize) -> bool {
        let top = self.memory.top();
        (top - super::RESERVE..top).contains(&address)
    }
}

// A suspended frame contains only the non-volatile ABI registers. No user
// SIMD instructions may be emitted in the freestanding integer kernel.
// x18 (platform register) and TPIDR always belong to the current executor.
#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn swap(_: *mut usize, _: usize, _: usize, _: *const c_void, _: Entry) {
    core::arch::naked_asm!(
        "stp x29, x30, [sp, #-96]!",
        "stp x19, x20, [sp, #16]",
        "stp x21, x22, [sp, #32]",
        "stp x23, x24, [sp, #48]",
        "stp x25, x26, [sp, #64]",
        "stp x27, x28, [sp, #80]",
        ".if {fp}",
        "stp d8, d9, [sp, #-80]!",
        "stp d10, d11, [sp, #16]",
        "stp d12, d13, [sp, #32]",
        "stp d14, d15, [sp, #48]",
        "mrs x9, fpcr",
        "str x9, [sp, #64]",
        ".endif",
        "mov x9, sp",
        "str x9, [x0]",
        "cbz x1, 2f",
        "mov sp, x1",
        ".if {fp}",
        "ldr x9, [sp, #64]",
        "msr fpcr, x9",
        "ldp d14, d15, [sp, #48]",
        "ldp d12, d13, [sp, #32]",
        "ldp d10, d11, [sp, #16]",
        "ldp d8, d9, [sp], #80",
        ".endif",
        "ldp x27, x28, [sp, #80]",
        "ldp x25, x26, [sp, #64]",
        "ldp x23, x24, [sp, #48]",
        "ldp x21, x22, [sp, #32]",
        "ldp x19, x20, [sp, #16]",
        "ldp x29, x30, [sp], #96",
        "ret",
        "2:",
        "mov sp, x2",
        "mov x29, xzr",
        "mov x30, xzr",
        "mov x0, x3",
        "br x4",
        fp = const cfg!(feature = "hosted") as u8,
    )
}

#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
unsafe extern "C" fn swap(_: *mut usize, _: usize, _: usize, _: *const c_void, _: Entry) {
    core::arch::naked_asm!(
        "push rbp", "push rbx", "push r12", "push r13", "push r14", "push r15",
        ".if {fp}",
        "sub rsp, 8",
        "stmxcsr [rsp]",
        "fnstcw [rsp + 4]",
        ".endif",
        "mov [rdi], rsp",
        "test rsi, rsi",
        "jz 2f",
        "mov rsp, rsi",
        ".if {fp}",
        "ldmxcsr [rsp]",
        "fldcw [rsp + 4]",
        "add rsp, 8",
        ".endif",
        "pop r15", "pop r14", "pop r13", "pop r12", "pop rbx", "pop rbp",
        "ret",
        "2:",
        "mov rsp, rdx",
        "xor ebp, ebp",
        "mov rdi, rcx",
        "push 0",
        "jmp r8",
        fp = const cfg!(feature = "hosted") as u8,
    )
}

#[cfg(feature = "hosted")]
mod mapping {
    use super::super::RESERVE;
    use trames_platform as os;

    pub(super) struct Mapping {
        base: usize,
        guard: usize,
    }
    impl Mapping {
        pub(super) fn allocate() -> Option<Self> {
            let guard = os::page_size();
            let len = RESERVE + guard * 2;
            // SAFETY: anonymous private mapping. Leave the first and last
            // pages inaccessible for the entire lifetime of the stack.
            unsafe {
                let p = os::mmap(
                    core::ptr::null_mut(),
                    len,
                    os::PROT_NONE,
                    os::MAP_PRIVATE | os::MAP_ANON,
                    -1,
                    0,
                );
                if p == os::MAP_FAILED {
                    return None;
                }
                if os::mprotect(p.byte_add(guard), RESERVE, os::PROT_READ | os::PROT_WRITE) != 0 {
                    os::munmap(p, len);
                    return None;
                }
                Some(Self {
                    base: p as usize,
                    guard,
                })
            }
        }
        pub(super) fn top(&self) -> usize {
            self.base + self.guard + RESERVE
        }
    }
    impl Drop for Mapping {
        fn drop(&mut self) {
            // SAFETY: returned to the caller and no borrowed frame survives.
            unsafe {
                os::munmap(self.base as *mut _, RESERVE + 2 * self.guard);
            }
        }
    }
}

#[cfg(not(feature = "hosted"))]
mod mapping {
    use super::super::RESERVE;
    unsafe extern "Rust" {
        fn trames_kernel_stack_allocate(bytes: usize) -> usize;
        fn trames_kernel_stack_release(base: usize, bytes: usize);
    }
    pub(super) struct Mapping(usize);
    impl Mapping {
        pub(super) fn allocate() -> Option<Self> {
            // SAFETY: board reserves a private guarded supervisor range. Zero
            // reports admission failure without retaining a partial run.
            let base = unsafe { trames_kernel_stack_allocate(RESERVE) };
            (base != 0).then(|| Self(base))
        }
        pub(super) fn top(&self) -> usize {
            self.0 + RESERVE
        }
    }
    impl Drop for Mapping {
        fn drop(&mut self) {
            // SAFETY: same unique mapping and size returned by the board.
            unsafe { trames_kernel_stack_release(self.0, RESERVE) }
        }
    }
}
