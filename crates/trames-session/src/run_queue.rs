// SPDX-License-Identifier: GPL-3.0-or-later
//! A frozen VM cohort owns every execution View until its workers have stopped.
//! Ready/parked tasks move between existing workers; no coordinator RPC or spin.
use crate::profile::{Cpu, SliceOutcome};
use crate::{
    futex::{Ticket, Wait},
    workers::{Control, Done, Work},
};
use alloc::{
    collections::BTreeMap, collections::BTreeSet, collections::VecDeque, sync::Arc, sync::Weak,
};
use core::{
    sync::atomic::AtomicBool, sync::atomic::AtomicU64, sync::atomic::Ordering, time::Duration,
};
#[cfg(not(target_os = "none"))]
use parking_lot::{Condvar as IdleSlot, Mutex as ControlLock, MutexGuard as Guard};
#[cfg(not(target_os = "none"))]
use std::sync::{Condvar, OnceLock};
use trames_engine::{DecodeStats, Preemption};
use trames_kernel::parked::Review;
use trames_kernel::placement::{Claim, Reservations};
use trames_kernel::sync::binding::Binding;
use trames_kernel::wake::idle::{Decision, Idle, Service};
use trames_kernel::{clock::deadline::Deadline, sync::batch::Batch};
use trames_shared::prelude::*;
#[cfg(not(target_os = "none"))]
use trames_shared::sync::Mutex;
#[cfg(target_os = "none")]
mod resident;
#[cfg(target_os = "none")]
use resident::{ControlLock, QueueGuard, QueueLock};
#[cfg(not(target_os = "none"))]
type QueueLock<C> = ControlLock<Queues<C>>;
#[cfg(not(target_os = "none"))]
type QueueGuard<'a, C> = Guard<'a, Queues<C>>;
use trames_shared::time::Instant;
use trames_shared::{queue::Gate, Published};
use trames_memory::TaskAccess as _;
mod accepted;
pub(super) use accepted::{ChildWait, SignalWait};
mod control;
pub(super) use control::Io;
pub(super) use trames_linux::IoCall;
mod delivery;
mod domains;
#[cfg(all(test, trames_interpreter_conformance))]
mod maintenance_tests;
pub(crate) mod mm_pause;
mod parked;
mod preemption;
#[cfg(test)]
mod scheduling_tests;
pub(super) use delivery::{Delivered, Delivery};
pub(super) use domains::{Checkpoint, CpuBinding, Domain};

trait Activate: Send + Sync {
    fn cover(&self, mask: u64);
    fn expand(&self);
}
impl<C: Cpu> Activate for Epoch<C> {
    fn expand(&self) {
        let Some(starter) = self.starter.get() else {
            return;
        };
        for slot in self.additional_slots(self.active_slots(), starter.capacity()) {
            // Pausing, stopping and concurrent activation all win over
            // deferred work. No worker is prepared under the queue lock.
            let _ = self.start_slot(slot, Some(1 << slot));
        }
    }
    fn cover(&self, mask: u64) {
        let _ = self.start_slot(mask.trailing_zeros() as usize, Some(mask));
    }
}

use trames_kernel::futex::queue::Resume as FutexResume;

enum ExecutionRequest {
    RetireFutex(Arc<Wait>),
    Activate(Weak<dyn Activate>, u64),
    Expand(Weak<dyn Activate>),
    Control(Arc<dyn trames_engine::ExecutionInterrupt>),
    Memory(Arc<dyn trames_engine::ExecutionInterrupt>),
    MappingIpi(fn(usize), usize),
}
type ExitRequests = trames_kernel::sync::batch::Batch<ExecutionRequest>;
// Publish pending bits under their original locks; invoke native cancellation
// only after releasing those locks so returning peers can park concurrently.
fn dispatch_exits(requests: ExitRequests) {
    requests.drain(|request| match request {
        ExecutionRequest::RetireFutex(wait) => drop(wait),
        ExecutionRequest::Expand(epoch) => {
            if let Some(epoch) = epoch.upgrade() {
                epoch.expand();
            }
        }
        ExecutionRequest::Activate(epoch, mask) => {
            if let Some(epoch) = epoch.upgrade() {
                epoch.cover(mask);
            }
        }
        ExecutionRequest::Control(cpu) => cpu.request_exit(),
        ExecutionRequest::Memory(cpu) => cpu.request_memory_exit(),
        ExecutionRequest::MappingIpi(send, slot) => send(slot),
    });
}

/// A single continuation moves between dispatch, queue, worker and return.
pub(super) enum WaitState {
    /// A lifecycle-owned wait; ring maintenance must not retire its syscall.
    OwnerEvent,
    Signal(Arc<SignalWait>),
    Child(Arc<ChildWait>),
    Completion(Arc<CompletionWait>),
    Namespace(Arc<NamespaceWait>),
    Policy(Arc<PolicyWait>),
    Barrier(Arc<crate::barrier::Wait>),
    Page(Arc<PageWait>, Review<Instant>),
    Delivery(Arc<Delivery>),
    /// Retry the retained pending CPU syscall after original task/mm custody.
    /// This is not a completed guest wait and must not overwrite its arguments.
    Custody(Arc<crate::process::tasks::AdmissionWait>),
    Futex {
        wait: Arc<Wait>,
        deadline: Option<crate::futex::Deadline>,
    },
    ClockSleep(Arc<crate::clock_sleep::ClockSleep>),
    Cgroup(Instant),
    Sleep {
        deadline: Instant,
        remaining: u64,
    },
}
pub(super) struct PageWait {
    pub(super) mapping_result: Option<u64>,
    pending: Arc<trames_memory::PageWait>,
    subscription: Gate<Binding<(Arc<trames_vfs::IoSignal>, Vec<trames_vfs::IoSubscription>)>>,
}
impl PageWait {
    pub fn new(pending: Arc<trames_memory::PageWait>) -> Arc<Self> {
        Self::with_result(pending, None)
    }
    pub fn with_result(
        pending: Arc<trames_memory::PageWait>,
        mapping_result: Option<u64>,
    ) -> Arc<Self> {
        Arc::new(Self {
            pending,
            mapping_result,
            subscription: Default::default(),
        })
    }
    pub fn ready(&self) -> bool {
        self.pending.ready()
    }
    pub fn deadline(&self) -> Option<Instant> {
        self.pending.deadline()
    }
    fn subscribe(&self, signal: &Arc<trames_vfs::IoSignal>) -> bool {
        Binding::bind(&self.subscription, || {
            Some((signal.clone(), self.pending.subscribe(signal)))
        })
    }
    #[cfg(test)]
    pub fn bind(&self, signal: &Arc<trames_vfs::IoSignal>) {
        if self.subscribe(signal) && self.pending.ready() {
            signal.notify();
        }
    }
}
pub(super) type PolicyWait =
    trames_kernel::sync::operation::TaskOperation<crate::process::seccomp::Install>;
pub(super) type NamespaceWait = trames_kernel::sync::operation::TaskOperation<Namespace>;
pub(super) struct Namespace(trames_vfs::TaskNamespaceWork);
impl From<trames_vfs::TaskNamespaceWork> for Namespace {
    fn from(work: trames_vfs::TaskNamespaceWork) -> Self {
        Self(work)
    }
}
impl trames_kernel::sync::operation::Work for Namespace {
    type Target = Arc<trames_vfs::IoSignal>;
    type Subscription = trames_vfs::IoSubscription;
    type Output = (trames_vfs::TaskNamespaces, Result<u64, trames_vfs::Errno>);
    type Watch = trames_vfs::TaskNamespaceWatch;
    fn watch(&self) -> Self::Watch {
        self.0.watch()
    }
    fn same(a: &Self::Watch, b: &Self::Watch) -> bool {
        a.same(b)
    }
    fn ready(admin: &Self::Watch) -> bool {
        admin.ready()
    }
    fn subscribe(admin: &Self::Watch, target: &Self::Target) -> Option<Self::Subscription> {
        admin.subscribe(target)
    }
    fn notify(target: &Self::Target) {
        target.notify()
    }
    fn attempt(self) -> core::ops::ControlFlow<Self::Output, Self> {
        use core::ops::ControlFlow::*;
        match self.0.run() {
            trames_vfs::TaskNamespaceAttempt::Complete(state, result) => Break((state, result)),
            trames_vfs::TaskNamespaceAttempt::Waiting(work) => Continue(Self(work)),
        }
    }
}
pub(super) struct CompletionWait {
    pub release: Arc<trames_kernel::completion::Completion>,
    subscriptions: Gate<Binding<Vec<trames_vfs::IoSubscription>>>,
}
impl CompletionWait {
    pub fn new(release: Arc<trames_kernel::completion::Completion>) -> Arc<Self> {
        Arc::new(Self {
            release,
            subscriptions: Default::default(),
        })
    }
    pub fn bind(&self, task: &trames_kernel::signal::IoTask, signal: &Arc<trames_vfs::IoSignal>) {
        let installed = Binding::bind(&self.subscriptions, || {
            let mut subscriptions = task.subscribe(signal);
            subscriptions.extend(self.release.listen(signal));
            Some(subscriptions)
        });
        if installed && self.release.finished() {
            signal.notify();
        }
    }
}
impl WaitState {
    /// Terminal retirement consumes the continuation before clear_tid or
    /// parent notification. Session suspension instead returns it in Done.
    pub fn retire(self) {
        match self {
            Self::Futex { wait, .. } => wait.cancel(),
            Self::Delivery(wait) => wait.cancel(),
            Self::Signal(wait) => wait.cancel(),
            _ => {}
        }
    }

    pub fn page(wait: Arc<PageWait>) -> Self {
        Self::Page(wait, Review::Pending(None))
    }

    /// The notification stays latched from the last provider read through
    /// queue publication. An unrelated wake may request one harmless review.
    fn prepare_page(
        slot: &mut Option<Self>,
        signal: Option<&Arc<trames_vfs::IoSignal>>,
        bind: bool,
    ) {
        if let Some(Self::Page(wait, review)) = slot {
            if let Some(signal) = signal {
                if signal.ready() {
                    signal.reset();
                }
                if bind {
                    wait.subscribe(signal);
                }
            }
            *review = Review::sample(|| wait.ready(), || wait.deadline());
        }
    }

    pub fn copy_pending(&self) -> bool {
        match self {
            Self::Signal(wait) => !wait.interruptible(),
            Self::Child(wait) => !wait.interruptible(),
            Self::Delivery(_) => true,
            _ => false,
        }
    }
    fn deadline(&self) -> Option<Instant> {
        self.expiry().map(|(at, _)| at)
    }
    fn expiry(&self) -> Option<(Instant, trames_kernel::parked::Expiry)> {
        use trames_kernel::parked::Expiry::{Complete, Recheck, Retry};
        Some(match self {
            Self::Futex { deadline, .. } => (deadline.as_ref()?.host()?, Complete),
            Self::Sleep { deadline, .. } => (*deadline, Complete),
            Self::ClockSleep(wait) => (wait.deadline()?, Complete),
            Self::Cgroup(deadline) => (*deadline, Retry),
            Self::Custody(wait) => (wait.deadline()?, Retry),
            Self::Signal(wait) => (wait.deadline()?, Recheck),
            Self::Page(_, review) => (review.deadline()?, Recheck),
            Self::Child(wait) => (wait.deadline()?, Recheck),
            Self::Delivery(wait) => (wait.deadline()?, Recheck),
            Self::OwnerEvent
            | Self::Completion(_)
            | Self::Namespace(_)
            | Self::Policy(_)
            | Self::Barrier(_) => return None,
        })
    }
    pub(super) fn woken(&self) -> bool {
        matches!(self, Self::Futex { wait, .. } if wait.woken())
    }
    /// Selection can commit between registration and giving up this CPU.
    /// The running task still owns its syscall and has no scheduler guard.
    /// A later notification must match the original ticket, never a new wait.
    pub(super) fn finish_if_woken(self) -> Result<u64, Self> {
        match self {
            Self::Futex { wait, .. } if wait.woken() => Ok(wait.complete(FutexResume::Wake, drop)),
            pending => Err(pending),
        }
    }
    fn bind<C: Cpu>(&self, epoch: &Arc<Epoch<C>>) {
        if let Self::Futex { wait, .. } = self {
            let target = Arc::downgrade(epoch);
            wait.ticket.bind(target);
        }
    }
    fn matches_ticket(&self, ticket: &Arc<Ticket>) -> bool {
        matches!(self, Self::Futex { wait, .. } if Arc::ptr_eq(&wait.ticket, ticket))
    }
    fn complete(self, cause: FutexResume, exits: &mut ExitRequests) -> u64 {
        match self {
            Self::Futex { wait, .. } => wait.complete(cause, |wait| {
                exits.append(ExecutionRequest::RetireFutex(wait));
            }),
            _ => 0,
        }
    }
}
#[derive(Default)]
pub(super) struct Stats {
    pub elapsed: Duration,
    pub before: DecodeStats,
    pub after: DecodeStats,
    pub worker: usize,
    pub instructions: u64,
    pub chunks: u64,
    pub syscalls: u64,
    pub direct_syscalls: u64,
    pub futex_wakes: u64,
    pub futex_woken: u64,
    pub futex_requeues: u64,
    pub serviced_syscalls: u64,
    pub live_mapping_edits: u64,
    pub live_mapping_time: Duration,
    pub service_wait: Duration,
    pub syscall_time: Duration,
    pub native: trames_accel::native::Metrics,
    pub rejected_native: Option<(u64, u64, u64)>,
    pub cpu_times: [Duration; 32],
    pub assignments: u64,
    pub waits: u64,
    pub resumes: u64,
    pub yields: u64,
    pub io_waits: u64,
    pub service_waits: u64,
    pub file_syscalls: u64,
    pub socket_syscalls: u64,
    pub timer_syscalls: u64,
    pub poll_syscalls: u64,
    pub uring_syscalls: u64,
    pub fd_syscalls: u64,
    pub gpu: crate::workers::GpuStats,
}
impl<C: Cpu> Done<C> {
    pub fn take_stats(&mut self) -> Stats {
        Stats {
            elapsed: core::mem::take(&mut self.elapsed),
            before: core::mem::take(&mut self.before),
            after: core::mem::take(&mut self.after),
            worker: core::mem::take(&mut self.worker),
            instructions: core::mem::take(&mut self.instructions),
            chunks: core::mem::take(&mut self.chunks),
            syscalls: core::mem::take(&mut self.syscalls),
            direct_syscalls: core::mem::take(&mut self.direct_syscalls),
            futex_wakes: core::mem::take(&mut self.futex_wakes),
            futex_woken: core::mem::take(&mut self.futex_woken),
            futex_requeues: core::mem::take(&mut self.futex_requeues),
            serviced_syscalls: core::mem::take(&mut self.serviced_syscalls),
            live_mapping_edits: core::mem::take(&mut self.live_mapping_edits),
            live_mapping_time: core::mem::take(&mut self.live_mapping_time),
            service_wait: core::mem::take(&mut self.service_wait),
            syscall_time: core::mem::take(&mut self.syscall_time),
            native: core::mem::take(&mut self.native),
            rejected_native: core::mem::take(&mut self.rejected_native),
            cpu_times: core::mem::take(&mut self.cpu_times),
            assignments: core::mem::take(&mut self.assignments),
            waits: core::mem::take(&mut self.waits),
            resumes: core::mem::take(&mut self.resumes),
            yields: core::mem::take(&mut self.yields),
            io_waits: core::mem::take(&mut self.io_waits),
            service_waits: core::mem::take(&mut self.service_waits),
            file_syscalls: core::mem::take(&mut self.file_syscalls),
            socket_syscalls: core::mem::take(&mut self.socket_syscalls),
            timer_syscalls: core::mem::take(&mut self.timer_syscalls),
            poll_syscalls: core::mem::take(&mut self.poll_syscalls),
            uring_syscalls: core::mem::take(&mut self.uring_syscalls),
            fd_syscalls: core::mem::take(&mut self.fd_syscalls),
            gpu: core::mem::take(&mut self.gpu),
        }
    }
}
impl Stats {
    pub(super) fn account(&mut self, slot: usize, elapsed: Duration) {
        self.elapsed += elapsed;
        self.cpu_times[slot] += elapsed;
    }

    pub fn merge(&mut self, other: Self) {
        self.after.lookups += other.after.lookups - other.before.lookups;
        self.after.misses += other.after.misses - other.before.misses;
        self.after.instructions += other.after.instructions - other.before.instructions;
        for (target, value) in self.cpu_times.iter_mut().zip(other.cpu_times) {
            *target += value;
        }
        self.native.merge(other.native);
        self.gpu.merge(other.gpu);
        self.rejected_native = self.rejected_native.or(other.rejected_native);
        self.elapsed += other.elapsed;
        self.instructions += other.instructions;
        self.chunks += other.chunks;
        self.syscalls += other.syscalls;
        self.direct_syscalls += other.direct_syscalls;
        self.futex_wakes += other.futex_wakes;
        self.futex_woken += other.futex_woken;
        self.futex_requeues += other.futex_requeues;
        self.serviced_syscalls += other.serviced_syscalls;
        self.live_mapping_edits += other.live_mapping_edits;
        self.live_mapping_time += other.live_mapping_time;
        self.service_wait += other.service_wait;
        self.syscall_time += other.syscall_time;
        self.assignments += other.assignments;
        self.waits += other.waits;
        self.resumes += other.resumes;
        self.yields += other.yields;
        self.io_waits += other.io_waits;
        self.service_waits += other.service_waits;
        self.file_syscalls += other.file_syscalls;
        self.socket_syscalls += other.socket_syscalls;
        self.timer_syscalls += other.timer_syscalls;
        self.poll_syscalls += other.poll_syscalls;
        self.uring_syscalls += other.uring_syscalls;
        self.fd_syscalls += other.fd_syscalls;
    }
}

