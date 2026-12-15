// SPDX-License-Identifier: GPL-3.0-or-later
//! One running execution in an address space. The domain serializes mutations
//! with entry and removal. No backend callback or wake runs in these methods
//! except retire, which consumes a detached lease on its original actor.
use crate::{
    barrier::{Dispatch, Participants},
    completion::Events,
};
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering::Relaxed};

pub mod budget;
pub mod checkpoint;
pub mod dependencies;
pub mod handoff;

pub struct Lease<I, P, E: Events> {
    target: Option<I>,
    pending: Arc<AtomicBool>,
    barriers: Participants<E>,
    parked: Option<Arc<P>>,
    scoped: bool,
}

impl<I, P, E: Events> Lease<I, P, E> {
    /// Already accepted work in an owned scope may finish during a pause.
    /// A stopped scheduler still forbids starting its optional CPU batch.
    pub fn enter(
        pending: &Arc<AtomicBool>,
        scoped: bool,
        paused: bool,
        stopped: bool,
    ) -> Option<Self> {
        if !scoped && (paused || stopped) {
            return None;
        }
        pending.store(stopped, Relaxed);
        Some(Self {
            target: None,
            pending: pending.clone(),
            barriers: Participants::default(),
            parked: None,
            scoped,
        })
    }

    /// Release the previous target only after leaving the domain lock.
    #[must_use]
    pub fn bind(&mut self, target: I, paused: bool) -> (Option<I>, bool) {
        let previous = self.target.replace(target);
        (
            previous,
            (self.scoped || !paused) && !self.pending.load(Relaxed),
        )
    }

    pub fn barrier(&mut self, request: &Dispatch<E>, slot: usize, caller: usize) -> Option<&I> {
        if !self.barriers.enlist(request, slot, caller, &self.pending) {
            return None;
        }
        self.target.as_ref()
    }

    pub fn interrupt(&self) -> (Option<&I>, Option<&Arc<P>>) {
        self.pending.store(true, Relaxed);
        (self.target.as_ref(), self.parked.as_ref())
    }

    /// Check and publish under the same domain guard as barrier enlistment.
    /// No view changes hands on refusal.
    pub fn park(&mut self, make: impl FnOnce() -> Arc<P>) -> Option<Arc<P>> {
        if self.parked.is_some() || !self.barriers.is_empty() {
            return None;
        }
        let record = make();
        self.parked = Some(record.clone());
        Some(record)
    }

    /// Slot numbers can be reused. Only a successful mapping handoff to
    /// this particular parked actor may withdraw its mapping interrupt.
    pub fn resume(&mut self, record: &Arc<P>, stopped: bool) {
        if self
            .parked
            .as_ref()
            .is_some_and(|old| Arc::ptr_eq(old, record))
        {
            self.parked = None;
            if self.barriers.is_empty() && !stopped {
                self.pending.store(false, Relaxed);
            }
        }
    }

    pub fn retire(self) {
        self.barriers.retire();
    }
}

#[cfg(test)]
mod tests;
