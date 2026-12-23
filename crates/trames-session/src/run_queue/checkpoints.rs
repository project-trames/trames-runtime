// SPDX-License-Identifier: GPL-3.0-or-later
//! A stopped scope belongs to its original admission, including image I/O,
//! layout publication and final task retirement. Only resource clocks need
//! sampling. A release never searches sleepers or other stopped scopes.
use super::*;
use crate::process::tasks::AdmissionWait;
use core::cell::OnceCell;
use trames_kernel::completion::queue::{Entry, Receipt, ResourceQueue};
use trames_shared::{IoSignal, IoWake};

pub(super) struct Checkpoints<C: Cpu> {
    epoch: Weak<Epoch<C>>,
    queue: ResourceQueue<Checkpoint<C>>,
    #[cfg(all(test, trames_interpreter_conformance))]
    source: bool,
}
impl<C: Cpu> Checkpoints<C> {
    pub(super) fn new(epoch: &Weak<Epoch<C>>, _source: bool) -> Arc<Self> {
        Arc::new(Self {
            epoch: epoch.clone(),
            queue: Default::default(),
            #[cfg(all(test, trames_interpreter_conformance))]
            source: _source,
        })
    }

    fn schedule(&self, epoch: &Epoch<C>, deadline: Option<Instant>) {
        let mut q = epoch.queues.lock();
        if epoch.control.stopped() {
            return;
        }
        // Publish before sampling idle CPU registrations. A busy executor
        // must also give up a slice if no other CPU can claim the scope.
        if let Some(at) = deadline {
            epoch.publish_deadline(Some(at));
        } else {
            // A different executor may already have selected this receipt.
            if !self.queue.records.runnable() {
                return;
            }
            epoch.next_deadline.store(0, Ordering::Relaxed);
        }
        #[cfg(all(test, trames_interpreter_conformance))]
        if let Some(events) = q.domains.events.as_ref().filter(|_| !self.source) {
            let _ = events.send(crate::workers::Event::VmReady);
        }
        epoch.notify(&mut q);
    }
}
impl<C: Cpu> IoWake for Checkpoints<C> {
    fn wake_io(&self, _: &Arc<IoSignal>) {
        if let Some(epoch) = self.epoch.upgrade() {
            self.schedule(&epoch, None);
        }
    }
    fn register_protocol(
        &self,
        protocol: Arc<dyn trames_shared::Protocol>,
    ) -> trames_shared::io::Result<()> {
        self.epoch
            .upgrade()
            .map_or(Ok(()), |epoch| epoch.register_protocol(protocol))
    }
    #[cfg(not(target_os = "none"))]
    fn host_events(&self) -> trames_shared::io::Result<Option<Arc<trames_shared::HostEvents>>> {
        self.epoch
            .upgrade()
            .map_or(Ok(None), |epoch| epoch.host_events())
    }
}

/// The issuing executor keeps this on its stack for one admission attempt.
/// No listener allocation on success. Only the final failed recheck commits.
pub(crate) struct Route<'a, C: Cpu> {
    epoch: &'a Epoch<C>,
    owner: &'a Arc<Checkpoints<C>>,
    receipt: OnceCell<Receipt<Checkpoint<C>>>,
}
impl<C: Cpu> Route<'_, C> {
    pub(crate) fn target(&self) -> Weak<dyn IoWake> {
        self.receipt
            .get_or_init(|| {
                self.owner
                    .queue
                    .records
                    .prepare(Arc::downgrade(self.owner) as Weak<dyn IoWake>)
            })
            .target()
    }

    pub(crate) fn defer(self, checkpoint: Checkpoint<C>, wait: AdmissionWait) {
        for peer in &checkpoint.peers {
            peer.abort();
        }
        let receipt = self
            .receipt
            .into_inner()
            .expect("original checkpoint subscription");
        if let Some(deadline) =
            self.owner
                .queue
                .park(receipt, checkpoint, wait.signal, wait.subscriptions)
        {
            self.owner.schedule(self.epoch, Some(deadline));
        }
    }
}

impl<C: Cpu> Epoch<C> {
    fn checkpoint_owner(&self, source: bool) -> &Arc<Checkpoints<C>> {
        #[cfg(all(test, trames_interpreter_conformance))]
        if !source {
            return &self.observed;
        }
        debug_assert!(source);
        &self.checkpoints
    }
    pub(crate) fn checkpoint_route(&self, checkpoint: &Checkpoint<C>) -> Route<'_, C> {
        Route {
            epoch: self,
            owner: self.checkpoint_owner(checkpoint.source_owned),
            receipt: OnceCell::new(),
        }
    }
    pub(super) fn checkpoint_ready(&self) -> bool {
        #[cfg(all(test, trames_interpreter_conformance))]
        if self.observed.queue.records.runnable() {
            return true;
        }
        self.checkpoints.queue.records.runnable()
    }
    pub(super) fn checkpoint_pending(&self) -> bool {
        #[cfg(all(test, trames_interpreter_conformance))]
        if self.observed.queue.records.pending() {
            return true;
        }
        self.checkpoints.queue.records.pending()
    }
    pub(super) fn detach_checkpoints(&self) -> impl Iterator<Item = Entry<Checkpoint<C>>> {
        let waits = self.checkpoints.queue.records.detach();
        #[cfg(all(test, trames_interpreter_conformance))]
        let waits = waits.chain(self.observed.queue.records.detach());
        waits
    }
    pub(super) fn claim_checkpoint(
        &self,
        q: &mut Queues<C>,
        source: bool,
    ) -> Option<Entry<Checkpoint<C>>> {
        self.checkpoint_owner(source)
            .queue
            .records
            .pop()
            .or_else(|| q.domains.take(source).map(|checkpoint| (checkpoint, None)))
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    pub fn take_checkpoint(&self) -> Option<Checkpoint<C>> {
        let mut q = self.sample_resource_clocks(self.queues.lock());
        let claimed = self.claim_checkpoint(&mut q, false);
        drop(q);
        claimed.map(|(checkpoint, _registration)| checkpoint)
    }
    pub(super) fn resource_alarm(&self) -> Option<Instant> {
        let deadline = self.checkpoints.queue.deadline();
        #[cfg(all(test, trames_interpreter_conformance))]
        let deadline = deadline
            .into_iter()
            .chain(self.observed.queue.deadline())
            .min();
        deadline
    }

    /// Only real clocks take part. A provider can stop this executor, change
    /// drivers or wake a checkpoint, so release the scheduler gate first.
    pub(super) fn sample_resource_clocks<'a>(
        &'a self,
        mut q: QueueGuard<'a, C>,
    ) -> QueueGuard<'a, C> {
        let lifecycle = self.lifecycle.get();
        let timed = self.checkpoints.queue.timed();
        #[cfg(all(test, trames_interpreter_conformance))]
        let timed = timed || self.observed.queue.timed();
        if !timed && !lifecycle.is_some_and(|l| l.timed_resources()) {
            return q;
        }
        q.completing += 1;
        drop(q);
        self.checkpoints.queue.sample();
        #[cfg(all(test, trames_interpreter_conformance))]
        self.observed.queue.sample();
        if let Some(lifecycle) = lifecycle {
            lifecycle.sample_resources();
        }
        q = self.queues.lock();
        q.completing -= 1;
        q
    }
}
