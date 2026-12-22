// SPDX-License-Identifier: GPL-3.0-or-later
//! A blocked operation owns one record. Its callback moves that record from
//! the waiting FIFO to the ready FIFO, even across executor replacement.
//! Lock order: source selection (if any), queue, one receipt or link.
//! A callback never enters source selection until the queue has been released.
use super::{Links, Record, Records};
use crate::{state::Slot, IoSignal, IoWake, Lock};
use alloc::sync::{Arc, Weak};

struct Entry<T> {
    value: Slot<Option<T>>,
    _listener: Option<Arc<Listener<T>>>,
}
type Node<T> = Record<Entry<T>>;
struct State<T> {
    waiting: Records<Entry<T>>,
    ready: Records<Entry<T>>,
    generation: u64,
}

pub struct Completions<T>(Arc<Slot<State<T>>>);
impl<T> Default for Completions<T> {
    fn default() -> Self {
        Self(Arc::new(Slot::new(State {
            waiting: Records::default(),
            ready: Records::default(),
            generation: 0,
        })))
    }
}

struct Link<T> {
    generation: u64,
    node: Weak<Node<T>>,
    signal: Arc<IoSignal>,
}
struct Listener<T> {
    queue: Weak<Slot<State<T>>>,
    link: Slot<Option<Link<T>>>,
    target: Weak<dyn IoWake>,
}

/// Create only when subscribing. The last failed recheck determines which
/// signal may move this record. Earlier abandoned subscriptions are harmless.
#[must_use]
pub struct Receipt<T>(Arc<Listener<T>>);

impl<T: Send + 'static> IoWake for Listener<T> {
    fn register_protocol(&self, protocol: Arc<dyn crate::Protocol>) -> crate::io::Result<()> {
        self.target
            .upgrade()
            .map_or(Ok(()), |target| target.register_protocol(protocol))
    }
    #[cfg(feature = "hosted")]
    fn host_events(&self) -> crate::io::Result<Option<Arc<crate::HostEvents>>> {
        self.target
            .upgrade()
            .map_or(Ok(None), |target| target.host_events())
    }
    fn wake_io(&self, signal: &Arc<IoSignal>) {
        let Some(queue) = self.queue.upgrade() else {
            return;
        };
        let released = queue.with(|state| {
            let link = self.link.with(|slot| {
                let link = slot.as_ref()?;
                if state.generation != link.generation || !Arc::ptr_eq(signal, &link.signal) {
                    return None;
                }
                slot.take()
            })?;
            let node = link.node.upgrade().expect("linked completion");
            assert!(state.waiting.unlink(&node));
            // Only this one-shot callback can transfer the node. No cursor
            // from the old FIFO survives unlink, and the consumer has not
            // seen it yet. Reuse the original links without allocating.
            *node.links.guard() = Some(Links {
                prev: Weak::new(),
                next: None,
                parked: false,
            });
            state.ready.push(node);
            Some(link)
        });
        if released.is_some() {
            if let Some(target) = self.target.upgrade() {
                target.wake_io(signal);
            }
        }
    }
}

impl<T: Send + 'static> Receipt<T> {
    pub fn target(&self) -> Weak<dyn IoWake> {
        Arc::downgrade(&self.0) as Weak<dyn IoWake>
    }

    pub fn submit(self, signal: Arc<IoSignal>, value: T) {
        let Some(queue) = self.0.queue.upgrade() else {
            return;
        };
        let node = Record::new(Entry {
            value: Slot::new(Some(value)),
            _listener: Some(self.0.clone()),
        });
        // The callback takes this same gate even before installation.
        // Its earlier release either published the latch or finds the link.
        let fired = queue.with(|state| {
            if signal.ready() {
                state.ready.push(node);
                true
            } else {
                self.0.link.with(|slot| {
                    *slot = Some(Link {
                        generation: state.generation,
                        node: Arc::downgrade(&node),
                        signal: signal.clone(),
                    })
                });
                state.waiting.push(node);
                false
            }
        });
        if fired {
            if let Some(target) = self.0.target.upgrade() {
                target.wake_io(&signal);
            }
        }
    }
}

