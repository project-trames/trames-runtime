// SPDX-License-Identifier: GPL-3.0-or-later
//! One published value per original object. Only use this for resident
//! metadata whose unpublished candidates can be discarded independently.

#[cfg(not(feature = "hosted"))]
use resident::Storage;
#[cfg(feature = "hosted")]
use std::sync::OnceLock as Storage;

/// Shared publication, with stable storage until exclusive access or drop.
/// Constructors must tolerate races. Serialize external side effects at the
/// owning object or use an explicit operation with a retry continuation.
#[repr(transparent)]
pub struct Published<T>(Storage<T>);

impl<T: Clone> Clone for Published<T> {
    fn clone(&self) -> Self {
        self.get().cloned().map_or_else(Self::new, Self::from)
    }
}

impl<T> From<T> for Published<T> {
    fn from(value: T) -> Self {
        Self(Storage::from(value))
    }
}

impl<T> Default for Published<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> Published<T> {
    pub const fn new() -> Self {
        Self(Storage::new())
    }

    /// A producer still preparing a candidate does not prevent a miss.
    #[inline]
    pub fn get(&self) -> Option<&T> {
        self.0.get()
    }

    #[inline]
    pub fn set(&self, value: T) -> Result<(), T> {
        self.0.set(value)
    }

    /// On Guest, preparation runs outside the publication gate. Each CPU
    /// may create its own candidate. Only the winner becomes observable.
    /// Hosted retains the original standard library initialization path.
    #[inline]
    pub fn get_or_publish(&self, prepare: impl FnOnce() -> T) -> &T {
        self.get_or_publish_with_status(prepare).0
    }

    /// Returns the shared value and whether this caller installed it.
    /// Only the winner may start work. Other callers can already observe
    /// the value, so put completion state in the value before publication.
    #[inline]
    pub fn get_or_publish_with_status(&self, prepare: impl FnOnce() -> T) -> (&T, bool) {
        #[cfg(feature = "hosted")]
        {
            let mut installed = false;
            let value = self.0.get_or_init(|| {
                installed = true;
                prepare()
            });
            (value, installed)
        }
        #[cfg(not(feature = "hosted"))]
        {
            if let Some(value) = self.get() {
                return (value, false);
            }
            let installed = self.set(prepare()).is_ok();
            (self.get().expect("publication precedes return"), installed)
        }
    }

    pub fn get_mut(&mut self) -> Option<&mut T> {
        self.0.get_mut()
    }

    pub fn take(&mut self) -> Option<T> {
        self.0.take()
    }
}

#[cfg(not(feature = "hosted"))]
mod resident {
    use core::{
        cell::OnceCell,
        sync::atomic::{
            AtomicU8,
            Ordering::{Acquire, Relaxed, Release},
        },
    };

    const EMPTY: u8 = 0;
    const WRITING: u8 = 1;
    const READY: u8 = 2;

    pub(super) struct Storage<T> {
        state: AtomicU8,
        value: OnceCell<T>,
    }

    // SAFETY: a single CAS winner accesses the OnceCell before publication.
    // Every shared reader must first acquire READY. Only an exclusive borrow
    // can take the value and reset the state. T can cross CPU boundaries and
    // must allow shared references after the producer returns.
    unsafe impl<T: Send + Sync> Sync for Storage<T> {}

    // The object has not escaped yet. No CPU pin or publication is needed.
    impl<T> From<T> for Storage<T> {
        fn from(value: T) -> Self {
            Self {
                state: AtomicU8::new(READY),
                value: OnceCell::from(value),
            }
        }
    }

    impl<T> Storage<T> {
        pub(super) const fn new() -> Self {
            Self {
                state: AtomicU8::new(EMPTY),
                value: OnceCell::new(),
            }
        }

        #[inline]
        pub(super) fn get(&self) -> Option<&T> {
            if self.state.load(Acquire) == READY {
                self.value.get()
            } else {
                None
            }
        }

        pub(super) fn set(&self, value: T) -> Result<(), T> {
            // Only move an already constructed value into its final slot.
            // No allocator, user code, lock acquisition or drop inside the pin.
            // A loser never waits on the constructor or retains its own pin.
            {
                let _pin = crate::spin::current().pin();
                if self
                    .state
                    .compare_exchange(EMPTY, WRITING, Relaxed, Relaxed)
                    .is_ok()
                {
                    let result = self.value.set(value);
                    self.state.store(READY, Release);
                    return result;
                }
            }
            while self.state.load(Acquire) != READY {
                core::hint::spin_loop();
            }
            Err(value)
        }

        pub(super) fn get_mut(&mut self) -> Option<&mut T> {
            self.value.get_mut()
        }

        pub(super) fn take(&mut self) -> Option<T> {
            *self.state.get_mut() = EMPTY;
            self.value.take()
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use alloc::sync::Arc;
    use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};
    use std::{sync::Barrier, thread};

