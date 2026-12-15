// SPDX-License-Identifier: GPL-3.0-or-later
//! Allocation-free link edits for a resident readiness object. Use the
//! same FIFO as mutex admission and operation completion. No callback,
//! allocator action or scheduler entry may occur inside a link guard.
use super::{Arc, AtomicU64, IoSignal, Lock, Ordering::Relaxed, Registry, Vec, Weak};
use crate::{
    queue::{List, ShortLocks, Ticket},
    spin::{Preemption, SpinLock},
};
use core::ops::DerefMut;

struct Links;
impl ShortLocks for Links {
    type Gate<T> = Gate<T>;
}

struct Gate<T>(SpinLock<T>);
impl<T> From<T> for Gate<T> {
    fn from(value: T) -> Self {
        Self(SpinLock::new(value))
    }
}

#[cfg(not(test))]
fn current() -> &'static Preemption {
    unsafe extern "Rust" {
        fn trames_guest_preemption() -> &'static Preemption;
    }
    // SAFETY: the entry layer returns the resident scheduling word for
    // this kernel stack, which cannot migrate across an active call.
    unsafe { trames_guest_preemption() }
}

#[cfg(test)]
fn current() -> &'static Preemption {
    crate::thread_local! {
        static CPU: &'static Preemption = alloc::boxed::Box::leak(alloc::boxed::Box::default());
    }
    CPU.with(|cpu| *cpu)
}

impl<T> Lock<T> for Gate<T> {
    fn guard(&self) -> impl DerefMut<Target = T> {
        let cpu = current();
        loop {
            if let Some(guard) = self.0.try_lock(cpu, 12) {
                return guard;
            }
            // The only nested acquisition is FIFO -> individual link.
            // A snapshot takes one link alone and never reverses that order.
            core::hint::spin_loop();
        }
    }
}

pub(crate) struct Listener {
    position: AtomicU64,
    signal: Weak<IoSignal>,
}
type Entry = Ticket<Links, Listener>;
#[derive(Default)]
struct State {
    listeners: List<Links, Listener>,
    next: u64,
}
pub(crate) struct Interests(Gate<State>);
impl Default for Interests {
    fn default() -> Self {
        Self(Gate::from(State::default()))
    }
}
pub(crate) struct Registration(Arc<Entry>);

impl Registry for Interests {
    type Key = Registration;
    fn insert(&self, signal: &Arc<IoSignal>, publish: impl FnOnce()) -> Registration {
        let ticket = Ticket::new(Listener {
            position: AtomicU64::new(0),
            signal: Arc::downgrade(signal),
        });
        let mut state = self.0.guard();
        // Published through the FIFO and link gates. Position is written
        // once, before linking. The registration owns the cancellation key.
        ticket.target.position.store(state.next, Relaxed);
        state.next = state
            .next
            .checked_add(1)
            .expect("listener sequence exhausted");
        state.listeners.push(&ticket);
        publish();
        Registration(ticket)
    }

    fn remove(&self, key: &Registration, disarm: impl FnOnce()) {
        let mut state = self.0.guard();
        state.listeners.unlink(&key.0);
        if state.listeners.is_empty() {
            disarm();
        }
        // The subscription still owns the ticket, even on last removal.
    }

    fn snapshot(&self) -> Vec<Arc<IoSignal>> {
        let mut signals = Vec::new();
        self.collect(|signal| signals.push(signal));
        signals
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.0.guard().listeners.is_empty()
    }
}

impl Interests {
    // Read one successor at a time. Only collect strong references here,
    // and run wake callbacks once the entire snapshot has been assembled.
    fn collect(&self, mut emit: impl FnMut(Arc<IoSignal>)) {
        let (mut cursor, end) = {
            let state = self.0.guard();
            (state.listeners.front(), state.next)
        };
        let mut first = 0;
        while let Some(entry) = cursor {
            let position = entry.target.position.load(Relaxed);
            if position >= end {
                break;
            }
            let Some(next) = entry.successor() else {
                // Cancelled between steps. Only a pre-existing entry can
                // force a restart. Skip the prefix already captured and
                // never follow new subscriptions beyond the initial tail.
                cursor = self.0.guard().listeners.front();
                continue;
            };
            if position >= first {
                first = position + 1;
                if let Some(signal) = entry.target.signal.upgrade() {
                    emit(signal);
                }
            }
            cursor = next;
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::IoWake;

    struct Target;
    impl IoWake for Target {
        fn wake_io(&self, _: &Arc<IoSignal>) {
            assert!(!current().disabled());
        }
    }

    #[test]
    fn cancelled_cursor_skips_prefix_and_never_visits_a_late_registration() {
        let listeners = Interests::default();
        let target: Arc<dyn IoWake> = Arc::new(Target);
        let signals = [1, 2, 3, 4, 5].map(|pid| IoSignal::new(pid, Arc::downgrade(&target)));
        let keys = signals[..4]
            .iter()
            .map(|s| listeners.insert(s, || {}))
            .collect::<Vec<_>>();
        let mut extra = None;
        let mut seen = Vec::new();
        listeners.collect(|signal| {
            assert!(!current().disabled());
            seen.push(signal.pid);
            if signal.pid == 2 {
                listeners.remove(&keys[2], || unreachable!());
                extra = Some(listeners.insert(&signals[4], || {}));
            }
        });
        assert_eq!(seen, [1, 2, 4]);
        assert_eq!(
            listeners
                .snapshot()
                .iter()
                .map(|s| s.pid)
                .collect::<Vec<_>>(),
            [1, 2, 4, 5]
        );
        for key in keys {
            listeners.remove(&key, || unreachable!());
        }
        listeners.remove(&extra.unwrap(), || assert!(current().disabled()));
        assert!(listeners.is_empty());
    }
}