impl<T> Completions<T> {
    pub fn prepare(&self, target: Weak<dyn IoWake>) -> Receipt<T> {
        Receipt(Arc::new(Listener {
            queue: Arc::downgrade(&self.0),
            link: Slot::default(),
            target,
        }))
    }
    /// Already runnable. The producer notifies the selected executor itself.
    pub fn push(&self, value: T) {
        let node = Record::new(Entry {
            value: Slot::new(Some(value)),
            _listener: None,
        });
        self.0.with(|state| state.ready.push(node));
    }
    pub fn pending(&self) -> bool {
        self.0
            .with(|state| !state.waiting.is_empty() || !state.ready.is_empty())
    }
    pub fn runnable(&self) -> bool {
        self.0.with(|state| !state.ready.is_empty())
    }
    /// Select one operation. Release the detached record and its callback
    /// outside the queue gate. Other ready records stay visible to peers.
    pub fn pop(&self) -> Option<T> {
        let node = self.0.with(|state| state.ready.pop())?;
        Some(node.target.value.take().expect("one completion consumer"))
    }
    pub fn take(&self) -> Completed<T> {
        self.0
            .with(|state| Completed(core::mem::take(&mut state.ready)))
    }
    /// Only for shutdown or final custody transfer. Even a callback already
    /// inside IoSignal cannot unlink a node from a detached generation.
    pub fn detach(&self) -> impl Iterator<Item = T> {
        let (ready, waiting) = self.0.with(|state| {
            state.generation = state
                .generation
                .checked_add(1)
                .expect("completion generation");
            (
                Completed(core::mem::take(&mut state.ready)),
                Completed(core::mem::take(&mut state.waiting)),
            )
        });
        ready.chain(waiting)
    }
}

#[must_use]
pub struct Completed<T>(Records<Entry<T>>);
impl<T> Iterator for Completed<T> {
    type Item = T;
    fn next(&mut self) -> Option<T> {
        let node = self.0.pop()?;
        Some(node.target.value.take().expect("one completion consumer"))
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use alloc::vec::Vec;
    use core::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct Notifications(AtomicUsize);
    impl IoWake for Notifications {
        fn wake_io(&self, _: &Arc<IoSignal>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn exact_subscription_survives_early_release_recheck_and_duplicate_notify() {
        let wake = Arc::new(Notifications::default());
        let queue = Completions::default();
        let mut signals = Vec::new();
        for i in 0..1024 {
            let receipt = queue.prepare(Arc::downgrade(&wake) as Weak<dyn IoWake>);
            let abandoned = IoSignal::new(7, receipt.target());
            let signal = IoSignal::new(7, receipt.target());
            if i == 811 {
                signal.notify();
            }
            receipt.submit(signal.clone(), i);
            abandoned.notify();
            signals.push(signal);
        }
        assert_eq!(queue.take().collect::<Vec<_>>(), [811]);
        assert!(queue.pending() && !queue.runnable());
        for i in (0..1024).rev() {
            let signal = &signals[i];
            signal.reset();
            signal.notify();
            signal.reset();
            signal.notify();
        }
        assert_eq!(
            queue.take().collect::<Vec<_>>(),
            (0..1024).rev().filter(|&i| i != 811).collect::<Vec<_>>()
        );
        assert!(!queue.pending());
        assert_eq!(wake.0.load(Ordering::Relaxed), 1024);
    }

    #[test]
    fn detached_wait_cannot_select_a_later_generation_or_reenter_a_held_gate() {
        let wake = Arc::new(Notifications::default());
        let queue = Completions::default();
        let subscribe = |i| {
            let receipt = queue.prepare(Arc::downgrade(&wake) as Weak<dyn IoWake>);
            let signal = IoSignal::new(7, receipt.target());
            receipt.submit(signal.clone(), i);
            signal
        };
        let old = subscribe(1);
        let old_tail = subscribe(2);
        let detached = queue.detach();
        let new = subscribe(3);
        old.notify();
        old_tail.notify();
        assert!(!queue.runnable());
        assert_eq!(detached.collect::<Vec<_>>(), [1, 2]);
        new.notify();
        assert_eq!(queue.take().collect::<Vec<_>>(), [3]);
        assert_eq!(wake.0.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn publication_and_final_collection_race_one_original_consumer() {
        let wake = Arc::new(Notifications::default());
        let queue = Completions::default();
        std::thread::scope(|scope| {
            let (tx, rx) = std::sync::mpsc::sync_channel::<Arc<IoSignal>>(0);
            let (done, ready) = std::sync::mpsc::sync_channel(0);
            scope.spawn(move || {
                for signal in rx {
                    signal.notify();
                    done.send(()).unwrap();
                }
            });
            for i in 0..1024 {
                let receipt = queue.prepare(Arc::downgrade(&wake) as Weak<dyn IoWake>);
                let signal = IoSignal::new(7, receipt.target());
                tx.send(signal.clone()).unwrap();
                receipt.submit(signal, i);
                if i % 2 == 0 {
                    let batch = queue.detach();
                    ready.recv().unwrap();
                    assert_eq!(batch.collect::<Vec<_>>(), [i]);
                } else {
                    ready.recv().unwrap();
                    assert_eq!(queue.take().collect::<Vec<_>>(), [i]);
                }
                assert!(!queue.pending());
            }
        });
    }
}
