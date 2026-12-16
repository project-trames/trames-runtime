// SPDX-License-Identifier: GPL-3.0-or-later
//! Internal executor ownership. This is only for scheduler bookkeeping,
//! never Linux locks or task waits. The CPU remains in the same synchronous
//! turn. No preemption gate covers object code, allocation or a device call.
//! Lock order is epoch then domain / preemption metadata. Device interrupts
//! must defer scheduler reentry until their current turn has released it.
use alloc::sync::Arc;
use trames_shared::{sync::ControlMutex, IoSignal};

pub(super) type Guard<'a, T> = trames_shared::sync::MutexGuard<'a, T>;
#[derive(Default)]
pub(super) struct ControlLock<T>(ControlMutex<T>);
impl<T> ControlLock<T> {
    pub(super) fn new(value: T) -> Self {
        Self(ControlMutex::new(value))
    }
    pub(super) fn lock(&self) -> Guard<'_, T> {
        self.0.lock().unwrap()
    }
}

/// One sleeper per CPU index. Serialize installation and removal with
/// the epoch. A wake after unlock but before idle is sticky on the signal.
#[derive(Default)]
pub(super) struct IdleSlot(trames_shared::state::Slot<Option<Arc<IoSignal>>>);
impl IdleSlot {
    pub(super) fn arm(&self, signal: Arc<IoSignal>) {
        assert!(self.0.replace(Some(signal)).is_none());
    }
    pub(super) fn notify_one(&self) {
        if let Some(signal) = self.0.take() {
            signal.notify();
        }
    }
    pub(super) fn disarm(&self) {
        drop(self.0.take());
    }
}
