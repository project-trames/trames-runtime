// SPDX-License-Identifier: GPL-3.0-or-later
use core::{cell::OnceCell, ffi::c_void};
use trames_platform::fiber::Fiber;

pub(super) struct Context(OnceCell<Fiber>);
unsafe extern "system" fn start(arg: *mut c_void) {
    // SAFETY: the box remains stable even if an empty stack migrates.
    unsafe { super::entry(arg) }
}
impl Context {
    pub(super) fn allocate() -> Option<Self> {
        Some(Self(OnceCell::new()))
    }
    pub(super) fn initialize(&self, arg: *const c_void) -> Option<()> {
        // SAFETY: called once on the final boxed address.
        self.0
            .set(unsafe { Fiber::create(super::RESERVE, start, arg.cast_mut())? })
            .ok()
    }
    pub(super) unsafe fn resume(
        &self,
        _: unsafe extern "C" fn(*const c_void) -> !,
        _: *const c_void,
    ) {
        unsafe { self.0.get().unwrap().resume() }
    }
    pub(super) unsafe fn leave(&self) {
        unsafe { self.0.get().unwrap().leave() }
    }
}
