// SPDX-License-Identifier: GPL-3.0-or-later
//! Original mapping membership, publication and retirement. A completion
//! pins only this journal, never a View or a worker's stack.
use alloc::sync::Arc;
use core::{
    any::Any,
    ops::Range,
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
};
pub(crate) use trames_execution::memory::revocation::Actor;
use trames_execution::memory::revocation::Revocations;
use trames_shared::{
    prelude::*, state::Catalog, IoSignal, IoSubscription, Readiness, ResourceWait,
};

pub(crate) type Owner = Arc<dyn Any + Send + Sync>;
#[derive(Default)]
struct Domain {
    journal: Catalog<Revocations<Owner>>,
    changes: Arc<Readiness>,
    #[cfg(not(target_os = "none"))]
    blocking: (parking_lot::Mutex<()>, parking_lot::Condvar),
}
#[derive(Default)]
pub(crate) struct Publication(Arc<Domain>);
struct Completion {
    domain: Arc<Domain>,
    target: u64,
}
impl ResourceWait for Completion {
    fn ready(&self) -> bool {
        !self.domain.journal.inspect(|j| j.pending(self.target))
    }
    fn subscribe(&self, signal: &Arc<IoSignal>) -> Vec<IoSubscription> {
        vec![self.domain.changes.subscribe(signal)]
    }
}

impl Publication {
    pub(crate) fn activate(&self, actor: &Actor, epoch: &AtomicU64) {
        if actor.parked() {
            // The actor remains idle until this read validates. A retry can
            // only move it forward, before it acquires any new capability.
            self.0.journal.inspect(|j| j.activate(actor, epoch));
        }
    }
    pub(crate) fn covers(&self, users: &AtomicUsize) -> bool {
        // Registration counts the user first. Drop removes membership
        // first. An in-flight clone/drop can only cause a decline.
        self.0
            .journal
            .inspect(|j| j.members() == users.load(Ordering::Acquire))
    }
    pub(crate) fn unregister(&self, actor: &Actor) {
        let released = self.0.journal.edit(|j| {
            j.unregister(actor);
            j.reclaim()
        });
        self.notify();
        drop(released);
    }
    pub(crate) fn register(&self, epoch: &AtomicU64) -> Actor {
        self.0.journal.edit(|j| j.register(epoch))
    }
    pub(crate) fn publish(&self, epoch: &AtomicU64, range: Range<u64>, owners: Vec<Owner>) -> u64 {
        // A whole revoked VMA may own many frames. Cloning a candidate
        // journal retains one batch per edit, not every individual frame.
        let batch = (!owners.is_empty()).then(|| Arc::new(owners) as Owner);
        self.0.journal.edit_and_publish(
            |j| j.stage(epoch, range.clone(), batch.iter().cloned().collect()),
            |j| {
                j.publish_staged(epoch);
            },
        );
        // The original mm holds exclusive structural admission throughout.
        epoch.load(Ordering::Relaxed)
    }
    pub(crate) fn since(&self, previous: u64, current: u64) -> Option<Vec<Range<u64>>> {
        self.0.journal.inspect(|j| j.since(previous, current))
    }
    pub(crate) fn reclaim(&self) {
        if self.0.journal.inspect(Revocations::has_retired) {
            let released = self.0.journal.edit(Revocations::reclaim);
            self.notify();
            drop(released);
        } else {
            // A permission-only edit can have no owners and still have waiters.
            self.notify();
        }
    }
    fn notify(&self) {
        #[cfg(not(target_os = "none"))]
        {
            let (gate, changed) = &self.0.blocking;
            let _guard = gate.lock();
            changed.notify_all();
        }
        self.0.changes.notify_atomic();
    }
    pub(crate) fn completion(&self, target: u64) -> Option<Arc<dyn ResourceWait>> {
        self.0.journal.inspect(|j| j.pending(target)).then(|| {
            Arc::new(Completion {
                domain: self.0.clone(),
                target,
            }) as Arc<dyn ResourceWait>
        })
    }
    #[cfg(not(target_os = "none"))]
    pub(crate) fn wait(&self, target: u64) {
        if !self.0.journal.inspect(|j| j.pending(target)) {
            return;
        }
        let (gate, changed) = &self.0.blocking;
        let mut guard = gate.lock();
        while self.0.journal.inspect(|j| j.pending(target)) {
            changed.wait(&mut guard);
        }
    }
}
