// SPDX-License-Identifier: GPL-3.0-or-later
//! Object-local FIFO shared by exclusive handoff and broadcast completion.
//! Hold the enclosing gate, then at most one link gate. Allocate before
//! entering, retain removed tickets until after leaving, wake outside both.
use super::{mutex::Park, Lock, ShortLocks};
use alloc::sync::{Arc, Weak};

pub(crate) struct List<P: ShortLocks, W> {
    front: Option<Arc<Ticket<P, W>>>,
    back: Weak<Ticket<P, W>>,
}
pub(crate) struct Ticket<P: ShortLocks, W> {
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
