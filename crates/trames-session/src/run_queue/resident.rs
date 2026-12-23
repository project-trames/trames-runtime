// SPDX-License-Identifier: GPL-3.0-or-later
//! Internal executor ownership. This is only for scheduler bookkeeping,
//! never Linux locks or task waits. The CPU remains in the same synchronous
//! turn. No preemption gate covers object code, allocation or a device call.
//! Lock order is epoch then domain / preemption metadata. Device interrupts
//! must defer scheduler reentry until their current turn has released it.
use super::{deferred, Cpu, Queues};
use core::ops::{Deref, DerefMut};
use trames_shared::sync::{ControlMutex, MutexGuard};

pub(super) type ControlGuard<'a, T> = deferred::Guard<MutexGuard<'a, T>>;
#[derive(Default)]
pub(super) struct ControlLock<T>(ControlMutex<T>);
impl<T> ControlLock<T> {
    pub(super) fn new(value: T) -> Self {
        Self(ControlMutex::new(value))
    }
    pub(super) fn lock(&self) -> ControlGuard<'_, T> {
        deferred::Guard::new(self.0.lock().unwrap())
    }
    pub(super) fn try_lock(&self) -> Option<ControlGuard<'_, T>> {
        self.0.try_lock().ok().map(deferred::Guard::new)
    }
}

/// The selected CPU may run as soon as its signal is published. Release
/// queue ownership first, including on every early return and error path.
pub(super) struct QueueLock<C: Cpu>(ControlMutex<Queues<C>>);

impl<C: Cpu> QueueLock<C> {
    pub(super) fn new(queues: Queues<C>) -> Self {
        Self(ControlMutex::new(queues))
    }
    pub(super) fn lock(&self) -> QueueGuard<'_, C> {
        QueueGuard(Some(self.0.lock().unwrap()), deferred::Scope::enter())
    }
}

// Fields drop after Drop::drop has released the queue and notified selected CPUs.
pub(super) struct QueueGuard<'a, C: Cpu>(Option<MutexGuard<'a, Queues<C>>>, deferred::Scope);

impl<C: Cpu> Deref for QueueGuard<'_, C> {
    type Target = Queues<C>;
    fn deref(&self) -> &Self::Target {
        self.0.as_deref().unwrap()
    }
}
impl<C: Cpu> DerefMut for QueueGuard<'_, C> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0.as_deref_mut().unwrap()
    }
}
impl<C: Cpu> Drop for QueueGuard<'_, C> {
    fn drop(&mut self) {
        let mut q = self.0.take().unwrap();
        let selected = q.selected.take();
        drop(q);
        if let Some(selected) = selected {
            selected.drain(|signal| {
                signal.notify();
            });
        }
    }
}
