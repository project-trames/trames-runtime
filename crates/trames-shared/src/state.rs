// SPDX-License-Identifier: GPL-3.0-or-later
//! Short, object-local state exchanges. A callback can only inspect resident
//! scalars, clone existing references or move prepared values. Return the
//! previous value to the caller for destruction after unlocking. Never call
//! a provider, wait for a byte guard or allocate under this lock.
#[cfg(not(feature = "hosted"))]
use crate::{queue::Gate, Lock};
#[cfg(feature = "hosted")]
use parking_lot::Mutex as Gate;

pub struct Slot<T>(Gate<T>);
impl<T: Default> Default for Slot<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}
impl<T> Slot<T> {
    pub fn new(value: T) -> Self {
        Self(Gate::from(value))
    }
    #[inline]
    pub fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        #[cfg(feature = "hosted")]
        let mut state = self.0.lock();
        #[cfg(not(feature = "hosted"))]
        let mut state = self.0.guard();
        f(&mut *state)
    }
    #[inline]
    pub fn replace(&self, value: T) -> T {
        self.with(|slot| core::mem::replace(slot, value))
    }
}
impl<T: Copy> Slot<T> {
    #[inline]
    pub fn get(&self) -> T {
        self.with(|slot| *slot)
    }
}
impl<T: ?Sized> Slot<alloc::sync::Arc<T>> {
    #[inline]
    pub fn load(&self) -> alloc::sync::Arc<T> {
        self.with(|slot| slot.clone())
    }
}
impl<T: ?Sized> Slot<Option<alloc::sync::Arc<T>>> {
    #[inline]
    pub fn load(&self) -> Option<alloc::sync::Arc<T>> {
        self.with(|slot| slot.clone())
    }
}
