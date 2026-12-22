// SPDX-License-Identifier: GPL-3.0-or-later
//! Freestanding cross-ISA context test. The standalone link arena has no
//! page tables. Guard leaves are exercised by the Session board.
use alloc::alloc::{alloc, dealloc, Layout};
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use trames_shared::kernel_stack::{Resume, Run, Stack};
static STACK_BYTES: AtomicUsize = AtomicUsize::new(0);
#[no_mangle]
pub fn trames_kernel_stack_allocate(bytes: usize) -> usize {
    // SAFETY: identical page layout in the release hook below.
    let base = unsafe { alloc(Layout::from_size_align(bytes, 4096).unwrap()) as usize };
    if base != 0 {
        STACK_BYTES.store(bytes, Relaxed);
    }
    base
}
#[no_mangle]
pub fn trames_kernel_stack_release(start: usize, bytes: usize) {
    unsafe {
        dealloc(
            start as *mut u8,
            Layout::from_size_align(bytes, 4096).unwrap(),
        )
    }
}
pub fn probe() {
    super::arena::with_capacity(super::arena::CAPACITY, transfers);
    // Exactly enough room for all resident pages. The subsequent control
    // allocation must fail cleanly and isolated() must see zero live blocks.
    let bytes = STACK_BYTES.swap(0, Relaxed);
    assert_ne!(bytes, 0);
    super::arena::with_capacity(bytes, || {
        let task = trames_shared::kernel_stack::TaskStack::default();
        assert!(task.prepare().is_none());
        assert_ne!(STACK_BYTES.load(Relaxed), 0);
        assert_eq!(super::arena::remaining(), 0);
    });
}
fn transfers() {
    let mut stack = Stack::allocate().unwrap();
    let addr = stack.call(|| {
        let value = core::hint::black_box([42u64; 16]);
        core::hint::black_box(value.as_ptr()) as usize
    });
    let caller = core::ptr::addr_of!(stack) as usize;
    assert!(caller.abs_diff(addr) > 4096);
    let first = stack.start(|cx| {
        let mut total = 0;
        for i in 0..4 {
            // SAFETY: only owned integers survive these transfers.
            if unsafe { cx.suspend(i) } == Resume::Cancel {
                break;
            }
            total += i + 1;
        }
        total
    });
    let Run::Waiting(a, 0) = first else { panic!() };
    let Run::Waiting(b, 1) = a.resume() else {
        panic!()
    };
    let (mut stack, count) = b.cancel();
    assert_eq!(count, 1);
    assert_eq!(stack.call(|| count + 1), 2);
    drop(stack);
    let task = trames_shared::kernel_stack::TaskStack::default();
    task.prepare().unwrap();
    let mut slot = 0usize;
    for n in 0..16 {
        task.dispatch(&mut slot, |current| {
            assert_eq!(*current, n);
            (
                (),
                Some(move |next: Option<&mut usize>| *next.unwrap() = n + 1),
            )
        });
        assert_eq!(task.run(|| n + 3), n + 3);
    }
    task.withdraw(&mut slot);
    assert_eq!(slot, 16);
    task.retire();
}
