// SPDX-License-Identifier: GPL-3.0-or-later
//! Internal executor ownership. This is only for scheduler bookkeeping,
//! never Linux locks or task waits. The CPU remains in the same synchronous
//! turn. No preemption gate covers object code, allocation or a device call.
//! Lock order is epoch then domain / preemption metadata. Device interrupts
//! must defer scheduler reentry until their current turn has released it.
use alloc::sync::Arc;
use trames_shared::{sync::Mutex, Executors, IoSignal, IoWake};

struct Control(Arc<dyn Executors>);
impl IoWake for Control {
    fn wake_io(&self, signal: &Arc<IoSignal>) {
        self.0.wake_control(signal);
    }
}
pub(super) type Guard<'a, T> = trames_shared::sync::MutexGuard<'a, T>;
#[derive(Default)]
pub(super) struct ControlLock<T>(Mutex<T>);
impl<T> ControlLock<T> {
    pub(super) fn new(value: T) -> Self {
        Self(Mutex::new(value))
    }
    pub(super) fn lock(&self) -> Guard<'_, T> {
        if let Ok(guard) = self.0.try_lock() {
            return guard;
        }
        self.contended()
    }
    #[cold]
    fn contended(&self) -> Guard<'_, T> {
        let driver = trames_shared::executors().expect("resident executor context");
        let target: Arc<dyn IoWake> = Arc::new(Control(driver.clone()));
        let signal = IoSignal::new(0, Arc::downgrade(&target));
        loop {
            signal.reset();
            let _subscription = match self.0.lock_on(&signal) {
                Ok(guard) => return guard,
                Err(binding) => binding,
            };
            while !signal.ready() {
                driver.wait_control(&signal);
            }
        }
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
