// SPDX-License-Identifier: GPL-3.0-or-later
//! Internal executor ownership. This is only for scheduler bookkeeping,
//! never Linux locks or task waits. The CPU remains in the same synchronous
//! turn. No preemption gate covers object code, allocation or a device call.
//! Lock order is epoch then domain / preemption metadata. Device interrupts
//! must defer scheduler reentry until their current turn has released it.
use super::{dispatch_exits, Cpu, Epoch, ExitRequests, Queues, Ticket};
use alloc::{sync::Arc, vec::Vec};
use core::ops::{Deref, DerefMut};
use trames_kernel::sync::batch::Batch;
use trames_shared::{sync::ControlMutex, IoSignal};

type ControlGuard<'a, T> = trames_shared::sync::MutexGuard<'a, T>;
#[derive(Default)]
pub(super) struct ControlLock<T>(ControlMutex<T>);
impl<T> ControlLock<T> {
    pub(super) fn new(value: T) -> Self {
        Self(ControlMutex::new(value))
    }
    pub(super) fn lock(&self) -> ControlGuard<'_, T> {
        self.0.lock().unwrap()
    }
}

/// Registration, selection and timeout are serialized by the queue itself.
/// Capture this exact sleep generation, never a slot number that another
/// task or deadline could have reused by the time the CPU is interrupted.
#[derive(Default)]
pub(super) struct Sleepers {
    armed: Vec<Option<Arc<IoSignal>>>,
    selected: Batch<Arc<IoSignal>>,
}

impl Sleepers {
    pub(super) fn arm(&mut self, slot: usize, signal: Arc<IoSignal>) {
        if self.armed.len() <= slot {
            self.armed.resize_with(slot + 1, || None);
        }
        assert!(self.armed[slot].replace(signal).is_none());
    }

    pub(super) fn select(&mut self, slot: usize) {
        if let Some(signal) = self.armed.get_mut(slot).and_then(Option::take) {
            self.selected.append(signal);
        }
    }

    pub(super) fn disarm(&mut self, slot: usize) {
        if let Some(signal) = self.armed.get_mut(slot) {
            drop(signal.take());
        }
    }
}

/// The selected CPU may run as soon as its signal is published. Release
/// queue ownership first, including on every early return and error path.
pub(super) struct QueueLock<C: Cpu>(ControlLock<Queues<C>>);

impl<C: Cpu> QueueLock<C> {
    pub(super) fn new(queues: Queues<C>) -> Self {
        Self(ControlLock::new(queues))
    }
    pub(super) fn lock(&self) -> QueueGuard<'_, C> {
        QueueGuard(Some(self.0.lock()), None)
    }
}

pub(super) struct QueueGuard<'a, C: Cpu>(
    Option<ControlGuard<'a, Queues<C>>>,
    Option<(&'a Epoch<C>, Arc<Ticket>)>,
);

impl<'a, C: Cpu> QueueGuard<'a, C> {
    pub(super) fn returning(&mut self, epoch: &'a Epoch<C>, ticket: Arc<Ticket>) {
        debug_assert!(self.1.is_none());
        self.1 = Some((epoch, ticket));
    }

    pub(super) fn selected_return(&mut self) -> Option<Arc<Ticket>> {
        let (_, ticket) = self.1.as_ref()?;
        if ticket.state() != trames_kernel::futex::State::Woken {
            return None;
        }
        // A terminal winner keeps the delivery bit. Consume the token
        // exactly once; Drop must not search for an already resumed wait.
        let (_, ticket) = self.1.take().unwrap();
        assert!(ticket.end_return());
        Some(ticket)
    }
}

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
        let mut exits = ExitRequests::default();
        if let Some((epoch, ticket)) = &self.1 {
            if ticket.end_return() && epoch.wake_parked(&mut q, ticket, &mut exits) {
                #[cfg(all(target_os = "none", feature = "handoff-probe"))]
                crate::handoff::Event::Unlocking.record();
                epoch.notify(&mut q);
            }
        }
        let selected = q.sleepers.selected.take();
        drop(q);
        dispatch_exits(exits);
        if let Some(selected) = selected {
            selected.drain(|signal| {
                signal.notify();
            });
        }
    }
}
