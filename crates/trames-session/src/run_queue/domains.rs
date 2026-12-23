// SPDX-License-Identifier: GPL-3.0-or-later
//! VM quiescence owns jobs, never their guest bytes. Closing admission
//! fences independent CPU claims before the controller collects the queues.
// Jobs retain their allocation through queues and VM checkpoints.
// Moving only Box pointers also avoids copying CPUs and translation caches.
#![allow(clippy::vec_box)]
use super::mm_pause::Paused;
use super::*;
use crate::workers::Sender;
use core::sync::atomic::{AtomicBool, AtomicUsize};
use trames_kernel::execution::{
    checkpoint::{Publication, Ready},
    dependencies::Dependencies,
};
use trames_shared::{
    collections::CatalogMap,
    state::{Catalog, Slot},
};

pub(crate) struct Domain<M> {
    pub id: u64,
    // The low bit closes admission. The rest counts CPUs executing this
    // mm, including hardware rendezvous until the original slot returns.
    // Admission and pause must be one decision when idle CPUs wake without
    // holding the control lock. It does not count sleeping tasks.
    admissions: AtomicUsize,
    // Published under the queue lock. A sleeper reaches its own domain
    // directly without looking up a task body or searching for a peer.
    access: Slot<Option<trames_memory::PublishedAccess>>,
    memory_pause: AtomicBool,
    host_pause: Arc<AtomicBool>,
    // The directory changes only when a CPU first executes this mm. Control
    // observers pin a version before acting on its independent slots.
    interrupts: Catalog<CatalogMap<usize, Arc<ExecutionSlot<M>>>>,
    membarrier_registered: Option<Arc<core::sync::atomic::AtomicU32>>,
}
type Active<M> = trames_kernel::execution::Lease<
    Arc<dyn trames_engine::ExecutionInterrupt>,
    Paused<M>,
    Arc<trames_vfs::Readiness>,
>;

type ExecutionSlot<M> = Slot<Option<Active<M>>>;
type BoundSlot<M> = (Weak<Domain<M>>, usize, Arc<ExecutionSlot<M>>);
type Restored<C> = (
    Vec<Box<Job<C>>>,
    Vec<Arc<Paused<crate::profile::MemoryAccess<C>>>>,
);

/// The worker owns one cache entry. An empty execution slot has no target,
/// task, mapping or pending flag. A Weak pins the identity, not the mm.
pub(crate) struct CpuBinding<M>(Option<BoundSlot<M>>);

impl<M> Default for CpuBinding<M> {
    fn default() -> Self {
        Self(None)
    }
}
impl<M> CpuBinding<M> {
    fn resolve(&mut self, domain: &Arc<Domain<M>>, slot: usize) -> Arc<ExecutionSlot<M>> {
        if let Some((mm, cpu, current)) = &self.0 {
            if *cpu == slot && core::ptr::eq(mm.as_ptr(), Arc::as_ptr(domain)) {
                return current.clone();
            }
        }
        let current = domain.slot(slot);
        self.0 = Some((Arc::downgrade(domain), slot, current.clone()));
        current
    }
}

/// Only this CPU and a real observer of the mm can change the lease. No
/// slot guard crosses execution or a task transition. Retirement, including
/// the final barrier completion, is outside both slot and directory locks.
pub(crate) struct ExecutionGuard<M> {
    domain: Arc<Domain<M>>,
    slot: Arc<ExecutionSlot<M>>,
    pending: Arc<AtomicBool>,
}
impl<M> Drop for ExecutionGuard<M> {
    fn drop(&mut self) {
        let active = self.slot.take().expect("original execution lease");
        active.retire();
    }
}
impl<M> ExecutionGuard<M> {
    pub fn pending(&self) -> bool {
        self.pending.load(Ordering::Relaxed)
    }
    pub fn bind_interrupt(&self, interrupt: Arc<dyn trames_engine::ExecutionInterrupt>) -> bool {
        let (previous, ready) = self.slot.with(|active| {
            active
                .as_mut()
                .expect("original execution lease")
                .bind(interrupt, self.domain.paused())
        });
        drop(previous);
        ready
    }
}
impl<M> Domain<M> {
    fn lookup(&self, cpu: usize) -> Option<Arc<ExecutionSlot<M>>> {
        self.interrupts
            .inspect(|directory| directory.get(&cpu).cloned())
    }

    fn slot(&self, cpu: usize) -> Arc<ExecutionSlot<M>> {
        if let Some(slot) = self.lookup(cpu) {
            return slot;
        }
        let candidate = Arc::new(ExecutionSlot::new(None));
        self.interrupts.edit(|directory| {
            if let Some(existing) = directory.get(&cpu) {
                return existing.clone();
            }
            directory.insert(cpu, candidate.clone());
            candidate.clone()
        })
    }

    #[cfg(all(test, trames_interpreter_conformance))]
    fn bind_interrupt(
        self: &Arc<Self>,
        slot: usize,
        interrupt: Arc<dyn trames_engine::ExecutionInterrupt>,
    ) -> Option<ExecutionGuard<M>> {
        let guard = self.enter(slot, Arc::new(AtomicBool::new(false)))?;
        guard.bind_interrupt(interrupt).then_some(guard)
    }
    #[cfg(test)]
    pub fn enter(
        self: &Arc<Self>,
        slot: usize,
        pending: Arc<AtomicBool>,
    ) -> Option<ExecutionGuard<M>> {
        self.enter_inner(self.slot(slot), pending, false, None)
    }
    pub fn enter_with_interrupt(
        self: &Arc<Self>,
        cache: &mut CpuBinding<M>,
        slot: usize,
        pending: Arc<AtomicBool>,
        interrupt: Option<Arc<dyn trames_engine::ExecutionInterrupt>>,
    ) -> Option<ExecutionGuard<M>> {
        self.enter_inner(cache.resolve(self, slot), pending, false, interrupt)
    }
    pub fn enter_scoped(self: &Arc<Self>, slot: usize) -> ExecutionGuard<M> {
        self.enter_inner(
            self.slot(slot),
            Arc::new(AtomicBool::new(false)),
            true,
            None,
        )
        .expect("owned mapping execution")
    }
    fn enter_inner(
        self: &Arc<Self>,
        slot: Arc<ExecutionSlot<M>>,
        pending: Arc<AtomicBool>,
        scoped: bool,
        interrupt: Option<Arc<dyn trames_engine::ExecutionInterrupt>>,
    ) -> Option<ExecutionGuard<M>> {
        // The pause bit is set before visiting slots. The visitor will
        // either see this lease or release this lock before we check it.
        // First publication and the observer's snapshot are ordered by
        // the catalog gate. A slot absent from the snapshot sees the pause.
        let mut target = interrupt;
        let mut rejected = None;
        slot.with(|active| {
            let paused = self.paused();
            let host_paused = self.host_pause.load(Ordering::Relaxed);
            let mut lease = Active::enter(&pending, scoped, paused, host_paused)?;
            if let Some(interrupt) = target.take() {
                let (previous, ready) = lease.bind(interrupt, paused);
                debug_assert!(previous.is_none());
                if !ready {
                    rejected = Some(lease);
                    return None;
                }
            }
            assert!(active.is_none(), "one running job per worker");
            *active = Some(lease);
            Some(())
        })?;
        Some(ExecutionGuard {
            domain: self.clone(),
            slot,
            pending,
        })
    }
    pub fn barrier(&self, request: &crate::barrier::Dispatch, caller: usize) {
        let mut exits = ExitRequests::default();
        self.interrupts.with_snapshot(|directory| {
            for (&slot, cell) in directory.iter() {
                let mut participant = request.participant(slot, caller);
                let target =
                    cell.with(|active| active.as_mut()?.barrier(&mut participant).cloned());
                if let Some(interrupt) = target {
                    exits.append(ExecutionRequest::Control(interrupt));
                }
            }
        });
        dispatch_exits(exits);
    }
    fn pause(&self, exits: &mut ExitRequests) {
        self.admissions.fetch_or(1, Ordering::AcqRel);
        self.interrupt(exits);
    }
    pub fn interrupted(&self) -> bool {
        self.paused() || self.host_pause.load(Ordering::Relaxed)
    }
    fn interrupt(&self, exits: &mut ExitRequests) {
        self.memory_pause.store(false, Ordering::Relaxed);
        // A CPU published before pause is kicked, including a not-yet-entered
        // CPU (the backend must latch the request). A later binder cannot enter.
        self.interrupts.with_snapshot(|directory| {
            for cell in directory.values() {
                if let Some((target, parked)) = cell.with(|active| {
                    let (target, parked) = active.as_ref()?.interrupt();
                    Some((target.cloned(), parked.cloned()))
                }) {
                    if let Some(parked) = parked {
                        parked.abort();
                    }
                    if let Some(interrupt) = target {
                        exits.append(ExecutionRequest::Control(interrupt));
                    }
                }
            }
        });
    }
    pub fn paused(&self) -> bool {
        self.admissions.load(Ordering::Relaxed) & 1 != 0
    }
    fn reopen(&self) {
        self.admissions.fetch_and(!1, Ordering::Release);
    }
    pub(super) fn running(&self) -> usize {
        self.admissions.load(Ordering::Acquire) >> 1
    }
    pub(super) fn admit_local(&self) -> bool {
        // No retry under contention. If a pause or another CPU changes the
        // word, the owner returns to coordinated selection without a job.
        let count = self.admissions.load(Ordering::Relaxed);
        count & 1 == 0
            && self
                .admissions
                .compare_exchange(count, count + 2, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
    }
    pub(super) fn release_cpu(&self) {
        let previous = self.admissions.fetch_sub(2, Ordering::Release);
        debug_assert!(previous >= 2);
    }
    pub fn memory_pause_requested(&self) -> bool {
        self.memory_pause.load(Ordering::Relaxed)
    }
    fn pause_mappings<C: Cpu>(&self, exits: &mut ExitRequests) {
        self.memory_pause.store(true, Ordering::Relaxed);
        self.admissions.fetch_or(1, Ordering::AcqRel);
        self.interrupts.with_snapshot(|directory| {
            for (&slot, cell) in directory.iter() {
                // Empty slots need neither an IPI nor a deferred interrupt.
                let Some(target) =
                    cell.with(|active| active.as_ref().map(|active| active.interrupt().0.cloned()))
                else {
                    continue;
                };
                if let Some(interrupt) = target {
                    exits.append(ExecutionRequest::Memory(interrupt));
                } else if let Some(send) = C::MAPPING_IPI {
                    exits.append(ExecutionRequest::MappingIpi(send, slot));
                }
            }
        });
    }
}
struct Entry<C: Cpu> {
    domain: Arc<Domain<C::Access>>,
    jobs: Vec<Box<Job<C>>>,
    parked: BTreeMap<u32, Arc<Paused<C::Access>>>,
    members: usize,
    publication: Publication,
    repeat_bytes: bool,
    // A mapping/clone scope needs the mm back, not the wait registrations.
    keep_waits: bool,
    withdrawn: Vec<Box<C::Access>>,
    mm_only: bool,
    proc_reads: bool,
    layouts: bool,
    requested: Option<Instant>,
    quiescent: Option<Instant>,
}
impl<C: Cpu> Entry<C> {
    fn quiescent(&self) -> bool {
        Self::all_returned(&self.domain, &self.parked)
    }
    fn all_returned(
        domain: &Domain<C::Access>,
        parked: &BTreeMap<u32, Arc<Paused<C::Access>>>,
    ) -> bool {
        let paused = if domain.memory_pause_requested() {
            parked
                .values()
                .filter(|p| !p.returned.load(Ordering::Relaxed) && !p.aborted())
                .count()
        } else {
            0
        };
        domain.running() == paused
    }
    // An aborted mapping rendezvous no longer accounts for a running CPU.
    // Its earlier notification may already have been consumed. Leave an
    // owned checkpoint alone, and rearm the rest for the final cold return.
    fn require_return(&mut self, ready: &mut Ready) {
        if self.domain.running() != 0 && self.publication.withdraw(ready) {
            self.quiescent = None;
        }
    }
    fn abort_memory(&mut self, ready: &mut Ready) {
        self.require_return(ready);
        self.domain.memory_pause.store(false, Ordering::Relaxed);
        for paused in self.parked.values() {
            paused.abort();
        }
    }
}
pub(super) enum MemoryRequest {
    Bytes,
    ProcReads,
    Layouts,
}

#[derive(Default)]
pub(super) struct Domains<C: Cpu> {
    pub host_pause: Arc<AtomicBool>,
    entries: BTreeMap<u64, Entry<C>>,
    dependencies: Dependencies,
    pub(super) tasks: BTreeMap<u32, u64>,
    retired: Vec<u64>,
    ready_checkpoints: Ready,
    #[cfg(all(test, trames_interpreter_conformance))]
    pub events: Option<Sender<crate::workers::Event<C>>>,
    pub source_lifecycle: bool,
}
pub(crate) struct Checkpoint<C: Cpu> {
    pub ids: BTreeSet<u64>,
    pub mm_only: bool,
    pub proc_reads: bool,
    pub layouts: bool,
    pub layout_only: bool,
    pub source_retry: bool,
    pub jobs: Vec<Box<Job<C>>>,
    pub peers: Vec<Arc<Paused<C::Access>>>,
    pub withdrawn: Vec<Box<C::Access>>,
    pub requested: Instant,
    pub quiescent: Instant,
    pub taken: Instant,
    pub(super) source_owned: bool,
    requesters: BTreeSet<u32>,
}
impl<C: Cpu> Checkpoint<C> {
    pub(crate) fn access_capabilities(&self) -> impl Iterator<Item = (u32, bool)> + '_ {
        self.jobs
            .iter()
            .map(|j| (j.work.pid, j.work.cpu.shared_raw_memory()))
            .chain(self.peers.iter().map(|p| (p.pid, p.shared_raw)))
    }

