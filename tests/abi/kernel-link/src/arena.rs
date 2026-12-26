// SPDX-License-Identifier: GPL-3.0-or-later
//! Single-threaded arena for the link test only. The executable is never reentered.
use core::{
    alloc::{GlobalAlloc, Layout},
    cell::UnsafeCell,
    ptr::null_mut,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
};
// Keep existing transactions within their original span. After those tests,
// provide a separate lower range for the real network stack including TCP
// send/receive buffers. The allocator never reuses still-live local storage.
pub const IMPORT_BYTES: usize = 64 * 1024;
const NETWORK: usize = 16 * 1024 * 1024;
pub const CAPACITY: usize = NETWORK + 128 * 1024 + IMPORT_BYTES;
static FLOOR: AtomicUsize = AtomicUsize::new(NETWORK);

pub fn begin_network() {
    FLOOR.store(0, Relaxed);
}

// This process has a single linear heap and no independent guest PFN pool.
// Decline run claims so resident storage allocates each frame from HEAP.
#[no_mangle]
pub fn trames_guest_claim_frames(_pages: usize, _zero: bool) -> *mut u8 {
    null_mut()
}
#[no_mangle]
pub fn trames_guest_return_frame(_frame: *mut u8) {
    panic!("returned a frame without a direct claim");
}
#[no_mangle]
pub fn trames_guest_frame_address(frame: *mut u8) -> u64 {
    frame.addr() as u64
}

/// The task stack is larger than the small-transaction budget. Temporarily
/// borrow the existing large span, then restore the same admission limit.
pub fn with_capacity(bytes: usize, run: fn()) {
    let previous = FLOOR.swap(CAPACITY - bytes, Relaxed);
    isolated(run);
    FLOOR.store(previous, Relaxed);
}
#[repr(C, align(4096))]
struct Arena(UnsafeCell<[u8; CAPACITY]>);
pub static UNDER_GATE: AtomicBool = AtomicBool::new(false);
static LIVE: AtomicUsize = AtomicUsize::new(0);
static REMAINING: AtomicUsize = AtomicUsize::new(CAPACITY);
#[global_allocator]
static HEAP: Arena = Arena(UnsafeCell::new([0; CAPACITY]));
// SAFETY: successful updates reserve disjoint ranges in the static array.
// An allocation is never reused until every outstanding allocation has
// been returned. Only the single-threaded entry can restart the span.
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
            (offset >= FLOOR.load(Relaxed)).then_some(offset)
        });
        if result.is_err() {
            return null_mut();
        }
        LIVE.fetch_add(1, Relaxed);
        // SAFETY: the base is 4096-aligned. Subtraction and rounding reserve
        // at least the requested length and leave offset inside the array.
        unsafe { self.0.get().cast::<u8>().add(offset) }
    }
    unsafe fn dealloc(&self, _: *mut u8, _: Layout) {
        LIVE.fetch_sub(1, Relaxed);
        if super::PREEMPT.disabled() {
            UNDER_GATE.store(true, Relaxed);
        }
    }
}

pub fn remaining() -> usize {
    REMAINING.load(Relaxed) - FLOOR.load(Relaxed)
}

/// Standalone transactions must return every allocation before another probe
/// can run. Keep the preemption violation latch and original arena size.
pub fn isolated(run: fn()) {
    assert_eq!(LIVE.load(Relaxed), 0);
    run();
    assert_eq!(LIVE.load(Relaxed), 0);
    REMAINING.store(CAPACITY, Relaxed);
}
