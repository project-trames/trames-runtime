// SPDX-License-Identifier: GPL-3.0-or-later
//! Resident queue links and other bounded Guest critical sections.
//! The entry path supplies the current vCPU and defers any interrupt which
//! could reenter the same gate. Only an explicit scheduler boundary consumes
//! a preemption request. Unlocking must never switch stacks or run callbacks.
use super::{Lock, ShortLocks};
#[cfg(test)]
use core::sync::atomic::Ordering::Relaxed;
use core::{
    marker::PhantomData,
    ops::DerefMut,
    sync::atomic::{
        AtomicUsize,
        Ordering::{AcqRel, Acquire},
    },
};
pub use trames_shared::spin::{Guard, Preemption, SpinLock};

/// One consumer per vCPU, multiple concurrent producers. The ready queue
/// owns work and its ordering. This word only coalesces idle notifications.
#[derive(Default)]
pub struct Idle(AtomicUsize);

impl Idle {
    const WAITING: usize = 1;
    const PENDING: usize = 2;

    pub const fn new() -> Self {
        Self(AtomicUsize::new(0))
    }

    /// After publishing work, send an interrupt only for the first pending
    /// event to an armed CPU. The acquire also observes its interrupt target.
    #[must_use]
    pub fn notify(&self) -> bool {
        self.0.fetch_or(Self::PENDING, AcqRel) == Self::WAITING
    }

    /// Enter with interrupts masked, after finding no work. The architecture
    /// must atomically enable interrupts and sleep (or observe an interrupt
    /// already pending), then restore the mask. No object guard spans this
    /// call. False indicates an unrelated interrupt; recheck work before idle.
    #[must_use]
    pub fn wait(&self, sleep: impl FnOnce()) -> bool {
        if self.0.fetch_or(Self::WAITING, AcqRel) & Self::PENDING == 0 {
            sleep();
        }
        self.0.swap(0, Acquire) & Self::PENDING != 0
    }
}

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
