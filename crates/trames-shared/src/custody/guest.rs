// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest structural custody. The executor must try admission before touching
//! published state, subscribe on contention and release all other permits
//! before parking. A kernel call stays on one vCPU until it returns, with no
//! guard, borrow or stack address in its continuation. Interrupt entry may
//! latch work but may not execute another task on this stack.
use crate::spin::{current, Preemption};
use core::{
    cell::{Cell, UnsafeCell},
    marker::PhantomData,
    ops::Deref,
    ptr,
    sync::atomic::{
        AtomicPtr,
        Ordering::{Acquire, Relaxed, Release},
    },
};

pub(super) struct ReentrantMutex<T> {
    owner: AtomicPtr<Preemption>,
    depth: Cell<usize>,
    value: UnsafeCell<T>,
}

// SAFETY: each live executor has a distinct, permanent Preemption word.
// A successful first acquisition excludes every other vCPU from depth
// and value until the final guard releases the owner word. Recursion
// only gives shared access to T. Custody's RefCell checks actual borrows.
unsafe impl<T: Send> Sync for ReentrantMutex<T> {}

pub(super) struct ReentrantMutexGuard<'a, T> {
    lock: &'a ReentrantMutex<T>,
    _local: PhantomData<*mut ()>,
}
impl<T> ReentrantMutex<T> {
    pub(super) fn new(value: T) -> Self {
        Self {
            owner: AtomicPtr::new(ptr::null_mut()),
            depth: Cell::new(0),
            value: UnsafeCell::new(value),
        }
    }
    pub(super) fn is_owned_by_current_thread(&self) -> bool {
        self.owner.load(Relaxed) == ptr::from_ref(current()).cast_mut()
    }
    pub(super) fn is_locked(&self) -> bool {
        !self.owner.load(Relaxed).is_null()
    }
    pub(super) fn data_ptr(&self) -> *mut T {
        self.value.get()
    }
    pub(super) fn try_lock(&self) -> Option<ReentrantMutexGuard<'_, T>> {
        let me = ptr::from_ref(current()).cast_mut();
        if self.owner.load(Relaxed) != me {
            self.owner
                .compare_exchange(ptr::null_mut(), me, Acquire, Relaxed)
                .ok()?;
        }
        self.depth.set(
            self.depth
                .get()
                .checked_add(1)
                .expect("custody recursion overflow"),
        );
        Some(ReentrantMutexGuard {
            lock: self,
            _local: PhantomData,
        })
    }
    // Synchronous methods can only be used on a private object or inside
    // an admitted operation. Contention belongs at the task/mm boundary.
    pub(super) fn lock(&self) -> ReentrantMutexGuard<'_, T> {
        self.try_lock()
            .expect("shared Guest access requires structural admission")
    }
}
impl<'a, T> ReentrantMutexGuard<'a, T> {
    pub(super) fn remutex(guard: &Self) -> &'a ReentrantMutex<T> {
        guard.lock
    }
}
impl<T> Deref for ReentrantMutexGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: this local guard retains the owning executor's acquisition.
        unsafe { &*self.lock.data_ptr() }
    }
}
impl<T> Drop for ReentrantMutexGuard<'_, T> {
    fn drop(&mut self) {
        let remaining = self.lock.depth.get() - 1;
        self.lock.depth.set(remaining);
        if remaining == 0 {
            self.lock.owner.store(ptr::null_mut(), Release);
        }
    }
}
