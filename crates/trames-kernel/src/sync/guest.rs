// SPDX-License-Identifier: GPL-3.0-or-later
//! Resident queue links and other bounded Guest critical sections.
//! The entry path supplies the current vCPU and defers any interrupt which
//! could reenter the same gate. Only an explicit scheduler boundary consumes
//! a preemption request. Unlocking must never switch stacks or run callbacks.
use super::{Lock, ShortLocks};
use core::{
    cell::UnsafeCell,
    marker::PhantomData,
    ops::{Deref, DerefMut},
    sync::atomic::{
        AtomicBool, AtomicUsize,
        Ordering::{AcqRel, Acquire, Relaxed, Release},
    },
};

const REQUESTED: usize = 1;
const LEVEL: usize = 2;

/// One word per vCPU. The low bit latches a scheduling hint across nested
/// critical sections. Protected data is published by the actual object lock.
pub struct Preemption(AtomicUsize);
impl Preemption {
    pub const fn new() -> Self {
        Self(AtomicUsize::new(0))
    }

    pub fn request(&self) {
        self.0.fetch_or(REQUESTED, Relaxed);
    }

    pub fn disabled(&self) -> bool {
        self.0.load(Relaxed) >= LEVEL
    }

    /// Called on the owning CPU after returning to a safe scheduling point.
    pub fn take_request(&self) -> bool {
        self.0
            .compare_exchange(REQUESTED, 0, Relaxed, Relaxed)
            .is_ok()
    }

    fn pin(&self) -> Pin<'_> {
        // Keep lock acquisition after disabling preemption, even when inlined.
        self.0
            .try_update(Acquire, Relaxed, |v| v.checked_add(LEVEL))
            .expect("preemption nesting overflow");
        Pin {
            state: &self.0,
            _local: PhantomData,
        }
    }
}
impl Default for Preemption {
    fn default() -> Self {
        Self::new()
    }
}

// A guard cannot restore local state on a different vCPU.
struct Pin<'a> {
    state: &'a AtomicUsize,
    _local: PhantomData<*mut ()>,
}
impl Drop for Pin<'_> {
    fn drop(&mut self) {
        self.state.fetch_sub(LEVEL, Release);
    }
}

pub struct SpinLock<T> {
    held: AtomicBool,
    data: UnsafeCell<T>,
}

// SAFETY: Access to the cell requires winning the exclusive acquire below.
// A release publishes every mutation before the next owner can obtain a
// reference. Transfer between owners requires T: Send. No guard is Send or
// Sync, and neither the pin nor scheduling hints grant access to the cell.
unsafe impl<T: Send> Sync for SpinLock<T> {}

impl<T> SpinLock<T> {
    pub const fn new(value: T) -> Self {
        Self {
            held: AtomicBool::new(false),
            data: UnsafeCell::new(value),
        }
    }

    /// One immediate attempt, then at most `retries` pause instructions.
    /// On failure release any outer guards before yielding or retrying.
    pub fn try_lock<'a>(&'a self, cpu: &'a Preemption, retries: u8) -> Option<Guard<'a, T>> {
        let pin = cpu.pin();
        if self
            .held
            .compare_exchange(false, true, Acquire, Relaxed)
            .is_ok()
        {
            return Some(Guard {
                lock: self,
                _pin: pin,
            });
        }
        for _ in 0..retries {
            core::hint::spin_loop();
            if !self.held.load(Relaxed)
                && self
                    .held
                    .compare_exchange(false, true, Acquire, Relaxed)
                    .is_ok()
            {
                return Some(Guard {
                    lock: self,
                    _pin: pin,
                });
            }
        }
        None
    }
}

#[must_use]
pub struct Guard<'a, T> {
    lock: &'a SpinLock<T>,
    _pin: Pin<'a>,
}
impl<T> Deref for Guard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: This guard exclusively owns the lock for this borrow.
        unsafe { &*self.lock.data.get() }
    }
}
impl<T> DerefMut for Guard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: The exclusive borrow of this guard excludes all aliases.
        unsafe { &mut *self.lock.data.get() }
    }
}
impl<T> Drop for Guard<'_, T> {
    fn drop(&mut self) {
        self.lock.held.store(false, Release);
        // Field drop restores the previous nesting level after publication.
    }
}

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
