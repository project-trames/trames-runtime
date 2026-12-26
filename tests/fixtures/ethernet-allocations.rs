// SPDX-License-Identifier: GPL-3.0-or-later
//! Compiled only for the allocation probe. The timed benchmark binary
//! always uses its normal allocator, without an instrumentation branch.
use super::*;
#[cfg(feature = "bomalloc")]
use bomalloc::BoGlobalAllocator as Backend;
#[cfg(not(feature = "bomalloc"))]
use std::alloc::System as Backend;
use std::alloc::{GlobalAlloc, Layout};

struct Probe;
#[global_allocator]
static ALLOCATOR: Probe = Probe;
static ACTIVE: AtomicBool = AtomicBool::new(false);
static CALLS: AtomicU64 = AtomicU64::new(0);
static BYTES: AtomicU64 = AtomicU64::new(0);

fn record(size: usize) {
    if ACTIVE.load(Ordering::Relaxed) {
        CALLS.fetch_add(1, Ordering::Relaxed);
        BYTES.fetch_add(size as u64, Ordering::Relaxed);
    }
}

// SAFETY: all operations delegate to the selected allocator, preserving
// the caller's pointer, layout and size. Atomic bookkeeping never allocates.
unsafe impl GlobalAlloc for Probe {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { Backend.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { Backend.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record(new_size);
        unsafe { Backend.realloc(ptr, layout, new_size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { Backend.dealloc(ptr, layout) }
    }
}

pub(super) fn profile(samples: usize) {
    let ctx = Context::new(Path::Ethernet, 1);
    let pair = Pair::new(&ctx, Protocol::Udp, 0);
    let data = [0x5a; 64];
    let mut buf = [0; 64];
    let mut transfer = || {
        let end = Instant::now() + Duration::from_secs(15);
        pair.exact_send(&pair.a, &data, end);
        // Endpoint::recv verifies the contents of the returned datagram.
        pair.exact_recv(&pair.b, &mut buf, end);
    };
    for _ in 0..20 {
        transfer();
    }
    println!("sample,allocations,requested_bytes");
    for sample in 0..samples {
        CALLS.store(0, Ordering::Relaxed);
        BYTES.store(0, Ordering::Relaxed);
        ACTIVE.store(true, Ordering::Relaxed);
        transfer();
        ACTIVE.store(false, Ordering::Relaxed);
        println!(
            "{sample},{},{}",
            CALLS.load(Ordering::Relaxed),
            BYTES.load(Ordering::Relaxed)
        );
    }
}
