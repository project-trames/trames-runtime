// SPDX-License-Identifier: GPL-3.0-or-later
//! One-shot arena for this link test only. The executable is never reentered.
use core::{
    alloc::{GlobalAlloc, Layout},
    cell::UnsafeCell,
    ptr::null_mut,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
};
// This bump allocator never recycles earlier probes' storage. Reserve the
// original arena plus one real VFS import buffer, which runs last.
pub const IMPORT_BYTES: usize = 64 * 1024;
const CAPACITY: usize = 128 * 1024 + IMPORT_BYTES;
#[repr(C, align(4096))]
struct Arena(UnsafeCell<[u8; CAPACITY]>);
pub static UNDER_GATE: AtomicBool = AtomicBool::new(false);
static REMAINING: AtomicUsize = AtomicUsize::new(CAPACITY);
#[global_allocator]
static HEAP: Arena = Arena(UnsafeCell::new([0; CAPACITY]));
// SAFETY: successful updates reserve disjoint ranges in the static array.
// No allocation is reused during the lifetime of this test process.
unsafe impl Sync for Arena {}
unsafe impl GlobalAlloc for Arena {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if super::PREEMPT.disabled() {
            UNDER_GATE.store(true, Relaxed);
        }
        if layout.align() > 4096 {
            return null_mut();
        }
        let mut offset = 0;
        let result = REMAINING.try_update(Relaxed, Relaxed, |remaining| {
            offset = remaining.checked_sub(layout.size())? & !(layout.align() - 1);
            Some(offset)
        });
        if result.is_err() {
            return null_mut();
        }
        // SAFETY: the base is 4096-aligned. Subtraction and rounding reserve
        // at least the requested length and leave offset inside the array.
        unsafe { self.0.get().cast::<u8>().add(offset) }
    }
    unsafe fn dealloc(&self, _: *mut u8, _: Layout) {
        if super::PREEMPT.disabled() {
            UNDER_GATE.store(true, Relaxed);
        }
    }
}

pub fn remaining() -> usize {
    REMAINING.load(Relaxed)
}
