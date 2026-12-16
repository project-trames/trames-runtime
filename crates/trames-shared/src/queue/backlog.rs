// SPDX-License-Identifier: GPL-3.0-or-later
//! A listener owns its children from pairing until successful selection.
//! Preparation may fault or enter other resources. Never replay it in a
//! Catalog edit. A claimed child remains visible to rights traversal.
use crate::{intervals::Index, state::Catalog};
use alloc::vec::Vec;

#[derive(Clone)]
struct State<T> {
    backlog: usize,
    next: u64,
    ready: Index<T>,
    held: Index<T>,
}
impl<T> Default for State<T> {
    fn default() -> Self {
        Self {
            backlog: 0,
            next: 0,
            ready: Index::default(),
            held: Index::default(),
        }
    }
}
impl<T> State<T> {
    // Linux compares the old queue length strictly *above* the backlog.
    // Reducing the backlog never discards an existing connection.
    fn room(&self) -> bool {
        self.ready.len() + self.held.len() <= self.backlog
    }
    fn key(&mut self) -> u64 {
        if self.ready.is_empty() && self.held.is_empty() {
            self.next = 0;
        }
        let key = self.next;
        self.next = key.checked_add(1).expect("listener sequence exhausted");
        key
    }
}

pub struct Backlog<T>(Catalog<State<T>>);
impl<T: Clone> Backlog<T> {
    pub fn new(backlog: usize) -> Self {
        Self(Catalog::new(State {
            backlog,
            ..Default::default()
        }))
    }
    pub fn resize(&self, backlog: usize) {
        self.0.edit(|state| state.backlog = backlog)
    }
    pub fn room(&self) -> bool {
        self.0.inspect(State::room)
    }
    pub fn ready(&self) -> bool {
        self.0.inspect(|s| !s.ready.is_empty())
    }
    pub fn front(&self) -> Option<T> {
        self.0
            .inspect(|s| s.ready.first_key_value().map(|(_, v)| v.clone()))
    }
    /// With exclusive custody the caller has already paired this endpoint.
    pub fn push(&self, child: T) -> bool {
        self.0.edit(|s| {
            if !s.room() {
                return false;
            }
            let key = s.key();
            s.ready.insert(key, child.clone());
            true
        })
    }
    pub fn pop(&self) -> Option<T> {
        self.0.edit(|s| {
            let key = *s.ready.first_key_value()?.0;
            s.ready.remove(&key)
        })
    }
    /// Hold an ownership edge before publishing the peer to other senders.
    /// The client may send rights as soon as pair() publishes the channel.
    /// Acquire every fallible resource before entering this operation.
    pub fn connect(&self, child: T, pair: impl FnOnce()) -> bool {
        let Some(key) = self.0.edit(|s| {
            if !s.room() {
                return None;
            }
            let key = s.key();
            s.held.insert(key, child.clone());
            Some(key)
        }) else {
            return false;
        };
        let mut pending = Change {
            queue: self,
            key,
            rollback: Some(false),
            wake: None::<fn()>,
        };
        pair();
        pending.finish(true);
        true
    }
    /// A failed preflight, including unwinding, puts the original endpoint
    /// back at its sequence number. Other acceptors may select the next peer.
    pub fn accept<R, E>(
        &self,
        prepare: impl FnOnce(&T) -> Result<R, E>,
        wake: impl FnOnce(),
    ) -> Option<Result<(T, R), E>> {
        let (key, child) = self.0.edit(|s| {
            let key = *s.ready.first_key_value()?.0;
            let item = s.ready.remove(&key).unwrap();
            s.held.insert(key, item.clone());
            Some((key, item))
        })?;
        let mut selection = Change {
            queue: self,
            key,
            rollback: Some(true),
            wake: Some(wake),
        };
        Some(prepare(&child).map(|output| {
            selection.finish(false);
            (child, output)
        }))
    }
    /// Only queued, unselected peers can be transferred to a display service.
    pub fn drain(&self) -> Vec<T> {
        let ready = self.0.edit(|s| core::mem::take(&mut s.ready));
        ready.iter().map(|(_, v)| v.clone()).collect()
    }
    pub fn children(&self) -> Vec<T> {
        self.0.with_snapshot(|s| {
            s.ready
                .iter()
                .chain(s.held.iter())
                .map(|(_, v)| v.clone())
                .collect()
        })
    }
}

// Only residue cleanup is done on drop. All endpoint construction, copying,
// FD reservation and wakeups occur after releasing the publication gate.
struct Change<'a, T: Clone, F: FnOnce()> {
    queue: &'a Backlog<T>,
    key: u64,
    rollback: Option<bool>,
    wake: Option<F>,
}
impl<T: Clone, F: FnOnce()> Change<'_, T, F> {
    fn finish(&mut self, publish: bool) {
        let key = self.key;
        let retired = self.queue.0.edit(|s| {
            let child = s.held.remove(&key).expect("original pending endpoint");
            if publish {
                s.ready.insert(key, child);
                None
            } else {
                Some(child)
            }
        });
        self.rollback = None;
        drop(retired);
    }
}
impl<T: Clone, F: FnOnce()> Drop for Change<'_, T, F> {
    fn drop(&mut self) {
        if let Some(restore) = self.rollback {
            self.finish(restore);
            if let Some(wake) = self.wake.take() {
                wake();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    #[test]
    fn unwind_and_nested_selection_restore_order_and_capacity() {
        let q = Backlog::new(1);
        assert!(q.connect(1, || {
            assert_eq!(q.children(), [1]);
            assert!(!q.ready());
        }));
        assert!(q.push(2));
        assert!(!q.room());
        let wake = core::cell::Cell::new(0);
        let failure = std::panic::catch_unwind(core::panic::AssertUnwindSafe(|| {
            let _ = q.accept(
                |one| -> Result<(), ()> {
                    assert_eq!(*one, 1);
                    assert_eq!(
                        q.accept(
                            |two| {
                                assert_eq!(*two, 2);
                                Err::<(), _>(14)
                            },
                            || wake.set(1)
                        ),
                        Some(Err(14))
                    );
                    assert_eq!(q.front(), Some(2));
                    panic!("fault in output preparation");
                },
                || wake.set(2),
            );
        }));
        assert!(failure.is_err());
        assert_eq!(wake.get(), 2);
        q.resize(0);
        assert_eq!(q.pop(), Some(1));
        assert!(!q.room());
        assert_eq!(q.drain(), [2]);
        assert!(q.room());
    }
    #[test]
    fn a_failed_pair_leaves_no_orphan_and_does_not_publish_a_child() {
        let q = Backlog::new(0);
        let failed = std::panic::catch_unwind(core::panic::AssertUnwindSafe(|| {
            q.connect(1, || panic!("pair"));
        }));
        assert!(failed.is_err() && q.room() && !q.ready() && q.children().is_empty());
        assert!(q.push(2));
        assert!(!q.connect(3, || unreachable!()));
        assert_eq!(q.pop(), Some(2));
    }
}
