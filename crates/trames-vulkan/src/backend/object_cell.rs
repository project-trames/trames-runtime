// SPDX-License-Identifier: GPL-3.0-or-later
//! Local command borrows belong to one pool lease. Shared resource borrows use
//! atomic alias bookkeeping; the arena read/write lease already orders the data.
//! These cells intentionally are not Sync on their own. The only cross-thread
//! access is the audited recording interface of the private OwnedBackend envelope.
use super::Kind;
use std::{
    cell::{Ref, RefCell, RefMut, UnsafeCell},
    ops::{Deref, DerefMut},
    sync::atomic::{AtomicIsize, Ordering},
};
pub(super) enum ObjectCell<T> {
    Local(RefCell<T>),
    Shared(Shared<T>),
}
pub(super) struct Shared<T> {
    value: UnsafeCell<T>,
    borrows: AtomicIsize,
}
impl<T> ObjectCell<T> {
    pub(super) fn new(value: T) -> Self {
        Self::Shared(Shared {
            value: UnsafeCell::new(value),
            borrows: AtomicIsize::new(0),
        })
    }
    pub(super) fn for_kind(value: T, kind: Kind) -> Self {
        if kind == Kind::CommandBuffer {
            Self::Local(RefCell::new(value))
        } else {
            Self::new(value)
        }
    }
    pub(super) fn borrow(&self) -> Read<'_, T> {
        match self {
            Self::Local(value) => Read::Local(value.borrow()),
            Self::Shared(value) => {
                let mut count = value.borrows.load(Ordering::Relaxed);
                loop {
                    assert!(
                        (0..isize::MAX).contains(&count),
                        "resource already mutably borrowed or borrow count exhausted"
                    );
                    match value.borrows.compare_exchange_weak(
                        count,
                        count + 1,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    ) {
                        Ok(_) => break,
                        Err(current) => count = current,
                    }
                }
                Read::Shared(SharedRead(value))
            }
        }
    }
    pub(super) fn borrow_mut(&self) -> Write<'_, T> {
        match self {
            Self::Local(value) => Write::Local(value.borrow_mut()),
            Self::Shared(value) => {
                value
                    .borrows
                    .compare_exchange(0, -1, Ordering::Relaxed, Ordering::Relaxed)
                    .expect("resource already borrowed");
                Write::Shared(SharedWrite(value))
            }
        }
    }
    pub(super) fn get_mut(&mut self) -> &mut T {
        match self {
            Self::Local(value) => value.get_mut(),
            Self::Shared(value) => value.value.get_mut(),
        }
    }
}
impl<T: Default> Default for ObjectCell<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}
pub(super) struct SharedRead<'a, T>(&'a Shared<T>);
impl<T> Deref for SharedRead<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: the borrow count excludes mutable aliases for this guard's
        // lifetime. The enclosing arena lease provides cross-thread ordering.
        unsafe { &*self.0.value.get() }
    }
}
impl<T> Drop for SharedRead<'_, T> {
    fn drop(&mut self) {
        self.0.borrows.fetch_sub(1, Ordering::Relaxed);
    }
}
pub(super) struct SharedWrite<'a, T>(&'a Shared<T>);
impl<T> Deref for SharedWrite<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: -1 reserves the sole borrow; all data writers also hold the
        // arena's exclusive lease. No resource writer runs under a read lease.
        unsafe { &*self.0.value.get() }
    }
}
impl<T> DerefMut for SharedWrite<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: the unique guard excludes every other resource borrow.
        unsafe { &mut *self.0.value.get() }
    }
}
impl<T> Drop for SharedWrite<'_, T> {
    fn drop(&mut self) {
        self.0.borrows.store(0, Ordering::Relaxed);
    }
}
pub(super) enum Read<'a, T> {
    Local(Ref<'a, T>),
    Shared(SharedRead<'a, T>),
}
impl<T> Deref for Read<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        match self {
            Self::Local(v) => v,
            Self::Shared(v) => v,
        }
    }
}
pub(super) enum Write<'a, T> {
    Local(RefMut<'a, T>),
    Shared(SharedWrite<'a, T>),
}
impl<T> Deref for Write<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        match self {
            Self::Local(v) => v,
            Self::Shared(v) => v,
        }
    }
}
impl<T> DerefMut for Write<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        match self {
            Self::Local(v) => v,
            Self::Shared(v) => v,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn failed_aliases_preserve_original_borrow_lifetimes() {
        for kind in [Kind::Buffer, Kind::CommandBuffer] {
            let cell = ObjectCell::for_kind(7u64, kind);
            let a = cell.borrow();
            let b = cell.borrow();
            assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _bad = cell.borrow_mut();
            }))
            .is_err());
            assert_eq!((*a, *b), (7, 7));
            drop(a);
            drop(b);
            let mut value = cell.borrow_mut();
            *value = 11;
            assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _bad = cell.borrow();
            }))
            .is_err());
            drop(value);
            assert_eq!(*cell.borrow(), 11);
        }
    }
    #[test]
    fn arena_ordered_resource_reads_share_only_atomic_borrow_bookkeeping() {
        struct Envelope(ObjectCell<u64>);
        // Same private envelope contract as Context: readers only borrow shared
        // resource data, writers hold the outer exclusive arena lease.
        unsafe impl Send for Envelope {}
        unsafe impl Sync for Envelope {}
        let arena = std::sync::Arc::new(std::sync::RwLock::new(Envelope(ObjectCell::new(7))));
        std::thread::scope(|scope| {
            for _ in 0..8 {
                let arena = arena.clone();
                scope.spawn(move || {
                    let read = arena.read().unwrap();
                    for _ in 0..2000 {
                        let a = read.0.borrow();
                        let b = read.0.borrow();
                        assert_eq!((*a, *b), (7, 7));
                    }
                });
            }
        });
        let write = arena.write().unwrap();
        *write.0.borrow_mut() = 11;
        assert_eq!(*write.0.borrow(), 11);
    }
}