    pub(crate) fn access_members(&self) -> Vec<(u32, usize)> {
        self.jobs
            .iter()
            .map(|j| (j.work.pid, j.stats.worker))
            .chain(self.peers.iter().map(|p| (p.pid, p.slot)))
            .collect()
    }

    /// attach_tasks preserves input order and private admission only borrows
    /// views in place. Match each original actor once, even in a large mm.
    pub(crate) fn install_access(&mut self, views: Vec<(u32, usize, Box<C::Access>)>) {
        assert_eq!(views.len(), self.jobs.len() + self.peers.len());
        let mut views = views.into_iter();
        for job in &mut self.jobs {
            let (pid, slot, view) = views.next().unwrap();
            assert_eq!((pid, slot), (job.work.pid, job.stats.worker));
            job.work.memory = Some(view);
        }
        for peer in &self.peers {
            let (pid, slot, view) = views.next().unwrap();
            assert_eq!((pid, slot), (peer.pid, peer.slot));
            peer.prepare(view);
        }
    }
}

impl<C: Cpu> Domains<C> {
    pub fn barrier_domains(
        &self,
        original: u64,
        scope: crate::barrier::Scope,
    ) -> Vec<Arc<Domain<C::Access>>> {
        if matches!(scope, crate::barrier::Scope::Private) {
            return vec![self.entries[&original].domain.clone()];
        }
        self.entries
            .values()
            .filter(|entry| {
                scope.includes(
                    original,
                    entry.domain.id,
                    entry.domain.membarrier_registered.as_deref(),
                )
            })
            .map(|entry| entry.domain.clone())
            .collect()
    }
    pub fn interrupt_host_pause(&mut self, exits: &mut ExitRequests) {
        for entry in self.entries.values_mut() {
            entry.require_return(&mut self.ready_checkpoints);
            entry.domain.interrupt(exits);
        }
    }
    pub fn new(_events: Option<Sender<crate::workers::Event<C>>>) -> Self {
        Self {
            #[cfg(all(test, trames_interpreter_conformance))]
            events: _events,
            ..Self::default()
        }
    }
    pub fn register(&mut self, job: &mut Job<C>, exits: &mut ExitRequests) {
        let view = job.work.memory.as_deref().expect("cohort view");
        let id = trames_memory::CpuMemory::instruction_identity(view).0;
        let pending = view.layout_requested();
        self.register_metadata(job, id, |job| {
            job.work.memory.as_deref().unwrap().commit_domains()
        });
        if pending {
            self.request_memory(id, MemoryRequest::Layouts, exits);
        }
    }
    pub fn register_waiting(&mut self, job: &mut Job<C>, id: u64) {
        self.register_metadata(job, id, |_| BTreeSet::new());
    }
    fn register_metadata(
        &mut self,
        job: &mut Job<C>,
        id: u64,
        keys: impl FnOnce(&Job<C>) -> BTreeSet<(u8, u64)>,
    ) {
        // Only a new address space publishes dependencies. Additional
        // threads cannot overwrite a layout while its checkpoint is owned.
        let entry = self.entries.entry(id).or_insert_with(|| {
            self.dependencies.replace(id, keys(job));
            Entry::<C> {
                domain: Arc::new(Domain {
                    id,
                    admissions: AtomicUsize::new(0),
                    access: Slot::default(),
                    memory_pause: AtomicBool::new(false),
                    host_pause: self.host_pause.clone(),
                    interrupts: Catalog::default(),
                    membarrier_registered: job
                        .work
                        .syscalls
                        .as_ref()
                        .and_then(|snapshot| snapshot.membarrier_registered.clone()),
                }),
                jobs: Vec::new(),
                parked: BTreeMap::new(),
                members: 0,
                publication: Publication::default(),
                repeat_bytes: false,
                keep_waits: false,
                withdrawn: Vec::new(),
                mm_only: false,
                proc_reads: false,
                layouts: false,
                requested: None,
                quiescent: None,
            }
        });
        if !C::Access::SOFTWARE && !entry.domain.paused() {
            if let Some(view) = job.work.memory.as_deref() {
                entry.domain.access.replace(view.publish_access());
            }
        }
        entry.members += 1;
        assert!(self.tasks.insert(job.work.pid, id).is_none());
        job.domain = Some(entry.domain.clone());
    }
    pub fn retire(&mut self, pid: u32) {
        let id = self.tasks.remove(&pid).expect("returned original task");
        let entry = self.entries.get_mut(&id).unwrap();
        entry.members -= 1;
        if entry.members == 0 {
            assert_eq!(entry.domain.running(), 0);

            assert!(entry.jobs.is_empty());
            if !entry.publication.owned() {
                entry.publication.withdraw(&mut self.ready_checkpoints);
                self.dependencies.remove(id);
                self.entries.remove(&id);
                if self.source_lifecycle {
                    self.retired.push(id);
                }
            }
        }
    }
    /// An exec checkpoint owns this returned job; keep the empty owned entry
    /// until restore consumes its scope, even when its last PID was replaced.
    pub fn forget_owned(&mut self, pid: u32) {
        let id = self.tasks.remove(&pid).expect("owned original task");
        let entry = self.entries.get_mut(&id).unwrap();
        assert!(entry.publication.owned() && entry.domain.paused());
        assert_eq!(entry.domain.running(), 0);

        entry.members -= 1;
    }
    pub fn contains(&self, id: u64) -> bool {
        self.entries.contains_key(&id)
    }
    pub fn has_retired(&self) -> bool {
        !self.retired.is_empty()
    }
    pub fn has_ready_checkpoint(&self) -> bool {
        self.ready_checkpoints.any()
    }
    pub fn take_retired(&mut self) -> Vec<u64> {
        core::mem::take(&mut self.retired)
    }
    pub fn suspended(&self, id: u64) -> bool {
        self.entries
            .get(&id)
            .is_some_and(|entry| entry.domain.paused() && entry.quiescent())
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    pub fn memory_owned(&self, id: u64) -> bool {
        self.entries
            .get(&id)
            .is_none_or(|entry| entry.publication.owned() && !entry.publication.owned_by_source())
    }
    pub fn pause_bytes(&mut self, id: u64, exits: &mut ExitRequests) {
        self.pause_access(id, exits, false);
    }
    pub(super) fn pause_access(&mut self, id: u64, exits: &mut ExitRequests, keep_waits: bool) {
        let entry = self.entries.get_mut(&id).unwrap();
        entry.keep_waits = keep_waits && (!entry.domain.paused() || entry.keep_waits);
        if entry.domain.memory_pause_requested() {
            entry.abort_memory(&mut self.ready_checkpoints);
        }
        if entry.publication.owned() {
            // A request published after this executor took its work belongs to
            // a subsequent scope. Keep the pause across its eventual restore.
            entry.repeat_bytes = true;
        }
        if !entry.domain.paused() {
            entry.mm_only = true;
            entry.requested = Some(Instant::now());
            entry.quiescent = None;
            entry.domain.pause(exits);
        }
    }
    // The task chosen while looking up the original memory may have
    // returned its CPU by now. A CLONE_VM peer can still own a View and
    // itself be waiting for this work. Select the live domain under the
    // same queue lock that publishes the pause, without a second PID lookup.
    pub(super) fn request_memory(
        &mut self,
        id: u64,
        request: MemoryRequest,
        exits: &mut ExitRequests,
    ) -> bool {
        let Some(entry) = self.entries.get(&id) else {
            return false;
        };
        // An exec may keep an empty owned entry until checkpoint restore.
        // It has no actor to service new metadata work.
        if entry.members == 0 && !matches!(request, MemoryRequest::Bytes) {
            return false;
        }
        self.pause_bytes(id, exits);
        match request {
            MemoryRequest::Bytes => {}
            MemoryRequest::ProcReads => self.entries.get_mut(&id).unwrap().proc_reads = true,
            MemoryRequest::Layouts => self.entries.get_mut(&id).unwrap().layouts = true,
        }
        true
    }
    pub fn running(&mut self, pid: u32) {
        let entry = self.entry(pid);
        let previous = entry.domain.admissions.fetch_add(2, Ordering::Relaxed);
        assert_eq!(previous & 1, 0, "admission to a paused domain");
    }
    fn entry(&mut self, pid: u32) -> &mut Entry<C> {
        let id = self.tasks[&pid];
        self.entries.get_mut(&id).unwrap()
    }
    pub fn returned(&mut self, pid: u32) -> Option<Box<C::Access>> {
        let entry = self.entry(pid);
        entry.domain.release_cpu();
        let paused = entry.parked.get(&pid)?;
        assert!(
            paused.aborted(),
            "only an aborted hardware pause returns a Job"
        );
        paused.returned.store(true, Ordering::Relaxed);
        if entry.publication.owned() {
            return None;
        }
        let mut view = entry.parked.remove(&pid).unwrap().take_prepared()?;
        view.park_mappings();
        Some(view)
    }

    pub fn pause_mappings(&mut self, id: u64, exits: &mut ExitRequests) -> bool {
        let entry = self.entries.get_mut(&id).unwrap();
        if !self.dependencies.isolated(id)
            || entry.publication.owned()
            || (entry.domain.paused() && !entry.domain.memory_pause_requested())
        {
            return false;
        }
        if !entry.domain.paused() {
            entry.mm_only = true;
            entry.requested = Some(Instant::now());
            entry.quiescent = None;
            entry.keep_waits = true;
            entry.domain.pause_mappings::<C>(exits);
        }
        true
    }
    #[cfg(not(target_os = "none"))]
    pub fn pause_memory_worker(
        &mut self,
        pid: u32,
        slot: usize,
        shared_raw: bool,
        view: &mut Option<Box<C::Access>>,
    ) -> Option<Arc<Paused<C::Access>>> {
        if !self.source_lifecycle {
            return None;
        }
        let entry = self.entry(pid);
        if !entry.domain.memory_pause_requested()
            || entry.publication.owned()
            || entry.domain.host_pause.load(Ordering::Relaxed)
        {
            return None;
        }
        let cell = entry.domain.lookup(slot)?;
        let paused = Paused::new(pid, slot, shared_raw, view.take().expect("running access"));
        if !cell.with(|active| active.as_mut().is_some_and(|lease| lease.park(&paused))) {
            // A racing barrier won. The record has never been published.
            *view = Some(paused.withdraw());
            return None;
        }
        assert!(entry.parked.insert(pid, paused.clone()).is_none());
        Some(paused)
    }

    /// Called under the wait bucket after closing admission. Hardware
    /// tasks have no private translations to commit. Leave their waits
    /// indexed, and drop access outside both locks on the lifecycle worker.
    pub(super) fn capture_wait(&mut self, job: &mut Job<C>) -> bool {
        let domain = job.domain.as_ref().expect("registered parked job");
        if !domain.paused() {
            return false;
        }
        if C::Access::SOFTWARE || !self.source_lifecycle {
            return true;
        }
        let entry = self.entries.get_mut(&domain.id).unwrap();
        if entry.publication.owned() {
            return false;
        }
        if !entry.keep_waits {
            return true;
        }
        if let Some(access) = job.work.memory.take() {
            job.work.cpu.clear_exclusive();
            entry.withdrawn.push(access);
        }
        false
    }

    /// Called under the same queue lock that closes and reopens the mm.
    /// A successful upgrade is equivalent to cloning a live sibling's
    /// access, with this task's own RLIMIT_STACK. It needs no publication.
    pub(super) fn rejoin(&self, job: &mut Job<C>) -> bool {
        if C::Access::SOFTWARE || !self.source_lifecycle {
            return false;
        }
        let domain = job.domain.as_ref().expect("registered dormant mm");
        if domain.interrupted() {
            return false;
        }
        let Some(mut access) = domain.access.with(|slot| C::Access::rejoin(slot.as_ref()?)) else {
            return false;
        };
        if let Some(limits) = job.work.syscalls.as_ref().and_then(|s| s.limits.as_ref()) {
            access.bind_stack_limits(limits.limits.stack_policy());
        }
        C::bind_access(&mut access);
        job.work.memory = Some(Box::new(access));
        true
    }

    /// A wake may win while the source already owns this mm. Its task
    /// needs a fresh access before dispatch, never an old mapping or a
    /// second copy of the original wait.
    pub(super) fn admit_woken(&mut self, job: Box<Job<C>>, exits: &mut ExitRequests) {
        let id = job.domain.as_ref().expect("registered dormant mm").id;
        if C::Access::SOFTWARE || !self.source_lifecycle {
            self.pause_bytes(id, exits);
            self.hold(job);
            return;
        }
        let entry = self.entries.get_mut(&id).unwrap();
        if entry.publication.owned() {
            entry.repeat_bytes = true;
        } else if !entry.domain.paused() {
            self.pause_access(id, exits, true);
        }
        self.entries.get_mut(&id).unwrap().jobs.push(job);
    }

    pub fn hold(&mut self, job: Box<Job<C>>) {
        let entry = self.entry(job.work.pid);
        assert!(
            entry.domain.paused()
                && (!entry.publication.owned() || entry.parked.contains_key(&job.work.pid))
        );
        entry.jobs.push(job);
    }
    pub fn pause(&mut self, ids: BTreeSet<u64>, exits: &mut ExitRequests) {
        for id in self.dependencies.closure(ids) {
            let entry = self.entries.get_mut(&id).unwrap();
            entry.mm_only = false;
            entry.keep_waits = false;
            entry.abort_memory(&mut self.ready_checkpoints);
            if !entry.domain.paused() {
                entry.requested = Some(Instant::now());
                entry.quiescent = None;
                entry.domain.pause(exits);
            } else {
                entry.domain.interrupt(exits);
            }
        }
    }
    pub fn paused(&self, pid: u32) -> bool {
        self.entries[&self.tasks[&pid]].domain.paused()
    }
    pub fn all_paused(&self) -> bool {
        self.entries.values().all(|entry| entry.domain.paused())
    }
    pub fn any_paused(&self) -> bool {
        self.entries.values().any(|entry| entry.domain.paused())
    }
    pub fn abort_memory_waiters(&mut self) {
        for entry in self.entries.values_mut() {
            entry.abort_memory(&mut self.ready_checkpoints);
        }
    }
    pub fn notify_ready(&mut self) -> bool {
        let mut changed = false;
        #[cfg(all(test, trames_interpreter_conformance))]
        let mut notifications = Vec::new();
        for entry in self.entries.values_mut() {
            if entry
                .publication
                .publish_if(&mut self.ready_checkpoints, || {
                    entry.domain.paused() && Entry::<C>::all_returned(&entry.domain, &entry.parked)
                })
            {
                entry.quiescent = Some(Instant::now());
                changed = true;
                #[cfg(all(test, trames_interpreter_conformance))]
                notifications.push((entry.domain.id, entry.mm_only));
            }
        }
        #[cfg(all(test, trames_interpreter_conformance))]
        for (id, mm_only) in notifications {
            let ids = if mm_only {
                BTreeSet::from([id])
            } else {
                self.dependencies.closure(BTreeSet::from([id]))
            };
            if !self.source_group(&ids) {
                if let Some(events) = &self.events {
                    let _ = events.send(crate::workers::Event::<C>::VmReady);
                }
            }
        }
        changed
    }
    fn source_group(&self, _ids: &BTreeSet<u64>) -> bool {
        #[cfg(all(test, trames_interpreter_conformance))]
        {
            let ids = _ids;
            self.source_lifecycle
                && crate::process::lifecycle::eligible(
                    ids.iter()
                        .flat_map(|id| self.entries[id].jobs.iter().map(Box::as_ref)),
                    ids.iter().any(|id| self.entries[id].proc_reads),
                    ids.iter().all(|id| self.entries[id].mm_only),
                    false,
                    ids.iter().any(|id| self.entries[id].layouts),
                )
        }
        #[cfg(not(all(test, trames_interpreter_conformance)))]
        {
            self.source_lifecycle
        }
    }
    /// A file writer needs returned bytes, not admission to another mm's
    /// structural operation. Drain this original domain independently even
    /// when its pending mmap closure intersects an already-owned scope.
    fn take_layout(&mut self) -> Option<Checkpoint<C>> {
        let id = self.entries.iter().find_map(|(&id, entry)| {
            (entry.layouts
                && entry.domain.paused()
                && !entry.publication.owned()
                && entry.domain.running() == 0
                && entry.jobs.iter().all(|job| job.work.task.is_some()))
            .then_some(id)
        })?;
        let entry = self.entries.get_mut(&id).unwrap();
        entry.publication.claim(&mut self.ready_checkpoints, true);
        entry.layouts = false;
        let jobs = core::mem::take(&mut entry.jobs);
        let now = Instant::now();
        Some(Checkpoint {
            ids: BTreeSet::from([id]),
            mm_only: entry.mm_only,
            proc_reads: false,
            layouts: true,
            layout_only: true,
            withdrawn: core::mem::take(&mut entry.withdrawn),
            source_retry: true,
            requesters: jobs
                .iter()
                .filter(|job| job.checkpoint().is_some())
                .map(|job| job.work.pid)
                .collect(),
            jobs,
            peers: Vec::new(),
            requested: entry.requested.unwrap_or(now),
            quiescent: entry.quiescent.unwrap_or(now),
            taken: now,
            source_owned: true,
        })
    }
    pub fn take(&mut self, source: bool) -> Option<Checkpoint<C>> {
        if source && self.source_lifecycle {
            if let Some(checkpoint) = self.take_layout() {
                return Some(checkpoint);
            }
        }
        let mut seen = BTreeSet::new();
        for (&id, entry) in &self.entries {
            if !entry.domain.paused() || entry.publication.owned() || seen.contains(&id) {
                continue;
            }
            let ids = if entry.mm_only {
                BTreeSet::from([id])
            } else {
                self.dependencies.closure(BTreeSet::from([id]))
            };
            seen.extend(ids.iter().copied());
            if ids.iter().any(|id| {
                let entry = &self.entries[id];
                !entry.domain.paused() || entry.publication.owned() || !entry.quiescent()
            }) {
                continue;
            }
            if self.source_group(&ids) != source {
                continue;
            }
            let taken = Instant::now();
            let requested = ids
                .iter()
                .filter_map(|id| self.entries[id].requested)
                .min()
                .unwrap_or(taken);
            let quiescent = ids
                .iter()
                .filter_map(|id| self.entries[id].quiescent)
                .max()
                .unwrap_or(taken);
            let mut jobs = Vec::new();
            let mut peers = Vec::new();
            let mut withdrawn = Vec::new();
            for id in &ids {
                let entry = self.entries.get_mut(id).unwrap();
                entry.publication.claim(&mut self.ready_checkpoints, source);
                jobs.append(&mut entry.jobs);
                if withdrawn.is_empty() {
                    core::mem::swap(&mut withdrawn, &mut entry.withdrawn);
                } else {
                    withdrawn.append(&mut entry.withdrawn);
                }
                peers.extend(entry.parked.values().cloned());
            }
            let requesters = jobs
                .iter()
                .filter(|job| job.checkpoint().is_some())
                .map(|job| job.work.pid)
                .collect();
            return Some(Checkpoint::<C> {
                mm_only: ids.iter().all(|id| self.entries[id].mm_only),
                proc_reads: ids.iter().any(|id| self.entries[id].proc_reads),
                layouts: ids.iter().any(|id| self.entries[id].layouts),
                layout_only: false,
                withdrawn,
                source_retry: false,
                ids,
                jobs,
                peers,
                requested,
                quiescent,
                taken,
                requesters,
                source_owned: source,
            });
        }
        None
    }
    pub fn admit(
        &mut self,
        checkpoint: &mut Checkpoint<C>,
        job: Box<Job<C>>,
        exits: &mut ExitRequests,
    ) {
        let id = self.tasks[&job.work.pid];
        let entry = self.entries.get_mut(&id).unwrap();
        if checkpoint.ids.insert(id) {
            // A fork made a new mm. It has no execution or service actor yet.
            assert_eq!(entry.domain.running(), 0);

            assert!(entry.jobs.is_empty());
            entry.domain.pause(exits);
            entry
                .publication
                .claim(&mut self.ready_checkpoints, checkpoint.source_owned);
            entry.mm_only = checkpoint.mm_only;
            entry.proc_reads = checkpoint.proc_reads;
            entry.layouts = checkpoint.layouts;
            entry.requested = Some(checkpoint.requested);
            entry.quiescent = Some(checkpoint.quiescent);
        } else {
            assert!(entry.publication.owned());
        }
        checkpoint.jobs.push(job);
    }
    /// Update layout dependencies before releasing any CPU. A new alias may
    /// join another already-paused VM; merge that checkpoint before resuming.
    pub fn restore(
        &mut self,
        checkpoint: Checkpoint<C>,
        resume: bool,
        exits: &mut ExitRequests,
    ) -> Restored<C> {
        let Checkpoint::<C> {
            mut ids,
            jobs,
            peers,
            requesters,
            mm_only,
            ..
        } = checkpoint;
        let mut updated = BTreeSet::new();
        for job in jobs {
            let id = self.tasks[&job.work.pid];
            let entry = self.entries.get_mut(&id).unwrap();
            if updated.insert(id) {
                if let Some(view) = job.work.memory.as_deref() {
                    self.dependencies.replace(id, view.commit_domains());
                }
            }
            entry.jobs.push(job);
        }
        // The actual wake/drop is deferred until after the queue mutex is
        // released. A peer that already cold-returned receives its replacement
        // on that original Job; a still-returning peer recovers it in returned().
        for peer in &peers {
            let entry = self.entry(peer.pid);
            if peer.returned.load(Ordering::Relaxed) {
                if let Some(job) = entry.jobs.iter_mut().find(|j| j.work.pid == peer.pid) {
                    assert!(job.work.memory.is_none());
                    job.work.memory = peer.take_prepared();
                }
                entry.parked.remove(&peer.pid);
            }
        }
        for id in &ids {
            let entry = self.entries.get_mut(id).unwrap();
            entry.publication.release();
        }
        ids.retain(|id| {
            if self.entries[id].members != 0 {
                return true;
            }
            self.dependencies.remove(*id);
            let entry = self.entries.remove(id).unwrap();
            assert!(entry.jobs.is_empty());
            if self.source_lifecycle {
                self.retired.push(*id);
            }
            false
        });
        if !resume {
            for id in &ids {
                self.entries
                    .get_mut(id)
                    .unwrap()
                    .abort_memory(&mut self.ready_checkpoints);
            }
            return (Vec::new(), peers);
        }
        if ids.iter().any(|id| self.entries[id].repeat_bytes) {
            for id in &ids {
                let entry = self.entries.get_mut(id).unwrap();
                entry.repeat_bytes = false;
                entry.abort_memory(&mut self.ready_checkpoints);
            }
            return (Vec::new(), peers);
        }
        let closure = if mm_only && ids.iter().all(|id| self.entries[id].mm_only) {
            ids.clone()
        } else {
            self.dependencies.closure(ids.clone())
        };
        if closure
            .iter()
            .any(|id| !ids.contains(id) && self.entries[id].domain.paused())
        {
            self.pause(closure, exits);
            return (Vec::new(), peers);
        }
        for peer in &peers {
            if !peer.aborted() {
                // Only this successful handoff can retract a mapping kick.
                // Cancellation and a control upgrade require a cold return.
                let entry = self.entry(peer.pid);
                entry.parked.remove(&peer.pid);
                if let Some(cell) = entry.domain.lookup(peer.slot) {
                    cell.with(|active| {
                        if let Some(active) = active {
                            active.resume(peer, entry.domain.host_pause.load(Ordering::Relaxed));
                        }
                    });
                }
            }
        }
        let mut ready = Vec::new();
        for id in ids {
            let entry = self.entries.get_mut(&id).unwrap();
            if !C::Access::SOFTWARE {
                // Only publish after the entire checkpoint succeeded. Old
                // references must not be reused by a subsequent generation.
                let access = entry
                    .jobs
                    .iter()
                    .find_map(|j| j.work.memory.as_deref()?.publish_access());
                entry.domain.access.replace(access);
            }
            entry.domain.reopen();
            entry.domain.memory_pause.store(false, Ordering::Relaxed);
            entry.requested = None;
            entry.quiescent = None;
            entry.proc_reads = false;
            entry.layouts = false;
            ready.append(&mut entry.jobs);
        }
        // Give preempted peers their first claim before the mapping callers.
        // A caller returning directly to another VM syscall must not repeatedly
        // pause the same peers before they can resume useful guest execution.
        ready.sort_by_key(|job| requesters.contains(&job.work.pid));
        (ready, peers)
    }
    pub fn drain(&mut self, withdrawn: &mut Vec<Box<C::Access>>) -> Vec<Box<Job<C>>> {
        let mut jobs = Vec::new();
        for entry in self.entries.values_mut() {
            assert_eq!(entry.domain.running(), 0);

            assert!(
                !entry.publication.owned(),
                "coordinator still owns a VM checkpoint"
            );
            jobs.append(&mut entry.jobs);
            withdrawn.append(&mut entry.withdrawn);
        }
        jobs
    }
}

#[cfg(all(test, trames_interpreter_conformance))]
mod tests {
    fn send<R>(publish: impl FnOnce(&mut ExitRequests) -> R) -> R {
        let mut exits = ExitRequests::default();
        let result = publish(&mut exits);
        dispatch_exits(exits);
        result
    }

