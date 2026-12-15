// SPDX-License-Identifier: GPL-3.0-or-later
//! Optional actor-local cold-fault accounting. No observer enters a page lock.
use alloc::sync::Arc;
use core::{
    cell::RefCell, sync::atomic::AtomicBool, sync::atomic::AtomicU64, sync::atomic::Ordering,
};
#[derive(Default)]
pub struct FaultCounts {
    counts: [AtomicU64; 4],
    kernel: AtomicBool,
}
impl FaultCounts {
    pub fn kernel(&self, kernel: bool) {
        self.kernel.store(kernel, Ordering::Relaxed);
    }
    pub fn take(&self) -> [u64; 4] {
        core::array::from_fn(|i| self.counts[i].swap(0, Ordering::Relaxed))
    }
}
crate::thread_local! {static CURRENT:RefCell<Option<Arc<FaultCounts>>>=const {RefCell::new(None)};}
pub struct FaultScope(Option<Arc<FaultCounts>>, core::marker::PhantomData<*mut ()>);
impl FaultScope {
    pub fn enter(counts: Option<Arc<FaultCounts>>) -> Self {
        Self(
            CURRENT.with(|current| current.replace(counts)),
            Default::default(),
        )
    }
    pub fn install(&self, counts: Arc<FaultCounts>) {
        CURRENT.with(|current| *current.borrow_mut() = Some(counts));
    }
}
impl Drop for FaultScope {
    fn drop(&mut self) {
        CURRENT.with(|current| *current.borrow_mut() = self.0.take());
    }
}
pub fn fault(major: bool) {
    CURRENT.with(|current| {
        if let Some(counts) = current.borrow().as_ref() {
            let i = usize::from(major) + usize::from(counts.kernel.load(Ordering::Relaxed)) * 2;
            counts.counts[i].fetch_add(1, Ordering::Relaxed);
        }
    });
}
