// SPDX-License-Identifier: GPL-3.0-or-later
//! Weak checkpoint requests. A request owns its cancellation handle.
//! A drain detaches the entire FIFO in one transaction. Old cancellations
//! cannot unlink newer work and a dropped caller cannot keep an mm alive.
use super::{Gate, List, Resident, Ticket};
use crate::Lock;
use alloc::sync::{Arc, Weak};

type Node<T> = Ticket<Resident, Weak<T>>;
struct State<T: ?Sized> {
    pending: Batch<T>,
    generation: u64,
}
pub struct Requests<T: ?Sized>(Arc<Gate<State<T>>>);
impl<T: ?Sized> Default for Requests<T> {
    fn default() -> Self {
        Self(Arc::new(Gate::from(State {
            pending: Batch(List::default()),
            generation: 0,
        })))
    }
}

pub struct Prepared<T: ?Sized>(Option<Arc<Node<T>>>);
impl<T: ?Sized> Prepared<T> {
    /// Allocate before taking any of the slot or queue guards.
    pub fn new(request: &Arc<T>) -> Self {
        Self(Some(Ticket::new(Arc::downgrade(request))))
    }
}

#[must_use = "retain in the original request until completion or cancellation"]
pub struct Registration<T: ?Sized> {
    queue: Arc<Gate<State<T>>>,
    generation: u64,
    node: Arc<Node<T>>,
}
impl<T: ?Sized> Drop for Registration<T> {
    fn drop(&mut self) {
        let mut state = self.queue.guard();
        if state.generation == self.generation {
            state.pending.0.unlink(&self.node);
        }
        // self.node retains the ticket until after the FIFO unlocks.
    }
}

impl<T: ?Sized> Requests<T> {
    /// A weak owner that needs no additional admission predicate.
    pub fn register(&self, target: &Arc<T>) -> Registration<T> {
        self.submit_if(&mut Prepared::new(target), || true).unwrap()
    }
    /// The readiness check may only observe resident atomic metadata.
    /// A failed check leaves the node with its caller for unlocked disposal.
    pub fn submit_if(
        &self,
        prepared: &mut Prepared<T>,
        live: impl FnOnce() -> bool,
    ) -> Option<Registration<T>> {
        let mut state = self.0.guard();
        if !live() {
            return None;
        }
        let node = prepared.0.take().expect("request already linked");
        state.pending.0.push(&node);
        Some(Registration {
            queue: self.0.clone(),
            generation: state.generation,
            node,
        })
    }
    /// Pair a newly installed retirement source with a concurrent drain.
    pub fn check_live(&self, live: impl FnOnce() -> bool) -> bool {
        let _guard = self.0.guard();
        live()
    }
    pub fn is_empty(&self) -> bool {
        self.0.guard().pending.0.is_empty()
    }
    /// Select one live request for a consumer. The detached node and its
    /// target are released outside the FIFO gate, including on cancellation.
    pub fn pop(&self) -> Option<Arc<T>> {
        loop {
            let (node, _) = self.0.guard().pending.0.pop()?;
            if let Some(request) = node.target.upgrade() {
                return Some(request);
            }
        }
    }
    pub fn drain(&self) -> Batch<T> {
        let mut state = self.0.guard();
        if !state.pending.0.is_empty() {
            state.generation = state
                .generation
                .checked_add(1)
                .expect("request generation exhausted");
        }
        core::mem::replace(&mut state.pending, Batch(List::default()))
    }
}

