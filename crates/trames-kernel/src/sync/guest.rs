// SPDX-License-Identifier: GPL-3.0-or-later
//! Resident queue links and other bounded Guest critical sections.
//! The entry path supplies the current vCPU and defers any interrupt which
//! could reenter the same gate. Only an explicit scheduler boundary consumes
//! a preemption request. Unlocking must never switch stacks or run callbacks.
use super::{Lock, ShortLocks};
#[cfg(test)]
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use core::{marker::PhantomData, ops::DerefMut};
pub use trames_shared::spin::{Guard, Idle, Preemption, SpinLock};

/// Single-vCPU admission for synchronous queue edits. No other CPU can own
/// the gate, so contention indicates illegal local reentry. Multiple vCPUs
/// must use bounded acquisition and an explicit retry policy.
pub trait SingleCpu: 'static {
    fn preemption() -> &'static Preemption;
}
pub struct Local<C>(PhantomData<fn() -> C>);
// Even a Send payload must not make a single-CPU gate shareable.
pub struct Gate<C, T>(SpinLock<T>, PhantomData<*mut C>);
impl<C, T> From<T> for Gate<C, T> {
    fn from(value: T) -> Self {
        Self(SpinLock::new(value), PhantomData)
    }
}
impl<C: SingleCpu, T> Lock<T> for Gate<C, T> {
    fn guard(&self) -> impl DerefMut<Target = T> {
        self.0
            .try_lock(C::preemption(), 0)
            .expect("recursive single-CPU gate")
    }
}
impl<C: SingleCpu> ShortLocks for Local<C> {
    type Gate<T> = Gate<C, T>;
}

#[cfg(test)]
mod tests;
