// SPDX-License-Identifier: GPL-3.0-or-later
//! Windows owns the stack bounds, exception metadata and fiber-local state.
//! Only the active caller may switch a fiber. The scheduler serializes resumes.
use core::{cell::Cell, ffi::c_void, ptr};
use windows_sys::Win32::System::Threading::{
    ConvertFiberToThread, ConvertThreadToFiberEx, CreateFiberEx, DeleteFiber, IsThreadAFiber,
    SwitchToFiber,
};
use windows_sys::Win32::System::WindowsProgramming::FIBER_FLAG_FLOAT_SWITCH;

pub struct Fiber {
    task: *mut c_void,
    caller: Cell<*mut c_void>,
}

/// The SDK defines GetCurrentFiber as the FiberData field of NT_TIB.
/// This path also supports embedders already running in their own fiber.
unsafe fn current() -> *mut c_void {
    let handle;
    #[cfg(target_arch = "x86_64")]
    unsafe {
        core::arch::asm!("mov {}, gs:[0x20]",out(reg) handle,options(nostack,readonly,preserves_flags))
    }
    #[cfg(target_arch = "aarch64")]
    unsafe {
        core::arch::asm!("ldr {}, [x18, #0x20]",out(reg) handle,options(nostack,readonly,preserves_flags))
    }
    handle
}
impl Fiber {
    /// # Safety
    /// The parameter stays at a fixed address until the last switch. The
    /// entry must suspend before returning and cannot unwind out of the fiber.
    pub unsafe fn create(
        reserve: usize,
        entry: unsafe extern "system" fn(*mut c_void),
        parameter: *mut c_void,
    ) -> Option<Self> {
        let task =
            unsafe { CreateFiberEx(0, reserve, FIBER_FLAG_FLOAT_SWITCH, Some(entry), parameter) };
        (!task.is_null()).then(|| Self {
            task,
            caller: Cell::new(ptr::null_mut()),
        })
    }
    /// # Safety
    /// This suspended fiber has one owner, distinct from the active caller.
    pub unsafe fn resume(&self) {
        unsafe {
            let converted = IsThreadAFiber() == 0;
            let here = if converted {
                ConvertThreadToFiberEx(ptr::null(), FIBER_FLAG_FLOAT_SWITCH)
            } else {
                current()
            };
            assert!(!here.is_null() && here != self.task);
            self.caller.set(here);
            SwitchToFiber(self.task);
            self.caller.set(ptr::null_mut());
            if converted {
                assert_ne!(ConvertFiberToThread(), 0);
            }
        }
    }
    /// # Safety
    /// Called on this fiber from inside the matching resume.
    pub unsafe fn leave(&self) {
        unsafe { SwitchToFiber(self.caller.get()) }
    }
}
impl Drop for Fiber {
    fn drop(&mut self) {
        // SAFETY: resume borrows this object until the caller is active again.
        unsafe { DeleteFiber(self.task) }
    }
}