pub struct Batch<T: ?Sized>(List<Resident, Weak<T>>);
impl<T: ?Sized> Iterator for Batch<T> {
    type Item = Arc<T>;
    fn next(&mut self) -> Option<Self::Item> {
        while let Some((ticket, _)) = self.0.pop() {
            if let Some(request) = ticket.target.upgrade() {
                return Some(request);
            }
        }
        None
    }
}
impl<T: ?Sized> Drop for Batch<T> {
    fn drop(&mut self) {
        // Even an abandoned large batch must fit on one kernel stack.
        while self.0.pop().is_some() {}
    }
}
#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use alloc::vec::Vec;
    use core::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Barrier;

    #[test]
    fn individual_selection_and_cancellation_can_interleave_with_drain() {
        let queue = Requests::default();
        let items: Vec<_> = (0..5).map(Arc::new).collect();
        let add = |i: usize| {
            queue
                .submit_if(&mut Prepared::new(&items[i]), || true)
                .unwrap()
        };
        let a = add(0);
        let b = add(1);
        let c = add(2);
        assert_eq!(queue.pop().as_deref(), Some(&0));
        drop((b, a));
        let d = add(3);
        assert_eq!(queue.pop().as_deref(), Some(&2));
        let batch = queue.drain();
        let _last = add(4);
        drop((c, d));
        assert_eq!(batch.map(|v| *v).collect::<Vec<_>>(), [3]);
        assert_eq!(queue.pop().as_deref(), Some(&4));
        assert!(queue.pop().is_none());
    }
    #[test]
    fn cancellation_and_detached_cleanup_do_not_touch_the_next_fifo() {
        let queue = Requests::default();
        let items: Vec<_> = (0..6).map(Arc::new).collect();
        let add = |i: usize| {
            queue
                .submit_if(&mut Prepared::new(&items[i]), || true)
                .unwrap()
        };
        let first = add(0);
        let middle = add(1);
        let third = add(2);
        let tail = add(3);
        drop((middle, tail));
        let old = queue.drain();
        let new = add(4);
        drop((first, third));
        let last = add(5);
        assert_eq!(old.map(|x| *x).collect::<Vec<_>>(), [0, 2]);
        drop(new);
        assert_eq!(queue.drain().map(|x| *x).collect::<Vec<_>>(), [5]);
        drop(last);
        assert!(queue.is_empty());
    }

    #[test]
    fn retirement_and_concurrent_submission_have_one_owner() {
        let queue = Requests::default();
        let barrier = Barrier::new(9);
        let retired = AtomicBool::new(false);
        let requests: Vec<_> = (0..8).map(Arc::new).collect();
        std::thread::scope(|scope| {
            let joins: Vec<_> = requests
                .iter()
                .map(|request| {
                    scope.spawn(|| {
                        let mut prepared = Prepared::new(request);
                        barrier.wait();
                        queue.submit_if(&mut prepared, || !retired.load(Ordering::Relaxed))
                    })
                })
                .collect();
            barrier.wait();
            retired.store(true, Ordering::Relaxed);
            let batch = queue.drain();
            let admitted: Vec<_> = joins
                .into_iter()
                .enumerate()
                .filter_map(|(i, j)| j.join().unwrap().map(|_| i))
                .collect();
            let mut completed: Vec<_> = batch.map(|v| *v).collect();
            completed.sort_unstable();
            assert_eq!(completed, admitted);
            assert!(queue.is_empty());
        });
    }

    #[test]
    fn abandoned_large_batch_releases_links_iteratively_and_never_keeps_requests_alive() {
        let queue = Requests::default();
        let request = Arc::new(());
        let tickets: Vec<_> = (0..16384)
            .map(|_| {
                queue
                    .submit_if(&mut Prepared::new(&request), || true)
                    .unwrap()
            })
            .collect();
        let batch = queue.drain();
        drop(tickets);
        assert_eq!(Arc::strong_count(&request), 1);
        drop(batch);
        assert_eq!(Arc::weak_count(&request), 0);
    }

    #[test]
    fn rejected_preparation_is_reusable_and_dead_requests_are_skipped() {
        let queue = Requests::default();
        let request = Arc::new(());
        let mut prepared = Prepared::new(&request);
        assert!(queue.submit_if(&mut prepared, || false).is_none());
        let ticket = queue.submit_if(&mut prepared, || true).unwrap();
        let mut batch = queue.drain();
        drop(request);
        assert!(batch.next().is_none());
        drop(ticket);
    }
}
