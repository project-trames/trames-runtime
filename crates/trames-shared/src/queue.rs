// SPDX-License-Identifier: GPL-3.0-or-later
//! Object-local FIFO shared by exclusive handoff and broadcast completion.
//! Hold the enclosing gate, then at most one link gate. Allocate before
//! entering, retain removed tickets until after leaving, wake outside both.
use crate::Lock;
use alloc::sync::{Arc, Weak};

mod completions;
pub use completions::{Completed, Completions, Receipt};
mod backlog;
pub use backlog::Backlog;
mod records;
pub use records::{Record, Records};
mod requests;
pub use requests::{Batch, Prepared, Registration, Requests};

#[cfg(feature = "hosted")]
pub use std::sync::Mutex as Gate;

#[cfg(not(feature = "hosted"))]
mod resident;
#[cfg(not(feature = "hosted"))]
pub use resident::Gate;

pub struct Resident;
impl ShortLocks for Resident {
    type Gate<T> = Gate<T>;
}

/// Only queue links and handoff state use these nested, non-sleeping gates.
/// A Guest implementation disables local preemption through the last drop.
pub trait ShortLocks: 'static {
    type Gate<T>: Lock<T>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum Park {
    /// The scheduler may release the slot. A later offer sends a wake.
    Sleep,
    /// Release won before publication. Schedule the continuation immediately.
    Ready,
}

pub struct List<P: ShortLocks, W> {
    front: Option<Arc<Ticket<P, W>>>,
    back: Weak<Ticket<P, W>>,
}
pub struct Ticket<P: ShortLocks, W> {
    pub target: W,
    // Taken on selection or cancellation, including a one-element queue.
    links: P::Gate<Option<Links<P, W>>>,
}
struct Links<P: ShortLocks, W> {
    prev: Weak<Ticket<P, W>>,
    next: Option<Arc<Ticket<P, W>>>,
    parked: bool,
}
impl<P: ShortLocks, W> Ticket<P, W> {
    /// A missing outer option means the cursor itself was cancelled.
    /// Keep the ticket alive through guard drop, even on the last link.
    #[cfg(not(feature = "hosted"))]
    pub(crate) fn successor(&self) -> Option<Option<Arc<Self>>> {
        self.links.guard().as_ref().map(|links| links.next.clone())
    }

    pub fn new(target: W) -> Arc<Self> {
        Arc::new(Self {
            target,
            links: P::Gate::from(Some(Links {
                prev: Weak::new(),
                next: None,
                parked: false,
            })),
        })
    }
}
impl<P: ShortLocks, W> Default for List<P, W> {
    fn default() -> Self {
        Self {
            front: None,
            back: Weak::new(),
        }
    }
}
impl<P: ShortLocks, W> List<P, W> {
    #[cfg(not(feature = "hosted"))]
    pub(crate) fn front(&self) -> Option<Arc<Ticket<P, W>>> {
        self.front.clone()
    }

    pub fn is_empty(&self) -> bool {
        self.front.is_none()
    }

    pub fn push(&mut self, ticket: &Arc<Ticket<P, W>>) {
        if let Some(last) = self.back.upgrade() {
            ticket.links.guard().as_mut().unwrap().prev = self.back.clone();
            last.links.guard().as_mut().unwrap().next = Some(ticket.clone());
        } else {
            self.front = Some(ticket.clone());
        }
        self.back = Arc::downgrade(ticket);
    }

    pub fn commit_park(&self, ticket: &Ticket<P, W>) -> Park {
        let mut slot = ticket.links.guard();
        let Some(links) = slot.as_mut() else {
            return Park::Ready;
        };
        links.parked = true;
        Park::Sleep
    }

    pub fn pop(&mut self) -> Option<(Arc<Ticket<P, W>>, bool)> {
        let ticket = self.front.clone()?;
        let parked = self.unlink(&ticket).expect("linked queue head");
        Some((ticket, parked))
    }

    pub fn unlink(&mut self, ticket: &Ticket<P, W>) -> Option<bool> {
        let Links { prev, next, parked } = ticket.links.guard().take()?;
        if let Some(next) = &next {
            next.links.guard().as_mut().unwrap().prev = prev.clone();
        } else {
            self.back = prev.clone();
        }
        if let Some(prev) = prev.upgrade() {
            prev.links.guard().as_mut().unwrap().next = next;
        } else {
            self.front = next;
        }
        Some(parked)
    }
}