    struct Candidate(usize, Arc<AtomicUsize>);
    impl Drop for Candidate {
        fn drop(&mut self) {
            #[cfg(not(feature = "hosted"))]
            assert!(!crate::spin::current().disabled());
            self.1.fetch_add(1, Relaxed);
        }
    }

    #[test]
    fn racing_producers_observe_one_value_and_retire_every_candidate_once() {
        let mut cell = Published::new();
        let drops = Arc::new(AtomicUsize::new(0));
        let started = AtomicUsize::new(0);
        let contenders = Barrier::new(8);
        thread::scope(|scope| {
            for id in 0..8 {
                let (cell, started, drops, contenders) = (&cell, &started, &drops, &contenders);
                scope.spawn(move || {
                    #[cfg(feature = "hosted")]
                    contenders.wait();
                    let winner = cell.get_or_publish(|| {
                        #[cfg(not(feature = "hosted"))]
                        {
                            assert!(!crate::spin::current().disabled());
                            assert!(cell.get().is_none());
                            contenders.wait();
                        }
                        started.fetch_add(1, Relaxed);
                        Candidate(id, drops.clone())
                    });
                    assert!(winner.0 < 8);
                    assert!(core::ptr::eq(winner, cell.get().unwrap()));
                });
            }
        });
        let count = if cfg!(feature = "hosted") { 1 } else { 8 };
        assert_eq!(started.load(Relaxed), count);
        assert_eq!(drops.load(Relaxed), count - 1);
        let rejected = cell.set(Candidate(9, drops.clone())).unwrap_err();
        assert_eq!(rejected.0, 9);
        assert_eq!(drops.load(Relaxed), count - 1);
        drop(rejected);
        drop(cell.take().unwrap());
        assert_eq!(drops.load(Relaxed), count + 1);
        assert!(cell.get().is_none());
        assert!(cell.set(Candidate(10, drops.clone())).is_ok());
        assert_eq!(cell.get_or_publish(|| unreachable!()).0, 10);
        drop(cell);
        assert_eq!(drops.load(Relaxed), count + 2);
    }

    #[test]
    fn only_the_publisher_can_start_work() {
        let mut slot = Published::new();
        let starts = AtomicUsize::new(0);
        let contenders = std::sync::Barrier::new(8);
        thread::scope(|scope| {
            for id in 0..8 {
                let (slot, starts, contenders) = (&slot, &starts, &contenders);
                scope.spawn(move || {
                    #[cfg(feature = "hosted")]
                    contenders.wait();
                    let (owner, installed) = slot.get_or_publish_with_status(|| {
                        #[cfg(not(feature = "hosted"))]
                        contenders.wait();
                        id
                    });
                    assert_eq!(*owner == id, installed);
                    if installed {
                        starts.fetch_add(1, Relaxed);
                    }
                });
            }
        });
        assert_eq!(starts.load(Relaxed), 1);
        *slot.get_mut().unwrap() = 42;
        assert_eq!(slot.get_or_publish_with_status(|| panic!()), (&42, false));
        assert_eq!(slot.take(), Some(42));
        assert_eq!(slot.get_mut(), None);
        assert!(slot.clone().get().is_none());
        slot.set(31).unwrap();
        let snapshot = slot.clone();
        assert_eq!(slot.take(), Some(31));
        assert_eq!(snapshot.get(), Some(&31));
    }

    #[test]
    fn initial_value_is_visible_and_take_allows_republication() {
        let mut cell = Published::from(17u32);
        assert_eq!(*cell.get_or_publish(|| panic!()), 17);
        assert_eq!(cell.set(23), Err(23));
        assert_eq!(cell.take(), Some(17));
        assert_eq!(cell.get(), None);
        assert_eq!(cell.set(42), Ok(()));
        assert_eq!(cell.get(), Some(&42));
    }

    #[test]
    fn failed_preparation_leaves_the_cell_reusable() {
        let cell = Published::new();
        let attempt = std::panic::catch_unwind(core::panic::AssertUnwindSafe(|| {
            cell.get_or_publish(|| panic!("interrupted preparation"))
        }));
        assert!(attempt.is_err());
        assert!(cell.get().is_none());
        assert_eq!(cell.get_or_publish(|| 37), &37);
    }

    #[cfg(not(feature = "hosted"))]
    #[test]
    fn paused_producer_cannot_hold_up_another_cpu() {
        let cell = Published::new();
        let (entered, ready) = std::sync::mpsc::channel();
        let (release, paused) = std::sync::mpsc::channel();
        thread::scope(|scope| {
            let producer = scope.spawn(|| {
                cell.get_or_publish(move || {
                    entered.send(()).unwrap();
                    paused
                        .recv_timeout(core::time::Duration::from_secs(5))
                        .unwrap();
                    [1u64; 8]
                })
            });
            ready.recv().unwrap();
            assert!(cell.get().is_none());
            let winner = cell.get_or_publish(|| [2u64; 8]);
            release.send(()).unwrap();
            assert!(core::ptr::eq(winner, producer.join().unwrap()));
            assert_eq!(*winner, [2; 8]);
        });
    }
}
