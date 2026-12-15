// SPDX-License-Identifier: GPL-3.0-or-later
//! Model three scheduler entries in one process. No dependence on Linux TLS.
use alloc::{sync::Arc, vec::Vec};
use core::{
    cell::{Cell, RefCell},
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
};
use trames_kernel::fault_accounting::{fault, FaultCounts, FaultScope};

static CPU: AtomicUsize = AtomicUsize::new(0);
#[unsafe(no_mangle)]
pub fn trames_guest_cpu() -> usize {
    CPU.load(Relaxed)
}

#[repr(align(128))]
struct Aligned(Cell<usize>);
struct Held(usize);
static DROPS: AtomicUsize = AtomicUsize::new(0);
impl Drop for Held {
    fn drop(&mut self) {
        assert!(ALIGNED.try_with(|_| ()).is_err());
        DROPS.store(DROPS.load(Relaxed) * 10 + self.0, Relaxed);
    }
}
trames_kernel::thread_local! {
    static ALIGNED: Aligned = const { Aligned(Cell::new(0)) };
    static LIST: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
    static FLAG: Cell<bool> = const { Cell::new(false) };
    static INNER: Held = Held(1);
    static OUTER: Held = {
        assert!(OUTER.try_with(|_| ()).is_err());
        INNER.with(|v| assert_eq!(v.0, 1));
        Held(2)
    };
}

pub fn probe() {
    let counts = Arc::new(FaultCounts::default());
    let other = Arc::new(FaultCounts::default());
    for cpu in 0..3 {
        CPU.store(cpu, Relaxed);
        let before = super::arena::remaining();
        ALIGNED.with(|v| {
            assert_eq!(core::ptr::from_ref(v).addr() % 128, 0);
            assert_eq!(v.0.replace(cpu + 11), 0);
            assert!(!FLAG.get());
            FLAG.set(cpu != 1);
            assert_eq!(ALIGNED.with(|inner| inner.0.get()), cpu + 11);
        });
        OUTER.with(|v| assert_eq!(v.0, 2));
        assert_eq!(super::arena::remaining(), before);
        LIST.with_borrow_mut(|v| v.push(cpu));
        let _outer = FaultScope::enter(Some(counts.clone()));
        fault(false);
        {
            let inner = FaultScope::enter(None);
            fault(false);
            inner.install(other.clone());
            fault(true);
        }
        fault(true);
    }
    assert_eq!(counts.take(), [3, 3, 0, 0]);
    assert_eq!(other.take(), [0, 3, 0, 0]);
    for cpu in (0..3).rev() {
        CPU.store(cpu, Relaxed);
        assert_eq!(FLAG.get(), cpu != 1);
        assert_eq!(ALIGNED.with(|v| v.0.get()), cpu + 11);
        assert_eq!(LIST.take(), [cpu]);
        fault(true);
        // SAFETY: all scopes have ended. The CPU cannot be entered again.
        unsafe { trames_kernel::local::retire() };
        assert!(LIST.try_with(|_| ()).is_err());
        assert_eq!(DROPS.swap(0, Relaxed), 21);
    }
    assert_eq!(counts.take(), [0; 4]);
    assert_eq!(Arc::strong_count(&other), 1);
}