    use trames_cpu::Cpu;
    type Work = crate::workers::Work<Cpu>;
    type Epoch = crate::run_queue::Epoch<Cpu>;
    type Job = crate::run_queue::Job<Cpu>;

    use super::*;
    use trames_memory::{
        CpuMemory, Memory, MemoryError, PageBacking, Permissions, SharedPage, PAGE_SIZE,
    };
    use trames_vfs::Errno;

    struct Interrupt(core::sync::atomic::AtomicUsize);
    impl trames_engine::ExecutionInterrupt for Interrupt {
        fn request_exit(&self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
    fn domain(id: u64) -> Arc<Domain<crate::profile::MemoryAccess<Cpu>>> {
        Arc::new(Domain {
            id,
            membarrier_registered: None,
            admissions: AtomicUsize::new(0),
            access: Slot::default(),
            memory_pause: AtomicBool::new(false),
            host_pause: Arc::default(),
            interrupts: Catalog::default(),
        })
    }
    #[test]
    fn warm_cpu_can_enter_and_retire_while_the_directory_and_another_cpu_are_occupied() {
        let mm = domain(11);
        let mut cache = CpuBinding::default();
        let pending = Arc::new(AtomicBool::new(false));
        let first = mm
            .enter_with_interrupt(&mut cache, 65, pending.clone(), None)
            .unwrap();
        let slot = first.slot.clone();
        drop(first);
        let peer = mm.slot(1);
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let owner = mm.clone();
        let (go, start) = std::sync::mpsc::channel();
        let actor = std::thread::spawn(move || {
            start.recv().unwrap();
            for _ in 0..1024 {
                let active = owner
                    .enter_with_interrupt(&mut cache, 65, pending.clone(), None)
                    .unwrap();
                assert!(Arc::ptr_eq(&slot, &active.slot));
            }
            let _ = tx.send(());
        });
        let arrived = mm.interrupts.edit(|_| {
            peer.with(|_| {
                go.send(()).unwrap();
                rx.recv_timeout(Duration::from_secs(5))
            })
        });
        actor.join().unwrap();
        arrived.expect("warm CPU used another CPU's lock or the domain directory");
        assert_eq!(mm.interrupts.inspect(|directory| directory.len()), 2);
    }

    #[test]
    fn cached_cpu_identity_cannot_cross_migration_replacement_or_pause() {
        let mut cache = CpuBinding::default();
        let old = domain(12);
        let pending = Arc::new(AtomicBool::new(false));
        let interrupt = Arc::new(Interrupt(0.into()));
        let first = old
            .enter_with_interrupt(&mut cache, 0, pending.clone(), Some(interrupt.clone()))
            .unwrap();
        let original = first.slot.clone();
        drop(first);
        let other = old
            .enter_with_interrupt(&mut cache, 1, pending.clone(), Some(interrupt.clone()))
            .unwrap();
        assert!(!Arc::ptr_eq(&other.slot, &original));
        send(|exits| old.pause_mappings::<Cpu>(exits));
        assert!(other.pending());
        assert_eq!(interrupt.0.load(Ordering::Relaxed), 1);
        drop(other);
        assert!(old
            .enter_with_interrupt(&mut cache, 1, pending.clone(), None)
            .is_none());
        let retired = Arc::downgrade(&old);
        drop(old);
        assert!(retired.upgrade().is_none());
        let replacement = domain(12);
        let current = replacement
            .enter_with_interrupt(&mut cache, 1, pending, None)
            .unwrap();
        assert!(!current.pending());
        assert!(Arc::ptr_eq(&replacement.slot(1), &current.slot));
        assert_eq!(Arc::strong_count(&interrupt), 1);
    }

    #[test]
    fn first_or_repeated_cpu_admission_racing_a_pause_is_rejected_or_interrupted() {
        use std::sync::Barrier;
        let gate = Barrier::new(2);
        let mm = domain(13);
        let mut missed = 0;
        std::thread::scope(|threads| {
            threads.spawn(|| {
                for _ in 0..1024 {
                    gate.wait();
                    send(|exits| mm.pause(exits));
                    gate.wait();
                    gate.wait();
                    mm.reopen();
                }
            });
            let mut cache = CpuBinding::default();
            let pending = Arc::new(AtomicBool::new(false));
            for n in 0..1024 {
                gate.wait();
                let guard = mm.enter_with_interrupt(&mut cache, n / 4, pending.clone(), None);
                gate.wait();
                missed += usize::from(guard.as_ref().is_some_and(|task| !task.pending()));
                drop(guard);
                gate.wait();
            }
        });
        assert_eq!(missed, 0);
        assert_eq!(mm.interrupts.inspect(|directory| directory.len()), 256);
    }

    #[test]
    fn a_pending_barrier_returns_the_only_slot_and_keeps_its_original_view() {
        let epoch = Epoch::new(Arc::new(Control::new(10000)));
        let mut first = memory();
        let mut second = memory();
        for (pid, m) in [(1, &mut first), (2, &mut second)] {
            epoch.add(job(
                pid,
                Box::new(m.parallel_view(&mut Default::default()).unwrap()),
                &epoch,
            ));
        }
        let mut caller = epoch.take(0).unwrap();
        assert_eq!(caller.work.pid, 1);
        let identity = caller.work.memory.as_deref().unwrap() as *const _ as usize;
        let domain = caller.domain.as_ref().unwrap().clone();
        let native = domain.enter(3, Arc::new(AtomicBool::new(false))).unwrap();
        let request = epoch.memory_barrier(domain.id, crate::barrier::Scope::Private, 0);
        let wait = crate::barrier::Wait::new(request.clone());
        let wake = trames_vfs::IoSignal::new(1, epoch.io_target.clone());
        wait.bind(&wake);
        caller.waiting = Some(WaitState::Barrier(wait.clone()));
        epoch.park(caller, None);
        let foreign = epoch.take(0).unwrap();
        assert_eq!(foreign.work.pid, 2);
        assert!(!wait.ready());
        epoch.park(foreign, None);
        drop(native);
        let mut found = None;
        for _ in 0..2 {
            let next = epoch.take(0).unwrap();
            if next.work.pid == 1 {
                found = Some(next);
                break;
            }
            epoch.park(next, None);
        }
        let mut caller = found.expect("original barrier readiness woke its caller");
        assert_eq!(
            caller.work.memory.as_deref().unwrap() as *const _ as usize,
            identity
        );
        assert_eq!(wait.finish(), Some(0));
        caller.waiting = None;
        epoch.park(caller, None);
        epoch.stop();
        assert_eq!(epoch.drain().len(), 2);
    }
    #[test]
    fn barriers_cover_native_preentry_scopes_and_original_leases_without_pausing_domains() {
        let original = domain(1);
        let unrelated = domain(2);
        let first = original.enter(0, Arc::new(AtomicBool::new(false))).unwrap();
        let native = original.enter(1, Arc::new(AtomicBool::new(false))).unwrap();
        let other = unrelated
            .enter(2, Arc::new(AtomicBool::new(false)))
            .unwrap();
        let request = crate::barrier::Dispatch::begin();
        original.barrier(&request, 0);
        let request = request.publish();
        assert!(native.pending() && !first.pending() && !other.pending());
        assert!(!request.ready() && !original.paused());
        let interrupt = Arc::new(Interrupt(Default::default()));
        assert!(!native.bind_interrupt(interrupt)); // request before CPU binding
        let late = original.enter(3, Arc::new(AtomicBool::new(false))).unwrap();
        assert!(!late.pending()); // admitted after the barrier publication
        drop(native);
        assert_eq!(request.finish(), Some(0));
        drop((late, first, other));
        send(|exits| original.pause(exits));
        let scope = original.enter_scoped(0);
        let request = crate::barrier::Dispatch::begin();
        original.barrier(&request, 1);
        let request = request.publish();
        assert!(scope.pending() && !request.ready());
        drop(scope);
        assert_eq!(request.finish(), Some(0));
    }
    #[test]
    fn concurrent_barriers_keep_native_acknowledgements_after_waiter_cancellation() {
        let original = domain(1);
        let (started, ready) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        let value = Arc::new(AtomicU64::new(0));
        let thread = {
            let original = original.clone();
            let value = value.clone();
            std::thread::spawn(move || {
                let guard = original.enter(0, Arc::new(AtomicBool::new(false))).unwrap();
                started.send(()).unwrap();
                released.recv().unwrap();
                value.store(77, Ordering::Relaxed);
                drop(guard);
            })
        };
        ready.recv().unwrap();
        let requests: Vec<_> = (0..16)
            .map(|_| {
                let r = crate::barrier::Dispatch::begin();
                original.barrier(&r, 1);
                r.publish()
            })
            .collect();
        assert!(requests.iter().all(|r| !r.ready()));
        let cancelled = crate::barrier::Wait::new(requests[0].clone());
        drop(cancelled);
        release.send(()).unwrap();
        thread.join().unwrap();
        assert!(requests.iter().all(|r| r.finish() == Some(0)));
        assert_eq!(value.load(Ordering::Relaxed), 77);
    }
    #[test]
    fn custody_release_before_or_after_queue_publication_preserves_the_original_checkpoint() {
        for early in [false, true] {
            let epoch = Epoch::new(Arc::new(Control::new(10000)));
            let mut memory = memory();
            epoch.add(job(
                1,
                Box::new(memory.parallel_view(&mut Default::default()).unwrap()),
                &epoch,
            ));
            let caller = epoch.take(0).unwrap();
            let original = (&*caller) as *const Job as usize;
            epoch.checkpoint(caller, SliceOutcome::Syscall { instructions: 1 });
            let checkpoint = epoch.take_checkpoint().unwrap();
            let object = trames_shared::Custody::new(0);
            let held = object.borrow_mut();
            let route = epoch.checkpoint_route(&checkpoint);
            let signal = trames_vfs::IoSignal::new(0, route.target());
            let subscription = object.subscribe(&signal);
            let held = if early {
                drop(held);
                None
            } else {
                Some(held)
            };
            route.defer(
                checkpoint,
                crate::process::tasks::AdmissionWait {
                    signal,
                    subscriptions: vec![subscription],
                },
            );
            if !early {
                assert!(epoch.take_checkpoint().is_none());
            }
            drop(held);
            let checkpoint = epoch.take_checkpoint().expect("latched resource release");
            assert_eq!((&*checkpoint.jobs[0]) as *const Job as usize, original);
            assert!(epoch.take_checkpoint().is_none(), "one claim per wake");
            epoch.restore_checkpoint(checkpoint, false);
            epoch.stop();
            let done = epoch.drain();
            assert_eq!(done.len(), 1);
            assert!(matches!(
                done[0].entry.outcome,
                Some(SliceOutcome::Syscall { instructions: 1 })
            ));
        }
    }
    #[test]
    fn pause_closes_both_preentry_orders_and_guard_withdraws_the_cpu() {
        let domain = Arc::new(Domain::<trames_memory::TaskMemory> {
            membarrier_registered: None,
            id: 1,
            admissions: AtomicUsize::new(0),
            access: Slot::default(),
            memory_pause: AtomicBool::new(false),
            host_pause: Arc::default(),
            interrupts: Catalog::default(),
        });
        let interrupt = Arc::new(Interrupt(Default::default()));
        let guard = domain.enter(0, Arc::new(AtomicBool::new(false))).unwrap();
        assert!(guard.bind_interrupt(interrupt.clone()));
        send(|exits| domain.pause(exits));
        assert_eq!(interrupt.0.load(Ordering::Relaxed), 1);
        assert!(domain.enter(1, Arc::new(AtomicBool::new(false))).is_none());
        drop(guard);
        domain.reopen();
        let guard = domain.enter(0, Arc::new(AtomicBool::new(false))).unwrap();
        assert!(guard.bind_interrupt(interrupt.clone()));
        drop(guard);
        send(|exits| domain.pause(exits));
        assert_eq!(interrupt.0.load(Ordering::Relaxed), 1);
    }
    #[test]
    fn host_pause_parks_dispatch_preserves_admission_and_cancellation() {
        for resume in [true, false] {
            let epoch = Epoch::new(Arc::new(Control::new(10000)));
            let mut a = memory();
            epoch.add(job(
                1,
                Box::new(a.parallel_view(&mut Default::default()).unwrap()),
                &epoch,
            ));
            let mut identity = None;
            epoch.inspect_ready(&epoch.queues.lock(), |job| {
                identity = Some((
                    job as *const Job as usize,
                    job.work.memory.as_deref().unwrap() as *const _ as usize,
                ));
            });
            let (original, view) = identity.unwrap();
            epoch.pause_host(true);
            let mut b = memory();
            let second = job(
                2,
                Box::new(b.parallel_view(&mut Default::default()).unwrap()),
                &epoch,
            );
            epoch.add(second);
            {
                let q = epoch.queues.lock();
                assert_eq!(epoch.runnable.len(), 2);
                epoch.inspect_ready(&q, |j| assert!(j.domain.as_ref().unwrap().interrupted()));
            }
            assert!(epoch.additional_slots(1.into(), 4).next().is_none());
            assert!(!epoch.idle());
            let (send, receive) = std::sync::mpsc::channel();
            let worker_epoch = epoch.clone();
            let worker = std::thread::spawn(move || send.send(worker_epoch.take(0)).unwrap());
            assert!(matches!(
                receive.recv_timeout(Duration::from_millis(20)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ));
            if resume {
                epoch.pause_host(false);
                let j = receive
                    .recv_timeout(Duration::from_secs(2))
                    .unwrap()
                    .unwrap();
                assert_eq!((&*j) as *const Job as usize, original);
                assert_eq!(j.work.memory.as_deref().unwrap() as *const _ as usize, view);
                epoch.park(j, None);
            } else {
                epoch.stop();
                assert!(receive
                    .recv_timeout(Duration::from_secs(2))
                    .unwrap()
                    .is_none());
            }
            worker.join().unwrap();
            epoch.stop();
            assert_eq!(epoch.drain().len(), 2);
        }
    }
    #[test]
    fn host_pause_closes_preentry_and_binding_without_changing_vm_pause() {
        let original = domain(1);
        let guard = original.enter(0, Arc::new(AtomicBool::new(false))).unwrap();
        original.host_pause.store(true, Ordering::Relaxed);
        send(|exits| original.interrupt(exits));
        assert!(guard.pending());
        let interrupt = Arc::new(Interrupt(Default::default()));
        assert!(!guard.bind_interrupt(interrupt.clone()));
        assert!(original
            .enter(1, Arc::new(AtomicBool::new(false)))
            .is_none());
        assert!(
            !original.paused(),
            "host suspension owns no mapping checkpoint"
        );
        let accepted_scope = original.enter_scoped(1);
        assert!(
            accepted_scope.pending(),
            "accepted work cannot batch guest instructions"
        );
        drop((guard, accepted_scope));
        original.host_pause.store(false, Ordering::Relaxed);
        let resumed = original.enter(0, Arc::new(AtomicBool::new(false))).unwrap();
        assert!(resumed.bind_interrupt(interrupt.clone()));
        original.host_pause.store(true, Ordering::Relaxed);
        send(|exits| original.interrupt(exits));
        assert!(resumed.pending());
        assert_eq!(interrupt.0.load(Ordering::Relaxed), 1);
        drop(resumed);
        send(|exits| original.pause(exits));
        original.host_pause.store(false, Ordering::Relaxed);
        assert!(
            original.paused(),
            "resume cannot clear an actual mapping pause"
        );
    }
    #[test]
    fn checkpoint_dependencies_last_until_final_member_or_owned_scope_retires() {
        let epoch = Epoch::new(Arc::new(Control::new(10000)));
        let mut domains = Domains::<Cpu>::default();
        let mut registry = Default::default();
        let mut memory = memory();
        let mut actor = |pid| {
            job(
                pid,
                Box::new(memory.parallel_view(&mut registry).unwrap()),
                &epoch,
            )
        };
        let mut first = actor(1);
        let mut sibling = actor(2);
        let mut other = actor(3);
        domains.register_metadata(&mut first, 1, |_| BTreeSet::from([(1, 10)]));
        domains.register_metadata(&mut sibling, 1, |_| panic!("duplicate layout"));
        domains.register_metadata(&mut other, 2, |_| BTreeSet::from([(1, 10)]));
        domains.retire(1);
        assert_eq!(
            domains.dependencies.closure(BTreeSet::from([1])),
            BTreeSet::from([1, 2])
        );
        domains.retire(2);
        assert_eq!(
            domains.dependencies.closure(BTreeSet::from([2])),
            BTreeSet::from([2])
        );
        domains.register_waiting(&mut sibling, 1);
        assert!(domains.dependencies.isolated(1));
        send(|exits| domains.pause_bytes(2, exits));
        domains.hold(other);
        let mut checkpoint = domains.take(false).unwrap();
        let retired = checkpoint.jobs.pop().unwrap();
        domains.forget_owned(retired.work.pid);
        assert!(!domains.dependencies.isolated(2));
        send(|exits| domains.restore(checkpoint, true, exits));
        assert!(domains.dependencies.isolated(2));
        assert!(!domains.contains(2));
    }

    #[test]
    fn pause_interrupts_aliased_backings_and_leaves_an_unrelated_cpu_running() {
        let epoch = Epoch::new(Arc::new(Control::new(10000)));
        let shared = Arc::new(SharedPage::new([0; PAGE_SIZE as usize]));
        let mut a = memory();
        let mut b = memory();
        let mut c = memory();
        map(&mut a, 0x3000, shared.clone());
        map(&mut b, 0x4000, shared);
        let mut registry = Default::default();
        for (pid, m) in [(1, &mut a), (2, &mut b), (3, &mut c)] {
            epoch.add(job(
                pid,
                Box::new(m.parallel_view(&mut registry).unwrap()),
                &epoch,
            ));
        }
        let caller = epoch.take(0).unwrap();
        let sibling = epoch.take(1).unwrap();
        let unrelated = epoch.take(2).unwrap();
        let related = Arc::new(Interrupt(Default::default()));
        let foreign = Arc::new(Interrupt(Default::default()));
        let related_guard = sibling
            .domain
            .as_ref()
            .unwrap()
            .bind_interrupt(1, related.clone())
            .unwrap();
        let foreign_guard = unrelated
            .domain
            .as_ref()
            .unwrap()
            .bind_interrupt(2, foreign.clone())
            .unwrap();
        epoch.checkpoint(caller, SliceOutcome::Syscall { instructions: 1 });
        assert_eq!(related.0.load(Ordering::Relaxed), 1);
        assert_eq!(foreign.0.load(Ordering::Relaxed), 0);
        assert!(epoch.take_checkpoint().is_none());
        drop(related_guard);
        epoch.park(sibling, None);
        let checkpoint = epoch.take_checkpoint().unwrap();
        assert_eq!(checkpoint.jobs.len(), 2);
        assert_eq!(checkpoint.ids.len(), 2);
        assert!(!epoch.checkpoint_owns_all_jobs(&checkpoint));
        assert!(checkpoint.requested <= checkpoint.quiescent);
        assert!(checkpoint.quiescent <= checkpoint.taken);
        epoch.restore_checkpoint(checkpoint, false);
        drop(foreign_guard);
        epoch.stop();
        epoch.park(unrelated, None);
        assert_eq!(epoch.drain().len(), 3);
    }
    #[test]
    fn source_exit_publishes_the_final_view_return_to_a_waiting_mm_checkpoint() {
        let (send, receive) = std::sync::mpsc::channel();
        let control = Arc::new(Control::new(10000));
        let epoch = Epoch::with_events(control.clone(), send, true);
        let mut memory = memory();
        let view = memory.parallel_view(&mut Default::default()).unwrap();
        epoch.add(job(1, Box::new(view.clone()), &epoch));
        epoch.add(job(2, Box::new(view), &epoch));
        let caller = epoch.take(0).unwrap();
        let peer = epoch.take(1).unwrap();
        epoch.checkpoint(caller, SliceOutcome::Syscall { instructions: 1 });
        assert!(epoch.take_checkpoint().is_none());
        assert!(receive.try_recv().is_err());
        let mut completed = peer.finish(Some(SliceOutcome::Syscall { instructions: 1 }), 0);
        completed.thread_exit = Some(0);
        epoch.finish(completed);
        assert!(!control.stopped());
        assert!(matches!(
            receive.recv_timeout(core::time::Duration::from_secs(1)),
            Ok(crate::workers::Event::VmReady)
        ));
        let checkpoint = epoch.take_checkpoint().unwrap();
        assert_eq!(checkpoint.jobs.len(), 1);
        epoch.restore_checkpoint(checkpoint, false);
        epoch.stop();
        assert_eq!(epoch.drain().len(), 2);
    }

    #[test]
    fn exclusive_cpu_capacity_requires_every_admitted_job_to_be_in_the_checkpoint() {
        let epoch = Epoch::new(Arc::new(Control::new(10000)));
        let mut memory = memory();
        let view = memory.parallel_view(&mut Default::default()).unwrap();
        epoch.add(job(1, Box::new(view.clone()), &epoch));
        epoch.add(job(2, Box::new(view), &epoch));
        let caller = epoch.take(0).unwrap();
        let peer = epoch.take(1).unwrap();
        epoch.checkpoint(caller, SliceOutcome::Syscall { instructions: 1 });
        assert!(epoch.take_checkpoint().is_none());
        epoch.park(peer, None);
        let checkpoint = epoch.take_checkpoint().unwrap();
        assert!(epoch.checkpoint_owns_all_jobs(&checkpoint));
        epoch.restore_checkpoint(checkpoint, false);
        epoch.stop();
        assert_eq!(epoch.drain().len(), 2);
    }
    #[test]
    fn maintenance_follows_the_live_mm_after_the_selected_task_retires() {
        for layout in [false, true] {
            let epoch = Epoch::new(Arc::new(Control::new(10000)));
            let mut mm = memory();
            let mut alias = mm.share();
            let view = alias.parallel_view(&mut Default::default()).unwrap();
            epoch.add(job(1, Box::new(view.clone()), &epoch));
            epoch.add(job(2, Box::new(view), &epoch));
            let leader = epoch.take(0).unwrap();
            assert_eq!(leader.work.pid, 1);
            let active = epoch.take(1).unwrap();
            assert!(epoch.contains(1));
            // The original owner is still valid in the task directory while
            // the last CPU return is being collected by a different executor.
            epoch.finish(leader.finish_retired(
                Some(SliceOutcome::Yield { instructions: 0 }),
                0,
                crate::worker_syscalls::Exit {
                    status: 0,
                    groups: Vec::new(),
                },
            ));
            let retired = epoch.take_source_retired();
            assert_eq!(retired.len(), 1);
            assert!(!epoch.contains(1));
            assert!(epoch.contains(2));
            assert!(!epoch.request_proc_reads(&memory()));
            let request = || {
                if layout {
                    epoch.request_file_layouts(&mm)
                } else {
                    epoch.request_proc_reads(&mm)
                }
            };
            assert!(request());
            assert!(epoch.take_checkpoint().is_none());
            epoch.park(active, None);
            let first = epoch
                .take_checkpoint()
                .expect("live sibling returns its view");
            assert_eq!((first.proc_reads, first.layouts), (!layout, layout));
            assert_eq!(first.jobs.len(), 1);
            assert_eq!(first.jobs[0].work.pid, 2);
            assert!(request());
            epoch.restore_checkpoint(first, true);
            let next = epoch
                .take_checkpoint()
                .expect("late mm request survives restore");
            assert_eq!((next.proc_reads, next.layouts), (!layout, layout));
            epoch.restore_checkpoint(next, true);
            let survivor = epoch.take(0).unwrap();
            assert_eq!(survivor.work.pid, 2);
            epoch.park(survivor, None);
            epoch.stop();
            assert_eq!(epoch.drain().len(), 1);
        }
    }
    #[test]
    fn byte_request_during_an_owned_scope_is_not_lost_on_restore() {
        let epoch = Epoch::new(Arc::new(Control::new(10000)));
        let mut memory = memory();
        let view = memory.parallel_view(&mut Default::default()).unwrap();
        let id = memory.coordinator_ownership().0;
        epoch.add(job(1, Box::new(view), &epoch));
        assert!(epoch.pause_memory(id));
        let checkpoint = epoch.take_checkpoint().unwrap();
        assert!(epoch.pause_memory(id), "late original mm request");
        epoch.restore_checkpoint(checkpoint, true);
        let checkpoint = epoch
            .take_checkpoint()
            .expect("late request keeps its pause");
        epoch.restore_checkpoint(checkpoint, true);
        let job = epoch.take(0).unwrap();
        assert_eq!(job.work.pid, 1);
        epoch.park(job, None);
        epoch.stop();
        assert_eq!(epoch.drain().len(), 1);
    }
    struct Backing(Arc<SharedPage>);
    impl PageBacking for Backing {
        fn parallel_key(&self) -> Option<(u64, u64)> {
            Some((Arc::as_ptr(&self.0) as usize as u64, 0))
        }
        fn shared_page(&self) -> Option<Arc<SharedPage>> {
            Some(self.0.clone())
        }
        fn check(&self, _: u64) -> Result<(), MemoryError> {
            Ok(())
        }
        fn read(&self, offset: usize, out: &mut [u8]) -> Result<(), MemoryError> {
            self.0
                .with_read(offset, out.len(), |bytes| out.copy_from_slice(bytes));
            Ok(())
        }
        fn write(&self, offset: usize, bytes: &[u8]) -> Result<(), MemoryError> {
            self.0
                .with_write(offset, bytes.len(), |out| out.copy_from_slice(bytes));
            Ok(())
        }
        fn sync(&self) -> Result<(), MemoryError> {
            Ok(())
        }
        fn version(&self) -> u64 {
            self.0.revision()
        }
        fn publish_write(&self, _: usize, _: usize) -> Result<(), MemoryError> {
            Ok(())
        }
        fn writable(&self) -> bool {
            true
        }
        fn next_page(&self, _: u64) -> Result<alloc::sync::Arc<dyn PageBacking>, MemoryError> {
            Err(MemoryError::InvalidRange)
        }
    }
    fn memory() -> Memory {
        let mut m = Memory::default();
        m.map(0x1000, 2 * PAGE_SIZE, Permissions::RW).unwrap();
        m
    }
    fn map(m: &mut Memory, address: u64, page: Arc<SharedPage>) {
        m.map_backed(
            address,
            vec![Arc::new(Backing(page))],
            true,
            Permissions::RW,
            false,
        )
        .unwrap();
    }
    fn job(pid: u32, view: Box<trames_memory::parallel::View>, epoch: &Arc<Epoch>) -> Box<Job> {
        Job::new(
            Work {
                trace: Default::default(),
                task: None,
                audio: None,
                pid,
                cpu: trames_cpu::Cpu::default().into(),
                memory: Some(view),
                control: epoch.control.clone(),
                syscalls: None,
                gpu: None,
            },
            u64::MAX,
            0,
            None,
        )
    }
    #[test]
    fn slice_extension_rechecks_competitors_deadlines_domain_and_control() {
        use trames_engine::SliceControl;
        let epoch = Epoch::new(Arc::new(Control::new(10000)));
        seed_slots(&epoch.active_slots, 1, Ordering::Relaxed);
        seed_slots(&epoch.running_slots, 1, Ordering::Relaxed);
        let original = domain(7);
        let allowed = || true;
        let slice = super::super::mm_pause::Slice {
            epoch: Some(&epoch),
            domain: Some(&original),
            slot: 0,
            handoff: None,
            continuation: &allowed,
        };
        assert!(slice.can_extend_slice());
        epoch.runnable.change(1, 0, 1);
        assert!(
            slice.can_extend_slice(),
            "a task pinned elsewhere is not a competitor"
        );
        epoch.runnable.change(1, 1, 0);
        epoch.runnable.change(0, 0, 1);
        assert!(!slice.can_extend_slice());
        epoch.runnable.change(0, 1, 0);
        send(|exits| original.pause(exits));
        assert!(!slice.can_extend_slice());
        original.reopen();
        let denied = || false;
        assert!(!super::super::mm_pause::Slice {
            epoch: Some(&epoch),
            domain: Some(&original),
            slot: 0,
            handoff: None,
            continuation: &denied
        }
        .can_extend_slice());
        let now = Instant::now();
        assert!(!slice.wake_covered(now));
        let guarded = super::super::mm_pause::Slice {
            handoff: Some(now),
            ..slice
        };
        assert!(guarded.wake_covered(now));
        assert!(!guarded.wake_covered(now + core::time::Duration::from_nanos(1)));
        epoch.publish_deadline(Some(now));
        assert_eq!(slice.maintenance_deadline(), Some(now));
        seed_slots(&epoch.active_slots, 3, Ordering::Release);
        assert_eq!(slice.maintenance_deadline(), None);
        seed_slots(&epoch.active_slots, 1, Ordering::Release);
        assert!(
            !slice.can_extend_slice(),
            "due maintenance wins at the quantum boundary"
        );
        epoch.next_deadline.store(u64::MAX, Ordering::Relaxed);
        epoch.control.stop();
        assert!(!slice.can_extend_slice());
    }

    #[test]
    fn checkpoint_affinity_change_releases_the_original_slot() {
        let epoch = Epoch::new(Arc::new(Control::new(1000)));
        let mut first = memory();
        let mut second = memory();
        let mut registry = Default::default();
        let view = Box::new(first.parallel_view(&mut registry).unwrap());
        let id = view.instruction_identity().0;
        epoch.add(job(1, view, &epoch));
        epoch.assign(&[(1, 0)]);
        let mut exits = ExitRequests::default();
        let mut checkpoint = {
            let mut q = epoch.queues.lock();
            q.domains.pause_bytes(id, &mut exits);
            epoch.capture_paused(&mut q);
            q.domains.take(false).unwrap()
        };
        dispatch_exits(exits);
        checkpoint.jobs[0].affinity = 2.into();
        epoch.restore_checkpoint(checkpoint, true);
        let view = Box::new(second.parallel_view(&mut registry).unwrap());
        let mut peer = job(2, view, &epoch);
        peer.affinity = 1.into();
        epoch.add(peer);

        let peer = epoch.take(0).unwrap();
        assert_eq!(peer.work.pid, 2);
        let moved = epoch.take(1).unwrap();
        assert_eq!(moved.work.pid, 1);
        for task in [peer, moved] {
            epoch.finish(task.finish(Some(SliceOutcome::Yield { instructions: 0 }), 0));
        }
        assert_eq!(epoch.drain().len(), 2);
    }
    #[test]
    fn checkpoint_keeps_foreign_queue_order_and_registered_deadlines() {
        let epoch = Epoch::new(Arc::new(Control::new(1000)));
        let mut first = memory();
        let mut second = memory();
        let mut registry = Default::default();
        let mut id = None;
        let now = Instant::now();
        for pid in 1..=7 {
            let selected = pid == 2 || pid == 5;
            let m = if selected { &mut first } else { &mut second };
            let view = Box::new(m.parallel_view(&mut registry).unwrap());
            let mut job = job(pid, view, &epoch);
            if pid >= 5 {
                job.waiting = Some(WaitState::Sleep {
                    deadline: now + Duration::from_secs(pid as u64),
                    remaining: 0,
                });
            }
            if selected {
                id = Some(job.work.memory.as_deref().unwrap().instruction_identity().0);
            }
            epoch.add(job);
        }
        let mut q = epoch.queues.lock();
        let mut original = BTreeMap::new();
        epoch.inspect_ready(&q, |j| {
            original.insert(j.work.pid, j as *const _ as usize);
        });
        assert_eq!(epoch.sleepers.ids().len(), 3);
        let mut exits = ExitRequests::default();
        q.domains.pause_bytes(id.unwrap(), &mut exits);
        epoch.capture_paused(&mut q);
        let mut remaining = Vec::new();
        epoch.inspect_ready(&q, |j| {
            remaining.push(j.work.pid);
            assert_eq!(original[&j.work.pid], j as *const _ as usize);
        });
        assert_eq!(remaining, [1, 3, 4]);
        assert_eq!(epoch.sleepers.ids(), [6, 7]);
        assert_eq!(
            epoch.sleepers.next_deadline(),
            Some(now + Duration::from_secs(6))
        );
        let checkpoint = q.domains.take(false).unwrap();
        assert_eq!(
            checkpoint
                .jobs
                .iter()
                .map(|job| job.work.pid)
                .collect::<Vec<_>>(),
            [2, 5]
        );
        drop(q);
        dispatch_exits(exits);
        epoch.restore_checkpoint(checkpoint, true);
        epoch.stop();
        assert_eq!(epoch.drain().len(), 7);
    }
    #[test]
    fn mapping_pause_batches_callers_and_keeps_unrelated_mm_and_original_worker() {
        let epoch = Epoch::new(Arc::new(Control::new(10000)));
        let mut domains = Domains::<Cpu> {
            source_lifecycle: true,
            ..Default::default()
        };
        let mut memory = memory();
        let mut registry = Default::default();
        let mut caller = job(
            1,
            Box::new(memory.parallel_view(&mut registry).unwrap()),
            &epoch,
        );
        let mut peer = job(
            2,
            Box::new(memory.parallel_view(&mut registry).unwrap()),
            &epoch,
        );
        let mut foreign_memory = self::memory();
        let mut foreign = job(
            3,
            Box::new(foreign_memory.parallel_view(&mut registry).unwrap()),
            &epoch,
        );
        for job in [&mut caller, &mut peer, &mut foreign] {
            send(|exits| domains.register(job, exits));
            domains.running(job.work.pid);
        }
        let original = peer.domain.clone().unwrap();
        let unrelated = foreign.domain.clone().unwrap();
        let kick = Arc::new(Interrupt(Default::default()));
        let other_kick = Arc::new(Interrupt(Default::default()));
        let guard = original.bind_interrupt(1, kick.clone()).unwrap();
        let other = unrelated.bind_interrupt(2, other_kick.clone()).unwrap();
        assert!(domains.returned(1).is_none());
        assert!(send(|exits| domains.pause_mappings(original.id, exits)));
        domains.hold(caller);
        assert!(send(|exits| domains.pause_mappings(original.id, exits))); // another caller joins, no second broadcast
        assert_eq!(kick.0.load(Ordering::Relaxed), 1);
        assert_eq!(other_kick.0.load(Ordering::Relaxed), 0);
        assert!(!unrelated.paused());
        let paused = domains
            .pause_memory_worker(2, 1, false, &mut peer.work.memory)
            .unwrap();
        assert!(domains.suspended(original.id));
        assert_eq!(domains.entries[&original.id].domain.running(), 1); // occupied original slot
        let mut checkpoint = domains.take(false).unwrap();
        assert_eq!(checkpoint.peers.len(), 1);
        assert_eq!(
            checkpoint.access_capabilities().collect::<Vec<_>>(),
            [(1, true), (2, false)]
        );
        assert_eq!(checkpoint.ids, BTreeSet::from([original.id]));
        drop(checkpoint.jobs[0].work.memory.take());
        paused.retire_access();
        assert!(memory.tasks_idle());
        memory.protect(0x1000, PAGE_SIZE, Permissions::R).unwrap();
        memory.publish_joined().unwrap();
        let members = checkpoint.access_members();
        assert_eq!(members, [(1, checkpoint.jobs[0].stats.worker), (2, 1)]);
        let views: Vec<_> = members
            .into_iter()
            .map(|(id, slot)| {
                (
                    id,
                    slot,
                    Box::new(memory.parallel_view(&mut registry).unwrap()),
                )
            })
            .collect();
        let job_view = &*views[0].2 as *const _;
        let peer_view = &*views[1].2 as *const _;
        checkpoint.install_access(views);
        assert!(core::ptr::eq(
            checkpoint.jobs[0].work.memory.as_deref().unwrap(),
            job_view
        ));
        let (ready, wake) = send(|exits| domains.restore(checkpoint, true, exits));
        assert_eq!(ready.len(), 1);
        assert!(!guard.pending());
        assert_eq!(domains.entries[&original.id].domain.running(), 1);
        for p in wake {
            p.resume();
        }
        peer.work.memory = paused.wait();
        assert!(core::ptr::eq(
            peer.work.memory.as_deref().unwrap(),
            peer_view
        ));
        assert!(peer
            .work
            .memory
            .as_mut()
            .unwrap()
            .write_array(0x1000, [1u8; 8])
            .is_err());
        drop(guard);
        assert!(domains.returned(2).is_none());
        drop(other);
        assert!(domains.returned(3).is_none());
    }

    #[test]
    fn mapping_restore_preserves_late_requests_until_the_original_lease_returns() {
        for reason in ["barrier", "control", "cancel"] {
            let epoch = Epoch::new(Arc::new(Control::new(10000)));
            let mut domains = Domains::<Cpu> {
                source_lifecycle: true,
                ..Default::default()
            };
            let mut memory = memory();
            let mut registry = Default::default();
            let mut peer = job(
                1,
                Box::new(memory.parallel_view(&mut registry).unwrap()),
                &epoch,
            );
            send(|exits| domains.register(&mut peer, exits));
            domains.running(1);
            let original = peer.domain.clone().unwrap();
            let guard = original.enter(0, Arc::default()).unwrap();
            assert!(send(|exits| domains.pause_mappings(original.id, exits)));
            let paused = domains
                .pause_memory_worker(1, 0, false, &mut peer.work.memory)
                .unwrap();
            let checkpoint = domains.take(true).unwrap();
            paused.retire_access();
            paused.prepare(Box::new(memory.parallel_view(&mut registry).unwrap()));
            let mut request = None;
            match reason {
                "control" => send(|exits| domains.pause_bytes(original.id, exits)),
                "barrier" => {
                    let dispatch = crate::barrier::Dispatch::begin();
                    original.barrier(&dispatch, 1);
                    request = Some(dispatch.publish());
                }
                _ => (),
            }
            let (_, peers) = send(|exits| domains.restore(checkpoint, reason != "cancel", exits));
            for p in peers {
                p.resume();
            }
            assert!(guard.pending(), "{reason} lost the exit request");
            peer.work.memory = paused.wait();
            assert_eq!(peer.work.memory.is_some(), reason == "barrier");
            if let Some(request) = &request {
                assert!(!request.ready());
            }
            drop(guard);
            if let Some(request) = request {
                assert_eq!(request.finish(), Some(0));
            }
            let returned = domains.returned(1);
            assert_eq!(returned.is_some(), reason != "barrier");
        }
    }

    #[test]
    fn mapping_pause_upgrade_and_stop_require_cold_return_before_new_checkpoint() {
        for reason in 0..4 {
            let epoch = Epoch::new(Arc::new(Control::new(10000)));
            let mut domains = Domains::<Cpu> {
                source_lifecycle: true,
                ..Default::default()
            };
            let mut memory = memory();
            let mut registry = Default::default();
            let mut peer = job(
                1,
                Box::new(memory.parallel_view(&mut registry).unwrap()),
                &epoch,
            );
            send(|exits| domains.register(&mut peer, exits));
            domains.running(1);
            let original = peer.domain.clone().unwrap();
            let guard = original
                .bind_interrupt(0, Arc::new(Interrupt(Default::default())))
                .unwrap();
            assert!(send(|exits| domains.pause_mappings(original.id, exits)));
            let paused = domains
                .pause_memory_worker(1, 0, false, &mut peer.work.memory)
                .unwrap();
            assert!(domains.suspended(original.id));
            assert!(domains.notify_ready());
            assert!(domains.has_ready_checkpoint());
            assert!(!domains.notify_ready());
            match reason {
                0 => send(|exits| domains.pause_bytes(original.id, exits)), // fork / proc / layout
                1 => send(|exits| domains.pause(BTreeSet::from([original.id]), exits)), // closure / signal
                2 => send(|exits| domains.interrupt_host_pause(exits)),
                _ => domains.abort_memory_waiters(), // stop
            }
            assert!(!domains.suspended(original.id));
            assert!(
                !domains.has_ready_checkpoint(),
                "stale mapping notification {reason}"
            );
            assert!(!domains.notify_ready());
            assert!(domains.take(false).is_none());
            assert!(paused.wait().is_none());
            assert!(memory.tasks_idle());
            drop(guard); // CPU completed its ordinary architectural capture
            assert!(domains.returned(1).is_none());
            domains.hold(peer);
            assert!(domains.suspended(original.id));
            assert!(
                domains.notify_ready(),
                "missing cold return notification {reason}"
            );
            assert!(!domains.notify_ready());
            assert!(domains.take(false).is_some());
            assert!(!domains.has_ready_checkpoint());
        }
    }

    #[test]
    fn new_layout_alias_merges_already_paused_domains_before_any_cpu_resumes() {
        let (send, _events) = std::sync::mpsc::channel();
        let epoch = Epoch::with_events(Arc::new(Control::new(10000)), send, true);
        let mut a = memory();
        let mut b = memory();
        let mut c = memory();
        let mut d = memory();
        let shared = Arc::new(SharedPage::new([0; PAGE_SIZE as usize]));
        map(&mut b, 0x3000, shared.clone());
        map(&mut c, 0x3000, shared.clone());
        let mut registry = Default::default();
        for (pid, m) in [(1, &mut a), (2, &mut b), (3, &mut c), (4, &mut d)] {
            epoch.add(job(
                pid,
                Box::new(m.parallel_view(&mut registry).unwrap()),
                &epoch,
            ));
        }
        let a_job = epoch.take(0).unwrap();
        let a_ptr = &*a_job as *const Job;
        let b_job = epoch.take(1).unwrap();
        epoch.checkpoint(a_job, SliceOutcome::Syscall { instructions: 1 });
        epoch.checkpoint(b_job, SliceOutcome::Syscall { instructions: 1 });
        let mut first = epoch.take_checkpoint().unwrap();
        assert_eq!(first.jobs.len(), 1);
        assert_eq!(first.jobs[0].work.pid, 1);
        drop(first.jobs[0].work.memory.take());
        a.publish_joined().unwrap();
        map(&mut a, 0x3000, shared);
        first.jobs[0].work.memory = Some(Box::new(a.parallel_view(&mut registry).unwrap()));
        first.jobs[0].take_checkpoint();
        epoch.restore_checkpoint(first, true);
        let unrelated = epoch.take(2).unwrap();
        assert_eq!(unrelated.work.pid, 4);
        let joined = epoch.take_checkpoint().unwrap();
        assert_eq!(joined.jobs.len(), 3);
        assert_eq!(joined.ids.len(), 3);
        assert!(joined.jobs.iter().any(|job| core::ptr::eq(&**job, a_ptr)));
        // Cancellation returns each original pending SVC once, while the
        // already-completed layout operation has no SVC left to replay.
        epoch.restore_checkpoint(joined, false);
        epoch.stop();
        epoch.park(unrelated, None);
        let done = epoch.drain();
        assert_eq!(done.len(), 4);
        assert!(matches!(
            done.iter().find(|d| d.pid == 2).unwrap().entry.outcome,
            Some(SliceOutcome::Syscall { .. })
        ));
        assert!(matches!(
            done.iter().find(|d| d.pid == 1).unwrap().entry.outcome,
            Some(SliceOutcome::Yield { .. })
        ));
    }

    #[test]
    fn paused_io_keeps_original_ofd_and_box_then_consumes_a_wake_after_layout_change() {
        let epoch = Epoch::new(Arc::new(Control::new(10000)));
        let mut m = memory();
        let mut registry = Default::default();
        let view = m.parallel_view(&mut registry).unwrap();
        let sibling = view.clone();
        epoch.add(job(1, Box::new(view), &epoch));
        epoch.add(job(2, Box::new(sibling), &epoch));
        let caller = epoch.take(0).unwrap();
        let mut waiting = epoch.take(1).unwrap();
        let address = &*waiting as *const Job;
        let mut v = trames_vfs::Vfs::default();
        let [reader, writer] = v.pipe(0).unwrap();
        let direct = trames_linux::DirectSyscalls::new(v.direct_descriptors());
        let Some(trames_linux::IoAttempt::Blocked(pending)) = direct.start(
            63,
            [reader as u64, 0x1000, 1, 0, 0, 0],
            waiting.work.memory.as_deref_mut().unwrap(),
            2,
            &epoch.io_target,
            None,
        ) else {
            panic!("must wait")
        };
        waiting.io = crate::run_queue::Io::Armed(pending);
        epoch.park_io(waiting);
        epoch.checkpoint(caller, SliceOutcome::Syscall { instructions: 1 });
        let mut checkpoint = epoch.take_checkpoint().unwrap();
        v.close(reader).unwrap();
        assert_eq!(v.eventfd(9, trames_vfs::O_NONBLOCK).unwrap(), reader);
        v.write(writer, b"o").unwrap();
        for job in &mut checkpoint.jobs {
            drop(job.work.memory.take());
            job.take_checkpoint();
        }
        m.publish_joined().unwrap();
        m.protect(0x2000, PAGE_SIZE, Permissions::R).unwrap();
        let view = m.parallel_view(&mut registry).unwrap();
        let mut views = vec![view.clone(), view];
        for job in &mut checkpoint.jobs {
            job.work.memory = Some(Box::new(views.pop().unwrap()));
        }
        epoch.restore_checkpoint(checkpoint, true);
        let one = epoch.take(0).unwrap();
        let two = epoch.take(1).unwrap();
        let (mut waiting, other) = if one.work.pid == 2 {
            (one, two)
        } else {
            (two, one)
        };
        assert!(core::ptr::eq(&*waiting, address));
        let pending = waiting.io.take_wait().unwrap();
        assert!(matches!(
            direct.resume(pending, waiting.work.memory.as_deref_mut().unwrap()),
            trames_linux::IoAttempt::Complete(Ok(1))
        ));
        assert_eq!(
            waiting
                .work
                .memory
                .as_deref()
                .unwrap()
                .read_array::<1>(0x1000)
                .unwrap(),
            *b"o"
        );
        assert_eq!(v.write(writer, b"x"), Err(Errno(32)));
        assert_eq!(v.read(reader, 8).unwrap(), 9u64.to_le_bytes());
        epoch.stop();
        epoch.park(waiting, None);
        epoch.park(other, None);
        assert_eq!(epoch.drain().len(), 2);
    }
}
