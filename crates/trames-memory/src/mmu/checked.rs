// SPDX-License-Identifier: GPL-3.0-or-later
//! Canonical RAM for hardware translations and checked kernel copies.
//! No signal fixups or software-CPU address aliases in these deployments.
use core::{convert::Infallible, ptr::NonNull};
#[cfg(windows)]
use windows_sys::Win32::System::Memory::{
    VirtualAlloc, VirtualFree, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE,
};
#[cfg(windows)]
pub(super) const WINDOW: usize = 1024 * 1024;
// Do not eagerly allocate a megabyte of guest RAM for one resident page.
#[cfg(not(windows))]
pub(super) const WINDOW: usize = 4096;
#[cfg(not(windows))]
const FRAME: core::alloc::Layout = match core::alloc::Layout::from_size_align(WINDOW, WINDOW) {
    Ok(layout) => layout,
    Err(_) => panic!("invalid RAM frame layout"),
};

pub(crate) struct Mapping {
    pub kernel: NonNull<u8>,
}
// SAFETY: retained raw storage; original region/page leases guard byte access.
unsafe impl Send for Mapping {}
unsafe impl Sync for Mapping {}
impl Mapping {
    pub fn new() -> Option<Self> {
        #[cfg(not(windows))]
        // SAFETY: FRAME is nonempty and page aligned. Null lets the pool
        // use its existing allocation-failure path. Fresh slots require zeroes.
        let pointer = unsafe { alloc::alloc::alloc_zeroed(FRAME) };
        #[cfg(windows)]
        let pointer = unsafe {
            VirtualAlloc(
                core::ptr::null(),
                WINDOW,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_READWRITE,
            )
        };
        NonNull::new(pointer.cast()).map(|kernel| Self { kernel })
    }
    pub(crate) fn native_allocation(&self) -> (*mut u8, usize) {
        (self.kernel.as_ptr(), WINDOW)
    }
    pub fn retain_slot(&self, _: usize) {}
    pub fn release_slot(&self, _: usize) {}
    #[cfg(test)]
    pub fn retired_bytes(&self) -> usize {
        0
    }
}
impl Drop for Mapping {
    fn drop(&mut self) {
        #[cfg(not(windows))]
        // SAFETY: the final mapping owner returns the original allocation.
        unsafe {
            alloc::alloc::dealloc(self.kernel.as_ptr(), FRAME)
        };
        #[cfg(windows)]
        unsafe {
            VirtualFree(self.kernel.as_ptr().cast(), 0, MEM_RELEASE)
        };
    }
}
/// No protected software-CPU window can be constructed in this composition.
pub(super) struct CpuMapping {
    pub cpu: NonNull<u8>,
    unavailable: Infallible,
}
// SAFETY: uninhabited type; no shared or transferred value exists.
unsafe impl Send for CpuMapping {}
unsafe impl Sync for CpuMapping {}
impl CpuMapping {
    pub fn new() -> Option<Self> {
        None
    }
    pub fn alias(&self, _: usize, _: &Mapping, _: usize, _: usize) -> bool {
        match self.unavailable {}
    }
    pub fn protect(&self, _: usize, _: usize, _: bool, _: bool) -> bool {
        match self.unavailable {}
    }
}
pub(super) fn page_size() -> Option<usize> {
    None
}
// A scalar fast-path miss goes through the original permission-checked
// copy. This function never dereferences a speculative user pointer.
pub(crate) mod access {
    #[inline(always)]
    pub(crate) unsafe fn access<const N: usize>(_: bool, _: *mut u8, _: *mut u8) -> bool {
        false
    }
}
