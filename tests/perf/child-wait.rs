// SPDX-License-Identifier: GPL-3.0-or-later
//! Count allocations around one published exit and one accepted wait.
//! Compile against the hosted trames-kernel and trames-memory build.
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::{
    atomic::{AtomicUsize, Ordering::Relaxed},
    Arc,
};
use trames_kernel::children::{Child, Children, Wait, WaitCall};
use trames_memory::{Memory, Permissions};

struct Counter;
static N: AtomicUsize = AtomicUsize::new(0);
// SAFETY: the counter cannot allocate. Forward every operation and layout
// unchanged to System. Only successful runs report allocation counts.
unsafe impl GlobalAlloc for Counter {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        N.fetch_add(1, Relaxed);
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) }
    }
}
#[global_allocator]
static ALLOC: Counter = Counter;

fn main() {
    println!("WaitCall bytes {}", std::mem::size_of::<WaitCall>());
    let mut mem = Memory::default();
    mem.map(0x1000, 4096, Permissions::RW).unwrap();
    let ns = Default::default();
    for with_fd in [false, true] {
        let parent = Arc::new(Children::default());
        let mut sum = 0;
        for turn in 0..=1000 {
            let child = Arc::new(Child::default());
            child.attach(Some(&parent), 42, 1, 0);
            let _pid = with_fd.then(|| child.pidfd(42));
            let count = N.load(Relaxed);
            child.exited(0);
            if turn != 0 {
                sum += N.load(Relaxed) - count;
            }
        }
        println!("child exit pidfd={with_fd} allocations={sum}");
    }
    for reuse in [false, true] {
        for (number, args) in [
            (260, [42, 0x1000, 0, 0, 0, 0]),
            (260, [42, 0x1000, 0, 0x1100, 0, 0]),
            (95, [0, 0, 0x1000, 4, 0, 0]),
            (95, [0, 0, 0x1000, 4, 0x1100, 0]),
        ] {
            let mut parent = Arc::new(Children::default());
            let mut sum = 0;
            for turn in 0..=1000 {
                if !reuse {
                    parent = Arc::new(Children::default());
                }
                let child = Arc::new(Child::default());
                child.attach(Some(&parent), 42, 1, 0);
                child.exited(0);
                let mut call = WaitCall::accepted(Wait::prepare(1, number, args).unwrap());
                let count = N.load(Relaxed);
                let result = call.check(&parent, &ns, 1, &mut mem);
                let allocations = N.load(Relaxed) - count;
                assert_eq!(result, Some(Ok(if number == 260 { 42 } else { 0 })));
                if turn != 0 {
                    sum += allocations;
                }
            }
            println!("reuse={reuse} {number} {args:?} allocations={sum}");
        }
    }
}
