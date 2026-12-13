// SPDX-License-Identifier: GPL-3.0-or-later
//! Sleepable mutex admission, independent of storage and executor. A queued
//! operation owns a registration. It never owns a guard or a stack borrow.
//! Lock order: one mutex queue, then at most one ticket link at a time.
use super::{
    queue::{List, Ticket},
    Lock, ShortLocks,
};
use alloc::sync::Arc;
use core::sync::atomic::{AtomicU8, Ordering};

/// Target a single original operation (including its generation). The
/// scheduler must ignore late delivery after cancellation. Never use a
/// numeric task ID alone. Called outside all queue and link gates.
pub trait Wake: 'static {
    fn wake(&self);
}

const FREE: u8 = 0;
const HELD: u8 = 1;
const CONTENDED: u8 = 2;

/// An object-local, non-reentrant admission policy. Access the protected
/// object only inside the supplied synchronous operation. This type does
/// not expose raw pointers or provide Sync for the protected storage.
pub struct Mutex<P: ShortLocks, W: Wake> {
    state: AtomicU8,
    queue: P::Gate<Queue<P, W>>,
}
struct Queue<P: ShortLocks, W: Wake> {
    waiting: List<P, W>,
    offered: Option<Arc<Ticket<P, W>>>,
}

/// Unique owner of a queued or offered acquisition. Drop cancels, including
/// after selection. Drop outside scheduler locks because it can wake a peer.
#[must_use]
pub struct Waiting<P: ShortLocks, W: Wake> {
    mutex: Arc<Mutex<P, W>>,
    ticket: Arc<Ticket<P, W>>,
    accepted: bool,
}

impl<P: ShortLocks, W: Wake> Default for Mutex<P, W> {
    fn default() -> Self {
        Self {
            state: AtomicU8::new(FREE),
            queue: P::Gate::from(Queue {
                waiting: List::default(),
                offered: None,
            }),
        }
    }
}
impl<P: ShortLocks, W: Wake> Queue<P, W> {
    fn selected(&self, ticket: &Arc<Ticket<P, W>>) -> bool {
        self.offered
            .as_ref()
            .is_some_and(|w| Arc::ptr_eq(w, ticket))
    }
    fn offer(&mut self, state: &AtomicU8) -> Option<Arc<Ticket<P, W>>> {
        let Some((ticket, parked)) = self.waiting.pop() else {
            state.store(FREE, Ordering::Release);
            return None;
        };
        self.offered = Some(ticket.clone());
        parked.then_some(ticket)
    }
}

struct Release<'a, P: ShortLocks, W: Wake>(&'a Mutex<P, W>);
impl<P: ShortLocks, W: Wake> Drop for Release<'_, P, W> {
    fn drop(&mut self) {
        let mutex = self.0;
        if mutex
            .state
            .compare_exchange(HELD, FREE, Ordering::Release, Ordering::Relaxed)
            .is_ok()
        {
            return;
        }
        // A queued contender changed HELD to CONTENDED. Even if all waiters
        // cancelled, only this owner may now publish FREE.
        let next = mutex.queue.guard().offer(&mutex.state);
        if let Some(ticket) = next {
            ticket.target.wake();
        }
    }
}

impl<P: ShortLocks, W: Wake> Mutex<P, W> {
    /// No allocation or queue gate on an uncontended acquisition.
    pub fn enter<R>(
        self: &Arc<Self>,
        target: impl FnOnce() -> W,
        operation: impl FnOnce() -> R,
    ) -> Result<R, Waiting<P, W>> {
        if self
            .state
            .compare_exchange(FREE, HELD, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            let ticket = Ticket::new(target());
            let mut queue = self.queue.guard();
            // Serialize publication with release. Seeing FREE acquires the
            // previous owner's writes, otherwise release must visit the queue.
            if self.state.swap(CONTENDED, Ordering::Acquire) != FREE {
                queue.waiting.push(&ticket);
                return Err(Waiting {
                    mutex: self.clone(),
                    ticket,
                    accepted: false,
                });
            }
            self.state.store(HELD, Ordering::Relaxed);
            drop(queue);
            // A discarded target can itself reenter the scheduler. Retain
            // it until after the newly acquired permit has been released.
            let _release = Release(self);
            return Ok(operation());
        }
        let _release = Release(self);
        Ok(operation())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum Park {
    /// The scheduler may release the slot. A later offer sends a wake.
    Sleep,
    /// Release won before publication. Schedule the continuation immediately.
    Ready,
}

impl<P: ShortLocks, W: Wake> Waiting<P, W> {
    /// Commit only after saving progress and unwinding the operation stack,
    /// under scheduler protection against an immediate wake.
    pub fn commit_park(&self) -> Park {
        let queue = self.mutex.queue.guard();
        queue.waiting.commit_park(&self.ticket)
    }
    /// Spurious wakes retain the exact same registration and queue position.
    /// An accepted handoff synchronizes through the queue gate, not a host
    /// notification. No new entrant may steal this reservation.
    pub fn resume<R>(mut self, operation: impl FnOnce() -> R) -> Result<R, Self> {
        {
            let mut queue = self.mutex.queue.guard();
            if !queue.selected(&self.ticket) {
                drop(queue);
                return Err(self);
            }
            queue.offered = None;
            if queue.waiting.is_empty() {
                self.mutex.state.store(HELD, Ordering::Relaxed);
            }
            self.accepted = true;
        }
        let _release = Release(&self.mutex);
        Ok(operation())
    }
}
impl<P: ShortLocks, W: Wake> Drop for Waiting<P, W> {
    fn drop(&mut self) {
        if self.accepted {
            return;
        }
        let next = {
            let mut queue = self.mutex.queue.guard();
            if queue.selected(&self.ticket) {
                queue.offered = None;
                queue.offer(&self.mutex.state)
            } else {
                queue.waiting.unlink(&self.ticket);
                None
            }
        };
        if let Some(ticket) = next {
            ticket.target.wake();
        }
    }
}
