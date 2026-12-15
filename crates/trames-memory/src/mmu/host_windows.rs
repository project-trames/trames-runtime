// SPDX-License-Identifier: GPL-3.0-or-later
//! Canonical host RAM for checked Runtime copies. WHPX, like KVM/HVF, owns
//! guest translations and uses Arena::without_cpu_aliases. A software-CPU
//! protected alias arena is not selected by the Windows hardware composition.
use core::{convert::Infallible, ptr::NonNull};
use windows_sys::Win32::System::Memory::{
    VirtualAlloc, VirtualFree, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE,
};
pub(super) const WINDOW: usize = 1024 * 1024;
pub(crate) struct Mapping {
    pub kernel: NonNull<u8>,
}
// SAFETY: retained raw storage; original region/page leases guard byte access.
unsafe impl Send for Mapping {}
unsafe impl Sync for Mapping {}
impl Mapping {
    pub fn new() -> Option<Self> {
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
        unsafe { VirtualFree(self.kernel.as_ptr().cast(), 0, MEM_RELEASE) };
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
    pub fn protect(&self, _: usize, _: usize, _: i32) -> bool {
        match self.unavailable {}
    }
}
pub(super) fn page_size() -> Option<usize> {
    None
}
#[cfg(feature = "native-code")]
pub(crate) struct NativeRange {
    pub pointer: NonNull<u8>,
    pub length: usize,
}
#[cfg(feature = "native-code")]
impl NativeRange {
    pub fn new(_: usize) -> Option<Self> {
        None
    }
}