/// Publish source ownership before a born host task becomes externally visible.
/// CPU membership follows only after its original View can actually execute.
pub(crate) struct HostAdmission<C: Cpu> {
    epoch: Weak<Epoch<C>>,
    id: u32,
}
impl<C: Cpu> Drop for HostAdmission<C> {
    fn drop(&mut self) {
        if let Some(epoch) = self.epoch.upgrade() {
            let mut q = epoch.queues.lock();
            q.host_admissions.remove(&self.id);
            epoch.notify(&mut q);
        }
    }
}
pub(super) struct Job<C: Cpu> {
    pub work: Work<C>,
    pub stats: Stats,
    pub affinity: u64,
    claim: Claim,
    pub waiting: Option<WaitState>,
    pub sleep_stop_generation: u64,
    pub io: Io,
    pub uring: Option<trames_linux::UringBackground>,
    pub hardware_wait: Option<Arc<trames_memory::HardwareWait>>,
    pub gpu_pending: Option<crate::gpu::Pending>,
    pub domain: Option<Arc<Domain<C::Access>>>,
    scope: Scope,
    parked_interest: trames_kernel::parked::Interest,
    pub maintenance_scope: bool,
    pub entry: crate::entry::Entry,
}
/// A maintenance request can arrive before the worker gets a chance to
/// consume a previously accepted exit. It never takes custody of that exit.
enum Scope {
    None,
    Maintenance,
    Entry,
}
impl<C: Cpu> Job<C> {
    pub fn request_checkpoint(&mut self, outcome: SliceOutcome) {
        debug_assert!(matches!(self.scope, Scope::None));
        self.scope = if matches!(outcome, SliceOutcome::Yield { instructions: 0 }) {
            Scope::Maintenance
        } else {
            assert!(
                self.entry.outcome.is_none(),
                "two accepted exits for one task"
            );
            self.entry.outcome = Some(outcome);
            Scope::Entry
        };
    }
    pub fn has_pending_exit(&self) -> bool {
        self.entry.outcome.is_some() || !matches!(self.scope, Scope::None)
    }
    pub fn checkpoint(&self) -> Option<&SliceOutcome> {
        match self.scope {
            Scope::None => None,
            Scope::Maintenance => Some(&SliceOutcome::Yield { instructions: 0 }),
            Scope::Entry => self.entry.outcome.as_ref(),
        }
    }
    /// A deferred exec keeps its exact original trap through the peer wait.
    pub fn release_checkpoint(&mut self) {
        debug_assert!(matches!(self.scope, Scope::Entry));
        self.scope = Scope::None;
    }
    /// A completed service must leave an unrelated pending entry intact.
    pub fn complete_checkpoint(&mut self) {
        if matches!(
            core::mem::replace(&mut self.scope, Scope::None),
            Scope::Entry
        ) {
            self.entry = Default::default();
        }
    }
    pub fn take_checkpoint(&mut self) -> Option<SliceOutcome> {
        match core::mem::replace(&mut self.scope, Scope::None) {
            Scope::None => None,
            Scope::Maintenance => Some(SliceOutcome::Yield { instructions: 0 }),
            Scope::Entry => self.entry.outcome.take(),
        }
    }
    pub fn structural_call(&self) -> Option<crate::structural::Call> {
        self.checkpoint_syscall()?;
        crate::structural::Call::from_cpu(&*self.work.cpu)
    }
    pub fn checkpoint_syscall(&self) -> Option<u32> {
        matches!(self.checkpoint(), Some(SliceOutcome::Syscall { .. }))
            .then(|| crate::profile::number(&*self.work.cpu))
    }
    pub fn new(
        mut work: Work<C>,
        affinity: u64,
        last_cpu: usize,
        waiting: Option<WaitState>,
    ) -> Box<Self> {
        // A queued/blocked job is not an admitted byte-access scope. In
        // particular it must not hold the sole worker's mapping issuer hostage.
        if let Some(memory) = work.memory.as_deref_mut() {
            memory.park_mappings();
        }
        let before = work.cpu.decode_stats();
        Box::new(Self {
            sleep_stop_generation: work
                .syscalls
                .as_ref()
                .map_or(0, |s| s.io_signals.lifecycle().stop_generation()),
            work,
            affinity,
            claim: Claim::default(),
            waiting,
            parked_interest: Default::default(),
            io: Io::Idle,
            uring: None,
            hardware_wait: None,
            gpu_pending: None,
            domain: None,
            scope: Scope::None,
            maintenance_scope: false,
            entry: Default::default(),
            stats: Stats {
                before,
                after: before,
                worker: last_cpu,
                ..Default::default()
            },
        })
    }
    fn finish_wake(&mut self, exits: &mut ExitRequests) {
        let waiting = self.waiting.take().expect("claimed futex wait");
        let value = waiting.complete(FutexResume::Wake, exits);
        self.work.trace.finish(&mut *self.work.cpu, value);
    }
    fn review_deadline(&mut self, now: impl FnOnce() -> Instant, exits: &mut ExitRequests) {
        let Some((at, action)) = self.waiting.as_ref().and_then(WaitState::expiry) else {
            return;
        };
        if at > now() || self.stopped() || self.restart_sleep_after_stop() {
            return;
        }
        if let Some(value) = action.apply(&mut self.waiting, |wait| {
            wait.complete(FutexResume::Deadline, exits)
        }) {
            self.work.trace.finish(&mut *self.work.cpu, value);
        }
    }
    pub fn restart_sleep_after_stop(&mut self) -> bool {
        if !matches!(
            self.waiting,
            Some(WaitState::Sleep { .. } | WaitState::ClockSleep(_))
        ) {
            return false;
        }
        let Some(snapshot) = &self.work.syscalls else {
            return false;
        };
        let generation = snapshot.io_signals.lifecycle().stop_generation();
        if generation == self.sleep_stop_generation || snapshot.quiesced() {
            return false;
        }
        self.sleep_stop_generation = generation;
        self.entry.restart = self.waiting.take();
        self.entry.decision = None;
        let absolute = crate::profile::number(&*self.work.cpu) == 115
            && crate::profile::argument(&*self.work.cpu, 1) & 1 != 0;
        crate::profile::restart_sleep_entry(&mut *self.work.cpu, absolute);
        self.entry.outcome = Some(SliceOutcome::Syscall { instructions: 0 });
        true
    }
    pub fn affinity(&self) -> u64 {
        self.work
            .syscalls
            .as_ref()
            .map_or(self.affinity, |s| s.io_signals.effective_affinity())
    }
    fn cpu_share(&self) -> Option<Arc<trames_vfs::CpuShare>> {
        self.work
            .syscalls
            .as_ref()?
            .io_signals
            .cgroup()?
            .cpu_share()
    }
    pub(super) fn guest_waiting(&self) -> bool {
        self.stopped()
            || self
                .hardware_wait
                .as_ref()
                .is_some_and(|wait| !wait.ready())
            || self.waiting.as_ref().is_some_and(|wait| !wait.woken())
            || self.io.waiting().is_some_and(|io| {
                !io.signal.ready() && !io.wake_deadline().is_some_and(|d| d <= Instant::now())
            })
            || self.gpu_pending.as_ref().is_some_and(|gpu| gpu.waiting())
    }
    /// Rearm the original task notification before the final level-state
    /// check under the run-queue lock. A previous STOP wake may remain fired
    /// while the stopped job parks; CONT must be able to notify it again.
    fn rearm_signals(&self, incoming: Option<&WaitState>) {
        // A worker may yield to an mm pause before reviewing an existing
        // page wake. Only prepare_page may clear it and resample the provider
        // outside the queue lock. A completed page need never notify again.
        if matches!(
            incoming.or(self.waiting.as_ref()),
            Some(WaitState::Page(..))
        ) {
            return;
        }
        if let Some(wake) = self
            .work
            .syscalls
            .as_ref()
            .and_then(|s| s.io_wake.as_ref())
            .filter(|s| s.ready())
        {
            wake.reset();
        }
    }
    fn stopped(&self) -> bool {
        self.work.syscalls.as_ref().is_some_and(|s| s.quiesced())
    }
    fn boundary(&self) -> trames_kernel::signal::Boundary {
        self.io.boundary(
            self.waiting.as_ref(),
            self.work
                .syscalls
                .as_ref()
                .is_some_and(|s| s.io_signals.has_pending_frame()),
            self.has_pending_exit(),
            self.hardware_wait.as_deref(),
            self.gpu_pending.as_ref(),
        )
    }
    pub fn stop_hold(&self) -> Option<bool> {
        if matches!(self.waiting, Some(WaitState::OwnerEvent)) {
            return None;
        }
        Some(self.boundary().holds_stop())
    }
    fn wake_deadline(&self) -> Option<Instant> {
        let stopped = self.stopped();
        [
            self.waiting
                .as_ref()
                .filter(|w| {
                    !stopped
                        || !matches!(
                            w,
                            WaitState::Signal(_)
                                | WaitState::Sleep { .. }
                                | WaitState::ClockSleep(_)
                                | WaitState::Cgroup(_)
                        )
                })
                .and_then(WaitState::deadline),
            self.io
                .waiting()
                .filter(|io| !stopped || Io::io_committed(io))
                .and_then(|io| io.wake_deadline()),
            self.gpu_pending
                .as_ref()
                .filter(|g| !stopped || g.compile.is_some())
                .and_then(|g| g.deadline()),
            self.uring.as_ref().and_then(|r| r.deadline()),
        ]
        .into_iter()
        .flatten()
        .min()
    }
    fn page_runnable(&self) -> bool {
        matches!(&self.waiting, Some(WaitState::Page(_, review)) if review.runnable(|| {
            self.work.syscalls.as_ref().and_then(|s| s.io_wake.as_ref()).is_some_and(|signal| signal.ready())
        }))
    }
    fn ring_ready(&self) -> bool {
        if self
            .work
            .syscalls
            .as_ref()
            .is_some_and(|s| s.io_signals.trace_control_pending())
            && self.stop_hold() != Some(true)
        {
            return true;
        }
        if matches!(&self.waiting, Some(WaitState::Custody(wait)) if wait.ready()) {
            return true;
        }
        if let Some(snapshot) = self
            .work
            .syscalls
            .as_ref()
            .filter(|s| s.io_signals.lifecycle().termination().is_some())
        {
            if self
                .io
                .waiting()
                .and_then(|io| io.aio.as_ref())
                .is_some_and(|call| call.exit_waiting())
            {
                return self.io.waiting().is_some_and(|io| {
                    io.signal.ready()
                        || io
                            .wake_deadline()
                            .is_some_and(|deadline| deadline <= Instant::now())
                });
            }
            return !snapshot.io_signals.exit_stop_held();
        }
        if self.stopped() {
            return self.work.syscalls.as_ref().is_some_and(|s| {
                s.next_io_signal().is_some_and(|(sig, _, action)| {
                    trames_kernel::signal::disposition(sig, action)
                        == trames_kernel::signal::Disposition::Terminate
                })
            }) || self.uring.as_ref().is_some_and(|r| {
                r.signal.ready() || r.deadline().is_some_and(|d| d <= Instant::now())
            }) || self
                .gpu_pending
                .as_ref()
                .is_some_and(|g| g.compile.is_some() && !g.waiting())
                || (matches!(&self.waiting, Some(WaitState::Namespace(wait)) if wait.ready())
                    || matches!(&self.waiting, Some(WaitState::Policy(wait)) if wait.ready())
                    || matches!(&self.waiting, Some(WaitState::Barrier(wait)) if wait.ready()))
                || self.page_runnable()
                || matches!(&self.waiting, Some(WaitState::Delivery(wait)) if wait.ready())
                || self.work.syscalls.as_ref().is_some_and(|snapshot| {
                    matches!(&self.waiting, Some(WaitState::Signal(wait)) if !wait.interruptible() && wait.ready(&snapshot.io_signals))
                        || matches!(&self.waiting, Some(WaitState::Child(wait)) if !wait.interruptible() && wait.ready(&snapshot.children, &snapshot.io_routes.namespace, snapshot.io_signals.group()))
                })
                || matches!(&self.waiting, Some(WaitState::Completion(wait)) if wait.release.resumable(||self.work.syscalls.as_ref().is_some_and(|s| s.io_signals.trace_stopped())))
                || self.io.waiting().is_some_and(|io| {
                    Io::io_committed(io)
                        && io.signal.ready()
                });
        }
        if (matches!(&self.waiting, Some(WaitState::Namespace(wait)) if wait.ready())
            || matches!(&self.waiting, Some(WaitState::Policy(wait)) if wait.ready())
            || matches!(&self.waiting, Some(WaitState::Barrier(wait)) if wait.ready()))
        {
            return true;
        }
        if self.page_runnable() {
            return true;
        }
        if matches!(&self.waiting, Some(WaitState::Delivery(wait)) if wait.ready()) {
            return true;
        }
        if matches!(&self.waiting,Some(WaitState::ClockSleep(w)) if w.ready()) {
            return true;
        }
        if let Some(WaitState::Completion(wait)) = &self.waiting {
            if wait.release.finished() {
                return true;
            }
        }
        if let Some(WaitState::Child(wait)) = &self.waiting {
            if self.work.syscalls.as_ref().is_some_and(|s| {
                wait.ready(&s.children, &s.io_routes.namespace, s.io_signals.group())
            }) {
                return true;
            }
        }
        if let Some(WaitState::Signal(wait)) = &self.waiting {
            if self
                .work
                .syscalls
                .as_ref()
                .is_some_and(|s| wait.ready(&s.io_signals))
            {
                return true;
            }
        }
        self.work.syscalls.as_ref().is_some_and(|s| {
            s.next_io_signal().is_some_and(|(sig, _, action)| {
                trames_kernel::signal::Boundary::should_wake(
                    trames_kernel::signal::disposition(sig, action),
                    || self.boundary(),
                    || {
                        self.io
                            .file()
                            .is_some_and(|file| file.fuse_interrupt_needed())
                    },
                )
            })
        }) || self.uring.as_ref().is_some_and(|ring| {
            ring.signal.ready() || ring.deadline().is_some_and(|d| d <= Instant::now())
        })
    }
    pub fn finish(self, outcome: Option<SliceOutcome>, peer: u64) -> Done<C> {
        // Cancellation can join a ready job before a worker consumes its
        // accepted CPU exit. Preserve it rather than skipping a past-PC SVC.
        let mut entry = self.entry;
        if entry.outcome.is_none() || outcome.is_none() {
            entry.outcome = outcome;
        }
        let io = self.io.close();
        let gpu_pending = self.gpu_pending.as_ref().and_then(|p| p.checkpoint(peer));
        drop(self.gpu_pending);
        let work = self.work;
        // Drop the retained View before any coordinator mapping operation.
        drop(work.memory);
        let mut done = self
            .stats
            .finish(work.pid, work.cpu, entry, self.waiting, io, gpu_pending);
        done.task = work.task;
        done.trace = work.trace;
        done
    }
    pub fn finish_retired(
        self,
        outcome: Option<SliceOutcome>,
        peer: u64,
        exit: crate::worker_syscalls::Exit,
    ) -> Done<C> {
        let vfork = self
            .work
            .syscalls
            .as_ref()
            .and_then(|s| s.vfork_release.clone());
        let mut done = self.finish(outcome, peer);
        if done.entry.outcome.is_some() {
            // A retired task never resumes this syscall. Drop its accepted
            // wait before the parent can observe exit; the cold CPU return
            // must not keep unread FUSE requests (or other waits) alive.
            if let Some(wait) = done.waiting.take() {
                wait.retire();
            }
            done.io = Io::Idle;
            done.entry = crate::entry::Entry {
                outcome: done.entry.outcome.take(),
                ..Default::default()
            };
            // The dying CPU can no longer access the old mm. Parent release
            // does not wait for unrelated FD/metadata destruction on its owner.
            if let Some(release) = vfork {
                release.finish();
            }
            done.thread_exit = Some(exit.status);
            done.exit_groups = exit.groups;
        }
        done
    }
}

impl Stats {
    pub fn finish<C: Cpu>(
        self,
        pid: u32,
        cpu: crate::registers::Registers<C>,
        entry: crate::entry::Entry,
        waiting: Option<WaitState>,
        io: Io<Box<trames_linux::PendingIo>>,
        gpu_pending: Option<crate::gpu::Compile>,
    ) -> Done<C> {
        Done::<C> {
            task: None,
            thread_exit: None,
            trace: Default::default(),
            fatal_fault: None,
            exit_groups: Vec::new(),
            pid,
            cpu,
            entry,
            waiting,
            io,
            elapsed: self.elapsed,
            before: self.before,
            after: self.after,
            worker: self.worker,
            instructions: self.instructions,
            chunks: self.chunks,
            syscalls: self.syscalls,
            direct_syscalls: self.direct_syscalls,
            futex_wakes: self.futex_wakes,
            futex_woken: self.futex_woken,
            futex_requeues: self.futex_requeues,
            serviced_syscalls: self.serviced_syscalls,
            live_mapping_edits: self.live_mapping_edits,
            live_mapping_time: self.live_mapping_time,
            service_wait: self.service_wait,
            syscall_time: self.syscall_time,
            native: self.native,
            rejected_native: self.rejected_native,
            cpu_times: self.cpu_times,
            assignments: self.assignments,
            waits: self.waits,
            resumes: self.resumes,
            yields: self.yields,
            io_waits: self.io_waits,
            service_waits: self.service_waits,
            file_syscalls: self.file_syscalls,
            socket_syscalls: self.socket_syscalls,
            timer_syscalls: self.timer_syscalls,
            poll_syscalls: self.poll_syscalls,
            uring_syscalls: self.uring_syscalls,
            fd_syscalls: self.fd_syscalls,
            gpu: self.gpu,
            gpu_pending,
        }
    }
}

#[derive(Default)]
struct Queues<C: Cpu> {
    #[cfg(target_os = "none")]
    sleepers: resident::Sleepers,
    ready: VecDeque<Box<Job<C>>>,
    cpu_service_floor: u64,
    parked: parked::Parked<C>,
    members: BTreeSet<u32>,
    host_admissions: BTreeSet<u32>,
    running: usize,
    running_slots: u64,
    completing: usize,
    // One epoch consumer from selection until publication, including errors.
    // The protocol registry's internal guard ends before queue reacquisition.
    protocol_active: bool,
    finished: Vec<Done<C>>,
    retirement_notified: bool,
    initial_slots: Reservations,
    gpu_peak_pending: usize,
    host_waiting: bool,
    host_wait_deadline: Option<Instant>,
    #[cfg(not(target_os = "none"))]
    last_host_poll: Option<Instant>,
    domains: domains::Domains<C>,
    custody_waits: Vec<CustodyWait<C>>,
    retired: Vec<(Box<Job<C>>, Option<SliceOutcome>)>,
    idle: Idle,
    sleeping_slots: u64,
    sleep_deadlines: [Option<Instant>; 32],
}
impl<C: Cpu> Queues<C> {
    fn service(&self, lifecycle: &crate::process::lifecycle::Lifecycle<C>) -> Option<Service> {
        Service::next(|op| match op {
            Service::Host => lifecycle.host_ready(),
            Service::Layouts => lifecycle.layouts_ready(),
            Service::Retirement => self.retirement_notified || lifecycle.retirement_ready(),
            Service::Futex => lifecycle.futex_ready(),
            Service::Proc => lifecycle.proc_ready(),
            Service::Reclaim => lifecycle.memory_ready(),
        })
    }
    fn targets(&self) -> impl ExactSizeIterator<Item = (u64, usize)> + '_ {
        self.ready.iter().map(|job| {
            let mask = job.claim.target(job.affinity());
            (mask, job.stats.worker)
        })
    }
}
type Resources = Batch<Arc<dyn trames_shared::ResourceWait>>;

