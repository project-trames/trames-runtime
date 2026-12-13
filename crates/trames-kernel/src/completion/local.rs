// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest-local completion queue. One short critical section per link
//! change. No allocation, target destruction or scheduler call inside it.
use super::Events;
use crate::sync::{
    mutex::{Park, Wake},
    queue::{List, Ticket},
    Lock, ShortLocks,
};
use alloc::sync::Arc;

pub struct Local<P: ShortLocks, W>(Arc<P::Gate<List<P, W>>>);

impl<P: ShortLocks, W> Default for Local<P, W> {
    fn default() -> Self {
        Self(Arc::new(P::Gate::from(List::default())))
    }
}

#[must_use]
pub struct Registration<P: ShortLocks, W> {
    queue: Arc<P::Gate<List<P, W>>>,
    ticket: Arc<Ticket<P, W>>,
}

impl<P: ShortLocks, W> Registration<P, W> {
    /// After saving progress, under scheduler protection against an
    /// immediate wake. A detached ticket must resume without sleeping.
    pub fn commit_park(&self) -> Park {
        self.queue.guard().commit_park(&self.ticket)
    }
}
impl<P: ShortLocks, W> Drop for Registration<P, W> {
    fn drop(&mut self) {
        self.queue.guard().unlink(&self.ticket);
    }
}

impl<P: ShortLocks, W: Wake + Clone> Events for Local<P, W> {
    type Target = W;
    type Subscription = Registration<P, W>;
    fn register(&self, target: &W) -> Self::Subscription {
        let ticket = Ticket::new(target.clone());
        self.0.guard().push(&ticket);
        Registration {
            queue: self.0.clone(),
            ticket,
        }
    }
    fn broadcast(&self) {
        loop {
            // End the guard before testing the result or waking a task.
            let next = self.0.guard().pop();
            let Some((ticket, parked)) = next else { return };
            if parked {
                ticket.target.wake();
            }
        }
    }
}
