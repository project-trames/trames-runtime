// SPDX-License-Identifier: GPL-3.0-or-later
//! An accepted asynchronous page resource, independent of its virtual aliases.
use alloc::sync::{Arc, Weak};
use core::{fmt, sync::atomic::AtomicBool, sync::atomic::Ordering};
use trames_shared::prelude::*;
use trames_shared::{IoSignal, IoSubscription, Readiness};

#[derive(Clone, Default)]
pub(super) enum Demand {
    #[default]
    Provider,
    Stack(Arc<crate::regions::MemoryPolicy>),
    // Only the allocation identity crosses a park. Never retain or
    // upgrade a charge through its account, pressure and wait graph.
    Fork(Weak<dyn Send + Sync>),
}

/// Completion belongs to the original page request. All faulting actors may
/// subscribe independently; cancelling one actor removes only its subscription.
#[derive(Default)]
pub struct PageWait {
    pub(super) mapping: Demand,
    // Demand queues are weak so the last cancelled actor can abandon a
    // request. A parked actor may keep only the subscription (e.g. file
    // input), not the PageFault that originally described the request.
    demand: Weak<Self>,
    complete: AtomicBool,
    changed: Arc<Readiness>,
    resource: Option<Arc<dyn trames_shared::ResourceWait>>,
}
#[derive(Default)]
struct RetryEdge(Arc<trames_shared::Readiness>);
impl trames_shared::IoWake for RetryEdge {
    fn wake_io(&self, _: &Arc<IoSignal>) {
        self.0.notify_atomic();
    }
}
struct Retry {
    edge: Arc<RetryEdge>,
    signal: Arc<IoSignal>,
    _binding: IoSubscription,
}
impl trames_shared::ResourceWait for Retry {
    fn event_only(&self) -> bool {
        true
    }
    fn ready(&self) -> bool {
        self.signal.ready()
    }
    fn subscribe(&self, signal: &Arc<IoSignal>) -> Vec<IoSubscription> {
        vec![self.edge.0.subscribe(signal)]
    }
}

impl PageWait {
    /// Bridge an admission subscription to the accepted file or ring request.
    /// The signal latches an unlock even before the executor subscribes. Drop
    /// the original binding on cancellation, without owning the resource.
    pub fn try_io<T>(
        enter: impl FnOnce(&Arc<IoSignal>) -> Result<T, IoSubscription>,
    ) -> Result<T, Arc<Self>> {
        let edge = Arc::new(RetryEdge::default());
        let target: Arc<dyn trames_shared::IoWake> = edge.clone();
        let signal = IoSignal::new(0, Arc::downgrade(&target));
        enter(&signal).map_err(|binding| {
            Self::resource(Arc::new(Retry {
                edge,
                signal,
                _binding: binding,
            }))
        })
    }

    pub(super) fn demand(mapping: Demand) -> Arc<Self> {
        Arc::new_cyclic(|weak| Self {
            mapping,
            demand: weak.clone(),
            ..Default::default()
        })
    }
    pub fn resource(resource: Arc<dyn trames_shared::ResourceWait>) -> Arc<Self> {
        Arc::new(Self {
            resource: Some(resource),
            ..Self::default()
        })
    }
    /// A joined owner can complete its own mapping request. External I/O
    /// and byte-owner waits must remain with their original provider.
    pub(crate) fn mapping_request(&self) -> bool {
        self.demand.strong_count() != 0
    }
    pub fn ready(&self) -> bool {
        self.complete.load(Ordering::Acquire)
            || self
                .resource
                .as_ref()
                .is_some_and(|resource| resource.ready())
    }
    /// Publish the provider's result before waking actors. A provider calls
    /// this after releasing its own page/request transaction.
    pub fn finish(&self) {
        if !self.complete.swap(true, Ordering::AcqRel) {
            self.changed.notify_atomic();
        }
    }
    /// A completion provider knows this wait has a single completion source.
    /// Fault consumers subscribe to every resource source with subscribe().
    pub fn subscribe_completion(&self, signal: &Arc<IoSignal>) -> IoSubscription {
        assert!(self.resource.is_none());
        self.completion(signal)
    }
    fn completion(&self, signal: &Arc<IoSignal>) -> IoSubscription {
        let registration = self.changed.subscribe(signal);
        match self.demand.upgrade() {
            Some(request) => registration.with_resource_wait(request),
            None => registration,
        }
    }
    pub fn subscribe(&self, signal: &Arc<IoSignal>) -> Vec<IoSubscription> {
        let mut subscriptions = self
            .resource
            .as_ref()
            .map_or_else(Vec::new, |resource| resource.subscribe(signal));
        let mut completion = self.completion(signal);
        if let Some(resource) = &self.resource {
            completion = completion.with_resource_wait(resource.clone());
        }
        subscriptions.push(completion);
        subscriptions
    }
    /// Observe later resource transitions even when it is currently ready.
    /// This does not attach an already-ready late native-source driver while
    /// another independent dependency still keeps the original work parked.
    pub fn subscribe_changes(&self, signal: &Arc<IoSignal>) -> Vec<IoSubscription> {
        let mut subscriptions = self
            .resource
            .as_ref()
            .map_or_else(Vec::new, |resource| resource.subscribe(signal));
        subscriptions.push(self.completion(signal));
        subscriptions
    }
    pub fn event_only(&self) -> bool {
        self.resource.as_ref().is_none_or(|wait| wait.event_only())
    }
    pub fn deadline(&self) -> Option<trames_shared::time::Instant> {
        self.resource
            .as_ref()
            .and_then(|resource| resource.deadline())
    }
    pub fn fault(self: &Arc<Self>, address: u64) -> crate::MemoryError {
        crate::MemoryError::Pending(PageFault {
            address,
            wait: self.clone(),
        })
    }
}
impl trames_shared::ResourceWait for PageWait {
    fn event_only(&self) -> bool {
        self.event_only()
    }
    fn ready(&self) -> bool {
        self.ready()
    }
    fn subscribe(&self, signal: &Arc<IoSignal>) -> Vec<IoSubscription> {
        self.subscribe(signal)
    }
    fn deadline(&self) -> Option<trames_shared::time::Instant> {
        self.deadline()
    }
}
#[derive(Clone)]
pub struct PageFault {
    pub address: u64,
    pub wait: Arc<PageWait>,
}
impl PageFault {
    pub(super) fn at(mut self, address: u64) -> Self {
        self.address = address;
        self
    }
}
impl fmt::Debug for PageFault {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("PageFault")
            .field("address", &self.address)
            .field("ready", &self.wait.ready())
            .finish()
    }
}
impl PartialEq for PageFault {
    fn eq(&self, other: &Self) -> bool {
        self.address == other.address && Arc::ptr_eq(&self.wait, &other.wait)
    }
}
impl Eq for PageFault {}