struct CustodyWait<C: Cpu> {
    checkpoint: Checkpoint<C>,
    registration: CustodyRegistration,
}
struct CustodyRegistration {
    signal: Arc<trames_vfs::IoSignal>,
    _subscriptions: Vec<trames_vfs::IoSubscription>,
    clock: Option<(Instant, Arc<Deadline<Resources>>)>,
}
impl<C: Cpu> CustodyWait<C> {
    fn deadline(&self) -> Option<Instant> {
        let (origin, clock) = self.registration.clock.as_ref()?;
        origin.checked_add(Duration::from_nanos(clock.next()?))
    }
    fn ready(&self) -> bool {
        self.registration.signal.ready()
            || self
                .deadline()
                .is_some_and(|deadline| deadline <= Instant::now())
    }
}
pub(super) struct Epoch<C: Cpu> {
    pub control: Arc<Control>,
    host_pause: Arc<core::sync::atomic::AtomicBool>,
    queues: QueueLock<C>,
    #[cfg(all(test, trames_interpreter_conformance))]
    changed: parking_lot::Condvar,
    #[cfg(not(target_os = "none"))]
    slot_changed: [IdleSlot; 32],
    // Only an external timer owner needs per-assignment exit handles.
    preemption_slots: Option<Box<ControlLock<preemption::Slots>>>,
    #[cfg(test)]
    wake_traffic: [AtomicU64; 2],
    #[cfg(all(test, trames_interpreter_conformance))]
    host_waits: AtomicU64,
    #[cfg(all(test, trames_interpreter_conformance))]
    idle_wakes: AtomicU64,
    #[cfg(not(target_os = "none"))]
    host_events: OnceLock<Result<Arc<trames_vfs::HostEvents>, Arc<trames_shared::io::Error>>>,
    host_error: Published<Arc<trames_shared::io::Error>>,
    protocols: trames_shared::Protocols,
    pub io_target: Weak<dyn trames_vfs::IoWake>,
    me: Weak<Self>,
    timers: Published<Arc<trames_kernel::timers::Timers>>,
    starter: Published<crate::workers::Starter<C>>,
    lifecycle: Published<crate::process::lifecycle::Lifecycle<C>>,
    active_slots: AtomicU64,
    activation_failed: core::sync::atomic::AtomicBool,
    deadline_origin: Instant,
    next_deadline: AtomicU64,
    ready_slots: AtomicU64,
    idle_slots: AtomicU64,
    maintenance_slot: trames_kernel::wake::Maintenance,
    #[cfg(all(test, trames_interpreter_conformance))]
    preemption: core::sync::atomic::AtomicBool,
    pub progress: AtomicU64,
    pub local_vm: bool,
    persistent: bool,
    terminal: AtomicBool,
    host_external: AtomicBool,
}
impl<C: Cpu> Epoch<C> {
    pub fn memory_barrier(
        &self,
        original: u64,
        scope: crate::barrier::Scope,
        caller: usize,
    ) -> Arc<crate::barrier::Request> {
        let request = crate::barrier::Dispatch::begin();
        let domains = self.queues.lock().domains.barrier_domains(original, scope);
        // Do not notify/drop acknowledgement resources under the queue lock.
        for domain in domains {
            domain.barrier(&request, caller);
        }
        request.publish()
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    pub fn new(control: Arc<Control>) -> Arc<Self> {
        Self::configured(control, None, false)
    }
    fn configured(
        control: Arc<Control>,
        events: Option<crate::workers::Sender<crate::workers::Event<C>>>,
        persistent: bool,
    ) -> Arc<Self> {
        let domains = domains::Domains::<C>::new(events.clone());
        let host_pause = domains.host_pause.clone();
        Arc::new_cyclic(|me: &Weak<Self>| Self {
            control,
            host_pause,
            queues: QueueLock::new(Queues::<C> {
                domains,
                ..Default::default()
            }),
            #[cfg(all(test, trames_interpreter_conformance))]
            changed: parking_lot::Condvar::new(),
            #[cfg(not(target_os = "none"))]
            slot_changed: core::array::from_fn(|_| IdleSlot::default()),
            preemption_slots: matches!(C::PREEMPTION, Preemption::ExternalInterrupt)
                .then(|| Box::new(ControlLock::new(preemption::Slots::default()))),
            #[cfg(test)]
            wake_traffic: core::array::from_fn(|_| AtomicU64::new(0)),
            #[cfg(all(test, trames_interpreter_conformance))]
            host_waits: AtomicU64::new(0),
            #[cfg(all(test, trames_interpreter_conformance))]
            idle_wakes: AtomicU64::new(0),
            #[cfg(not(target_os = "none"))]
            host_events: OnceLock::new(),
            host_error: Published::new(),
            protocols: Default::default(),
            io_target: me.clone(),
            me: me.clone(),
            timers: Published::new(),
            starter: Published::new(),
            lifecycle: Published::new(),
            active_slots: AtomicU64::new(0),
            activation_failed: core::sync::atomic::AtomicBool::new(false),
            deadline_origin: Instant::now(),
            next_deadline: AtomicU64::new(u64::MAX),
            ready_slots: AtomicU64::new(0),
            idle_slots: AtomicU64::new(0),
            maintenance_slot: Default::default(),
            #[cfg(all(test, trames_interpreter_conformance))]
            preemption: core::sync::atomic::AtomicBool::new(true),
            progress: AtomicU64::new(0),
            local_vm: events.is_some(),
            persistent,
            terminal: AtomicBool::new(false),
            host_external: AtomicBool::new(false),
        })
    }
    pub fn with_events(
        control: Arc<Control>,
        events: crate::workers::Sender<crate::workers::Event<C>>,
        persistent: bool,
    ) -> Arc<Self> {
        Self::configured(control, Some(events), persistent)
    }
    /// Suspend guest dispatch without returning CPUs, Views or accepted waits.
    /// The original execution leases close both pause/pre-entry orders. Existing
    /// workers remain available for accepted backing and lifecycle completion.
    pub fn pause_host(&self, paused: bool) {
        let mut exits = ExitRequests::default();
        if self.host_pause.load(Ordering::Relaxed) == paused {
            return;
        }
        let mut q = self.queues.lock();
        if self.host_pause.swap(paused, Ordering::Relaxed) == paused {
            return;
        }
        if paused {
            q.domains.interrupt_host_pause(&mut exits);
        } else {
            // An Idle event observed during host suspension is deliberately
            // ignored. Resume must let the queue publish that state again.
            q.idle.invalidate();
        }
        self.refresh_ready(&q);
        self.notify(&mut q);
        drop(q);
        dispatch_exits(exits);
        if !paused {
            self.expand();
        }
    }
    pub(crate) fn bind_host_wait(&self, external: bool) {
        self.host_external.store(external, Ordering::Relaxed);
    }
    pub(crate) fn bind_session(&self, terminal: bool) {
        self.terminal.store(terminal, Ordering::Relaxed);
    }
    pub fn bind_lifecycle(&self, lifecycle: crate::process::lifecycle::Lifecycle<C>) {
        lifecycle.bind_memory(self.io_target.clone(), &self.control);
        assert!(self.lifecycle.set(lifecycle).is_ok());
        self.queues.lock().domains.source_lifecycle = true;
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    pub fn collect_lifecycle(
        &self,
        kernel: &mut crate::process::Kernel<C>,
    ) -> Option<crate::RuntimeError> {
        let lifecycle = self
            .lifecycle
            .get()
            .and_then(|lifecycle| lifecycle.collect(kernel));
        self.host_error
            .get()
            .cloned()
            .map(crate::RuntimeError::HostIo)
            .or(lifecycle)
            .or_else(|| {
                (self.control.end() == Some(crate::execution_control::End::Deadlocked))
                    .then_some(crate::RuntimeError::Deadlock)
            })
    }
    /// Run only on a returned executor. No mutable Kernel or host callback enters.
    pub(crate) fn finish_closed(&self) {
        assert!(self.control.closing());
        let lifecycle = self.lifecycle.get().expect("source completion lifecycle");
        let result = crate::catch_unwind(core::panic::AssertUnwindSafe(|| {
            lifecycle.finish_closed(
                self,
                self.control.end() != Some(crate::execution_control::End::Budget),
            )
        }))
        .unwrap_or(Err(crate::RuntimeError::Arguments(
            "session completion panicked",
        )));
        if let Err(error) = result {
            lifecycle.host_error(error);
        }
    }
    pub(crate) fn collect_closed(
        &self,
        kernel: &mut crate::process::Kernel<C>,
    ) -> Option<crate::RuntimeError> {
        let lifecycle = self
            .lifecycle
            .get()
            .expect("source completion lifecycle")
            .collect_closed(kernel);
        self.host_error
            .get()
            .cloned()
            .map(crate::RuntimeError::HostIo)
            .or(lifecycle)
            .or_else(|| {
                (self.control.end() == Some(crate::execution_control::End::Deadlocked))
                    .then_some(crate::RuntimeError::Deadlock)
            })
    }
    pub(crate) fn drain_closed(&self, publish: impl FnMut(Done<C>)) {
        assert!(self.control.closing());
        self.drain_into(publish);
        self.queues.lock().members.clear();
    }
    pub fn bind_starter(&self, starter: crate::workers::Starter<C>) {
        self.starter.get_or_publish(|| starter);
    }
    pub fn active_slots(&self) -> u64 {
        self.active_slots.load(Ordering::Relaxed)
    }
    pub fn activation_failed(&self) -> bool {
        self.activation_failed.load(Ordering::Relaxed)
    }
    pub fn activate(&self, slot: usize) -> trames_shared::io::Result<()> {
        self.start_slot(slot, None)
    }
    fn start_slot(&self, slot: usize, demand: Option<u64>) -> trames_shared::io::Result<()> {
        let bit = 1u64 << slot;
        let skip = || {
            self.control.stopped()
                || self.active_slots() & demand.unwrap_or(bit) != 0
                || (demand.is_some() && self.host_pause.load(Ordering::Relaxed))
        };
        if skip() {
            return Ok(());
        }
        // Creating a host thread and waiting for its pool slot can block.
        // Neither operation may hold the runnable queue. Registration still
        // serializes with join and rechecks any peer admitted in the meantime.
        let prepared = self.starter.get().expect("bound CPU pool").prepare(slot);
        let mut q = self.queues.lock();
        if skip() {
            return Ok(());
        }
        if let Err(error) = prepared
            .and_then(|worker| worker.start(self.me.upgrade().expect("live execution epoch")))
        {
            self.activation_failed.store(true, Ordering::Relaxed);
            self.control.close(crate::execution_control::End::Failed);
            self.notify(&mut q);
            return Err(error);
        }
        self.active_slots.fetch_or(bit, Ordering::Relaxed);
        self.refresh_ready(&q);
        Ok(())
    }
    fn activate_for(&self, exits: &mut ExitRequests, mask: u64) {
        if self.control.stopped() || self.host_pause.load(Ordering::Relaxed) {
            return;
        }
        let Some(starter) = self.starter.get() else {
            return;
        };
        let mask = mask & ((1u64 << starter.capacity()) - 1);
        if mask != 0 && mask & self.active_slots() == 0 {
            exits.append(ExecutionRequest::Activate(self.me.clone(), mask));
        }
    }
    // A broadcast or deadline can make a whole cohort runnable without
    // adding a task or changing any affinity. One deferred placement pass
    // sees the final queue after the whole batch, including returning jobs.
    fn expand_for(&self, q: &Queues<C>, exits: &mut ExitRequests, affinity: u64) {
        let active = self.active_slots();
        if q.running + q.ready.len() <= active.count_ones() as usize
            || (q.ready.len() == 1 && affinity & !active == 0)
            || self.control.stopped()
            || self.host_pause.load(Ordering::Relaxed)
        {
            return;
        }
        let Some(starter) = self.starter.get() else {
            return;
        };
        let cold = !active & ((1u64 << starter.capacity()) - 1);
        if cold != 0
            && !exits
                .iter()
                .any(|request| matches!(request, ExecutionRequest::Expand(_)))
        {
            exits.append(ExecutionRequest::Expand(self.me.clone()));
        }
    }
    pub fn bind_timers(self: &Arc<Self>, timers: Arc<trames_kernel::timers::Timers>) {
        assert!(self.timers.set(timers.clone()).is_ok());
        let target: Arc<dyn trames_kernel::timers::TimerWake> = self.clone();
        timers.bind(Arc::downgrade(&target));
        timers.monotonic().observe(self.clone());
    }
    fn deadline_ticks(&self, deadline: Instant) -> u64 {
        deadline
            .saturating_duration_since(self.deadline_origin)
            .as_nanos()
            .min((u64::MAX - 1) as u128) as u64
    }
    fn notify_slot(&self, q: &mut Queues<C>, slot: usize) {
        #[cfg(test)]
        self.wake_traffic[0].fetch_add(1, Ordering::Relaxed);
        #[cfg(target_os = "none")]
        q.sleepers.select(slot);
        #[cfg(not(target_os = "none"))]
        {
            let _ = q;
            self.slot_changed[slot].notify_one();
        }
    }
    // Called under the existing queue mutex. A sleeper registers before the
    // atomic mutex-release/wait, so targeted notifications cannot be lost.
    fn notify(&self, q: &mut Queues<C>) {
        let stopped = self.control.stopped();
        if stopped {
            q.domains.abort_memory_waiters();
        }
        let capacity = trames_kernel::wake::Capacity {
            active: self.active_slots(),
            running: q.running_slots,
            sleeping: q.sleeping_slots,
            completing: q.completing,
            waiting_for_events: q.host_waiting,
        };
        let plan = capacity.plan(stopped, q.targets(), || {
            let maintenance = q.domains.has_ready_checkpoint()
                || q.domains.has_retired()
                || q.retirement_notified
                || q.custody_waits.iter().any(CustodyWait::ready)
                || self.lifecycle.get().is_some_and(|l| q.service(l).is_some());
            let deadline = self.preemption_hint();
            let due = self.deadline_due();
            let earlier_sleep = deadline.is_some_and(|at| {
                !q.sleep_deadlines.iter().enumerate().any(|(slot, old)| {
                    q.sleeping_slots & (1 << slot) != 0 && old.is_some_and(|old| old <= at)
                })
            });
            let external = q.parked.external() || self.protocols.external();
            let idle_probe = q.running == 0 && q.completing == 0 && q.ready.is_empty();
            let earlier_event =
                deadline.is_some_and(|at| q.host_wait_deadline.is_none_or(|old| at < old));
            trames_kernel::wake::Demand {
                maintenance_due: maintenance || due,
                earlier_sleep,
                earlier_event,
                external,
                idle_probe,
            }
        });
        let mut wake = plan.slots;
        q.sleeping_slots &= !wake;
        while wake != 0 {
            let slot = wake.trailing_zeros() as usize;
            wake &= wake - 1;
            self.notify_slot(q, slot);
        }
        self.wake_preemption(q);
        #[cfg(all(test, trames_interpreter_conformance))]
        self.changed.notify_all();
        #[cfg(not(target_os = "none"))]
        if plan.interrupt_wait {
            if let Some(Ok(events)) = self.host_events.get() {
                #[cfg(test)]
                self.wake_traffic[1].fetch_add(1, Ordering::Relaxed);
                events.wake();
            }
        }
    }
    fn publish_deadline(&self, deadline: Option<Instant>) {
        if let Some(deadline) = deadline {
            self.next_deadline
                .fetch_min(self.deadline_ticks(deadline), Ordering::Relaxed);
        }
    }
    /// Scheduling hint only; the queue lock owns and publishes actual jobs.
    /// With no deadline, CPU/native execution does not query the host clock.
    pub fn deadline_due(&self) -> bool {
        let next = self.next_deadline.load(Ordering::Relaxed);
        (next != u64::MAX && self.deadline_ticks(Instant::now()) >= next)
            || self.timers.get().is_some_and(|t| t.due())
            || self.protocols.due()
    }
    fn refresh_ready(&self, q: &Queues<C>) {
        let free = self.active_slots() & !q.running_slots;
        self.idle_slots.store(free, Ordering::Release);
        let contended = if q.running_slots == 0 || self.host_pause.load(Ordering::Relaxed) {
            0
        } else {
            trames_kernel::placement::cover(q.targets(), free, q.running_slots).contended
        };
        let prev = self.ready_slots.swap(contended, Ordering::AcqRel);
        if let Preemption::LocalTimer { kick: Some(kick) } = C::PREEMPTION {
            let mut newly = contended & !prev;
            while newly != 0 {
                let slot = newly.trailing_zeros() as usize;
                newly &= newly - 1;
                kick(slot);
            }
        }
    }
    fn returned_slot(&self, q: &mut Queues<C>, slot: usize) {
        q.running -= 1;
        q.running_slots &= !(1 << slot);
        self.refresh_ready(q);
        #[cfg(all(test, trames_interpreter_conformance))]
        self.changed.notify_all();
    }
    fn ready(&self, q: &mut Queues<C>, mut job: Box<Job<C>>, exits: &mut ExitRequests) {
        if job.work.memory.is_none() {
            // A dormant original actor has no byte View until an actual event
            // makes it runnable. Existing workers prepare only this mm under
            // its original custody; unrelated executing domains keep their Views.
            let id = job.domain.as_ref().expect("registered dormant mm").id;
            q.idle.invalidate();
            q.domains.pause_bytes(id, exits);
            q.domains.hold(job);
            self.capture_paused(q);
            // An idle executor is notified by the caller. With every slot busy,
            // reuse the existing bounded-slice hint for one maintenance turn.
            self.next_deadline.store(0, Ordering::Relaxed);
            return;
        }
        if let Some(snapshot) = &job.work.syscalls {
            snapshot.io_signals.proc_view.waiting(false);
        }
        q.idle.invalidate();
        let slot = job.stats.worker;
        let affinity = job.affinity();
        if job.stats.assignments != 0
            && q.initial_slots.returning(
                &mut job.claim,
                slot,
                affinity,
                q.sleeping_slots,
                q.ready.len(),
            )
        {
            // Reserve the first claim on an idle original executor, retaining
            // its MMU/native caches. Never wait for a busy CPU.
            q.sleeping_slots &= !(1 << slot);
            self.notify_slot(q, slot);
        }
        self.activate_for(exits, affinity);
        q.ready.push_back(job);
        self.expand_for(q, exits, affinity);
        self.refresh_ready(q);
    }
    pub fn bind_execution(
        &self,
        slot: usize,
        began: Instant,
        interrupt: Arc<dyn trames_engine::ExecutionInterrupt>,
    ) {
        let Some(slots) = &self.preemption_slots else {
            return;
        };
        slots.lock().bind(slot, began, interrupt);
        if self.ready_slots.load(Ordering::Relaxed) != 0
            || self.next_deadline.load(Ordering::Relaxed) != u64::MAX
        {
            let q = self.queues.lock();
            self.wake_preemption(&q);
        }
    }
    pub fn unbind_execution(&self, slot: usize) {
        if let Some(slots) = &self.preemption_slots {
            let previous = slots.lock().unbind(slot);
            drop(previous);
        }
    }
    fn preemption_hint(&self) -> Option<Instant> {
        let ticks = self.next_deadline.load(Ordering::Relaxed);
        (ticks != u64::MAX)
            .then(|| {
                self.deadline_origin
                    .checked_add(Duration::from_nanos(ticks))
            })
            .flatten()
            .into_iter()
            .chain(self.timers.get().and_then(|t| t.next_deadline()))
            .chain(self.protocols.deadline())
            .min()
    }
    fn wake_preemption(&self, q: &Queues<C>) {
        let Some(slots) = &self.preemption_slots else {
            return;
        };
        let active = self.active_slots();
        let mut preemption = slots.lock();
        if q.ready.is_empty() && preemption.live() & active != active {
            return; // An idle executor services deadlines without waking the owner.
        }
        let needed = preemption.deadline(
            q.targets().map(|(mask, _)| mask),
            active,
            self.preemption_hint(),
        );
        if preemption.wake_if_earlier(needed) {
            self.control.notify_host();
        }
    }
    /// Existing embedding wait requests physical CPU return only. Reading the
    /// hints and replacing the armed deadline share publication's queue lock.
    pub fn preemption_deadline(&self) -> Option<Instant> {
        let slots = self.preemption_slots.as_ref()?;
        let mut exits = ExitRequests::default();
        let q = self.queues.lock();
        let mut preemption = slots.lock();
        let deadline = self.preemption_hint();
        let now = Instant::now();
        let due = deadline.is_some_and(|at| at <= now);
        let active = self.active_slots();
        let all_busy = active != 0 && preemption.live() & active == active;
        let maintenance = if due && all_busy {
            preemption
                .oldest(active)
                .map(|slot| self.maintenance_slot.elect(slot))
        } else {
            None
        };
        let next = preemption.service(
            now,
            q.targets().map(|(mask, _)| mask),
            active,
            maintenance,
            |interrupt| exits.append(ExecutionRequest::Control(interrupt.clone())),
        );
        let next = next
            .into_iter()
            .chain(deadline.filter(|at| *at > now && all_busy))
            .min();
        preemption.arm(next);
        drop(preemption);
        drop(q);
        dispatch_exits(exits);
        next
    }
    /// Explicit sched_yield needs another eligible job or due maintenance, not
    /// an unconditional round trip through the ready queue.
    pub fn has_ready_for(&self, slot: usize) -> bool {
        self.maintenance_due(slot) || self.ready_slots.load(Ordering::Relaxed) & (1u64 << slot) != 0
    }
    fn maintenance_due(&self, slot: usize) -> bool {
        if self.idle_slots.load(Ordering::Relaxed) != 0 || !self.deadline_due() {
            return false;
        }
        self.maintenance_slot.elect(slot) == slot
    }
    pub fn should_yield(&self, slot: usize, began: Instant, progressed: bool) -> bool {
        // Handoff/retirement tests control scheduling explicitly; their result
        // must not depend on whether instrumentation takes 250 microseconds.
        #[cfg(all(test, trames_interpreter_conformance))]
        if !self.preemption.load(Ordering::Relaxed) {
            return self.deadline_due();
        }
        self.maintenance_due(slot)
            || (progressed
                && self.ready_slots.load(Ordering::Relaxed) & (1 << slot) != 0
                && began.elapsed()
                    >= Duration::from_nanos(trames_kernel::scheduling::FAIR_QUANTUM_NS))
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    pub fn unpreempted(control: Arc<Control>) -> Arc<Self> {
        let epoch = Self::new(control);
        epoch.preemption.store(false, Ordering::Relaxed);
        epoch
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    pub fn expire_parked_io(&self, pid: u32) {
        let until = Instant::now() + Duration::from_secs(5);
        let mut q = self.queues.lock();
        while !q.parked.get(&pid).is_some_and(|job| job.io.active()) {
            assert!(!self.control.stopped(), "cohort stopped before I/O park");
            let left = until.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "I/O did not park");
            self.changed.wait_for(&mut q, left);
        }
        let deadline = Instant::now();
        parked::update(&mut q.parked, pid, |job| {
            let io = job.io.waiting_mut().unwrap();
            io.deadline = Some(deadline);
            if let Some(wait) = io.retained_poll.as_mut() {
                Arc::make_mut(wait).deadline = Some(deadline);
            }
        });
        self.publish_deadline(Some(deadline));
        self.notify(&mut q);
    }
    /// Only before launch: every View is prepared/admitted before any CPU runs.
    #[cfg(all(test, trames_interpreter_conformance))]
    pub fn wait_child_parked(&self, pid: u32) {
        let until = Instant::now() + Duration::from_secs(5);
        let mut q = self.queues.lock();
        while !q
            .parked
            .get(&pid)
            .is_some_and(|j| matches!(j.waiting, Some(WaitState::Child(_))))
        {
            assert!(!self.control.stopped(), "cohort stopped before child wait");
            let left = until.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "child wait did not park");
            self.changed.wait_for(&mut q, left);
        }
    }
    /// Bind original readiness before publishing either an initial or new job.
    fn bind_job(&self, job: &mut Job<C>) {
        let pid = job.work.pid;
        if let Some(io) = job.io.waiting_mut() {
            io.rebind_transfer(pid, &self.io_target);
        }
        if let Some(snapshot) = &mut job.work.syscalls {
            let signal = trames_vfs::IoSignal::new(pid, self.io_target.clone());
            snapshot.io_signals.set_wake(&signal);
            if let Some(WaitState::ClockSleep(wait)) = &job.waiting {
                if let Err(error) = wait.bind(&signal) {
                    self.fail_host_io(error);
                }
            }
            if let Some(WaitState::Signal(wait)) = &job.waiting {
                wait.bind(&snapshot.io_signals, &signal);
            }
            if let Some(WaitState::Delivery(wait)) = &job.waiting {
                wait.bind(&signal);
            }
            if let Some(WaitState::Child(wait)) = &job.waiting {
                wait.bind(&snapshot.children, &snapshot.io_signals, &signal);
            }
            if let Some(WaitState::Completion(wait)) = &job.waiting {
                wait.bind(&snapshot.io_signals, &signal);
            }
            if let Some(WaitState::Namespace(wait)) = &job.waiting {
                wait.bind(&signal);
            }
            if let Some(WaitState::Barrier(wait)) = &job.waiting {
                wait.bind(&signal);
            }
            if let Some(WaitState::Policy(wait)) = &job.waiting {
                wait.bind(&signal);
            }
            snapshot.io_wake = Some(signal);
            if let Err(error) = snapshot.direct.bind_host_protocol(&self.io_target) {
                self.fail_host_io(error);
            }
            job.uring = snapshot.direct.uring_background(pid, &self.io_target);
        }
        WaitState::prepare_page(
            &mut job.waiting,
            job.work.syscalls.as_ref().and_then(|s| s.io_wake.as_ref()),
            true,
        );
    }
    pub fn add(self: &Arc<Self>, job: Box<Job<C>>) {
        self.add_inner(job, None);
    }
    pub fn add_dormant(self: &Arc<Self>, job: Box<Job<C>>, memory: u64) {
        assert!(
            job.work.memory.is_none(),
            "dormant admission owns no byte View"
        );
        self.add_inner(job, Some(memory));
    }
    fn add_inner(self: &Arc<Self>, mut job: Box<Job<C>>, dormant: Option<u64>) {
        let mut exits = ExitRequests::default();
        self.bind_job(&mut job);
        let pid = job.work.pid;
        let mut q = self.queues.lock();
        assert!(q.members.insert(pid), "duplicate cohort task");
        if let Some(memory) = dormant {
            q.domains.register_waiting(&mut job, memory);
        } else {
            q.domains.register(&mut job, &mut exits);
        }
        if q.domains.paused(pid) {
            q.domains.hold(job);
            self.capture_paused(&mut q);
            self.notify(&mut q);
            drop(q);
            dispatch_exits(exits);
            return;
        }
        if let Some(waiting) = &job.waiting {
            waiting.bind(self);
            if waiting.woken() {
                job.finish_wake(&mut exits);
            } else if job.uring.is_none() && !job.ring_ready() {
                self.publish_deadline(waiting.deadline());
                q.parked.insert(pid, job);
                // A new original waiter may introduce the first deadline or
                // native producer while every existing executor is asleep.
                self.notify(&mut q);
                drop(q);
                dispatch_exits(exits);
                return;
            }
        } else if job.uring.is_none()
            && job
                .io
                .waiting()
                .is_some_and(|io| io.process_transfer() && !io.signal.ready())
            && !job.ring_ready()
        {
            // Binding preceded publication. A racing notification either
            // set the ready bit above or will find this job under the lock.
            q.parked.insert(pid, job);
            self.notify(&mut q);
            drop(q);
            dispatch_exits(exits);
            return;
        }
        self.ready(&mut q, job, &mut exits);
        self.notify(&mut q);
        drop(q);
        dispatch_exits(exits);
    }
    pub(crate) fn reserve_host(&self, id: u32) -> HostAdmission<C> {
        assert!(self.queues.lock().host_admissions.insert(id));
        HostAdmission {
            epoch: self.me.clone(),
            id,
        }
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    pub(crate) fn controls(&self, id: u32) -> bool {
        let q = self.queues.lock();
        q.members.contains(&id) || q.host_admissions.contains(&id)
    }
    pub(crate) fn admit_live(&self, job: Box<Job<C>>) {
        let original = self.me.upgrade().expect("live host admission");
        original.add(job);
    }
    pub(crate) fn admit_dormant(&self, job: Box<Job<C>>, memory: u64) {
        self.me
            .upgrade()
            .expect("live futex admission")
            .add_dormant(job, memory);
    }
    pub(crate) fn submit_host(&self, request: trames_linux::HostSpawn) -> bool {
        if let Some(lifecycle) = self.lifecycle.get() {
            lifecycle.submit_host(request);
            true
        } else {
            request.process.fail(38);
            false
        }
    }
    pub(crate) fn source_session(&self) -> bool {
        self.terminal.load(Ordering::Relaxed) && self.source_lifecycle()
    }
    /// Joining cannot suspend a production session. Source completion must
    /// already have closed admission; it carries no guest operation to the host.
    pub fn join(&self) {
        let mut q = self.queues.lock();
        if self.source_session() {
            assert!(
                self.control.closing(),
                "production admission ends only through source completion"
            );
        } else {
            self.test_handoff();
        }
        self.notify(&mut q);
    }
    fn test_handoff(&self) {
        #[cfg(all(test, trames_interpreter_conformance))]
        self.control.handoff();
        #[cfg(not(all(test, trames_interpreter_conformance)))]
        unreachable!("production execution requires an original source session");
    }
    pub(crate) fn futex_target(&self) -> Weak<dyn crate::futex::Wake> {
        self.me.clone()
    }
    /// A source scope retired this original CPU. Its slot was already returned
    /// when the scope was taken, so there is no running-count decrement here.
    pub(crate) fn finish_checkpoint_retired(&self, done: Done<C>) {
        assert!(done.thread_exit.is_some());
        let mut q = self.queues.lock();
        q.finished.push(done);
        self.notify(&mut q);
        drop(q);
        self.lifecycle
            .get()
            .expect("original source retirement")
            .notify_retirement();
    }
    /// One-way session completion. The waiting host receives no guest work.
    fn end(&self, reason: crate::execution_control::End) {
        let mut exits = ExitRequests::default();
        let mut q = self.queues.lock();
        self.control.close(reason);
        q.domains.interrupt_host_pause(&mut exits);
        self.notify(&mut q);
        drop(q);
        dispatch_exits(exits);
    }
    pub(crate) fn fail(&self) {
        self.end(crate::execution_control::End::Failed);
    }
    pub(crate) fn cancel(&self) {
        self.end(crate::execution_control::End::Cancelled);
    }
    pub(crate) fn complete(&self) {
        if self.terminal.load(Ordering::Relaxed) {
            self.end(crate::execution_control::End::Exited);
        } else {
            let mut q = self.queues.lock();
            self.test_handoff();
            self.notify(&mut q);
        }
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    pub(crate) fn stop(&self) {
        let mut q = self.queues.lock();
        self.test_handoff();
        self.notify(&mut q);
    }
    /// Terminal host failure. Keep the first cause and drain original actors;
    /// never reinterpret it as a missing guest operation or owner retry.
    pub(crate) fn fail_execution(&self, error: crate::RuntimeError) {
        self.lifecycle
            .get()
            .expect("source execution lifecycle")
            .host_error(error);
        self.fail();
    }
    pub fn fail_host_io(&self, error: trames_shared::io::Error) {
        let _ = self.host_error.set(Arc::new(error));
        self.fail();
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    pub(crate) fn reject_host_events(&self, error: trames_shared::io::Error) {
        assert!(self.host_events.set(Err(Arc::new(error))).is_ok());
    }
    pub fn assign(&self, chosen: &[(u32, usize)]) {
        let mut q = self.queues.lock();
        // Initial placement belongs to runnable work. A parked parent must
        // not reserve a CPU that its child's new peer can later occupy.
        let Queues {
            ready,
            initial_slots,
            ..
        } = &mut *q;
        for &(pid, slot) in chosen {
            if let Some(job) = ready.iter_mut().find(|job| job.work.pid == pid) {
                let affinity = job.affinity();
                initial_slots.assign(&mut job.claim, slot, affinity);
            }
        }
        self.refresh_ready(&q);
    }
    fn capture_paused(&self, q: &mut Queues<C>) {
        if q.domains.all_paused() {
            for mut job in q.ready.drain(..) {
                q.initial_slots.release(&mut job.claim);
                q.domains.hold(job);
            }
            for job in core::mem::take(&mut q.parked).into_values() {
                q.domains.hold(job);
            }
        } else {
            // Queue membership retains the original registered domain. Rotate
            // exactly the initial length, preserving FIFO and deque capacity.
            for _ in 0..q.ready.len() {
                let mut job = q.ready.pop_front().unwrap();
                if job.domain.as_ref().expect("registered ready job").paused() {
                    q.initial_slots.release(&mut job.claim);
                    q.domains.hold(job);
                } else {
                    q.ready.push_back(job);
                }
            }
            q.parked.transfer_if(
                |job| job.domain.as_ref().expect("registered parked job").paused(),
                |job| q.domains.hold(job),
            );
        }
        self.refresh_ready(q);
        q.domains.notify_ready();
    }
    pub fn checkpoint(&self, mut job: Box<Job<C>>, outcome: SliceOutcome) {
        let mut exits = ExitRequests::default();
        let id = job.domain.as_ref().expect("registered VM").id;
        let mut q = self.queues.lock();
        self.returned_slot(&mut q, job.stats.worker);
        if let Some(view) = q.domains.returned(job.work.pid) {
            assert!(job.work.memory.is_none());
            job.work.memory = Some(view);
        }
        job.request_checkpoint(outcome);
        if job
            .structural_call()
            .and_then(|call| call.memory())
            .is_some_and(|call| call.shootdown())
            && q.domains.pause_mappings(id, &mut exits)
        {
            // Concurrent mapping callers join this same owned-mm batch.
        } else if job.structural_call().is_some_and(|call| call.task()) {
            q.domains.pause_bytes(id, &mut exits);
        } else {
            q.domains.pause(BTreeSet::from([id]), &mut exits);
        }
        q.domains.hold(job);
        self.capture_paused(&mut q);
        self.notify(&mut q);
        drop(q);
        dispatch_exits(exits);
    }
    /// The creator's checkpoint still owns all private execution actors of
    /// this mm. Register a child there, never in the runnable queue early.
    #[cfg(all(test, trames_interpreter_conformance))]
    pub fn admit_checkpoint(&self, checkpoint: &mut Checkpoint<C>, mut job: Box<Job<C>>) {
        let mut exits = ExitRequests::default();
        self.bind_job(&mut job);
        let mut q = self.queues.lock();
        assert!(q.members.insert(job.work.pid), "duplicate created task");
        q.domains.register(&mut job, &mut exits);
        q.domains.admit(checkpoint, job, &mut exits);
        drop(q);
        dispatch_exits(exits);
    }
    /// Publish an already-created task into the owned scope before rebuilding
    /// Views. A pending file layout can now defer the scope without losing the
    /// child or replaying its creator's syscall, including epoch cancellation.
    pub fn admit_waiting_checkpoint(
        &self,
        checkpoint: &mut Checkpoint<C>,
        mut job: Box<Job<C>>,
        memory: u64,
    ) {
        let mut exits = ExitRequests::default();
        self.bind_job(&mut job);
        let mut q = self.queues.lock();
        assert!(q.members.insert(job.work.pid), "duplicate created task");
        q.domains.register_waiting(&mut job, memory);
        q.domains.admit(checkpoint, job, &mut exits);
        drop(q);
        dispatch_exits(exits);
    }
    /// A completed peer can still be queued for asynchronous accounting when
    /// exec replaces its group. Claim that exact return, never a reused PID.
    pub fn take_replaced_return(
        &self,
        pid: u32,
        task: &crate::process::tasks::Handle<C>,
    ) -> Option<Done<C>> {
        let mut q = self.queues.lock();
        let index = q.finished.iter().position(|done| {
            done.pid == pid && done.task.as_ref().is_some_and(|old| old.same(task))
        })?;
        let done = q.finished.swap_remove(index);
        assert!(q.members.remove(&pid));
        self.refresh_ready(&q);
        q.domains.retire(pid);
        Some(done)
    }
    pub fn forget_checkpoint_member(&self, pid: u32) {
        let mut q = self.queues.lock();
        assert!(q.members.remove(&pid));
        self.refresh_ready(&q);
        q.domains.forget_owned(pid);
    }
    /// Extend existing CPU participation only when ready/running work needs
    /// it, including a child whose affinity excludes every active executor.
    pub fn additional_slots(&self, active: u64, cpus: usize) -> impl Iterator<Item = usize> {
        let q = self.queues.lock();
        let mask = if self.host_pause.load(Ordering::Relaxed) {
            0
        } else {
            trames_kernel::placement::additional(
                active,
                cpus,
                q.running,
                q.ready.iter().map(|job| job.affinity()),
            )
        };
        (0..cpus).filter(move |slot| mask & (1 << slot) != 0)
    }
    /// Dynamic resources can acquire their own locks and notify this
    /// queue. Copy only probe handles while locked. Registrations stay
    /// with the checkpoint and can still be claimed by a concurrent wake.
    fn refresh_custody<'a>(&'a self, mut q: QueueGuard<'a, C>) -> QueueGuard<'a, C> {
        let mut probes = Batch::Empty;
        for wait in &q.custody_waits {
            if let Some((_, clock)) = &wait.registration.clock {
                if !wait.registration.signal.ready() {
                    if let Some(probe) = clock.probe() {
                        probes.append(probe);
                    }
                }
            }
        }
        if !probes.is_empty() {
            q.completing += 1;
            drop(q);
            probes.drain(|probe| {
                probe.refresh(|sources| self.resource_deadline(sources));
            });
            q = self.queues.lock();
            q.completing -= 1;
        }
        q
    }

    fn resource_deadline(&self, sources: &Resources) -> Option<u64> {
        sources
            .iter()
            .filter_map(|s| s.deadline())
            .min()
            .map(|at| self.deadline_ticks(at))
    }
    fn claim_checkpoint(
        q: &mut Queues<C>,
        source: bool,
    ) -> Option<(Checkpoint<C>, Option<CustodyRegistration>)> {
        if let Some(index) = q.custody_waits.iter().position(|wait| {
            #[cfg(all(test, trames_interpreter_conformance))]
            {
                wait.ready()
                    && (q.domains.source_lifecycle
                        && crate::process::lifecycle::eligible(
                            wait.checkpoint.jobs.iter().map(Box::as_ref),
                            wait.checkpoint.proc_reads,
                            wait.checkpoint.mm_only,
                            wait.checkpoint.source_retry,
                            wait.checkpoint.layout_only,
                        ))
                        == source
            }
            #[cfg(not(all(test, trames_interpreter_conformance)))]
            {
                wait.ready() && q.domains.source_lifecycle == source
            }
        }) {
            let wait = q.custody_waits.swap_remove(index);
            Some((wait.checkpoint, Some(wait.registration)))
        } else {
            q.domains.take(source).map(|checkpoint| (checkpoint, None))
        }
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    pub fn take_checkpoint(&self) -> Option<Checkpoint<C>> {
        let mut q = self.queues.lock();
        q = self.refresh_custody(q);
        let claimed = Self::claim_checkpoint(&mut q, false);
        drop(q);
        // Subscription destruction stays outside the queue mutex.
        claimed.map(|(checkpoint, _subscriptions)| checkpoint)
    }
    pub fn defer_checkpoint(
        &self,
        checkpoint: Checkpoint<C>,
        signal: Arc<trames_vfs::IoSignal>,
        subscriptions: Vec<trames_vfs::IoSubscription>,
    ) {
        // Resource waits release execution slots. The CPUs cold-return while
        // this checkpoint retains the original accepted requests.
        for peer in &checkpoint.peers {
            peer.abort();
        }
        let mut sources = Batch::Empty;
        for resource in subscriptions
            .iter()
            .filter_map(|entry| entry.resource_wait())
        {
            sources.append(resource.clone());
        }
        let clock = (!sources.is_empty()).then(|| {
            let first = self.resource_deadline(&sources);
            (self.deadline_origin, Deadline::new(sources, first))
        });
        let wait = CustodyWait {
            checkpoint,
            registration: CustodyRegistration {
                signal,
                _subscriptions: subscriptions,
                clock,
            },
        };
        let mut q = self.queues.lock();
        let deadline = wait.deadline();
        let ready = wait.registration.signal.ready()
            || deadline.is_some_and(|deadline| deadline <= Instant::now());
        #[cfg(all(test, trames_interpreter_conformance))]
        let source = q.domains.source_lifecycle
            && crate::process::lifecycle::eligible(
                wait.checkpoint.jobs.iter().map(Box::as_ref),
                wait.checkpoint.proc_reads,
                wait.checkpoint.mm_only,
                wait.checkpoint.source_retry,
                wait.checkpoint.layout_only,
            );
        q.custody_waits.push(wait);
        // Publication and wake share this mutex. A release before publication
        // is latched in the signal; a later release finds the published wait.
        self.publish_deadline(deadline);
        if ready || deadline.is_some() {
            if ready {
                self.next_deadline.store(0, Ordering::Relaxed);
            }
            #[cfg(all(test, trames_interpreter_conformance))]
            if let Some(events) = q.domains.events.as_ref().filter(|_| !source) {
                let _ = events.send(crate::workers::Event::VmReady);
            }
            self.notify(&mut q);
        }
    }
    /// Locate the scheduler's current domain through an actual original task.
    /// The owner selected that task by MemoryReport resource identity, never a
    /// decoder epoch number or a PID from a prior incarnation.
    pub fn request_proc_reads(&self, memory: &trames_memory::Memory) -> bool {
        self.request_memory(
            memory.coordinator_ownership().0,
            domains::MemoryRequest::ProcReads,
        )
    }
    pub fn request_file_layouts(&self, memory: &trames_memory::Memory) -> bool {
        self.request_memory(
            memory.coordinator_ownership().0,
            domains::MemoryRequest::Layouts,
        )
    }
    pub fn pause_memory(&self, id: u64) -> bool {
        self.request_memory(id, domains::MemoryRequest::Bytes)
    }
    fn request_memory(&self, id: u64, request: domains::MemoryRequest) -> bool {
        let mut exits = ExitRequests::default();
        let mut q = self.queues.lock();
        if !q.domains.request_memory(id, request, &mut exits) {
            return false;
        }
        self.capture_paused(&mut q);
        self.notify(&mut q);
        drop(q);
        dispatch_exits(exits);
        true
    }
    /// The existing owner may briefly execute guest code only when no worker
    /// can claim an unrelated job. This reserves logical CPU capacity without
    /// adding an execution slot or pausing unrelated address spaces.
    pub fn checkpoint_owns_all_jobs(&self, checkpoint: &Checkpoint<C>) -> bool {
        checkpoint.jobs.len() == self.queues.lock().members.len()
    }
    // Bounded interpreter fixtures may observe an empty queue. Production
    // terminal decisions must use the stronger locked protocol below.
    #[cfg(all(test, trames_interpreter_conformance))]
    pub fn idle(&self) -> bool {
        let mut q = self.queues.lock();
        if self.host_pause.load(Ordering::Relaxed) {
            return false;
        }
        // An Idle event may predate the latest park or a maintenance wake.
        // Match the worker's decision, including a pending proc reader.
        let idle = q.running == 0
            && q.completing == 0
            && q.ready.is_empty()
            && !q.domains.any_paused()
            && !q.parked.device_pending()
            && !q.parked.external()
            && q.parked.next_deadline().is_none()
            && self.lifecycle.get().is_none_or(|lifecycle| {
                !lifecycle.retirements_pending()
                    && !lifecycle.layouts_pending()
                    && !lifecycle.host_pending()
                    && !lifecycle.futex_pending()
                    && q.service(lifecycle).is_none()
            });
        if !idle {
            // The current notification has been consumed. A service can
            // finish without putting a CPU job back onto the ready queue.
            q.idle.invalidate();
        }
        idle
    }
    /// Terminal quiescence is stronger than a momentarily empty ready queue.
    /// Both observations use this same predicate; no producer may be omitted
    /// after the native-service probe releases and reacquires the queue lock.
    fn terminal_idle(&self, q: &Queues<C>) -> bool {
        !self.control.closing()
            && !self.host_pause.load(Ordering::Relaxed)
            && !self.host_external.load(Ordering::Relaxed)
            && q.running == 0
            && q.completing == 0
            && q.ready.is_empty()
            && q.host_admissions.is_empty()
            && q.custody_waits.is_empty()
            && !q.host_waiting
            && !q.retirement_notified
            && !q.domains.has_retired()
            && !self.protocols.pending()
            && q.parked.next_deadline().is_none()
            && self
                .timers
                .get()
                .and_then(|timers| timers.next_deadline())
                .is_none()
            && !q.parked.device_pending()
            && !q.parked.external()
            && !q.domains.any_paused()
            && self.lifecycle.get().is_none_or(|lifecycle| {
                !lifecycle.retirements_pending()
                    && !lifecycle.layouts_pending()
                    && !lifecycle.host_pending()
                    && !lifecycle.futex_pending()
                    && q.service(lifecycle).is_none()
            })
    }
    fn close_idle(
        &self,
        q: &mut Queues<C>,
        observed: u64,
        native: bool,
        exits: &mut ExitRequests,
    ) -> bool {
        // Ready publication invalidates this probe even if that task has
        // already parked again. A later observer cannot revive an old probe.
        match q.idle.decide(observed, native, || self.terminal_idle(q)) {
            Decision::Retry => return false,
            Decision::Sleep => return true, // keep the lock through the atomic sleep
            Decision::Deadlocked => {}
        }
        // Publication and admission closure share the original queue mutex.
        // No wake/return can enter between the final check and this decision.
        // Keep the cause in that same one-way transition, without taking a
        // lifecycle/report mutex under the queue lock.
        self.control
            .close(crate::execution_control::End::Deadlocked);
        q.domains.interrupt_host_pause(exits);
        self.notify(q);
        true
    }
    pub fn restore_checkpoint(&self, checkpoint: Checkpoint<C>, resume: bool) {
        let mut exits = ExitRequests::default();
        let mut q = self.queues.lock();
        let (jobs, peers) = q.domains.restore(checkpoint, resume, &mut exits);
        for mut job in jobs {
            // Restored checkpoint Views were freshly prepared and registered as
            // active mapping actors; queued/blocked jobs must park them until a
            // worker actually admits the job and calls refresh_mappings().
            if let Some(memory) = job.work.memory.as_deref_mut() {
                memory.park_mappings();
            }
            // A page may have become ready while this scope was paused.
            job.rearm_signals(None);
            if job.waiting.as_ref().is_some_and(|w| w.woken()) {
                job.finish_wake(&mut exits);
                job.stats.resumes += 1;
            }
            let pending = job.hardware_wait.as_ref().is_some_and(|w| !w.ready())
                || job.waiting.is_some()
                || job.io.waiting().is_some_and(|io| !io.signal.ready())
                || job.gpu_pending.as_ref().is_some_and(|gpu| gpu.waiting());
            if pending && !job.ring_ready() {
                self.publish_deadline(job.wake_deadline());
                assert!(q.parked.insert(job.work.pid, job).is_none());
            } else {
                self.ready(&mut q, job, &mut exits);
            }
        }
        self.capture_paused(&mut q);
        self.notify(&mut q);
        drop(q);
        dispatch_exits(exits);
        for peer in peers {
            peer.resume();
        }
    }
    fn take_woken(
        &self,
        q: &mut Queues<C>,
        ticket: &Arc<Ticket>,
        exits: &mut ExitRequests,
    ) -> Option<Box<Job<C>>> {
        if !q.parked.get(&ticket.pid).is_some_and(|job| {
            job.waiting
                .as_ref()
                .is_some_and(|w| w.matches_ticket(ticket))
        }) {
            return None;
        }
        let mut job = q.parked.remove(&ticket.pid).unwrap();
        job.finish_wake(exits);
        job.stats.resumes += 1;
        Some(job)
    }

    fn wake_parked(
        &self,
        q: &mut Queues<C>,
        ticket: &Arc<Ticket>,
        exits: &mut ExitRequests,
    ) -> bool {
        let Some(job) = self.take_woken(q, ticket, exits) else {
            return false;
        };
        self.ready(q, job, exits);
        true
    }

    /// Apply the ordinary scheduling policy to a queue with a single
    /// candidate. The owner is still on this CPU and no other consumer
    /// can observe the task between withdrawal and dispatch.
    fn local_winner(&self, q: &Queues<C>, job: &Job<C>, slot: usize) -> bool {
        q.ready.is_empty()
            && job.stats.worker == slot
            && job.work.memory.is_some()
            && !self.control.stopped()
            && self.control.budget_ready()
            && !self.host_pause.load(Ordering::Relaxed)
            && !q.domains.paused(job.work.pid)
            && !job.stopped()
            && job.affinity() & (1 << slot) != 0
    }

    /// Only the CPU holding the exact return ticket can take this path.
    /// A deadline, cancellation or old wake may already have removed it.
    fn select_return(
        &self,
        q: &mut Queues<C>,
        slot: usize,
        ticket: &Arc<Ticket>,
        exits: &mut ExitRequests,
    ) -> Option<Box<Job<C>>> {
        let job = self.take_woken(q, ticket, exits)?;
        #[cfg(all(target_os = "none", feature = "handoff-probe"))]
        crate::handoff::Event::Selecting.record();
        if self.local_winner(q, &job, slot) {
            if let Some(snapshot) = &job.work.syscalls {
                snapshot.io_signals.proc_view.waiting(false);
            }
            q.idle.invalidate();
            let deadline = self.refresh_deadline(q);
            return Some(self.dispatch_selected(q, slot, job, deadline));
        }
        self.ready(q, job, exits);
        self.notify(q);
        None
    }

    /// Common admission after selecting either a local waiter or queued work.
    /// Fair-share accounting, CPU migration and domain admission are identical.
    fn dispatch_selected(
        &self,
        q: &mut Queues<C>,
        slot: usize,
        mut job: Box<Job<C>>,
        deadline: Option<Instant>,
    ) -> Box<Job<C>> {
        if let Some(share) = job.cpu_share() {
            q.cpu_service_floor = q.cpu_service_floor.max(share.service());
            share.start(q.cpu_service_floor);
        }
        let work = &mut job.work;
        q.initial_slots.release(&mut job.claim);
        if job.stats.worker != slot {
            work.cpu.clear_exclusive();
        }
        job.stats.worker = slot;
        if let Some(snapshot) = &mut work.syscalls {
            snapshot.processor = slot as u32;
            snapshot.io_signals.proc_view.dispatched(slot);
        }
        q.running += 1;
        q.running_slots |= 1 << slot;
        self.refresh_ready(q);
        q.domains.running(work.pid);
        // A woken worker may have taken a pinned task ahead of the
        // flexible task that selected it. Pass remaining ready work on.
        // Also hand off a newly published deadline if this worker
        // takes the last job while peers are asleep with older timers.
        if !q.ready.is_empty()
            || ((q.sleeping_slots != 0 || q.host_waiting)
                && (deadline.is_some() || self.protocols.due()))
        {
            self.notify(q);
        }
        job
    }

    fn refresh_deadline(&self, q: &Queues<C>) -> Option<Instant> {
        let deadline = q
            .parked
            .next_deadline()
            .into_iter()
            .chain(self.timers.get().and_then(|t| t.next_deadline()))
            // The active owner is responsible for publishing the next
            // deadline. A peer must not spin on the expired previous one.
            .chain(
                (!q.protocol_active)
                    .then(|| self.protocols.deadline())
                    .flatten(),
            )
            .chain(q.custody_waits.iter().filter_map(CustodyWait::deadline))
            .chain(
                self.lifecycle
                    .get()
                    .and_then(|lifecycle| lifecycle.host_deadline()),
            )
            .chain(
                self.lifecycle
                    .get()
                    .and_then(|lifecycle| lifecycle.layouts_deadline()),
            )
            .min();
        self.next_deadline.store(
            deadline.map_or(u64::MAX, |d| self.deadline_ticks(d)),
            Ordering::Relaxed,
        );
        self.maintenance_slot.clear();
        deadline
    }

    pub fn wake(&self, ticket: &Arc<Ticket>) -> bool {
        self.wake_many(core::slice::from_ref(ticket)).is_empty()
    }
    /// One original queue custody/notification for a futex broadcast. Wake may
    /// precede park; its already-claimed ticket is then consumed by park below.
    pub fn wake_many(&self, tickets: &[Arc<Ticket>]) -> Vec<Arc<Ticket>> {
        let mut exits = ExitRequests::default();
        let mut q = self.queues.lock();
        if self.control.stopped() {
            return tickets.to_vec();
        }
        let mut unbound = Vec::new();
        let mut changed = false;
        for ticket in tickets {
            if !q.members.contains(&ticket.pid) {
                unbound.push(ticket.clone());
                continue;
            }
            if self.wake_parked(&mut q, ticket, &mut exits) {
                #[cfg(all(target_os = "none", feature = "handoff-probe"))]
                crate::handoff::Event::Published.record();
                changed = true;
            }
        }
        if changed {
            self.notify(&mut q); // affinity can require a particular worker
        }
        drop(q);
        dispatch_exits(exits);
        unbound
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    pub fn take(&self, slot: usize) -> Option<Box<Job<C>>> {
        self.take_with_engine(slot, &mut C::Engine::default())
    }
    // Recheck after callbacks that released the queue lock. A peer may have
    // spent the final credit and parked while this callback was still counted
    // in completing. No further producer is then available to wake the queue.
    fn dispatch_finished(&self, q: &mut Queues<C>) -> bool {
        if self.control.stopped() {
            return true;
        }
        if q.running == 0 && q.completing == 0 && !self.control.budget_ready() {
            self.control.close(crate::execution_control::End::Budget);
            self.notify(q);
            return true;
        }
        false
    }
    #[cfg(test)]
    pub fn take_with_engine(&self, slot: usize, engine: &mut C::Engine) -> Option<Box<Job<C>>> {
        self.take_turn(slot, engine, None)
    }

    /// A worker that gives up its CPU selects the next owner in the same
    /// scheduler transaction. Device work and out-of-lock completions still
    /// require an explicit boundary before we may claim another task.
    pub(super) fn take_turn(
        &self,
        slot: usize,
        engine: &mut C::Engine,
        returned: Option<(Box<Job<C>>, Option<WaitState>)>,
    ) -> Option<Box<Job<C>>> {
        let mut exits = ExitRequests::default();
        #[cfg(not(target_os = "none"))]
        let mut returning = None;
        let mut held = returned.map(|(job, waiting)| {
            debug_assert_eq!(job.stats.worker, slot);
            self.return_task(
                job,
                waiting,
                &mut exits,
                #[cfg(not(target_os = "none"))]
                &mut returning,
            )
        });
        if !exits.is_empty() {
            drop(held.take());
            dispatch_exits(core::mem::take(&mut exits));
        }
        #[cfg(target_os = "none")]
        if held.is_none() || trames_shared::io_pending() {
            drop(held.take());
            if let Err(error) = trames_shared::service_io() {
                let _ = self.host_error.set(Arc::new(error));
                self.control.close(crate::execution_control::End::Failed);
                self.notify(&mut self.queues.lock());
                return None;
            }
        }
        let mut q = held.unwrap_or_else(|| self.queues.lock());
        #[cfg(not(target_os = "none"))]
        let mut dispatched = false;
        loop {
            if self.dispatch_finished(&mut q) {
                return None;
            }
            if !q.custody_waits.is_empty() {
                q = self.refresh_custody(q);
                if self.dispatch_finished(&mut q) {
                    return None;
                }
            }
            // Timer/sleeper events can make a dormant mm need its first View.
            // Publish those scopes before claiming source work, so one executor
            // cannot sleep with freshly prepared metadata work still unclaimed.
            if let Some(timers) = self.timers.get().filter(|t| t.due()) {
                // Signal callbacks may acquire this queue. Timer maintenance
                // runs on this existing executor, always outside its mutex.
                // Keep this producer live after the deadline leaves the timer
                // index and before its signal publishes a runnable task.
                q.completing += 1;
                drop(q);
                timers.tick();
                q = self.queues.lock();
                q.completing -= 1;
                // Completion may have acquired/notified this queue while the
                // callback ran. Do not dispatch or register a new sleep after it.
                if self.dispatch_finished(&mut q) {
                    return None;
                }
            }
            if !q.protocol_active && self.protocols.due() {
                // Protocol progress can consume its deadline before publishing
                // the resulting readiness through the original queue callback.
                q.protocol_active = true;
                q.completing += 1;
                drop(q);
                let result = self.protocols.progress(
                    #[cfg(not(target_os = "none"))]
                    &|| {
                        trames_vfs::IoWake::host_events(self)?
                            .ok_or_else(|| trames_shared::io::Error::other("missing host events"))
                    },
                );
                q = self.queues.lock();
                q.protocol_active = false;
                q.completing -= 1;
                if let Err(error) = result {
                    let _ = self.host_error.set(Arc::new(error));
                    self.control.close(crate::execution_control::End::Failed);
                    self.notify(&mut q);
                }
                if self.dispatch_finished(&mut q) {
                    return None;
                }
            }
            let now = Instant::now();
            // Each wake can transfer dormant siblings into a checkpoint.
            // Withdraw one original job at a time without a temporary PID list.
            while let Some(mut job) = q.parked.pop_expired(now, Instant::now) {
                job.review_deadline(|| now, &mut exits);
                // I/O must perform a final resource check and scatter, even on
                // timeout. Keep its pending call and do not execute SVC twice.
                job.stats.resumes += 1;
                self.ready(&mut q, job, &mut exits);
            }
            if !exits.is_empty() {
                drop(q);
                dispatch_exits(core::mem::take(&mut exits));
                q = self.queues.lock();
                continue;
            }
            if let Some(lifecycle) = self.lifecycle.get() {
                let retired = q.domains.take_retired();
                if !retired.is_empty() {
                    q.completing += 1;
                    drop(q);
                    lifecycle.retire_memory_domains(retired);
                    q = self.queues.lock();
                    q.completing -= 1;
                    continue;
                }
                if let Some(service) = q.service(lifecycle) {
                    q.completing += 1;
                    drop(q);
                    match service {
                        Service::Host => {
                            if let Err(error) = lifecycle.pump_host(self, slot) {
                                lifecycle.host_error(error);
                                self.fail();
                            }
                        }
                        Service::Layouts => lifecycle.pump_layouts(self),
                        Service::Retirement => lifecycle.retire_ready(self),
                        Service::Futex => lifecycle.activate_futexes(self),
                        Service::Proc => lifecycle.activate_reads(self),
                        Service::Reclaim => lifecycle.reclaim(self),
                    }
                    q = self.queues.lock();
                    q.completing -= 1;
                    continue;
                }
                if let Some((checkpoint, subscriptions)) = Self::claim_checkpoint(&mut q, true) {
                    // The existing executor owns only this quiescent scope.
                    // No task/mm acquisition or operation holds the queue lock.
                    // Restoring jobs can let another CPU park on this scope's
                    // still-retained custody. Its release remains an actual
                    // producer until the complete handler has returned.
                    q.completing += 1;
                    drop(q);
                    drop(subscriptions);
                    lifecycle.run(self, checkpoint, slot, engine);
                    q = self.queues.lock();
                    q.completing -= 1;
                    continue;
                }
            }
            // A selection can arrive during transfer to the scheduler.
            // An uncontended winner belongs to this CPU without a second
            // enqueue, activation, service comparison or wake notification.
            #[cfg(target_os = "none")]
            let selected = q.selected_return();
            #[cfg(not(target_os = "none"))]
            let selected = returning
                .take()
                .filter(|t| t.state() == trames_kernel::futex::State::Woken);
            if let Some(ticket) = selected {
                if let Some(job) = self.select_return(&mut q, slot, &ticket, &mut exits) {
                    drop(q);
                    dispatch_exits(exits);
                    return Some(job);
                }
                if !exits.is_empty() {
                    drop(q);
                    dispatch_exits(core::mem::take(&mut exits));
                    q = self.queues.lock();
                    continue;
                }
            }
            let deadline = self.refresh_deadline(&q);
            let available =
                if self.host_pause.load(Ordering::Relaxed) || !self.control.budget_ready() {
                    None
                } else {
                    let reserved = (!q.initial_slots.is_empty())
                        .then_some(|job: &Job<C>| job.claim.slot(|| job.affinity()));
                    trames_kernel::placement::select(
                        q.ready.iter().map(Box::as_ref),
                        slot,
                        q.cpu_service_floor,
                        reserved,
                        Job::affinity,
                        |job| job.cpu_share().map(|share| share.service()),
                    )
                };
            // A protocol callback can raise a second edge between
            // consuming the previous one and registering this sleeper.
            // Recheck under the same guard used by wake_io before either
            // the host event wait or the resident idle transition.
            if available.is_none() && !q.protocol_active && self.protocols.due() {
                continue;
            }
            let external = q.parked.external() || self.protocols.external();
            // Runnable work drains host events at most once per 500 us;
            // an idle executor still enters the original blocking wait now.
            #[cfg(not(target_os = "none"))]
            let poll_due = !dispatched
                && q.last_host_poll.is_none_or(|last| {
                    now.saturating_duration_since(last) >= Duration::from_micros(500)
                });
            #[cfg(not(target_os = "none"))]
            if external && !q.host_waiting && (available.is_none() || poll_due) {
                // A parked eventfd can acquire its first native producer on
                // another worker. Its resource metadata wakes us; initialize
                // the existing host wait hub here before arming it.
                let events = match trames_vfs::IoWake::host_events(self) {
                    Ok(Some(events)) => events,
                    Ok(None) => unreachable!("original epoch provides native events"),
                    Err(error) => {
                        let _ = self.host_error.set(Arc::new(error));
                        self.control.close(crate::execution_control::End::Failed);
                        self.notify(&mut q);
                        continue;
                    }
                };
                q.host_waiting = true;
                #[cfg(all(test, trames_interpreter_conformance))]
                {
                    self.host_waits.fetch_add(1, Ordering::Relaxed);
                    self.changed.notify_all();
                }
                events.arm();
                // With runnable work this is one nonblocking dispatch at a
                // scheduling boundary. Otherwise sleep until an actual event
                // or deadline. No timer polling or dedicated reactor thread.
                let until = if available.is_some() {
                    Some(Instant::now())
                } else {
                    deadline
                };
                q.host_wait_deadline = until;
                drop(q);
                let result = events.wait(until);
                q = self.queues.lock();
                events.disarm();
                q.host_waiting = false;
                q.host_wait_deadline = None;
                q.last_host_poll = Some(Instant::now());
                dispatched = true;
                if let Err(error) = result {
                    let _ = self.host_error.set(Arc::new(error));
                    self.control.close(crate::execution_control::End::Failed);
                    self.notify(&mut q);
                }
                // Readiness callbacks already publish and notify their jobs.
                // This executor observes queue/deadline changes on the next
                // turn. Relaying an empty host return only wakes an idle peer,
                // which can steal the wait and bounce the same notification.
                continue;
            }
            if let Some(i) = available {
                let job = q.ready.remove(i).unwrap();
                return Some(self.dispatch_selected(&mut q, slot, job, deadline));
            }
            if q.running == 0
                && q.completing == 0
                && q.ready.is_empty()
                && deadline.is_none()
                && !q.parked.device_pending()
                && !external
                && !q.domains.any_paused()
                && self.lifecycle.get().is_none_or(|lifecycle| {
                    !lifecycle.retirements_pending()
                        && !lifecycle.layouts_pending()
                        && !lifecycle.host_pending()
                        && !lifecycle.futex_pending()
                })
            {
                if self.source_session() {
                    if self.terminal_idle(&q) {
                        let observed = q.idle.begin();
                        drop(q);
                        let native = self
                            .lifecycle
                            .get()
                            .is_some_and(|lifecycle| lifecycle.has_native_services());
                        q = self.queues.lock();
                        let idle = self.close_idle(&mut q, observed, native, &mut exits);
                        if !exits.is_empty() {
                            drop(q);
                            dispatch_exits(core::mem::take(&mut exits));
                            q = self.queues.lock();
                            continue;
                        }
                        if !idle || self.control.closing() {
                            // Recompute runnable work/deadlines and process
                            // source readiness before deciding to sleep again.
                            continue;
                        }
                    }
                } else if self.persistent {
                    #[cfg(all(test, trames_interpreter_conformance))]
                    if !q.idle.announced() {
                        q.idle.begin();
                        if let Some(events) = &q.domains.events {
                            let _ = events.send(crate::workers::Event::<C>::Idle);
                        }
                    }
                } else {
                    self.test_handoff();
                    self.notify(&mut q);
                    return None;
                }
            }
            q.sleeping_slots |= 1 << slot;
            #[cfg(all(test, trames_interpreter_conformance))]
            self.changed.notify_all();
            q.sleep_deadlines[slot] = deadline;
            #[cfg(not(target_os = "none"))]
            if let Some(deadline) = deadline {
                self.slot_changed[slot].wait_until(&mut q, deadline);
            } else {
                self.slot_changed[slot].wait(&mut q);
            }
            #[cfg(target_os = "none")]
            {
                // No selected job, CPU View or queue guard crosses idle.
                let result = trames_shared::EmbeddingWait::new().and_then(|mut wait| {
                    wait.begin();
                    if let Some(at) = deadline {
                        wait.until(at);
                    }
                    q.sleepers.arm(slot, wait.signal().clone());
                    let reason = trames_shared::IdleReason::Queue {
                        running: q.running_slots,
                        sleeping: q.sleeping_slots,
                        ready: q.ready.len(),
                        contended: self.ready_slots.load(Ordering::Relaxed),
                        completing: q.completing,
                    };
                    drop(q);
                    wait.wait_for(reason)
                });
                q = self.queues.lock();
                q.sleepers.disarm(slot);
                if let Err(error) = result {
                    let _ = self.host_error.set(Arc::new(error));
                    self.control.close(crate::execution_control::End::Failed);
                    self.notify(&mut q);
                }
            }
            q.sleep_deadlines[slot] = None;
            #[cfg(all(test, trames_interpreter_conformance))]
            self.idle_wakes.fetch_add(1, Ordering::Relaxed);
            q.sleeping_slots &= !(1 << slot);
        }
    }
    #[cfg(test)]
    pub fn park(&self, job: Box<Job<C>>, waiting: Option<WaitState>) {
        let mut exits = ExitRequests::default();
        drop(self.return_task(
            job,
            waiting,
            &mut exits,
            #[cfg(not(target_os = "none"))]
            &mut None,
        ));
        dispatch_exits(exits);
    }

    fn return_task(
        &self,
        mut job: Box<Job<C>>,
        mut waiting: Option<WaitState>,
        exits: &mut ExitRequests,
        #[cfg(not(target_os = "none"))] candidate: &mut Option<Arc<Ticket>>,
    ) -> QueueGuard<'_, C> {
        // Retain delivery on the exact wait, not a slot shared by every
        // processor in this Epoch. The action is closed under the lock
        // before its next owner can claim the task.
        let returning = match &waiting {
            Some(WaitState::Futex { wait, .. }) if wait.ticket.begin_return() => {
                Some(wait.ticket.clone())
            }
            _ => None,
        };
        if let Some(snapshot) = &job.work.syscalls {
            snapshot.io_signals.proc_view.waiting(waiting.is_some());
        }
        WaitState::prepare_page(
            &mut waiting,
            job.work.syscalls.as_ref().and_then(|s| s.io_wake.as_ref()),
            true,
        );
        let mut q = self.queues.lock();
        #[cfg(all(target_os = "none", feature = "handoff-probe"))]
        let claimed = returning.is_some();
        if let Some(ticket) = returning {
            #[cfg(target_os = "none")]
            q.returning(self, ticket);
            // Hosted condition variables may release the lock directly.
            // The normal state check below consumes a prior winner.
            #[cfg(not(target_os = "none"))]
            {
                // Once ordinary delivery is armed the worker can still
                // win the race to consume the exact, already selected wait.
                if !ticket.end_return() {
                    *candidate = Some(ticket);
                }
            }
        }
        job.rearm_signals(waiting.as_ref());
        self.returned_slot(&mut q, job.stats.worker);
        if let Some(view) = q.domains.returned(job.work.pid) {
            assert!(job.work.memory.is_none());
            job.work.memory = Some(view);
        }
        let pid = job.work.pid;
        if q.domains.paused(pid) {
            if waiting.is_some() {
                job.stats.waits += 1;
                job.waiting = waiting;
            }
            q.domains.hold(job);
            if q.domains.notify_ready() {
                self.notify(&mut q);
            }
            return q;
        }
        if let Some(waiting) = waiting {
            job.stats.waits += 1;
            let woken = waiting.woken();
            job.waiting = Some(waiting);
            if woken {
                #[cfg(all(target_os = "none", feature = "handoff-probe"))]
                {
                    use crate::handoff::Event;
                    (if claimed {
                        Event::Locked
                    } else {
                        Event::Returned
                    })
                    .record();
                }
                job.finish_wake(exits);
                job.stats.resumes += 1;
                self.ready(&mut q, job, exits);
            } else {
                self.publish_deadline(job.wake_deadline());
                if job.ring_ready() {
                    self.ready(&mut q, job, exits);
                } else {
                    assert!(q.parked.insert(pid, job).is_none());
                }
            }
        } else {
            job.stats.yields += 1;
            self.ready(&mut q, job, exits);
        }
        self.notify(&mut q);
        q
    }
    /// Source-task maintenance reuses the task's existing wait subscriptions.
    /// It cannot complete an unrelated syscall or rearm a hardware/GPU wait.
    pub fn park_maintenance(&self, mut job: Box<Job<C>>) {
        let mut exits = ExitRequests::default();
        if let Some(snapshot) = &job.work.syscalls {
            snapshot.io_signals.proc_view.waiting(job.guest_waiting());
        }
        WaitState::prepare_page(
            &mut job.waiting,
            job.work.syscalls.as_ref().and_then(|s| s.io_wake.as_ref()),
            false,
        );
        let mut q = self.queues.lock();
        job.rearm_signals(None);
        self.returned_slot(&mut q, job.stats.worker);
        if let Some(view) = q.domains.returned(job.work.pid) {
            assert!(job.work.memory.is_none());
            job.work.memory = Some(view);
        }
        if q.domains.paused(job.work.pid) {
            q.domains.hold(job);
            if q.domains.notify_ready() {
                self.notify(&mut q);
            }
            return;
        } else {
            if job.waiting.as_ref().is_some_and(WaitState::woken) {
                job.finish_wake(&mut exits);
            } else {
                job.review_deadline(Instant::now, &mut exits);
            }
            if job.ring_ready() || !job.guest_waiting() {
                self.ready(&mut q, job, &mut exits);
            } else {
                self.publish_deadline(job.wake_deadline());
                assert!(q.parked.insert(job.work.pid, job).is_none());
            }
        }
        self.notify(&mut q);
        drop(q);
        dispatch_exits(exits);
    }
    pub fn park_hardware(
        self: &Arc<Self>,
        mut job: Box<Job<C>>,
        wait: Arc<trames_memory::HardwareWait>,
    ) {
        let mut exits = ExitRequests::default();
        if let Some(snapshot) = &job.work.syscalls {
            snapshot.io_signals.proc_view.waiting(true);
        }
        let weak = Arc::downgrade(self);
        let pid = job.work.pid;
        wait.subscribe(move || {
            if let Some(epoch) = weak.upgrade() {
                let mut exits = ExitRequests::default();
                let mut q = epoch.queues.lock();
                if q.parked
                    .get(&pid)
                    .is_some_and(|j| j.hardware_wait.as_ref().is_some_and(|w| w.ready()))
                {
                    let mut job = q.parked.remove(&pid).unwrap();
                    job.hardware_wait = None;
                    epoch.ready(&mut q, job, &mut exits);
                    epoch.notify(&mut q);
                    drop(q);
                    dispatch_exits(exits);
                }
            }
        });
        let mut q = self.queues.lock();
        job.rearm_signals(None);
        self.returned_slot(&mut q, job.stats.worker);
        if let Some(view) = q.domains.returned(pid) {
            assert!(job.work.memory.is_none());
            job.work.memory = Some(view);
        }
        let ready = wait.ready();
        job.hardware_wait = Some(wait);
        if q.domains.paused(pid) {
            q.domains.hold(job);
            if q.domains.notify_ready() {
                self.notify(&mut q);
            }
            return;
        } else if ready || job.ring_ready() {
            job.hardware_wait = None;
            self.ready(&mut q, job, &mut exits);
        } else {
            assert!(q.parked.insert(pid, job).is_none());
        }
        self.notify(&mut q);
        drop(q);
        dispatch_exits(exits);
    }
    pub fn park_io(&self, mut job: Box<Job<C>>, pending: trames_linux::PendingIo) {
        let mut exits = ExitRequests::default();
        if let Some(snapshot) = &job.work.syscalls {
            snapshot.io_signals.proc_view.waiting(true);
        }
        let mut q = self.queues.lock();
        job.rearm_signals(None);
        self.returned_slot(&mut q, job.stats.worker);
        if let Some(view) = q.domains.returned(job.work.pid) {
            assert!(job.work.memory.is_none());
            job.work.memory = Some(view);
        }
        job.stats.io_waits += 1;
        let ready = pending.signal.ready();
        job.io = crate::run_queue::Io::Armed(pending);
        if q.domains.paused(job.work.pid) {
            q.domains.hold(job);
            if q.domains.notify_ready() {
                self.notify(&mut q);
            }
            return;
        } else if ready || job.ring_ready() {
            job.stats.resumes += 1;
            self.ready(&mut q, job, &mut exits);
        } else {
            self.publish_deadline(job.wake_deadline());
            assert!(q.parked.insert(job.work.pid, job).is_none());
        }
        self.notify(&mut q);
        drop(q);
        dispatch_exits(exits);
    }
    pub fn park_gpu(&self, mut job: Box<Job<C>>, pending: crate::gpu::Pending) {
        let mut exits = ExitRequests::default();
        if let Some(snapshot) = &job.work.syscalls {
            snapshot.io_signals.proc_view.waiting(true);
        }
        let mut q = self.queues.lock();
        job.rearm_signals(None);
        self.returned_slot(&mut q, job.stats.worker);
        if let Some(view) = q.domains.returned(job.work.pid) {
            assert!(job.work.memory.is_none());
            job.work.memory = Some(view);
        }
        job.stats.gpu.waits += 1;
        let ready = !pending.waiting();
        job.gpu_pending = Some(pending);
        self.publish_deadline(job.wake_deadline());
        if q.domains.paused(job.work.pid) {
            q.domains.hold(job);
            if q.domains.notify_ready() {
                self.notify(&mut q);
            }
            return;
        } else if ready || job.ring_ready() {
            job.stats.resumes += 1;
            self.ready(&mut q, job, &mut exits);
        } else {
            assert!(q.parked.insert(job.work.pid, job).is_none());
            let count = q.parked.compile_count();
            q.gpu_peak_pending = q.gpu_peak_pending.max(count);
        }
        self.notify(&mut q);
        drop(q);
        dispatch_exits(exits);
    }
    pub fn gpu_peak_pending(&self) -> usize {
        self.queues.lock().gpu_peak_pending
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    pub fn await_gpu_park(&self, pid: u32) {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut q = self.queues.lock();
        while !q.parked.get(&pid).is_some_and(|j| j.gpu_pending.is_some()) {
            assert!(!self.control.stopped(), "cohort stopped before GPU park");
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "GPU did not park");
            self.changed.wait_for(&mut q, left);
        }
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    pub fn await_io_park(&self, pid: u32) {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut q = self.queues.lock();
        while !q.parked.get(&pid).is_some_and(|j| j.io.active()) {
            assert!(!self.control.stopped(), "cohort stopped before I/O park");
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "I/O did not park");
            self.changed.wait_for(&mut q, left);
        }
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    pub(crate) fn lifecycle_for_test(&self) -> &crate::process::lifecycle::Lifecycle<C> {
        self.lifecycle.get().expect("bound source lifecycle")
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    pub(crate) fn host_pause_settled_for_test(&self) -> bool {
        let q = self.queues.lock();
        self.host_pause.load(Ordering::Relaxed) && q.running == 0 && q.completing == 0
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    pub(crate) fn await_ready_job(&self, pid: u32) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut q = self.queues.lock();
        while !q.ready.iter().any(|job| job.work.pid == pid) {
            assert!(
                !self.control.stopped(),
                "cohort stopped before job publication"
            );
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "job was not published");
            self.changed.wait_for(&mut q, left);
        }
    }
    pub fn finish(&self, done: Done<C>) {
        let mut q = self.queues.lock();
        self.returned_slot(&mut q, done.worker);
        let retired_view = q.domains.returned(done.pid);
        // A source exit can be the final active View of an already requested
        // mm checkpoint. Publish its quiescence without stopping other jobs.
        q.domains.notify_ready();
        let exited = done.thread_exit.is_some();
        q.finished.push(done);
        if exited && !q.retirement_notified {
            q.retirement_notified = true;
            #[cfg(all(test, trames_interpreter_conformance))]
            if let Some(events) = q
                .domains
                .events
                .as_ref()
                .filter(|_| self.lifecycle.get().is_none())
            {
                let _ = events.send(crate::workers::Event::<C>::Retired);
            }
        }
        if !exited && !self.control.closing() {
            self.test_handoff();
        }
        self.notify(&mut q);
        drop(q);
        drop(retired_view);
        if exited {
            if let Some(lifecycle) = self.lifecycle.get() {
                lifecycle.notify_retirement();
            }
        }
    }
    /// The complete CPU/metrics return once, without waiting for unrelated Views.
    #[cfg(all(test, trames_interpreter_conformance))]
    pub fn take_retired(&self) -> Vec<Done<C>> {
        if self.lifecycle.get().is_some() {
            return Vec::new();
        }
        self.take_source_retired()
    }
    pub fn take_source_retired(&self) -> Vec<Done<C>> {
        let mut q = self.queues.lock();
        let mut retired = Vec::new();
        let mut i = 0;
        while i < q.finished.len() {
            if q.finished[i].thread_exit.is_some() {
                let done = q.finished.swap_remove(i);
                assert!(q.members.remove(&done.pid));
                q.domains.retire(done.pid);
                retired.push(done);
            } else {
                i += 1;
            }
        }
        q.retirement_notified = false;
        retired
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    pub fn member_ids(&self) -> Vec<u32> {
        self.queues.lock().members.iter().copied().collect()
    }
    pub fn contains(&self, pid: u32) -> bool {
        self.queues.lock().members.contains(&pid)
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    pub fn memory_owned(&self, id: u64) -> bool {
        self.queues.lock().domains.memory_owned(id)
    }
    pub fn contains_memory(&self, id: u64) -> bool {
        self.queues.lock().domains.contains(id)
    }
    pub fn suspended_memory(&self, id: u64) -> bool {
        self.queues.lock().domains.suspended(id)
    }
    pub fn source_lifecycle(&self) -> bool {
        self.lifecycle.get().is_some()
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    pub fn drain(&self) -> Vec<Done<C>> {
        let mut results = Vec::new();
        self.drain_into(|done| results.push(done));
        results
    }
    /// All workers have acknowledged stop. Detach the existing owners before
    /// returning any CPU. A parked task already owns its register image, so
    /// converting the whole population into a second array of Done at the
    /// physical low watermark can exhaust memory just trying to exit.
    fn drain_into(&self, mut publish: impl FnMut(Done<C>)) {
        let mut exits = ExitRequests::default();
        let mut q = self.queues.lock();
        assert_eq!(q.running, 0);
        assert_eq!(
            q.completing, 0,
            "in-flight resource completion still owns a View"
        );
        let done = core::mem::take(&mut q.finished);
        q.retirement_notified = false;
        let ready = core::mem::take(&mut q.ready);
        q.initial_slots = Reservations::default();
        let parked = core::mem::take(&mut q.parked);
        let waits = core::mem::take(&mut q.custody_waits);
        let mut peers = Vec::new();
        let mut subscriptions = Vec::new();
        for wait in waits {
            peers.extend(q.domains.restore(wait.checkpoint, false, &mut exits).1);
            subscriptions.push(wait.registration);
        }
        let checkpointed = q.domains.drain();
        let retired = core::mem::take(&mut q.retired);
        self.refresh_ready(&q);
        drop(q);
        dispatch_exits(exits);
        drop(subscriptions);
        for peer in peers {
            peer.resume();
        }
        // Final OFD release can notify another job in this same queue.
        for result in done {
            publish(result);
        }
        for mut job in ready
            .into_iter()
            .chain(parked.into_values())
            .chain(checkpointed)
        {
            let outcome = job
                .take_checkpoint()
                .unwrap_or(SliceOutcome::Yield { instructions: 0 });
            publish(job.finish(Some(outcome), self.progress.load(Ordering::Relaxed)));
        }
        for (job, outcome) in retired {
            publish(job.finish(outcome, self.progress.load(Ordering::Relaxed)));
        }
    }
}

impl<C: Cpu> trames_shared::monotonic::ClockObserver for Epoch<C> {
    fn clock_changed(&self) {
        let mut q = self.queues.lock();
        q.parked.reindex_deadlines();
        self.next_deadline.store(0, Ordering::Relaxed);
        self.notify(&mut q);
    }
}
impl<C: Cpu> trames_kernel::timers::TimerWake for Epoch<C> {
    fn timers_changed(&self) {
        let mut q = self.queues.lock();
        if !self.control.stopped() {
            self.notify(&mut q);
        }
    }
}

impl<C: Cpu> trames_vfs::IoWake for Epoch<C> {
    fn register_protocol(
        &self,
        protocol: Arc<dyn trames_shared::Protocol>,
    ) -> trames_shared::io::Result<()> {
        self.protocols.register(protocol, self.io_target.clone());
        self.next_deadline.store(0, Ordering::Relaxed);
        let mut q = self.queues.lock();
        q.idle.invalidate();
        self.notify(&mut q);
        Ok(())
    }
    #[cfg(not(target_os = "none"))]
    fn host_events(&self) -> trames_shared::io::Result<Option<Arc<trames_vfs::HostEvents>>> {
        match self
            .host_events
            .get_or_init(|| trames_vfs::HostEvents::new().map_err(Arc::new))
        {
            Ok(events) => Ok(Some(events.clone())),
            Err(error) => Err(error.raw_os_error().map_or_else(
                || trames_shared::io::Error::new(error.kind(), error.clone()),
                trames_shared::io::Error::from_raw_os_error,
            )),
        }
    }
    fn wake_io(&self, signal: &Arc<trames_vfs::IoSignal>) {
        let mut exits = ExitRequests::default();
        if self.protocols.wake(signal) {
            self.next_deadline.store(0, Ordering::Relaxed);
            let mut q = self.queues.lock();
            self.notify(&mut q);
            return;
        }
        let mut q = self.queues.lock();
        if self.control.stopped() {
            return;
        }
        if self
            .lifecycle
            .get()
            .is_some_and(|lifecycle| lifecycle.memory_signal(signal))
        {
            // Reuse the existing scheduling hint when every slot is running.
            // One bounded CPU slice yields for resource maintenance; no new
            // instruction-path check, timer or polling task is introduced.
            self.next_deadline.store(0, Ordering::Relaxed);
            self.notify(&mut q);
            return;
        }
        if let Some(_wait) = q
            .custody_waits
            .iter()
            .find(|wait| Arc::ptr_eq(&wait.registration.signal, signal))
        {
            // A completed image/custody wait may have no runnable CPU yet.
            // Return an existing busy slot for its source continuation, just
            // as for dormant-mm preparation and resource maintenance above.
            self.next_deadline.store(0, Ordering::Relaxed);
            #[cfg(all(test, trames_interpreter_conformance))]
            let source = q.domains.source_lifecycle
                && crate::process::lifecycle::eligible(
                    _wait.checkpoint.jobs.iter().map(Box::as_ref),
                    _wait.checkpoint.proc_reads,
                    _wait.checkpoint.mm_only,
                    _wait.checkpoint.source_retry,
                    _wait.checkpoint.layout_only,
                );
            #[cfg(all(test, trames_interpreter_conformance))]
            if let Some(events) = q.domains.events.as_ref().filter(|_| !source) {
                let _ = events.send(crate::workers::Event::VmReady);
            }
            self.notify(&mut q);
            return;
        }
        if q.parked.get(&signal.pid).is_some_and(|job| {
            matches!(&job.waiting, Some(WaitState::Custody(wait)) if Arc::ptr_eq(&wait.signal, signal)) || job.work
                .syscalls
                .as_ref()
                .and_then(|s| s.io_wake.as_ref())
                .is_some_and(|s| Arc::ptr_eq(s, signal))
                || job
                    .io
                    .waiting()
                    .is_some_and(|io| Arc::ptr_eq(&io.signal, signal))
                || job
                    .gpu_pending
                    .as_ref()
                    .is_some_and(|gpu| Arc::ptr_eq(gpu.signal(), signal))
                || job
                    .uring
                    .as_ref()
                    .is_some_and(|ring| Arc::ptr_eq(&ring.signal, signal))
        }) {
            let mut job = q.parked.remove(&signal.pid).unwrap();
            job.stats.resumes += 1;
            self.ready(&mut q, job, &mut exits);
            self.notify(&mut q);
        }
        let Queues {
            ready,
            initial_slots,
            ..
        } = &mut *q;
        if let Some(job) = ready.iter_mut().find(|job| {
            job.work.pid == signal.pid
                && job
                    .work
                    .syscalls
                    .as_ref()
                    .and_then(|s| s.io_wake.as_ref())
                    .is_some_and(|s| Arc::ptr_eq(s, signal))
        }) {
            let mask = job.affinity();
            initial_slots.release(&mut job.claim);
            self.activate_for(&mut exits, mask);
            self.expand_for(&q, &mut exits, mask);
            self.refresh_ready(&q);
            self.notify(&mut q);
        }
        // If still running, park_io consumes the signal's fired bit under this
        // same queue lock. Notifications never access a guest Memory or CPU.
        drop(q);
        dispatch_exits(exits);
    }
}

#[cfg(all(test, trames_interpreter_conformance))]
mod tests {
    pub(super) fn close_idle(
        epoch: &Epoch,
        q: &mut parking_lot::MutexGuard<'_, Queues<Cpu>>,
        observed: u64,
        native: bool,
    ) -> bool {
        let mut exits = ExitRequests::default();
        let result = epoch.close_idle(q, observed, native, &mut exits);
        parking_lot::MutexGuard::unlocked(q, || dispatch_exits(exits));
        result
    }

    use trames_cpu::Cpu;
    type Work = crate::workers::Work<Cpu>;
    type Epoch = crate::run_queue::Epoch<Cpu>;
    type Job = crate::run_queue::Job<Cpu>;

    use super::*;
    use trames_memory::{CpuMemory, Memory, Permissions, PAGE_SIZE};
    #[test]
    fn cancelled_control_binding_notifies_after_releasing_its_original_receipt_lock() {
        struct Wake {
            wait: alloc::sync::Weak<SignalWait>,
            called: AtomicBool,
        }
        impl trames_vfs::IoWake for Wake {
            fn wake_io(&self, _: &Arc<trames_vfs::IoSignal>) {
                let wait = self.wait.upgrade().unwrap();
                assert!(
                    wait.available(),
                    "scheduling callback cannot run under the accepted call lock"
                );
                self.called.store(true, Ordering::Relaxed);
            }
        }
        let wait = SignalWait::control(trames_kernel::signal::ControlCall::new(
            136,
            [0; 6],
            0,
            trames_kernel::signal::Signals::default().actions.shared(),
            Arc::default(),
        ));
        wait.cancel();
        let wake = Arc::new(Wake {
            wait: Arc::downgrade(&wait),
            called: AtomicBool::new(false),
        });
        let target: Arc<dyn trames_vfs::IoWake> = wake.clone();
        let signal = trames_vfs::IoSignal::new(1, Arc::downgrade(&target));
        wait.bind(&Arc::default(), &signal);
        assert!(wake.called.load(Ordering::Relaxed));
    }
    #[test]
    fn completed_checkpoint_wait_reclaims_a_busy_slot_even_without_a_ready_cpu() {
        for early in [false, true] {
            let epoch = Epoch::new(Arc::new(Control::new(100)));
            epoch.add(job(1, &epoch));
            epoch.add(job(2, &epoch));
            let original = epoch.take(0).unwrap();
            epoch.checkpoint(original, SliceOutcome::Syscall { instructions: 0 });
            let checkpoint = epoch.take_checkpoint().unwrap();
            let busy = epoch.take(0).unwrap();
            assert!(!epoch.should_yield(0, Instant::now(), true));
            let signal = trames_vfs::IoSignal::new(1, epoch.io_target.clone());
            if early {
                signal.notify();
            }
            epoch.defer_checkpoint(checkpoint, signal.clone(), Vec::new());
            if !early {
                assert!(!epoch.should_yield(0, Instant::now(), true));
                signal.notify();
            }
            assert!(epoch.should_yield(0, Instant::now(), true));
            let checkpoint = epoch.take_checkpoint().expect("completed original wait");
            epoch.restore_checkpoint(checkpoint, true);
            epoch.park(busy, None);
            epoch.stop();
            assert_eq!(epoch.drain().len(), 2);
        }
    }
    #[test]
    fn custody_deadline_callback_can_publish_readiness_or_stop_the_source_slot() {
        struct Resource {
            epoch: Weak<Epoch>,
            signal: Arc<trames_vfs::IoSignal>,
            armed: AtomicBool,
            stop: bool,
        }
        impl trames_shared::ResourceWait for Resource {
            fn ready(&self) -> bool {
                self.signal.ready()
            }
            fn subscribe(&self, _: &Arc<trames_vfs::IoSignal>) -> Vec<trames_vfs::IoSubscription> {
                Vec::new()
            }
            fn deadline(&self) -> Option<Instant> {
                if self.armed.swap(false, Ordering::Relaxed) {
                    let epoch = self.epoch.upgrade().unwrap();
                    assert!(epoch.queues.try_lock().is_some());
                    if self.stop {
                        epoch.stop();
                    } else {
                        self.signal.notify();
                    }
                }
                None
            }
        }
        for stop in [false, true] {
            let epoch = Epoch::new(Arc::new(Control::new(100)));
            epoch.add(job(1, &epoch));
            let original = epoch.take(0).unwrap();
            epoch.checkpoint(original, SliceOutcome::Syscall { instructions: 0 });
            let checkpoint = epoch.take_checkpoint().unwrap();
            let signal = trames_vfs::IoSignal::new(1, epoch.io_target.clone());
            let resource = Arc::new(Resource {
                epoch: Arc::downgrade(&epoch),
                signal: signal.clone(),
                armed: AtomicBool::new(false),
                stop,
            });
            let subscriptions =
                trames_memory::PageWait::resource(resource.clone()).subscribe(&signal);
            epoch.defer_checkpoint(checkpoint, signal, subscriptions);
            resource.armed.store(true, Ordering::Relaxed);
            if stop {
                assert!(epoch.take(0).is_none());
            } else {
                let checkpoint = epoch.take_checkpoint().expect("reentrant resource wake");
                assert!(epoch.take_checkpoint().is_none());
                epoch.restore_checkpoint(checkpoint, true);
                epoch.stop();
            }
            assert!(!resource.armed.load(Ordering::Relaxed));
            assert_eq!(epoch.drain().len(), 1);
            assert_eq!(Arc::strong_count(&resource), 1);
        }
    }

    #[test]
    fn a_resource_deadline_reclaims_its_original_checkpoint_without_a_notification() {
        struct Budget(Mutex<Instant>, alloc::sync::Weak<Epoch>);
        impl trames_shared::ResourceWait for Budget {
            fn ready(&self) -> bool {
                *self.0.lock().unwrap() <= Instant::now()
            }
            fn subscribe(&self, _: &Arc<trames_vfs::IoSignal>) -> Vec<trames_vfs::IoSubscription> {
                Vec::new()
            }
            fn deadline(&self) -> Option<Instant> {
                let epoch = self.1.upgrade().unwrap();
                assert!(
                    epoch.queues.try_lock().is_some(),
                    "deadline provider must be able to reenter the scheduler"
                );
                Some(*self.0.lock().unwrap())
            }
        }
        let epoch = Epoch::new(Arc::new(Control::new(100)));
        epoch.add(job(1, &epoch));
        let original = epoch.take(0).unwrap();
        epoch.checkpoint(original, SliceOutcome::Syscall { instructions: 0 });
        let checkpoint = epoch.take_checkpoint().unwrap();
        let budget = Arc::new(Budget(
            Mutex::new(Instant::now() + Duration::from_secs(60)),
            Arc::downgrade(&epoch),
        ));
        let page = trames_memory::PageWait::resource(budget.clone());
        let signal = trames_vfs::IoSignal::new(1, epoch.io_target.clone());
        let subscriptions = page.subscribe(&signal);
        epoch.defer_checkpoint(checkpoint, signal.clone(), subscriptions);
        assert!(!signal.ready());
        assert!(epoch.take_checkpoint().is_none());
        assert!(!epoch.terminal_idle(&epoch.queues.lock()));
        assert_ne!(epoch.next_deadline.load(Ordering::Relaxed), u64::MAX);
        // Advancing this fixture's resource clock needs no sleeping host
        // thread. The claim must observe the subscription's current deadline.
        *budget.0.lock().unwrap() = Instant::now();
        assert!(!signal.ready());
        let checkpoint = epoch
            .take_checkpoint()
            .expect("due original resource checkpoint");
        assert_eq!(checkpoint.jobs[0].work.pid, 1);
        epoch.restore_checkpoint(checkpoint, true);
        epoch.stop();
        assert_eq!(epoch.drain().len(), 1);
    }
    #[test]
    fn terminal_idle_probe_rechecks_new_waits_returns_and_admissions() {
        for transition in 0..6 {
            let epoch = Epoch::new(Arc::new(Control::new(1000)));
            let mut q = epoch.queues.lock();
            assert!(epoch.terminal_idle(&q));
            assert_eq!(q.idle.begin(), 1);
            drop(q); // native-service inspection releases this same mutex
            let mut q = epoch.queues.lock();
            match transition {
                0 => {
                    let mut sleeper = job(1, &epoch);
                    sleeper.waiting = Some(WaitState::Sleep {
                        deadline: Instant::now() + Duration::from_secs(30),
                        remaining: 0,
                    });
                    q.parked.insert(1, sleeper);
                }
                1 => {
                    q.retirement_notified = true;
                }
                2 => {
                    q.host_admissions.insert(1);
                }
                3 => {
                    q.host_waiting = true;
                }
                4 => {
                    epoch.host_external.store(true, Ordering::Relaxed);
                }
                _ => {
                    epoch.control.close(crate::execution_control::End::Exited);
                }
            }
            assert!(!close_idle(&epoch, &mut q, 1, false));
            assert_ne!(
                epoch.control.end(),
                Some(crate::execution_control::End::Deadlocked)
            );
        }
    }
    #[test]
    fn ready_then_repark_cannot_revive_an_older_terminal_probe() {
        let epoch = Epoch::new(Arc::new(Control::new(1000)));
        {
            let mut q = epoch.queues.lock();
            assert_eq!(q.idle.begin(), 1);
        }
        let producer = epoch.clone();
        std::thread::spawn(move || {
            producer.add(job(1, &producer));
            let current = producer.take(0).unwrap();
            producer.park(current, Some(WaitState::OwnerEvent));
        })
        .join()
        .unwrap();
        let mut q = epoch.queues.lock();
        // The queues look idle again, but their original ready publication
        // invalidated the service observation made before that task ran.
        assert!(epoch.terminal_idle(&q));
        assert!(!close_idle(&epoch, &mut q, 1, false));
        assert_eq!(q.idle.begin(), 2);
        assert!(!close_idle(&epoch, &mut q, 1, false));
        assert!(close_idle(&epoch, &mut q, 2, true));
        assert!(
            !epoch.control.closing(),
            "native event source parks rather than spins or closes"
        );
        assert!(close_idle(&epoch, &mut q, 2, false));
        assert_eq!(
            epoch.control.end(),
            Some(crate::execution_control::End::Deadlocked)
        );
    }
    #[test]
    fn deferred_slot_request_rechecks_stop_pause_and_existing_coverage() {
        for ending in 0..3 {
            let pool = crate::workers::Pool::<Cpu>::new(2);
            let epoch = Epoch::with_events(Arc::new(Control::new(1000)), pool.events(), true);
            epoch.bind_starter(pool.starter());
            let mut requests = ExitRequests::default();
            epoch.activate_for(&mut requests, 3);
            assert_eq!(requests.len(), 1);
            assert_eq!(epoch.active_slots(), 0);
            match ending {
                0 => epoch.cancel(),
                1 => epoch.pause_host(true),
                _ => epoch.activate(1).unwrap(),
            }
            dispatch_exits(requests);
            assert_eq!(epoch.active_slots(), if ending == 2 { 2 } else { 0 });
            assert!(!epoch.activation_failed());
            epoch.cancel();
        }
    }
    #[test]
    fn ready_affinity_starts_only_the_required_cold_cpu_without_an_owner_request() {
        for pause in [false, true] {
            let mut pool = crate::workers::Pool::<Cpu>::new(4);
            let epoch = Epoch::with_events(Arc::new(Control::new(1000)), pool.events(), true);
            epoch.bind_starter(pool.starter());
            epoch.pause_host(pause);
            let mut source = job(7, &epoch);
            source.affinity = 8;
            epoch.add(source);
            if pause {
                assert_eq!(epoch.active_slots(), 0);
                epoch.pause_host(false);
            }
            assert_eq!(epoch.active_slots(), 8);
            assert!(!epoch.activation_failed());
            let until = Instant::now() + Duration::from_secs(3);
            loop {
                match pool
                    .event_timeout(until.saturating_duration_since(Instant::now()))
                    .unwrap()
                {
                    Some(crate::workers::Event::EpochStopped(3)) => break,
                    Some(crate::workers::Event::Idle | crate::workers::Event::Retired) => {
                        epoch.stop()
                    }
                    None => panic!("cold CPU did not finish"),
                    _ => panic!("unexpected owner request"),
                }
            }
            let returned = epoch.drain();
            assert_eq!(returned.len(), 1);
            assert_eq!(returned[0].worker, 3);
            assert_eq!(returned[0].pid, 7);
        }
    }
    #[test]
    fn host_pause_settles_only_after_running_jobs_and_completions_return() {
        let epoch = Epoch::new(Arc::new(Control::new(1000)));
        epoch.add(job(1, &epoch));
        let running = epoch.take(0).unwrap();
        epoch.pause_host(true);
        assert!(!epoch.host_pause_settled_for_test());
        epoch.park(running, None);
        assert!(epoch.host_pause_settled_for_test());
        epoch.queues.lock().completing += 1;
        assert!(!epoch.host_pause_settled_for_test());
        epoch.queues.lock().completing -= 1;
        assert!(epoch.host_pause_settled_for_test());
        epoch.pause_host(false);
        assert!(!epoch.host_pause_settled_for_test());
        assert!(epoch.take(0).is_some());
    }
    #[test]
    fn host_pause_resume_reannounces_idle_after_ignored_paused_notification() {
        let (send, receive) = std::sync::mpsc::channel();
        let epoch = Epoch::with_events(Arc::new(Control::new(1000)), send, true);
        epoch.pause_host(true);
        let worker_epoch = epoch.clone();
        let worker = std::thread::spawn(move || assert!(worker_epoch.take(0).is_none()));
        assert!(matches!(
            receive.recv_timeout(Duration::from_secs(2)),
            Ok(crate::workers::Event::Idle)
        ));
        assert!(!epoch.idle());
        assert!(matches!(
            receive.recv_timeout(Duration::from_millis(20)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        epoch.pause_host(false);
        let resumed = receive.recv_timeout(Duration::from_millis(100));
        epoch.stop();
        worker.join().unwrap();
        assert!(
            matches!(resumed, Ok(crate::workers::Event::Idle)),
            "resume must reannounce a previously ignored idle state"
        );
        assert!(epoch.idle());
    }
    #[test]
    fn retired_job_drops_its_fuse_wait_before_publishing_the_cpu_return() {
        let mut v = trames_vfs::Vfs::default();
        v.set_runtime_info(1, trames_vfs::RuntimeInfo::default());
        v.mkdir_at(trames_vfs::AT_FDCWD, b"/mnt", 0o755).unwrap();
        let fd = v.open_at(trames_vfs::AT_FDCWD, b"/dev/fuse", 2, 0).unwrap();
        let options = format!("fd={fd},rootmode=40755,user_id=0,group_id=0");
        v.mount(None, b"/mnt", Some(b"fuse"), 0, Some(options.as_bytes()))
            .unwrap();
        let init = v.read(fd, 8192).unwrap();
        let mut reply = [0u8; 80];
        reply[..4].copy_from_slice(&80u32.to_le_bytes());
        reply[8..16].copy_from_slice(&init[8..16]);
        reply[16..20].copy_from_slice(&7u32.to_le_bytes());
        reply[20..24].copy_from_slice(&31u32.to_le_bytes());
        v.write(fd, &reply).unwrap();
        let paths = v.path_queries();
        let work = paths.namespace_work(trames_vfs::NamespaceCall::Statfs {
            fd: trames_vfs::AT_FDCWD,
            path: Some(b"/mnt".to_vec()),
        });
        let trames_vfs::FileOutcome::Waiting(work) = work.run() else {
            panic!()
        };
        let epoch = Epoch::new(Arc::new(Control::new(1000)));
        let mut current = job(1, &epoch);
        let result = Arc::new(trames_linux::FileResult::default());
        result.complete(trames_vfs::FileOutcome::Waiting(work));
        current.io = Io::Retry(IoCall {
            number: 43,
            held: trames_linux::IoResources {
                file: Some(trames_linux::FilePending::new(
                    result,
                    trames_linux::FileOutput::None,
                    None,
                )),
                ..Default::default()
            },
            ..Default::default()
        });
        let done = current.finish_retired(
            Some(SliceOutcome::Yield { instructions: 0 }),
            0,
            crate::worker_syscalls::Exit {
                status: 9,
                groups: Vec::new(),
            },
        );
        // Keep Done alive, just as the original parent runs after waitpid while
        // its child's returned CPU is still awaiting cold resource retirement.
        assert_eq!(v.read(fd, 8192), Err(trames_vfs::Errno(11)));
        assert!(!done.io.active());
        assert_eq!(done.thread_exit, Some(9));
    }
    #[test]
    fn initially_parked_task_can_resume_while_its_old_cpu_is_occupied() {
        let epoch = Epoch::new(Arc::new(Control::new(1000)));
        let mut parent = job(1, &epoch);
        parent.affinity = 3;
        parent.waiting = Some(WaitState::Sleep {
            deadline: Instant::now() + Duration::from_millis(30),
            remaining: 0,
        });
        let mut producer = job(2, &epoch);
        producer.affinity = 3;
        epoch.add(parent);
        epoch.add(producer);
        epoch.assign(&[(1, 0), (2, 1)]);
        let producer = epoch.take(1).unwrap();
        let mut peer = job(3, &epoch);
        peer.affinity = 3;
        epoch.add(peer);
        let peer = epoch.take(0).unwrap();
        assert_eq!(peer.work.pid, 3);
        epoch.finish(producer.finish_retired(
            Some(SliceOutcome::Yield { instructions: 0 }),
            0,
            crate::worker_syscalls::Exit {
                status: 0,
                groups: Vec::new(),
            },
        ));
        let (send, receive) = std::sync::mpsc::channel();
        let worker = {
            let epoch = epoch.clone();
            std::thread::spawn(move || {
                let result = epoch.take(1).map(|job| {
                    let pid = job.work.pid;
                    epoch.finish(job.finish(Some(SliceOutcome::Yield { instructions: 0 }), 0));
                    pid
                });
                send.send(result).unwrap();
            })
        };
        let result = receive.recv_timeout(Duration::from_secs(1));
        epoch.stop();
        worker.join().unwrap();
        epoch.finish(peer.finish(Some(SliceOutcome::Yield { instructions: 0 }), 0));
        let _ = epoch.drain();
        assert_eq!(result, Ok(Some(1)));
    }
    #[test]
    fn vm_checkpoint_requeues_an_unarmed_adopted_gpu_compile() {
        let epoch = Epoch::new(Arc::new(Control::new(100)));
        let mut gpu = job(1, &epoch);
        let mut mapper = job(2, &epoch);
        mapper.affinity = 2;
        mapper.work.memory = gpu.work.memory.clone();
        gpu.gpu_pending = Some(crate::gpu::Pending::adopted(crate::gpu::Compile {
            call: crate::gpu::Call {
                pc: 0x1000,
                operation: 65,
                args: [65, 0, 0],
            },
            job: 71,
            began: Instant::now(),
            peer_instructions: 0,
        }));
        epoch.add(gpu);
        epoch.add(mapper);
        let gpu = epoch.take(0).unwrap();
        let mapper = epoch.take(1).unwrap();
        epoch.park(gpu, None);
        epoch.checkpoint(mapper, SliceOutcome::Syscall { instructions: 0 });
        let checkpoint = epoch.take_checkpoint().unwrap();
        epoch.restore_checkpoint(checkpoint, true);
        let mut resumed = [epoch.take(0).unwrap(), epoch.take(1).unwrap()];
        resumed.sort_by_key(|job| job.work.pid);
        assert_eq!(resumed[0].work.pid, 1);
        assert_eq!(
            resumed[0]
                .gpu_pending
                .as_ref()
                .unwrap()
                .checkpoint(0)
                .unwrap()
                .job,
            71
        );
    }

    #[test]
    fn ready_peer_preempts_only_after_progress_and_quantum() {
        let epoch = Epoch::new(Arc::new(Control::new(100)));
        epoch.add(job(1, &epoch));
        let _busy = epoch.take(0).unwrap();
        epoch.add(job(2, &epoch));
        let now = Instant::now();
        let old = now - Duration::from_secs(1);
        assert!(!epoch.should_yield(0, old, false));
        assert!(!epoch.should_yield(0, now + Duration::from_secs(1), true));
        assert!(epoch.should_yield(0, old, true));
        assert!(!epoch.should_yield(1, old, true));
        let unpreempted = Epoch::unpreempted(Arc::new(Control::new(100)));
        unpreempted.add(job(1, &unpreempted));
        assert!(!unpreempted.should_yield(0, old, true));
        unpreempted.publish_deadline(Some(old));
        assert!(unpreempted.should_yield(0, old, true));
    }
    #[test]
    fn gpu_timeout_returns_its_slot_and_wakes_without_a_completion_or_poll_timer() {
        let epoch = Epoch::new(Arc::new(Control::new(100)));
        epoch.add(job(1, &epoch));
        epoch.add(job(2, &epoch));
        let gpu = epoch.take(0).unwrap();
        let began = Instant::now();
        let deadline = began + Duration::from_millis(30);
        let pending = crate::gpu::Pending::timed_for_test(deadline, 1, &epoch.io_target);
        epoch.park_gpu(gpu, pending);
        let peer = epoch.take(0).unwrap();
        assert_eq!(peer.work.pid, 2);
        epoch.park_hardware(peer, Arc::new(trames_memory::HardwareWait::default()));
        let resumed = epoch.take(0).unwrap();
        assert_eq!(resumed.work.pid, 1);
        assert!(Instant::now() >= deadline && began.elapsed() < Duration::from_secs(2));
        assert!(!resumed.gpu_pending.as_ref().unwrap().waiting());
    }
    pub(super) fn job(pid: u32, epoch: &Arc<Epoch>) -> Box<Job> {
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        Job::new(
            Work {
                task: None,
                audio: None,
                gpu: None,
                pid,
                cpu: trames_cpu::Cpu::default().into(),
                memory: Some(Box::new(
                    memory.parallel_view(&mut Default::default()).unwrap(),
                )),
                control: epoch.control.clone(),
                trace: Default::default(),
                syscalls: None,
            },
            1,
            0,
            None,
        )
    }
    #[test]
    fn parked_deadline_index_replaces_cancels_and_expires_original_jobs_once() {
        let epoch = Epoch::new(Arc::new(Control::new(1000)));
        let now = Instant::now();
        let mut parked = parked::Parked::default();
        let sleeper = |pid, seconds| {
            let mut item = job(pid, &epoch);
            item.waiting = Some(WaitState::Sleep {
                deadline: now + Duration::from_secs(seconds),
                remaining: 0,
            });
            item
        };
        parked.insert(1, sleeper(1, 30));
        parked.insert(2, sleeper(2, 10));
        parked.insert(3, job(3, &epoch));
        assert_eq!(parked.next_deadline(), Some(now + Duration::from_secs(10)));
        assert!(parked.expired(now + Duration::from_secs(9)).is_empty());
        parked.remove(&2).unwrap();
        assert_eq!(parked.next_deadline(), Some(now + Duration::from_secs(30)));
        assert!(parked.insert(1, sleeper(1, 40)).is_some());
        assert!(parked.expired(now + Duration::from_secs(35)).is_empty());
        assert_eq!(parked.expired(now + Duration::from_secs(41)), vec![1]);
        parked.remove(&1).unwrap();
        assert!(parked.expired(now + Duration::from_secs(42)).is_empty());
        assert!(parked.next_deadline().is_none());
        assert_eq!(
            core::mem::take(&mut parked)
                .into_values()
                .map(|j| j.work.pid)
                .collect::<Vec<_>>(),
            vec![3]
        );
        assert!(parked.is_empty());
    }
    #[test]
    fn parked_deadline_index_tracks_early_rearms_and_gpu_wait_lifetime() {
        let epoch = Epoch::new(Arc::new(Control::new(1000)));
        let now = Instant::now();
        let mut parked = parked::Parked::default();
        let mut item = job(1, &epoch);
        item.gpu_pending = Some(crate::gpu::Pending::timed_for_test(
            now + Duration::from_secs(60),
            1,
            &epoch.io_target,
        ));
        parked.insert(1, item);
        assert!(parked.device_pending());
        assert_eq!(parked.compile_count(), 0);
        parked::update(&mut parked, 1, |j| {
            j.waiting = Some(WaitState::Sleep {
                deadline: now + Duration::from_secs(2),
                remaining: 0,
            })
        });
        assert_eq!(parked.next_deadline(), Some(now + Duration::from_secs(2)));
        assert_eq!(parked.expired(now + Duration::from_secs(3)), vec![1]);
        parked.remove(&1).unwrap();
        assert!(!parked.device_pending());
        assert!(!parked.external());
        assert!(parked.next_deadline().is_none());
    }
    #[test]
    #[ignore = "parked scheduling timing; run with --release --nocapture"]
    fn parked_dispatch_benchmark() {
        let epoch = Epoch::new(Arc::new(Control::new(1000)));
        let now = Instant::now();
        let mut parked = parked::Parked::default();
        for pid in 1..=512 {
            let mut item = job(pid, &epoch);
            item.waiting = Some(WaitState::Sleep {
                deadline: now + Duration::from_secs(60),
                remaining: 0,
            });
            parked.insert(pid, item);
        }
        for legacy in [true, false] {
            let began = Instant::now();
            for _ in 0..10_000 {
                let (expired, next) = if legacy {
                    (
                        parked
                            .values()
                            .filter(|j| j.wake_deadline().is_some_and(|d| d <= now))
                            .count(),
                        parked.values().filter_map(|j| j.wake_deadline()).min(),
                    )
                } else {
                    (parked.expired(now).len(), parked.next_deadline())
                };
                assert_eq!(core::hint::black_box(expired), 0);
                assert_eq!(next, Some(now + Duration::from_secs(60)));
            }
            std::println!(
                "parked scheduling legacy={legacy}: 512 sleepers, 10000 dispatches, {} us",
                began.elapsed().as_micros()
            );
        }
    }
    #[test]
    fn targeted_wakes_preserve_pinned_affinity_and_stop_every_waiting_slot() {
        let (events, _receive) = std::sync::mpsc::channel();
        let epoch = Epoch::with_events(Arc::new(Control::new(100)), events, true);
        for pid in 1..=2 {
            let mut task = job(pid, &epoch);
            task.affinity = 1 << (pid - 1);
            epoch.add(task);
        }
        let first = epoch.take(0).unwrap();
        let second = epoch.take(1).unwrap();
        let waits = [
            Arc::new(trames_memory::HardwareWait::default()),
            Arc::new(trames_memory::HardwareWait::default()),
        ];
        epoch.park_hardware(first, waits[0].clone());
        epoch.park_hardware(second, waits[1].clone());
        let (send, receive) = std::sync::mpsc::channel();
        let mut workers = Vec::new();
        for slot in 0..2 {
            let epoch = epoch.clone();
            let send = send.clone();
            workers.push(std::thread::spawn(move || {
                if let Some(task) = epoch.take(slot) {
                    send.send((task.work.pid, slot)).unwrap();
                    epoch.park_hardware(task, Arc::new(trames_memory::HardwareWait::default()));
                }
                assert!(epoch.take(slot).is_none());
            }));
        }
        let until = Instant::now() + Duration::from_secs(5);
        let mut q = epoch.queues.lock();
        while q.sleeping_slots & 3 != 3 {
            let left = until.saturating_duration_since(Instant::now());
            assert!(!left.is_zero());
            epoch.changed.wait_for(&mut q, left);
        }
        drop(q);
        waits[1].fire();
        assert_eq!(
            receive.recv_timeout(Duration::from_secs(5)).unwrap(),
            (2, 1)
        );
        waits[0].fire();
        assert_eq!(
            receive.recv_timeout(Duration::from_secs(5)).unwrap(),
            (1, 0)
        );
        epoch.stop();
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(epoch.drain().len(), 2);
    }
    #[test]
    fn stop_keeps_an_accepted_cpu_exit_until_the_joined_kernel_consumes_it() {
        for outcome in [
            SliceOutcome::Syscall { instructions: 0 },
            SliceOutcome::NativeCall {
                instructions: 0,
                pc: 0x1000,
                module: 0x10001,
                function: 3,
            },
            SliceOutcome::Fault(trames_engine::CpuFault::Host("accepted fault".into())),
        ] {
            let expected = format!("{outcome:?}");
            let epoch = Epoch::new(Arc::new(Control::new(100)));
            let mut task = job(1, &epoch);
            task.entry.outcome = Some(outcome);
            epoch.add(task);
            epoch.stop();
            let mut done = epoch.drain();
            assert_eq!(done.len(), 1);
            assert_eq!(
                format!("{:?}", done.pop().unwrap().entry.outcome.unwrap()),
                expected
            );
            assert!(epoch.drain().is_empty());
        }
    }
    #[test]
    fn hardware_borrow_wait_releases_slot_and_resumes_same_task() {
        let epoch = Epoch::new(Arc::new(Control::new(100)));
        epoch.add(job(1, &epoch));
        epoch.add(job(2, &epoch));
        let mut first = epoch.take(0).unwrap();
        first.work.cpu.set_x(0, 47);
        let wait = Arc::new(trames_memory::HardwareWait::default());
        epoch.park_hardware(first, wait.clone());
        let peer = epoch.take(0).unwrap();
        assert_eq!(peer.work.pid, 2);
        wait.fire();
        epoch.park(peer, None);
        let resumed = epoch.take(0).unwrap();
        assert_eq!(resumed.work.pid, 1);
        assert_eq!(resumed.work.cpu.x(0), 47);
    }
    #[test]
    fn hardware_borrow_release_before_park_is_consumed_once() {
        let epoch = Epoch::new(Arc::new(Control::new(100)));
        epoch.add(job(1, &epoch));
        let running = epoch.take(0).unwrap();
        let wait = Arc::new(trames_memory::HardwareWait::default());
        wait.fire();
        epoch.park_hardware(running, wait.clone());
        wait.fire();
        let q = epoch.queues.lock();
        assert_eq!(q.ready.len(), 1);
        assert!(q.parked.is_empty());
        assert_eq!(q.running, 0);
    }
    #[test]
    fn stopping_a_hardware_borrow_wait_drops_the_retained_view() {
        let epoch = Epoch::new(Arc::new(Control::new(100)));
        epoch.add(job(1, &epoch));
        let running = epoch.take(0).unwrap();
        let wait = Arc::new(trames_memory::HardwareWait::default());
        epoch.park_hardware(running, wait.clone());
        epoch.control.stop();
        assert_eq!(epoch.drain().len(), 1);
        wait.fire();
        assert!(epoch.queues.lock().parked.is_empty());
    }
    pub(super) fn tcp() -> (trames_vfs::Vfs, u32, std::net::TcpStream) {
        use core::net::Ipv4Addr;
        use std::net::TcpListener;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut v = trames_vfs::Vfs::default();
        v.configure_network(trames_vfs::NetworkMode::Loopback)
            .unwrap();
        let fd = v.socket(2, 1, 0).unwrap();
        let socket = v.socket_fd(fd).unwrap();
        assert!(matches!(
            socket.connect(listener.local_addr().unwrap()),
            Ok(()) | Err(trames_net::NetError(115))
        ));
        let peer = listener.accept().unwrap().0;
        assert_eq!(socket.connect_complete(), Ok(true));
        (v, fd, peer)
    }
    #[test]
    fn late_native_source_backend_failure_stops_the_idle_executor_without_owner_retry() {
        let mut v = trames_vfs::Vfs::default();
        let fd = v.eventfd(0, 0).unwrap();
        let direct = trames_linux::DirectSyscalls::new(v.direct_descriptors());
        let epoch = Epoch::new(Arc::new(Control::new(1000)));
        epoch.reject_host_events(trames_shared::io::Error::new(
            trames_shared::io::ErrorKind::PermissionDenied,
            "original idle backend failure",
        ));
        epoch.add(job(1, &epoch));
        let mut running = epoch.take(0).unwrap();
        let Some(trames_linux::IoAttempt::Blocked(wait)) = direct.start(
            63,
            [fd as u64, 0x1000, 8, 0, 0, 0],
            running.work.memory.as_deref_mut().unwrap(),
            1,
            &epoch.io_target,
            None,
        ) else {
            panic!("an ordinary eventfd requires no native backend");
        };
        epoch.park_io(running, wait);
        let native = v.native_events().event(fd).unwrap();
        // Publication may first wake the original task to recheck its level.
        // No bytes were produced. Its next real native idle wait must retain
        // the backend error rather than returning a guest/owner checkpoint.
        for _ in 0..2 {
            let Some(mut running) = epoch.take(0) else {
                break;
            };
            let wait = running.io.take_wait().unwrap();
            let trames_linux::IoAttempt::Blocked(wait) =
                direct.resume(wait, running.work.memory.as_deref_mut().unwrap())
            else {
                panic!("no eventfd bytes were produced");
            };
            epoch.park_io(running, wait);
        }
        assert!(epoch.control.stopped());
        let error = epoch.host_error.get().unwrap();
        assert_eq!(error.kind(), trames_shared::io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("original idle backend failure"));
        let done = epoch.drain();
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].syscalls, 0);
        assert_eq!(done[0].serviced_syscalls, 0);
        drop(native);
    }
    pub(super) fn tcp_wait(
        epoch: &Arc<Epoch>,
        direct: &trames_linux::DirectSyscalls,
        fd: u32,
        pid: u32,
    ) {
        epoch.add(job(pid, epoch));
        let mut running = epoch.take(0).unwrap();
        let Some(trames_linux::IoAttempt::Blocked(pending)) = direct.start(
            63,
            [fd as u64, 0x1000, 1, 0, 0, 0],
            running.work.memory.as_deref_mut().unwrap(),
            pid,
            &epoch.io_target,
            None,
        ) else {
            panic!("TCP must park");
        };
        assert!(pending.external_wait());
        epoch.park_io(running, pending);
    }
    pub(super) fn await_host_wait(epoch: &Arc<Epoch>) {
        let until = Instant::now() + Duration::from_secs(2);
        let mut q = epoch.queues.lock();
        while !q.host_waiting {
            let left = until.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "executor never entered host wait");
            epoch.changed.wait_for(&mut q, left);
        }
    }
    #[test]
    fn accepted_tcp_read_follows_the_socket_across_epoch_and_fd_reuse() {
        use trames_shared::io::{Read, Write};
        let (mut v, fd, mut peer) = tcp();
        v.socket_fd(fd)
            .unwrap()
            .set_io_timeout(true, Some(Duration::from_secs(3)));
        let direct = trames_linux::DirectSyscalls::new(v.direct_descriptors())
            .with_network(v.direct_network());
        let old = Epoch::new(Arc::new(Control::new(100)));
        tcp_wait(&old, &direct, fd, 1);
        old.stop();
        let call = old
            .drain()
            .pop()
            .unwrap()
            .io
            .into_retry()
            .expect("accepted read");
        let deadline = call.deadline.expect("original deadline");
        drop(old);
        drop(direct);
        v.close(fd).unwrap();
        let [other, writer] = v.pipe(0).unwrap();
        assert_eq!(other, fd);
        v.write(writer, b"n").unwrap();
        let next = Epoch::new(Arc::new(Control::new(100)));
        next.add(job(1, &next));
        let mut running = next.take(0).unwrap();
        let direct = trames_linux::DirectSyscalls::new(v.direct_descriptors())
            .with_network(v.direct_network());
        let result = Io::Retry(call)
            .resume(
                &direct,
                running.work.memory.as_deref_mut().unwrap(),
                1,
                Some(&next.io_target),
            )
            .2;
        let trames_linux::IoAttempt::Blocked(wait) = result else {
            panic!("the reused pipe fd must not complete the original socket read");
        };
        assert_eq!(wait.deadline, Some(deadline));
        next.park_io(running, wait);
        peer.write_all(b"o").unwrap();
        let mut running = next.take(0).unwrap();
        assert!(matches!(
            direct.resume(
                running.io.take_wait().unwrap(),
                running.work.memory.as_deref_mut().unwrap()
            ),
            trames_linux::IoAttempt::Complete(Ok(1))
        ));
        assert_eq!(
            running
                .work
                .memory
                .as_ref()
                .unwrap()
                .read_array::<1>(0x1000)
                .unwrap(),
            *b"o"
        );
        assert_eq!(v.read(other, 1).unwrap(), b"n");
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        assert_eq!(
            peer.read(&mut [0; 1]).unwrap(),
            0,
            "last accepted socket reference"
        );
    }

    #[test]
    fn tcp_readiness_resumes_parked_view_and_socket_deadline_survives_retry() {
        use trames_shared::io::Write;
        let (v, fd, mut peer) = tcp();
        v.socket_fd(fd)
            .unwrap()
            .set_io_timeout(true, Some(Duration::from_secs(2)));
        let direct = trames_linux::DirectSyscalls::new(v.direct_descriptors())
            .with_network(v.direct_network());
        let epoch = Epoch::new(Arc::new(Control::new(100)));
        tcp_wait(&epoch, &direct, fd, 1);
        let deadline = epoch.queues.lock().parked[&1]
            .io
            .waiting()
            .unwrap()
            .deadline
            .unwrap();
        // Data precedes take/host wait: a level registration must retain it.
        peer.write_all(b"x").unwrap();
        let mut running = epoch.take(0).unwrap();
        assert_eq!(running.stats.resumes, 1);
        assert!(matches!(
            direct.resume(
                running.io.take_wait().unwrap(),
                running.work.memory.as_deref_mut().unwrap()
            ),
            trames_linux::IoAttempt::Complete(Ok(1))
        ));
        assert_eq!(
            running
                .work
                .memory
                .as_ref()
                .unwrap()
                .read_array::<1>(0x1000)
                .unwrap(),
            *b"x"
        );
        // A checkpointed timeout must not be extended by cohort re-entry.
        let expired = Instant::now() - Duration::from_secs(1);
        assert!(deadline > expired);
        assert!(matches!(
            direct.start(
                63,
                [fd as u64, 0x1000, 1, 0, 0, 0],
                running.work.memory.as_deref_mut().unwrap(),
                1,
                &epoch.io_target,
                Some(expired)
            ),
            Some(trames_linux::IoAttempt::Complete(Err(trames_vfs::Errno(
                11
            ))))
        ));
        epoch.finish(running.finish(None, 0));
        assert_eq!(epoch.drain().len(), 1);
    }
    #[test]
    fn empty_host_wake_does_not_relay_between_idle_executors() {
        let (v, fd, _peer) = tcp();
        let direct = trames_linux::DirectSyscalls::new(v.direct_descriptors())
            .with_network(v.direct_network());
        let epoch = Epoch::new(Arc::new(Control::new(100)));
        tcp_wait(&epoch, &direct, fd, 1);
        let mut workers = Vec::new();
        for slot in 0..2 {
            let e = epoch.clone();
            workers.push(std::thread::spawn(move || assert!(e.take(slot).is_none())));
            if slot == 0 {
                await_host_wait(&epoch);
            }
        }
        let until = Instant::now() + Duration::from_secs(2);
        let mut q = epoch.queues.lock();
        while q.sleeping_slots & 2 == 0 {
            let left = until.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "second executor never slept");
            epoch.changed.wait_for(&mut q, left);
        }
        let before = epoch.host_waits.load(Ordering::Relaxed);
        let idle_before = epoch.idle_wakes.load(Ordering::Relaxed);
        // Interrupt the elected host wait without publishing a runnable task.
        // One executor re-arms it; sleeping peers have no new work to observe.
        epoch.host_events.get().unwrap().as_ref().unwrap().wake();
        while epoch.host_waits.load(Ordering::Relaxed) == before {
            let left = until.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "host wait did not re-arm");
            epoch.changed.wait_for(&mut q, left);
        }
        let quiet_until = Instant::now() + Duration::from_millis(50);
        while Instant::now() < quiet_until && epoch.host_waits.load(Ordering::Relaxed) <= before + 1
        {
            epoch.changed.wait_until(&mut q, quiet_until);
        }
        let after = epoch.host_waits.load(Ordering::Relaxed);
        let idle_after = epoch.idle_wakes.load(Ordering::Relaxed);
        drop(q);
        epoch.stop();
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(epoch.drain().len(), 1);
        assert_eq!(
            after,
            before + 1,
            "empty wake must not start an idle notification relay"
        );
        assert_eq!(
            idle_after, idle_before,
            "empty host return must not wake an idle peer"
        );
    }
    #[test]
    fn stop_wakes_host_wait_and_releases_pending_fd_leases() {
        let (mut v, fd, mut peer) = tcp();
        let direct = trames_linux::DirectSyscalls::new(v.direct_descriptors())
            .with_network(v.direct_network());
        let epoch = Epoch::new(Arc::new(Control::new(100)));
        tcp_wait(&epoch, &direct, fd, 1);
        let e = epoch.clone();
        let thread = std::thread::spawn(move || assert!(e.take(0).is_none()));
        await_host_wait(&epoch);
        epoch.stop();
        thread.join().unwrap();
        assert_eq!(epoch.drain().len(), 1);
        v.close(fd).unwrap();
        use trames_shared::io::Read;
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        assert_eq!(peer.read(&mut [0; 1]).unwrap(), 0);
    }
    #[test]
    fn socket_timeout_resumes_original_call_without_external_traffic() {
        let (v, fd, _peer) = tcp();
        v.socket_fd(fd)
            .unwrap()
            .set_io_timeout(true, Some(Duration::from_millis(20)));
        let direct = trames_linux::DirectSyscalls::new(v.direct_descriptors())
            .with_network(v.direct_network());
        let epoch = Epoch::new(Arc::new(Control::new(100)));
        tcp_wait(&epoch, &direct, fd, 1);
        let mut running = epoch.take(0).unwrap();
        let pending = running.io.take_wait().unwrap();
        assert!(pending.deadline.unwrap() <= Instant::now());
        assert!(matches!(
            direct.resume(pending, running.work.memory.as_deref_mut().unwrap()),
            trames_linux::IoAttempt::Complete(Err(trames_vfs::Errno(11)))
        ));
        epoch.finish(running.finish(None, 0));
        assert_eq!(epoch.drain().len(), 1);
    }
    #[test]
    fn local_resource_notification_interrupts_host_wait_without_network_traffic() {
        let (mut v, fd, _peer) = tcp();
        let [r, w] = v.pipe(0).unwrap();
        let direct = trames_linux::DirectSyscalls::new(v.direct_descriptors())
            .with_network(v.direct_network());
        let epoch = Epoch::new(Arc::new(Control::new(100)));
        tcp_wait(&epoch, &direct, fd, 1);
        epoch.add(job(2, &epoch));
        let mut running = epoch.take(0).unwrap();
        let Some(trames_linux::IoAttempt::Blocked(pending)) = direct.start(
            63,
            [r as u64, 0x1000, 1, 0, 0, 0],
            running.work.memory.as_deref_mut().unwrap(),
            2,
            &epoch.io_target,
            None,
        ) else {
            panic!("pipe wait");
        };
        epoch.park_io(running, pending);
        let e = epoch.clone();
        let thread = std::thread::spawn(move || e.take(0).unwrap());
        await_host_wait(&epoch);
        v.write(w, b"p").unwrap();
        let mut running = thread.join().unwrap();
        assert_eq!(running.work.pid, 2);
        assert!(matches!(
            direct.resume(
                running.io.take_wait().unwrap(),
                running.work.memory.as_deref_mut().unwrap()
            ),
            trames_linux::IoAttempt::Complete(Ok(1))
        ));
        epoch.finish(running.finish(None, 0));
        assert_eq!(epoch.drain().len(), 2);
    }
    #[test]
    fn flock_stop_hands_off_original_request_and_drops_old_subscriptions() {
        let mut vfs = trames_vfs::Vfs::default();
        let a = vfs.open_at(-100, b"/lock", 0x42, 0o600).unwrap();
        let b = vfs.open_at(-100, b"/lock", 2, 0).unwrap();
        vfs.flock(b, 6).unwrap();
        let mut files = trames_vfs::FileEpoch::default();
        let direct = trames_linux::DirectSyscalls::new(vfs.direct_descriptors())
            .with_files(files.capture(&vfs, true));
        let epoch = Epoch::new(Arc::new(Control::new(100)));
        epoch.add(job(1, &epoch));
        let mut running = epoch.take(0).unwrap();
        let args = [a as u64, 2, 0, 0, 0, 0];
        let Some(trames_linux::IoAttempt::Blocked(pending)) = direct.start(
            32,
            args,
            running.work.memory.as_deref_mut().unwrap(),
            1,
            &epoch.io_target,
            None,
        ) else {
            panic!("flock wait");
        };
        let signal = Arc::downgrade(&pending.signal);
        let request = pending.flock.as_ref().unwrap().clone();
        epoch.park_io(running, pending);
        epoch.stop();
        let done = epoch.drain();
        assert!(signal.upgrade().is_none());
        assert!(done[0]
            .io
            .retry()
            .unwrap()
            .flock
            .as_ref()
            .unwrap()
            .same_owner(&request));
        assert_eq!(done[0].io.retry().unwrap().args, args);
        vfs.flock(b, 8).unwrap(); // Old callback cannot resurrect this stopped epoch.
        assert!(epoch.take(0).is_none());
        assert_eq!(request.try_lock(), Ok(()));
        files.finish();
    }

    #[test]
    fn io_wake_before_park_and_stop_preserve_pending_call_and_release_subscriptions() {
        let mut vfs = trames_vfs::Vfs::default();
        let [read, write] = vfs.pipe(0).unwrap();
        let direct = trames_linux::DirectSyscalls::new(vfs.direct_descriptors());
        let epoch = Epoch::new(Arc::new(Control::new(100)));
        epoch.add(job(1, &epoch));
        let mut running = epoch.take(0).unwrap();
        let args = [read as u64, 0x1000, 1, 0, 0, 0];
        let attempt = direct
            .start(
                63,
                args,
                running.work.memory.as_deref_mut().unwrap(),
                1,
                &epoch.io_target,
                None,
            )
            .unwrap();
        let trames_linux::IoAttempt::Blocked(pending) = attempt else {
            panic!("expected wait");
        };
        // Wake while the task is running and has not yet entered parked.
        vfs.write(write, b"x").unwrap();
        assert!(pending.signal.ready());
        epoch.park_io(running, pending);
        let mut running = epoch.take(0).unwrap();
        assert_eq!(running.stats.resumes, 1);
        let pending = running.io.take_wait().unwrap();
        assert!(matches!(
            direct.resume(pending, running.work.memory.as_deref_mut().unwrap()),
            trames_linux::IoAttempt::Complete(Ok(1))
        ));
        let attempt = direct
            .start(
                63,
                args,
                running.work.memory.as_deref_mut().unwrap(),
                1,
                &epoch.io_target,
                None,
            )
            .unwrap();
        let trames_linux::IoAttempt::Blocked(pending) = attempt else {
            panic!("expected wait");
        };
        let signal = Arc::downgrade(&pending.signal);
        epoch.park_io(running, pending);
        epoch.stop();
        let done = epoch.drain();
        assert_eq!(done[0].io.retry().unwrap().args, args);
        assert!(signal.upgrade().is_none());
        // Old callbacks cannot resurrect a stopped cohort or retain a View.
        vfs.write(write, b"y").unwrap();
        assert!(epoch.take(0).is_none());
    }
    #[test]
    fn futex_broadcast_resumes_parked_and_not_yet_parked_jobs_exactly_once() {
        let table = crate::futex::Futexes::default();
        let epoch = Epoch::new(Arc::new(Control::new(100)));
        let target: alloc::sync::Weak<dyn crate::futex::Wake> = Arc::downgrade(&epoch) as _;
        let key = (0, 1, 0x1000);
        for pid in 1..=20 {
            epoch.add(job(pid, &epoch));
        }
        for _ in 0..19 {
            let running = epoch.take(0).unwrap();
            let wait = table
                .wait_target(key, running.work.pid, 1, Some(target.clone()), || {
                    Ok::<_, ()>(())
                })
                .unwrap();
            epoch.park(
                running,
                Some(WaitState::Futex {
                    wait,
                    deadline: None,
                }),
            );
        }
        let running = epoch.take(0).unwrap();
        let wait = table
            .wait_target(key, running.work.pid, 1, Some(target), || Ok::<_, ()>(()))
            .unwrap();
        assert_eq!(table.wake(key, u32::MAX, u32::MAX), 20);
        assert_eq!(epoch.queues.lock().ready.len(), 19);
        epoch.park(
            running,
            Some(WaitState::Futex {
                wait,
                deadline: None,
            }),
        );
        assert_eq!(epoch.queues.lock().ready.len(), 20);
        let mut resumed = alloc::collections::BTreeSet::new();
        for _ in 0..20 {
            let running = epoch.take(0).unwrap();
            assert_eq!(running.stats.resumes, 1);
            assert!(resumed.insert(running.work.pid));
            assert!(running.waiting.is_none());
            epoch.park(
                running,
                Some(WaitState::Sleep {
                    deadline: Instant::now() + Duration::from_secs(3600),
                    remaining: 0,
                }),
            );
        }
        assert_eq!(resumed.len(), 20);
        assert_eq!(table.wake(key, u32::MAX, u32::MAX), 0);
        let mut unbound = Vec::new();
        table.take_ready(&mut unbound);
        assert!(unbound.is_empty());
        epoch.stop();
        assert_eq!(epoch.drain().len(), 20);
    }
    #[test]
    fn futex_broadcast_hands_foreign_and_stopped_owner_tickets_to_original_ready_hub() {
        for stopped in [false, true] {
            let table = crate::futex::Futexes::default();
            let epoch = Epoch::new(Arc::new(Control::new(100)));
            epoch.add(job(1, &epoch));
            let running = epoch.take(0).unwrap();
            let target: alloc::sync::Weak<dyn crate::futex::Wake> = Arc::downgrade(&epoch) as _;
            let key = (0, 1, 0x1000);
            let wait = table
                .wait_target(key, 1, 1, Some(target.clone()), || Ok::<_, ()>(()))
                .unwrap();
            let foreign = table
                .wait_target(key, 99, 1, Some(target), || Ok::<_, ()>(()))
                .unwrap();
            epoch.park(
                running,
                Some(WaitState::Futex {
                    wait,
                    deadline: None,
                }),
            );
            if stopped {
                epoch.stop();
            }
            assert_eq!(table.wake(key, u32::MAX, u32::MAX), 2);
            assert_eq!(epoch.queues.lock().ready.len(), usize::from(!stopped));
            let mut unbound = Vec::new();
            table.take_ready(&mut unbound);
            assert_eq!(
                unbound.iter().map(|ticket| ticket.pid).collect::<Vec<_>>(),
                if stopped { vec![1, 99] } else { vec![99] }
            );
            assert!(foreign.woken());
            assert_eq!(table.wake(key, u32::MAX, u32::MAX), 0);
            epoch.stop();
            assert_eq!(epoch.drain().len(), 1);
        }
    }
    #[test]
    fn local_winner_reuses_the_owner_and_a_late_callback_cannot_wake_the_next_wait() {
        let table = crate::futex::Futexes::default();
        let epoch = Epoch::new(Arc::new(Control::new(1000)));
        let key = (0, 1, 0x1000);
        let initial = job(1, &epoch);
        let ptr = core::ptr::from_ref(&*initial);
        epoch.add(initial);
        let mut running = epoch.take(0).unwrap();
        for count in 1..=128 {
            let wait = table
                .wait_target(key, 1, 1, Some(epoch.futex_target()), || Ok::<_, ()>(()))
                .unwrap();
            let ticket = wait.ticket.clone();
            let mut exits = ExitRequests::default();
            let mut candidate = None;
            let mut q = epoch.return_task(
                running,
                Some(WaitState::Futex {
                    wait,
                    deadline: None,
                }),
                &mut exits,
                &mut candidate,
            );
            assert!(Arc::ptr_eq(&candidate.unwrap(), &ticket));
            let delayed = table.kernel().wake_regular(key, 1, 1).unwrap();
            running = epoch.select_return(&mut q, 0, &ticket, &mut exits).unwrap();
            assert_eq!(core::ptr::from_ref(&*running), ptr);
            assert!(running.waiting.is_none());
            assert_eq!((running.stats.waits, running.stats.resumes), (count, count));
            assert_eq!((q.running_slots, q.running), (1, 1));
            assert!(q.ready.is_empty() && q.parked.get(&1).is_none());
            assert!(epoch
                .select_return(&mut q, 0, &ticket, &mut exits)
                .is_none());
            drop(q);
            dispatch_exits(exits);
            let next = table
                .wait_target(key, 1, 1, Some(epoch.futex_target()), || Ok::<_, ()>(()))
                .unwrap();
            assert_eq!(table.publish(delayed).woken, 1);
            assert!(!next.woken());
            next.cancel();
        }
        epoch.park(running, None);
        epoch.stop();
        assert_eq!(epoch.drain().len(), 1);
        assert!(table.kernel().is_empty());
    }

    #[test]
    fn local_winner_respects_competition_affinity_pause_and_shutdown() {
        for condition in ["competitor", "migrate", "pause", "stop"] {
            let table = crate::futex::Futexes::default();
            let epoch = Epoch::new(Arc::new(Control::new(1000)));
            let key = (0, 1, 0x1000);
            epoch.add(job(1, &epoch));
            let mut current = epoch.take(0).unwrap();
            match condition {
                "competitor" => epoch.add(job(2, &epoch)),
                "migrate" => current.affinity = 2,
                "pause" => epoch.pause_host(true),
                _ => epoch.stop(),
            }
            let wait = table
                .wait_target(key, 1, 1, Some(epoch.futex_target()), || Ok::<_, ()>(()))
                .unwrap();
            let ticket = wait.ticket.clone();
            epoch.park(
                current,
                Some(WaitState::Futex {
                    wait,
                    deadline: None,
                }),
            );
            let delayed = table.kernel().wake_regular(key, 1, 1).unwrap();
            let mut exits = ExitRequests::default();
            let mut q = epoch.queues.lock();
            assert!(epoch
                .select_return(&mut q, 0, &ticket, &mut exits)
                .is_none());
            assert_eq!(q.running, 0);
            assert_eq!(q.ready.len(), if condition == "competitor" { 2 } else { 1 });
            drop(q);
            dispatch_exits(exits);
            assert_eq!(table.publish(delayed).woken, 1);
            if condition == "pause" {
                epoch.pause_host(false);
            }
            if condition != "stop" {
                let slot = usize::from(condition == "migrate");
                let next = epoch.take(slot).unwrap();
                assert_eq!(next.work.pid, if condition == "competitor" { 2 } else { 1 });
                assert_eq!(next.stats.worker, slot);
                epoch.park(next, None);
                epoch.stop();
            }
            assert_eq!(
                epoch.drain().len(),
                if condition == "competitor" { 2 } else { 1 }
            );
            assert!(table.kernel().is_empty());
        }
    }

    #[test]
    fn returning_worker_claims_the_next_owner_without_losing_waits_or_shutdown() {
        let table = crate::futex::Futexes::default();
        let epoch = Epoch::new(Arc::new(Control::new(1000)));
        let key = (0, 1, 0x1000);
        let mut engine = Default::default();
        let first = job(1, &epoch);
        let original = core::ptr::from_ref(&*first);
        epoch.add(first);
        epoch.add(job(2, &epoch));
        let mut running = epoch.take_turn(0, &mut engine, None).unwrap();
        for i in 0..128 {
            assert_eq!(running.work.pid, 1);
            assert_eq!(core::ptr::from_ref(&*running), original);
            let wait = table
                .wait_target(key, 1, 1, Some(epoch.futex_target()), || Ok::<_, ()>(()))
                .unwrap();
            let waiting = WaitState::Futex {
                wait,
                deadline: None,
            };
            let peer = epoch
                .take_turn(0, &mut engine, Some((running, Some(waiting))))
                .unwrap();
            assert_eq!(peer.work.pid, 2);
            assert_eq!(table.wake(key, 1, 1), 1);
            running = epoch.take_turn(0, &mut engine, Some((peer, None))).unwrap();
            assert!(running.waiting.is_none());
            assert_eq!(running.stats.resumes, i + 1);
            let q = epoch.queues.lock();
            assert_eq!((q.running_slots, q.running, q.ready.len()), (1, 1, 1));
        }
        epoch.stop();
        assert!(epoch
            .take_turn(0, &mut engine, Some((running, None)))
            .is_none());
        assert_eq!(epoch.drain().len(), 2);
        assert!(table.kernel().is_empty());
    }
    #[test]
    fn futex_selection_before_yield_finishes_inline_and_late_delivery_is_harmless() {
        for vector in [false, true] {
            let table = crate::futex::Futexes::default();
            let epoch = Epoch::new(Arc::new(Control::new(100)));
            epoch.add(job(1, &epoch));
            let running = epoch.take(0).unwrap();
            let keys = [(0, 1, 0x1000), (0, 1, 0x2004)];
            let target = Some(epoch.futex_target());
            let wait = if vector {
                table.wait_vector(&keys, 1, target, || Ok::<_, ()>(()))
            } else {
                table.wait_target(keys[0], 1, 1, target, || Ok::<_, ()>(()))
            }
            .unwrap();
            let original = Arc::downgrade(&wait);
            let first = WaitState::Futex {
                wait,
                deadline: Some(Instant::now().into()),
            };
            let pending = first.finish_if_woken().expect_err("not selected");
            let index = usize::from(vector);
            let delivery = table.kernel().wake_regular(keys[index], 1, 1).unwrap();
            // No scheduler callback yet. Even an expired deadline cannot
            // replace this winner. The running CPU has no reason to yield.
            assert_eq!(pending.finish_if_woken().ok(), Some(index as u64));
            assert!(original.upgrade().is_none());
            assert!(table.kernel().is_empty());
            assert!(epoch.queues.lock().ready.is_empty());
            let wait = table
                .wait_target(
                    keys[0],
                    1,
                    1,
                    Some(epoch.futex_target()),
                    || Ok::<_, ()>(()),
                )
                .unwrap();
            epoch.park(
                running,
                Some(WaitState::Futex {
                    wait,
                    deadline: None,
                }),
            );
            assert_eq!(table.publish(delivery).woken, 1);
            assert!(epoch.queues.lock().ready.is_empty());
            assert_eq!(table.wake(keys[0], 1, 1), 1);
            let resumed = epoch.take(0).unwrap();
            assert_eq!((resumed.stats.waits, resumed.stats.resumes), (1, 1));
            assert!(resumed.waiting.is_none());
            assert!(table.kernel().is_empty());
            epoch.park(resumed, None);
            epoch.stop();
            assert_eq!(epoch.drain().len(), 1);
        }
    }
    #[test]
    fn futex_handoff_keeps_one_job_and_exit_retires_before_cpu_collection() {
        let table = crate::futex::Futexes::default();
        let epoch = Epoch::new(Arc::new(Control::new(100)));
        let key = (0, 1, 0x1000);
        let mut task = job(1, &epoch);
        task.affinity = 3;
        let original = core::ptr::from_ref(&*task);
        epoch.add(task);
        for slot in [0, 1, 0, 1] {
            let running = epoch.take(slot).unwrap();
            assert_eq!(core::ptr::from_ref(&*running), original);
            assert!(running.waiting.is_none());
            let wait = table
                .wait_target(key, 1, 1, Some(epoch.futex_target()), || Ok::<_, ()>(()))
                .unwrap();
            epoch.park(
                running,
                Some(WaitState::Futex {
                    wait,
                    deadline: None,
                }),
            );
            assert_eq!(table.wake(key, 1, 1), 1);
        }
        let mut running = epoch.take(0).unwrap();
        assert_eq!(running.stats.resumes, 4);
        let retained = table.wait(key, 1, 1, || Ok::<_, ()>(())).unwrap();
        running.waiting = Some(WaitState::Futex {
            wait: retained.clone(),
            deadline: None,
        });
        let done = running.finish_retired(
            Some(SliceOutcome::Yield { instructions: 0 }),
            0,
            crate::worker_syscalls::Exit {
                status: 9,
                groups: Vec::new(),
            },
        );
        assert!(done.waiting.is_none());
        assert_eq!(table.wake(key, 1, 1), 0);
        assert!(table.kernel().is_empty());
        epoch.finish(done);
        assert_eq!(epoch.drain().len(), 1);
    }

    #[test]
    fn wake_before_park_is_retained_and_cancellation_drops_blocked_leases() {
        let table = crate::futex::Futexes::default();
        let epoch = Epoch::new(Arc::new(Control::new(100)));
        epoch.add(job(1, &epoch));
        let running = epoch.take(0).unwrap();
        let wait = table
            .wait_target(
                (0, 1, 0x1000),
                1,
                1,
                Some({
                    let target = Arc::downgrade(&epoch);
                    let target: alloc::sync::Weak<dyn crate::futex::Wake> = target;
                    target
                }),
                || Ok::<_, ()>(()),
            )
            .unwrap();
        assert_eq!(table.wake((0, 1, 0x1000), 1, 1), 1);
        assert!(!epoch.control.stopped());
        epoch.park(
            running,
            Some(WaitState::Futex {
                wait,
                deadline: None,
            }),
        );
        let running = epoch.take(0).unwrap();
        assert_eq!(running.stats.resumes, 1);
        let wait = table
            .wait_target(
                (0, 1, 0x1000),
                1,
                1,
                Some({
                    let target = Arc::downgrade(&epoch);
                    let target: alloc::sync::Weak<dyn crate::futex::Wake> = target;
                    target
                }),
                || Ok::<_, ()>(()),
            )
            .unwrap();
        epoch.park(
            running,
            Some(WaitState::Futex {
                wait,
                deadline: None,
            }),
        );
        epoch.stop();
        let drained = epoch.drain();
        assert_eq!(drained.len(), 1);
        assert!(drained[0].waiting.is_some());
        drop(drained);
        assert_eq!(table.wake((0, 1, 0x1000), 1, 1), 0);
    }
    #[test]
    fn sleep_releases_its_slot_and_retains_deadline_and_remaining_on_stop() {
        let epoch = Epoch::new(Arc::new(Control::new(100)));
        let deadline = Instant::now() + Duration::from_millis(2);
        let mut sleeper = job(1, &epoch);
        sleeper.waiting = Some(WaitState::Sleep {
            deadline,
            remaining: 0x1080,
        });
        epoch.add(sleeper);
        epoch.add(job(2, &epoch));
        let peer = epoch.take(0).unwrap();
        assert_eq!(peer.work.pid, 2);
        epoch.park(
            peer,
            Some(WaitState::Sleep {
                deadline: deadline + Duration::from_secs(3600),
                remaining: 0,
            }),
        );
        let sleeper = epoch.take(0).unwrap();
        assert!(Instant::now() >= deadline);
        assert_eq!(
            sleeper.work.cpu.x(0),
            0,
            "sleep expiry is success, not ETIMEDOUT"
        );
        assert!(sleeper.waiting.is_none());
        epoch.park(
            sleeper,
            Some(WaitState::Sleep {
                deadline,
                remaining: 0x1080,
            }),
        );
        epoch.stop();
        let done = epoch.drain();
        assert!(done.iter().any(|d| matches!(d.waiting, Some(WaitState::Sleep { deadline: d, remaining: 0x1080 }) if d == deadline)));
    }

    #[test]
    fn futex_timeout_and_vector_wake_retire_other_keys_after_queue_unlock() {
        for woken in [false, true] {
            let table = crate::futex::Futexes::default();
            let epoch = Epoch::new(Arc::new(Control::new(100)));
            let keys = [(0, 1, 0x1000), (0, 1, 0x1004)];
            let wait = table
                .wait_vector(&keys, 1, None, || Ok::<_, ()>(()))
                .unwrap();
            let original = Arc::downgrade(&wait);
            let mut task = job(1, &epoch);
            task.waiting = Some(WaitState::Futex {
                wait,
                deadline: Some(Instant::now().into()),
            });
            if woken {
                assert_eq!(table.wake(keys[1], 1, 1), 1);
            }
            let guard = epoch.queues.lock();
            let mut exits = ExitRequests::default();
            if woken {
                task.finish_wake(&mut exits);
            } else {
                task.review_deadline(Instant::now, &mut exits);
            }
            assert!(task.waiting.is_none());
            assert!(
                original.upgrade().is_some(),
                "retired under run queue guard"
            );
            assert_eq!(exits.len(), 1);
            drop(guard);
            dispatch_exits(exits);
            assert!(original.upgrade().is_none());
            assert!(table.kernel().is_empty());
        }
    }
    #[test]
    fn expired_wait_resumes_on_eligible_cpu_without_a_coordinator() {
        let table = crate::futex::Futexes::default();
        let epoch = Epoch::new(Arc::new(Control::new(100)));
        let wait = table
            .wait((0, 1, 0x1000), 1, 1, || Ok::<_, ()>(()))
            .unwrap();
        let mut task = job(1, &epoch);
        task.affinity = 2;
        task.waiting = Some(WaitState::Futex {
            wait,
            deadline: Some((Instant::now() + Duration::from_millis(1)).into()),
        });
        epoch.add(task);
        // A worker sleeps until the actual deadline; no polling retry loop.
        let task = epoch.take(1).unwrap();
        assert_eq!(task.work.cpu.x(0), 0u64.wrapping_sub(110));
        assert_eq!(task.stats.resumes, 1);
        assert_eq!(task.stats.worker, 1);
        epoch.finish(task.finish(Some(SliceOutcome::Yield { instructions: 0 }), 0));
        assert_eq!(epoch.drain().len(), 1);
        assert_eq!(table.wake((0, 1, 0x1000), 1, 1), 0);
    }
    #[test]
    fn initial_assignment_keeps_a_flexible_task_out_of_a_pinned_tasks_slot() {
        let epoch = Epoch::new(Arc::new(Control::new(100)));
        let mut flexible = job(1, &epoch);
        flexible.affinity = 3;
        epoch.add(flexible);
        epoch.add(job(2, &epoch));
        epoch.assign(&[(1, 1), (2, 0)]);
        let pinned = epoch.take(0).unwrap();
        let flexible = epoch.take(1).unwrap();
        assert_eq!(pinned.work.pid, 2);
        assert_eq!(flexible.work.pid, 1);
        epoch.finish(pinned.finish(Some(SliceOutcome::Yield { instructions: 0 }), 0));
        epoch.finish(flexible.finish(Some(SliceOutcome::Yield { instructions: 0 }), 0));
        assert_eq!(epoch.drain().len(), 2);
    }
    #[test]
    fn stop_notifies_an_idle_worker_and_returns_every_view() {
        let epoch = Epoch::new(Arc::new(Control::new(100)));
        let table = crate::futex::Futexes::default();
        let mut task = job(1, &epoch);
        task.waiting = Some(WaitState::Futex {
            wait: table
                .wait((0, 1, 0x1000), 1, 1, || Ok::<_, ()>(()))
                .unwrap(),
            deadline: Some((Instant::now() + Duration::from_secs(3600)).into()),
        });
        epoch.add(task);
        let peer = epoch.clone();
        let thread = std::thread::spawn(move || assert!(peer.take(0).is_none()));
        epoch.stop();
        thread.join().unwrap();
        assert_eq!(epoch.drain().len(), 1);
    }
    #[test]
    fn restored_checkpoint_parks_software_mapping_views_for_blocked_peers() {
        let epoch = Epoch::new(Arc::new(Control::new(100)));
        let base = 0x1000_0000;
        let mut memory = Memory::default();
        memory.map(base, 2 * 1024 * 1024, Permissions::RW).unwrap();
        memory.prepare_interpreter_mappings().unwrap();
        let mut registry = trames_memory::parallel::Registry::default();
        let make = |pid, view, waiting| {
            Job::new(
                Work {
                    task: None,
                    audio: None,
                    gpu: None,
                    pid,
                    cpu: trames_cpu::Cpu::default().into(),
                    memory: Some(Box::new(view)),
                    control: epoch.control.clone(),
                    trace: Default::default(),
                    syscalls: None,
                },
                u64::MAX,
                0,
                waiting,
            )
        };
        let table = crate::futex::Futexes::default();
        let wait = WaitState::Futex {
            wait: table
                .wait((0, 2, 0x1000), 1, 1, || Ok::<_, ()>(()))
                .unwrap(),
            deadline: Some((Instant::now() + Duration::from_secs(3600)).into()),
        };
        let v1 = memory.parallel_view(&mut registry).unwrap();
        let v2 = v1.clone();
        epoch.add(make(1, v1, None));
        epoch.add(make(2, v2, Some(wait)));
        let running = epoch.take(0).unwrap();
        assert_eq!(running.work.pid, 1);
        epoch.checkpoint(running, SliceOutcome::Syscall { instructions: 0 });
        let mut checkpoint = epoch.take_checkpoint().expect("shared domain checkpoint");
        assert_eq!(checkpoint.jobs.len(), 2);
        // Simulate checkpoint view replacement (freshly registered, unparked Views).
        for j in &mut checkpoint.jobs {
            drop(j.work.memory.take());
        }
        assert!(memory.tasks_idle());
        let fresh1 = memory.parallel_view(&mut registry).unwrap();
        let fresh2 = fresh1.clone();
        let mut views = vec![fresh1, fresh2];
        for j in &mut checkpoint.jobs {
            j.work.memory = Some(Box::new(views.pop().unwrap()));
        }
        epoch.restore_checkpoint(checkpoint, true);
        let mut resumed = epoch.take(0).unwrap();
        assert_eq!(resumed.work.pid, 1);
        let view = resumed.work.memory.as_deref_mut().unwrap();
        view.refresh_mappings();
        memory
            .edit_anonymous_live(
                base,
                PAGE_SIZE,
                trames_memory::AnonymousEdit::Protect(Permissions::R),
            )
            .unwrap()
            .unwrap();
        // Must return immediately without deadlocking on parked peer PID 2.
        view.finish_mapping_edit();
        epoch.finish(resumed.finish(Some(SliceOutcome::Yield { instructions: 0 }), 0));
        epoch.stop();
        assert_eq!(epoch.drain().len(), 2);
    }
}

#[cfg(all(test, trames_interpreter_conformance))]
#[path = "run_queue_completion_tests.rs"]
mod completion_tests;
