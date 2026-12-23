// SPDX-License-Identifier: GPL-3.0-or-later
//! Group control snapshots belong to the selected original members. Delivery
//! can enter another group transaction, so it only consumes owned handles.
use super::{Participant, TaskGroup};
use crate::lifecycle::{decode_status, encode_status, wait::exit::Batch};
use alloc::sync::Arc;
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// A task may observe a group exit request before cleanup publishes the final
/// result. Only the group's owner writes this word, under the membership guard.
#[derive(Default)]
pub struct Termination(AtomicU64);
impl Termination {
    pub fn pending(&self) -> Option<i32> {
        decode_status(self.0.load(Relaxed))
    }
}

#[must_use]
pub struct Targets<T, I> {
    interrupts: Batch<I>,
    members: Batch<Arc<T>>,
}
impl<T, I> Targets<T, I> {
    /// Kick bound executors, publish the parent notice, then wake members.
    pub fn deliver(
        self,
        interrupt: impl FnMut(I),
        publish: impl FnOnce(),
        wake: impl FnMut(Arc<T>),
    ) {
        self.interrupts.drain(interrupt);
        publish();
        self.members.drain(wake);
    }
}
impl<T: Participant> TaskGroup<T> {
    /// A new CPU clock deadline affects currently executing members only.
    /// An executor binding after this snapshot sees the published deadline.
    pub(crate) fn accounting_targets(&self, caller: Option<&T>) -> Batch<T::Interrupt> {
        let mut targets = Batch::Empty;
        for task in self.originals() {
            if caller.is_some_and(|t| core::ptr::eq(t, task.as_ref())) {
                continue;
            }
            if let Some(target) = task.execution().interrupt_target() {
                targets.append(target);
            }
        }
        targets
    }
    /// One traversal. A retiring member may still have a bound executor.
    pub fn targets(&self) -> Targets<T, T::Interrupt> {
        let mut targets = Targets {
            interrupts: Batch::Empty,
            members: Batch::Empty,
        };
        for task in self.originals() {
            if let Some(interrupt) = task.execution().interrupt_target() {
                targets.interrupts.append(interrupt);
            }
            if task.live() {
                targets.members.append(task);
            }
        }
        targets
    }

    pub fn request_exit(
        &mut self,
        termination: &Termination,
        status: i32,
    ) -> (i32, Option<Targets<T, T::Interrupt>>) {
        let status = self.begin_group_exit(status);
        if termination.pending().is_some() {
            return (status, None);
        }
        termination.0.store(encode_status(status), Relaxed);
        self.kill();
        (status, Some(self.targets()))
    }
}
