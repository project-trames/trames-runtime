// SPDX-License-Identifier: GPL-3.0-or-later
use super::{CompletionFor, Events};
use alloc::sync::Arc;
use trames_shared::Readiness;
use trames_vfs::{IoSignal, IoSubscription, PidNamespace, PidReference};

pub type Completion = CompletionFor<Arc<Readiness>, PidReference>;

impl Events for Arc<Readiness> {
    type Target = Arc<IoSignal>;
    type Subscription = IoSubscription;
    fn register(&self, signal: &Self::Target) -> Self::Subscription {
        self.subscribe(signal)
    }
    fn broadcast(&self) {
        self.notify_atomic();
    }
}
impl Completion {
    pub fn for_vfork(child: u32, namespace: &PidNamespace) -> Self {
        Self::with_child(child, namespace.retain(child))
    }
    /// A disk image loader published a new dependency, not a final image.
    /// Hosted readiness observers must rebind to that dependency.
    pub fn retry_available(&self) {
        self.events.notify_atomic();
    }
}
