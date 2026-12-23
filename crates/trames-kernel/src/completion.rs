// SPDX-License-Identifier: GPL-3.0-or-later
//! One-shot publication of task progress, independent of PID/CPU custody.
//! A waiter owns its registration. No executor, stack borrow or lock guard
//! is carried across suspension.
use crate::sync::try_or_wait;
use core::sync::atomic::{AtomicBool, Ordering};

mod local;
#[cfg(feature = "tasks")]
pub mod queue;
pub use local::{Local, Registration};
#[cfg(feature = "tasks")]
mod hosted;
#[cfg(feature = "tasks")]
pub use hosted::Completion;

/// Registration must serialize with broadcast. Either the publisher sees
/// the registration, or the retry observes publication (including on ARM).
pub trait Events: Default {
    type Target;
    type Subscription;
    fn register(&self, target: &Self::Target) -> Self::Subscription;
    fn broadcast(&self);
}

/// R keeps the original PID translation alive until the vfork waiter has
/// consumed the release, even when SIGCHLD disposition causes auto-reap.
pub struct CompletionFor<E: Events, R> {
    finished: AtomicBool,
    events: E,
    vfork: Option<(u32, Option<R>)>,
}
impl<E: Events, R> Default for CompletionFor<E, R> {
    fn default() -> Self {
        Self {
            finished: AtomicBool::new(false),
            events: E::default(),
            vfork: None,
        }
    }
}
impl<E: Events, R> CompletionFor<E, R> {
    pub fn with_child(id: u32, reference: Option<R>) -> Self {
        Self {
            vfork: Some((id, reference)),
            ..Self::default()
        }
    }
    pub fn vfork_child(&self) -> Option<u32> {
        self.vfork.as_ref().map(|(id, _)| *id)
    }
    pub fn finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }
    pub fn finish(&self) {
        // Exactly one broadcast. Resumption acquires the completed mm
        // release, image result, or execution departure through finished().
        if !self.finished.swap(true, Ordering::Release) {
            self.events.broadcast();
        }
    }
    /// None means the operation has already completed. Do not park on it.
    /// A pending registration must latch a wake until park is committed.
    #[must_use]
    pub fn listen(&self, target: &E::Target) -> Option<E::Subscription> {
        try_or_wait(
            || self.finished().then_some(()),
            || self.events.register(target),
        )
        .err()
    }
    /// A trace stop defers consumption, never the original publication.
    pub fn resumable(&self, trace_stopped: impl FnOnce() -> bool) -> bool {
        self.finished() && !trace_stopped()
    }
}

#[cfg(test)]
mod tests;
