// SPDX-License-Identifier: GPL-3.0-or-later
//! CPU workers retain state and run until an event or a requested checkpoint.
//! Pure NativeCall and seccomp-allowed snapshot/clock syscalls run on workers.
//! Task handoff uses retained views; admitted path metadata uses the common
//! resolver and shared inode objects. Lifecycle and namespace changes still join.
//! No queue lock spans interpreter or native execution.
use crate::profile::{execution_state, Cpu, SliceOutcome};
use alloc::sync::Arc;
use core::{
    sync::atomic::AtomicBool, sync::atomic::AtomicUsize, sync::atomic::Ordering, time::Duration,
};
#[cfg(not(target_os = "none"))]
use std::{sync::mpsc, sync::Mutex, thread};
#[cfg(target_os = "none")]
#[path = "workers/mailbox.rs"]
mod mpsc;
pub(crate) use mpsc::Sender;
#[cfg(target_os = "none")]
#[path = "workers/resident.rs"]
mod resident;
use trames_engine::DecodeStats;
use trames_memory::parallel::View;
use trames_shared::prelude::*;
use trames_shared::time::Instant;

struct NativeContinuation<F>(F);
// SAFETY: the read-only catalog contains only immutable guest byte reads; the
// worker closure below preserves the frozen View and never executes guest code.
unsafe impl<F> trames_engine::NativeHandler<View> for NativeContinuation<F>
where
    F: FnMut(&mut View, trames_engine::NativeCall) -> Option<trames_engine::NativeReturn>,
{
    fn read_only(&self, call: trames_engine::NativeCall) -> bool {
        trames_accel::native::Registry::read_only(call.module, call.function)
    }
    fn invoke(
        &mut self,
        memory: &mut View,
        call: trames_engine::NativeCall,
    ) -> Option<trames_engine::NativeReturn> {
        (self.0)(memory, call)
    }
}

/// Local interpreter polls, not scheduler quanta. Completing one of these does
/// not send a message, wait for peers, or give up the CPU or memory view.
pub(crate) const POLL_INSTRUCTIONS: u64 = 65_536;

pub(crate) use crate::execution_control::Control;

/// Calibrated on this original interpreter worker, only during sampled runs.
/// Cross the estimated deadline with bounded execution margin instead of
/// polling tiny fragments or returning just before it. Otherwise descheduling
/// bookkeeping can consume a user sampling point. Instruction limits win.
#[derive(Default)]
struct PerfPacing {
    ns_per_instruction_q10: u64,
}
impl PerfPacing {
    fn limit(&self, limit: u64, left: Duration) -> u64 {
        if self.ns_per_instruction_q10 == 0 {
            return limit.min(2048);
        }
        let estimate = (left.as_nanos().saturating_mul(1280)
            / u128::from(self.ns_per_instruction_q10))
        .clamp(64, u128::from(u64::MAX)) as u64;
        limit.min(estimate)
    }
    fn observe(&mut self, instructions: u64, elapsed: Duration) {
        if instructions < 64 || elapsed.is_zero() {
            return;
        }
        let sample = (elapsed.as_nanos().saturating_mul(1024) / u128::from(instructions))
            .clamp(1, u128::from(u64::MAX)) as u64;
        self.ns_per_instruction_q10 = if self.ns_per_instruction_q10 == 0 {
            sample
        } else {
            ((u128::from(self.ns_per_instruction_q10) * 3 + u128::from(sample)) / 4) as u64
        };
    }
}

pub(super) struct Work<C: Cpu> {
    /// Original task body, retained through every queue/checkpoint and return.
    /// Execution touches CPU/View without holding task-body custody.
    pub task: Option<crate::process::tasks::Handle<C>>,
    pub pid: u32,
    pub cpu: C,
    // Keep worker-local translation caches stationary through preparation,
    // queues and resource waits. Interpreter/native code still borrows the View itself.
    pub memory: Option<Box<View>>,
    pub control: Arc<Control>,
    pub syscalls: Option<crate::worker_syscalls::Snapshot>,
    pub trace: crate::syscall_trace::Trace,
    pub gpu: Option<crate::gpu::Authority>,
    pub audio: Option<crate::devices::Audio>,
}
#[derive(Default)]
pub(super) struct GpuStats {
    pub calls: u64,
    pub transfers: trames_vulkan::TransferMetrics,
    pub errors: u64,
    pub last_error: Option<(u64, u64, u64)>,
    pub last_fault: Option<Box<(u64, u64, trames_memory::MemoryError)>>,
    pub compiles: u64,
    pub waits: u64,
    pub wait_time: Duration,
    pub peer_instructions: u64,
}
impl GpuStats {
    fn native_error(&mut self, pc: u64, op: u64, error: &trames_accel::native::Error) {
        if let trames_accel::native::Error::Memory(error) = error {
            if !matches!(error, trames_memory::MemoryError::Pending(_)) {
                self.last_fault = Some(Box::new((pc, op, error.clone())));
            }
        }
    }
    pub(super) fn record(
        &mut self,
        pc: u64,
        operation: u64,
        value: &Result<trames_vulkan::Invocation, trames_memory::MemoryError>,
        transfers: trames_vulkan::TransferMetrics,
    ) {
        self.calls += 1;
        self.transfers.merge(transfers);
        if let Ok(trames_vulkan::Invocation::Complete(value)) = value {
            self.record_error(pc, operation, *value);
        }
    }
    pub(super) fn record_error(&mut self, pc: u64, operation: u64, value: u64) {
        if (value as i64) < 0 {
            self.errors += 1;
            self.last_error = Some((pc, operation, value));
        }
    }
    pub fn merge(&mut self, other: Self) {
        self.calls += other.calls;
        self.transfers.merge(other.transfers);
        self.errors += other.errors;
        self.last_error = other.last_error.or(self.last_error);
        if other.last_fault.is_some() {
            self.last_fault = other.last_fault;
        }
        self.compiles += other.compiles;
        self.waits += other.waits;
        self.wait_time += other.wait_time;
        self.peer_instructions += other.peer_instructions;
    }
}
pub(super) struct Done<C: Cpu> {
    /// A cross-mm operation cannot be reduced to its syscall arguments.
    pub transfer: Option<Box<trames_linux::PendingIo>>,
    pub task: Option<crate::process::tasks::Handle<C>>,
    pub thread_exit: Option<i32>,
    pub pending_entry: crate::profile::PendingSlot<crate::PendingEntry>,
    pub trace: crate::syscall_trace::Trace,
    pub fatal_fault: Option<crate::profile::CpuFault>,
    pub exit_groups: Vec<Arc<trames_kernel::task_control::Group>>,
    pub seccomp_entry: Option<crate::process::seccomp::EntryDecision>,
    pub pid: u32,
    pub cpu: C,
    pub outcome: Option<SliceOutcome>,
    pub elapsed: Duration,
    pub before: DecodeStats,
    pub after: DecodeStats,
    pub worker: usize,
    /// All retired instructions, including earlier uninterrupted local polls.
    pub instructions: u64,
    pub chunks: u64,
    pub syscalls: u64,
    pub direct_syscalls: u64,
    pub futex_wakes: u64,
    pub futex_woken: u64,
    pub futex_requeues: u64,
    pub serviced_syscalls: u64,
    pub additive_mmaps: u64,
    pub live_mapping_edits: u64,
    pub live_mapping_time: Duration,
    pub service_wait: Duration,
    pub syscall_time: Duration,
    pub native: trames_accel::native::Metrics,
    pub rejected_native: Option<(u64, u64, u64)>,
    pub waiting: Option<crate::run_queue::WaitState>,
    pub io: Option<crate::run_queue::IoCall>,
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
    pub gpu: GpuStats,
    pub gpu_pending: Option<crate::gpu::Compile>,
}
pub(super) enum Event<C: Cpu> {
    Done(Box<Done<C>>),
    EpochStopped(usize),
    #[cfg(all(test, trames_interpreter_conformance))]
    VmReady,
    #[cfg(all(test, trames_interpreter_conformance))]
    Retired,
    #[cfg(all(test, trames_interpreter_conformance))]
    Idle,
}
pub(super) fn native_fault<C: Cpu>(
    cpu: &mut C,
    error: trames_accel::native::Error,
    pc: u64,
    module: u64,
    function: u64,
    rejected: &mut Option<(u64, u64, u64)>,
) -> crate::profile::CpuFault {
    match error {
        trames_accel::native::Error::Memory(error) => trames_engine::CpuFault::Memory { pc, error },
        trames_accel::native::Error::InvalidEntry => {
            *rejected = Some((pc, module, function));
            crate::profile::rejected_native(cpu, pc)
        }
        trames_accel::native::Error::Checkpoint => {
            unreachable!("native checkpoint handled before fault delivery")
        }
    }
}

/// Resolve a user fault before it can escape to the session's backend error
/// path. A resumed NativeCall has exactly the same fault semantics as an
/// inline call. Neither path retires a failed instruction a second time.
fn resolve_fault(
    snapshot: Option<&crate::worker_syscalls::Snapshot>,
    fault: crate::profile::CpuFault,
    parked: &mut Option<crate::run_queue::WaitState>,
    fatal: &mut Option<crate::profile::CpuFault>,
) -> Option<SliceOutcome> {
    if let Some(pending) = fault.pending_page() {
        *parked = Some(crate::run_queue::WaitState::page(
            crate::run_queue::PageWait::new(pending.wait.clone()),
        ));
        return Some(SliceOutcome::Yield { instructions: 0 });
    }
    match snapshot.and_then(|s| s.synchronous_fault(&fault)) {
        Some(caught) => {
            if !caught {
                *fatal = Some(fault);
            }
            // Revisit signal delivery and group exit before entering user mode.
            None
        }
        None => Some(SliceOutcome::Fault(fault)),
    }
}
fn source_native<C: Cpu>(work: &Work<C>, epoch: Option<&crate::run_queue::Epoch<C>>) -> bool {
    epoch.is_some_and(|epoch| epoch.local_vm) && work.task.is_some() && work.syscalls.is_some()
}
/// Native scopes begin after stub validation; even unwinding releases the count.
struct NativeScope<'a>(Option<&'a AtomicUsize>);
impl Drop for NativeScope<'_> {
    fn drop(&mut self) {
        if let Some(active) = self.0 {
            active.fetch_sub(1, Ordering::Relaxed);
        }
    }
}
enum Command<C: Cpu> {
    #[cfg(all(test, trames_interpreter_conformance))]
    One(Box<Work<C>>),
    Epoch(Arc<crate::run_queue::Epoch<C>>),
    Complete(Arc<crate::run_queue::Epoch<C>>, mpsc::Sender<()>),
}
#[cfg(not(target_os = "none"))]
struct Worker<C: Cpu> {
    send: mpsc::Sender<Command<C>>,
    join: thread::JoinHandle<()>,
    control: Option<Arc<Control>>,
    epoch: Option<Arc<crate::run_queue::Epoch<C>>>,
}
#[cfg(target_os = "none")]
#[path = "workers/resident_disk.rs"]
mod disk_queue;
#[cfg(not(target_os = "none"))]
#[path = "workers/disk_queue.rs"]
mod disk_queue;
// Keep ordinary file jobs inline as before; only cold image requests allocate.
#[allow(clippy::large_enum_variant)]
enum DiskJob<C: Cpu> {
    File(trames_vfs::FileWork, Arc<trames_linux::FileResult>),
    Console(crate::terminal::Write),
    Host(
        Box<dyn trames_linux::HostFileTask>,
        Option<trames_memory::layout::LayoutExclusive>,
    ),
    Image(
        Box<crate::process::exec::Request>,
        Arc<crate::process::exec::Pending<C>>,
    ),
}
impl<C: Cpu> DiskJob<C> {
    fn fail(self) {
        match self {
            Self::File(_, result) => result.fail(5),
            Self::Console(work) => work.fail(),
            Self::Image(_, result) => result.complete(Err(trames_vfs::Errno(5).into())),
            Self::Host(work, _) => work.fail(),
        }
    }
    fn run(self) {
        match self {
            Self::Host(work, exclusive) => {
                // A panic drops the original response and admission. Preserve
                // the disk worker for other accepted operations.
                let _ = crate::catch_unwind(core::panic::AssertUnwindSafe(|| work.run(exclusive)));
            }
            Self::Console(work) => work.run(),
            Self::File(job, result) => {
                match crate::catch_unwind(core::panic::AssertUnwindSafe(|| job.run())) {
                    Ok(reply) => result.complete(reply),
                    Err(_) => result.fail(5),
                }
            }
            Self::Image(request, result) => result.complete(
                crate::catch_unwind(core::panic::AssertUnwindSafe(|| request.load()))
                    .unwrap_or(Err(trames_vfs::Errno(5).into())),
            ),
        }
    }
}
impl<C: Cpu> disk_queue::Work for DiskJob<C> {
    fn run(self) {
        DiskJob::run(self);
    }
    fn fail(self) {
        DiskJob::fail(self);
    }
    fn may_run_inline(&self) -> bool {
        !matches!(self, DiskJob::Console(_) | DiskJob::Host(..))
    }
}
struct DiskPool<C: Cpu>(disk_queue::Queue<DiskJob<C>>);
impl<C: Cpu> DiskPool<C> {
    fn submit(&self, job: DiskJob<C>) {
        self.0.submit(job);
    }
    fn shutdown(&self) {
        self.0.shutdown();
    }
}
impl<C: Cpu> trames_linux::FileExecutor for DiskPool<C> {
    fn submit_host(
        &self,
        work: Box<dyn trames_linux::HostFileTask>,
        exclusive: Option<trames_memory::layout::LayoutExclusive>,
    ) {
        self.submit(DiskJob::Host(work, exclusive));
    }
    fn submit_file(&self, job: trames_vfs::FileWork, result: Arc<trames_linux::FileResult>) {
        result.begin();
        self.submit(DiskJob::File(job.queued(), result));
    }
}
impl<C: Cpu> crate::terminal::Executor for DiskPool<C> {
    fn write(&self, work: crate::terminal::Write) {
        self.submit(DiskJob::Console(work));
    }
}
impl<C: Cpu> crate::process::exec::Executor<C> for DiskPool<C> {
    fn submit_image(
        &self,
        request: crate::process::exec::Request,
        result: Arc<crate::process::exec::Pending<C>>,
    ) {
        self.submit(DiskJob::Image(Box::new(request), result));
    }
}
/// Shared authority over existing CPU slots. Only startup/teardown and command
/// publication take a per-slot lock; no guest CPU/Memory crosses that lock.
pub(super) struct Starter<C: Cpu> {
    #[cfg(not(target_os = "none"))]
    streams: trames_accel::streams::Shared,
    #[cfg(not(target_os = "none"))]
    workers: Arc<Vec<Mutex<Option<Worker<C>>>>>,
    #[cfg(target_os = "none")]
    workers: Arc<resident::Slots<C>>,
    send: mpsc::Sender<Event<C>>,
    active: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
    peak_native: Arc<AtomicUsize>,
    active_native: Arc<AtomicUsize>,
    profile_native_overlap: bool,
    closed: Arc<AtomicBool>,
}
pub(super) struct Pool<C: Cpu> {
    #[cfg(not(target_os = "none"))]
    streams: trames_accel::streams::Shared,
    #[cfg(not(target_os = "none"))]
    workers: Arc<Vec<Mutex<Option<Worker<C>>>>>,
    #[cfg(target_os = "none")]
    workers: Arc<resident::Slots<C>>,
    closed: Arc<AtomicBool>,
    send: mpsc::Sender<Event<C>>,
    receive: mpsc::Receiver<Event<C>>,
    active: Arc<AtomicUsize>,
    pub peak: Arc<AtomicUsize>,
    pub peak_native: Arc<AtomicUsize>,
    active_native: Arc<AtomicUsize>,
    profile_native_overlap: bool,
    disk: Arc<DiskPool<C>>,
}
impl<C: Cpu> Pool<C> {
    pub fn events(&self) -> mpsc::Sender<Event<C>> {
        self.send.clone()
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    pub fn new(count: usize) -> Self {
        Self::with_profiling(count, true)
    }
    pub fn with_profiling(count: usize, profile_native_overlap: bool) -> Self {
        let (send, receive) = mpsc::channel();
        Self {
            #[cfg(not(target_os = "none"))]
            streams: trames_accel::streams::Shared::default(),
            #[cfg(target_os = "none")]
            workers: Arc::new(resident::Slots::new(count)),
            #[cfg(not(target_os = "none"))]
            workers: Arc::new((0..count).map(|_| Mutex::new(None)).collect()),
            closed: Arc::new(AtomicBool::new(false)),
            // At most three synchronous Windows standard-handle operations
            // can wait independently. Keep the original two file-work slots
            // available in this same lazy pool; never create a console pump.
            // Workers start only for actual outstanding operations.
            #[cfg(not(target_os = "none"))]
            disk: Arc::new(DiskPool(disk_queue::Queue::new(if cfg!(windows) {
                5
            } else {
                count.clamp(1, 2)
            }))),
            #[cfg(target_os = "none")]
            disk: Arc::new(DiskPool(disk_queue::Queue::new())),
            send,
            receive,
            active: Arc::new(AtomicUsize::new(0)),
            peak: Arc::new(AtomicUsize::new(0)),
            peak_native: Arc::new(AtomicUsize::new(0)),
            active_native: Arc::new(AtomicUsize::new(0)),
            profile_native_overlap,
        }
    }
    pub fn starter(&self) -> Starter<C> {
        Starter {
            #[cfg(not(target_os = "none"))]
            streams: self.streams.clone(),
            workers: self.workers.clone(),
            send: self.send.clone(),
            active: self.active.clone(),
            peak: self.peak.clone(),
            peak_native: self.peak_native.clone(),
            active_native: self.active_native.clone(),
            profile_native_overlap: self.profile_native_overlap,
            closed: self.closed.clone(),
        }
    }
    pub fn ensure(&mut self, index: usize) -> trames_shared::io::Result<()> {
        self.starter().ensure(index)
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    pub fn dispatch(&mut self, index: usize, work: Work<C>) -> Result<(), ()> {
        let mut slot = self.workers[index].lock().unwrap();
        let worker = slot.as_mut().ok_or(())?;
        if worker.control.is_some() {
            return Err(());
        }
        worker.control = Some(work.control.clone());
        worker
            .send
            .send(Command::<C>::One(Box::new(work)))
            .map_err(|_| ())
    }
    pub fn launch(
        &mut self,
        index: usize,
        epoch: Arc<crate::run_queue::Epoch<C>>,
    ) -> Result<(), ()> {
        epoch.bind_starter(self.starter());
        epoch.activate(index).map_err(|_| ())
    }
    pub fn file_executor(&self) -> Arc<dyn trames_linux::FileExecutor> {
        self.disk.clone()
    }
    pub(crate) fn terminal_executor(&self) -> Arc<dyn crate::terminal::Executor> {
        self.disk.clone()
    }
    pub(crate) fn image_executor(&self) -> Arc<dyn crate::process::exec::Executor<C>> {
        self.disk.clone()
    }
    #[cfg(not(target_os = "none"))]
    fn received(&mut self, event: Event<C>) -> Event<C> {
        if let Event::<C>::EpochStopped(slot) = &event {
            let mut entry = self.workers[*slot].lock().unwrap();
            let worker = entry.as_mut().expect("cohort worker");
            worker.control = None;
            worker.epoch = None;
        }
        if let Event::<C>::Done(done) = &event {
            self.workers[done.worker]
                .lock()
                .unwrap()
                .as_mut()
                .expect("completed worker")
                .control = None;
        }
        event
    }
    #[cfg(not(target_os = "none"))]
    /// Reuse a returned CPU executor; the reply has no guest-operation payload.
    pub(crate) fn finish_closed(
        &mut self,
        epoch: Arc<crate::run_queue::Epoch<C>>,
    ) -> Result<(), ()> {
        let (send, receive) = mpsc::channel();
        let slot = self
            .workers
            .iter()
            .find_map(|slot| {
                slot.lock()
                    .unwrap()
                    .as_ref()
                    .map(|worker| worker.send.clone())
            })
            .ok_or(())?;
        slot.send(Command::Complete(epoch, send)).map_err(|_| ())?;
        receive.recv().map_err(|_| ())
    }
    pub fn event_timeout(&mut self, timeout: Duration) -> Result<Option<Event<C>>, ()> {
        match self.receive.recv_timeout(timeout) {
            Ok(event) => Ok(Some(self.received(event))),
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(()),
        }
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    pub fn complete(&mut self) -> Result<Done<C>, ()> {
        let event = self.receive.recv().map_err(|_| ())?;
        match self.received(event) {
            Event::<C>::Done(done) => Ok(*done),
            Event::<C>::EpochStopped(_)
            | Event::<C>::VmReady
            | Event::<C>::Idle
            | Event::<C>::Retired => Err(()),
        }
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    pub fn complete_timeout(&mut self, timeout: Duration) -> Result<Option<Done<C>>, ()> {
        match self.event_timeout(timeout)? {
            Some(Event::<C>::Done(done)) => Ok(Some(*done)),
            Some(
                Event::<C>::EpochStopped(_)
                | Event::<C>::VmReady
                | Event::<C>::Idle
                | Event::<C>::Retired,
            ) => Err(()),
            None => Ok(None),
        }
    }
}

#[cfg(not(target_os = "none"))]
/// The pool slot is prepared before entering the epoch queue. Publication
/// keeps the slot locked so shutdown cannot detach a newly assigned worker.
pub(super) struct Prepared<'a, C: Cpu>(std::sync::MutexGuard<'a, Option<Worker<C>>>);
#[cfg(not(target_os = "none"))]
impl<C: Cpu> Prepared<'_, C> {
    pub fn start(
        mut self,
        epoch: Arc<crate::run_queue::Epoch<C>>,
    ) -> trames_shared::io::Result<()> {
        let worker = self.0.as_mut().expect("prepared CPU");
        if worker.control.is_some() {
            return Err(trames_shared::io::Error::other(
                "CPU slot already executing",
            ));
        }
        worker
            .send
            .send(Command::Epoch(epoch.clone()))
            .map_err(|_| trames_shared::io::Error::other("CPU worker disconnected"))?;
        worker.control = Some(epoch.control.clone());
        worker.epoch = Some(epoch);
        Ok(())
    }
}

impl<C: Cpu> Starter<C> {
    pub fn capacity(&self) -> usize {
        self.workers.len()
    }
    pub fn ensure(&self, index: usize) -> trames_shared::io::Result<()> {
        self.prepare(index).map(drop)
    }
#[cfg(not(target_os = "none"))]
    #[rustfmt::skip]
    pub fn prepare(&self, index: usize) -> trames_shared::io::Result<Prepared<'_, C>> {
        let mut slot = self.workers[index].lock().unwrap();
        if self.closed.load(Ordering::Relaxed) { return Err(trames_shared::io::Error::other("CPU pool closed")); }
        if slot.is_some() {
            return Ok(Prepared(slot));
        }
        let (send, receive) = mpsc::channel::<Command<C>>();
        let run=self.runner(index, move || receive.recv().ok());
        let mut builder = thread::Builder::new().name(format!("trames-cpu-{index}"));
        #[cfg(not(any(target_os = "ios", target_os = "android")))]
        {
            builder = builder.stack_size(8 * 1024 * 1024);
        }
        let join = builder.spawn(run)?;
        *slot = Some(Worker::<C> {
            send,
            join,
            control: None,
            epoch: None,
        });
        Ok(Prepared(slot))
    }
    // The CPU engine, execution loop, syscall paths and checkpoint handoff
    // are shared. Only the source of work and executor activation differ.
    #[rustfmt::skip]
    fn runner(&self,index:usize, mut next:impl FnMut()->Option<Command<C>>+Send+'static)->impl FnOnce()+Send+'static{
        let done = self.send.clone();
        let active = self.active.clone();
        let peak = self.peak.clone();
        let active_native = self.active_native.clone();
        let peak_native = self.peak_native.clone();
        let profile_native_overlap = self.profile_native_overlap;
        #[cfg(not(target_os="none"))]
        let streams=self.streams.clone();
        move || {
                let mut engine = C::Engine::default();
                let mut perf_pacing = PerfPacing::default();
                #[cfg(target_os="none")]
                let mut registry = trames_accel::native::Registry::default();
                #[cfg(not(target_os="none"))]
                let mut registry = trames_accel::native::Registry::with_stream_cache(streams);
                let mut direct_scratch = Vec::new();
                let mut file_cache = trames_vfs::DiskReadCache::default();
                let barrier_pending = Arc::new(AtomicBool::new(false));
                C::bind_worker_pending(&mut engine, &barrier_pending);
                while let Some(command) = next() {
                    let (epoch, mut single) = match command {
                        #[cfg(all(test, trames_interpreter_conformance))]
                        Command::<C>::One(work) => (None, Some(crate::run_queue::Job::<C>::new(*work, u64::MAX, index, None))),
                        Command::<C>::Epoch(epoch) => (Some(epoch), None),
                        Command::<C>::Complete(epoch, reply) => {
                            epoch.finish_closed();
                            let _ = reply.send(());
                            continue;
                        }
                    };
                loop {
                    let Some(mut job) = (if let Some(epoch) = &epoch { epoch.take_with_engine(index, &mut engine) } else { single.take() }) else { break };
                    let domain = job.domain.clone();
                    let work = &mut job.work;
                    if let Some(memory) = work.memory.as_deref_mut() { memory.refresh_mappings(); }
                    work.trace.flush();
                    let mut parked = None;
                    let mut parked_hardware = None;
                    let mut parked_io = None;
                    let mut parked_gpu = None;
                    let mut maintenance = false;
                    let mut thread_exit = None;
                    let mut fatal_fault = None;
                    let mut yielded = false;
                    let mut vm_checkpoint = false;
                    let mut memory_policy_checkpoint = false;
                    let resident_interrupt = C::resident_interrupt(&mut engine);
                    let mut interrupt_prepared = resident_interrupt.is_some();
                    let execution_guard = domain.as_ref().and_then(|domain| {
                        domain.enter_with_interrupt(
                            index,
                            barrier_pending.clone(),
                            resident_interrupt.clone(),
                        )
                    });
                    let (control_lease, control_ready) = match work.syscalls.as_ref() {
                        Some(s) => {
                            let (lease, ready) = s.io_signals.lifecycle().enter_with_interrupt(
                                &s.io_signals,
                                work.pid,
                                resident_interrupt,
                            );
                            (Some(lease), ready)
                        }
                        None => (None, true),
                    };
                    if interrupt_prepared && (!control_ready || work.syscalls.as_ref().is_some_and(|s| s.frozen())) {
                        // Defer to the ordinary maintenance yield at slice entry.
                        interrupt_prepared = false;
                    }

                    if let Some(snapshot) = &work.syscalls {
                        snapshot.direct.swap_scratch(&mut direct_scratch);
                        snapshot.direct.swap_disk_cache(&mut file_cache);
                    }
                    let cpu_share = work.syscalls.as_ref().and_then(|s| s.io_signals.cgroup()).and_then(trames_vfs::CgroupTask::cpu_share);
                    let _resource_scope = work.syscalls.as_ref().and_then(|snapshot| snapshot.io_signals.cgroup()).map(trames_vfs::CgroupTask::resource_scope);
                    let _file_actor = work.syscalls.as_ref().map(|snapshot| trames_vfs::FileActorScope::enter_with_sync(
                        snapshot.io_signals.credentials().clone(), snapshot.io_signals.tid(), snapshot.direct.sync_executor()));
                    let began = Instant::now();
                    if let Some(snapshot)=&work.syscalls {snapshot.io_signals.proc_view.begin_accounting(began,index);}
                    let mut perf_execution=work.syscalls.as_ref().and_then(|snapshot|snapshot.perf_execution(index,work.cpu.program_counter()));
                    let mut instructions = 0;
                    let mut pressure_progress = false;
                    let mut chunks = 0;
                    let mut running = false;
                    let mut rejected_native = None;
                    let mut gpu_stats = GpuStats::default();
                    let mut credit = 0;
                    let mut syscalls = 0;
                    let mut syscall_time = Duration::ZERO;
                    let mut resource_start = began;
                    let mut outcome = crate::catch_unwind(core::panic::AssertUnwindSafe(|| {
                        loop {
                            if let Some(perf)=&perf_execution {
                                perf.kernel(job.io.is_some() || job.retry.is_some()
                                    || job.waiting.as_ref().is_some_and(crate::run_queue::WaitState::copy_pending)
                                    || job.work.syscalls.as_ref().is_some_and(|s|s.io_signals.has_pending_frame())
                                    || matches!(job.pending_cpu,Some(SliceOutcome::Syscall {..})));
                            }
                            job.restart_sleep_after_stop();
                            let work = &mut job.work;
                            if work.control.stopped() {
                                break SliceOutcome::Yield { instructions: 0 };
                            }
                            // A committed mapping cannot reenter userspace, trace
                            // return or deliver a signal until old access loans drain.
                            if let Some(crate::run_queue::WaitState::Page(wait,_))=&job.waiting {
                                if let Some(value)=wait.mapping_result {
                                    if !wait.ready(){
                                        parked=job.waiting.take();
                                        break SliceOutcome::Yield{instructions:0};
                                    }
                                    job.waiting=None;
                                    work.trace.finish(&mut work.cpu,value);
                                }
                            }
                            if execution_guard.as_ref().map_or_else(|| domain.as_ref().is_some_and(|domain|domain.interrupted()), |guard|guard.pending()) {
                                yielded = true;
                                break SliceOutcome::Yield { instructions: 0 };
                            }
                            if let Some(snapshot) = &work.syscalls {
                                if snapshot.io_signals.cgroup().is_some_and(trames_vfs::CgroupTask::memory_controlled)
                                    && work.memory.as_ref().is_some_and(|memory| memory.hardware_ranges_enabled()) {
                                    // A live migration/controller update revokes the
                                    // original mm's coarse exports at its existing
                                    // joined checkpoint before executing new bytes.
                                    memory_policy_checkpoint = true;
                                    vm_checkpoint = true;
                                    break SliceOutcome::Yield { instructions: 0 };
                                }
                                if let Some(state) = (!(snapshot.io_signals.has_pending_frame() || job.waiting.as_ref().is_some_and(crate::run_queue::WaitState::copy_pending))).then(||snapshot.io_signals.take_trace_update()).flatten() {
                                    if let Err(error) = work.cpu.materialize_execution_state(&mut engine) {
                                        break SliceOutcome::Fault(error);
                                    }
                                    work.cpu.restore_architectural_state(&state);
                                }
                                if epoch.is_some() && snapshot.io_signals.effective_affinity() & (1u64 << index) == 0 {
                                    yielded = true;
                                    break SliceOutcome::Yield { instructions: 0 };
                                }
                                if let Some(status) = snapshot.io_signals.lifecycle().termination() {
                                    if let Some(call) = job.io.as_ref().and_then(|io|io.aio.as_ref())
                                        .or_else(||job.retry.as_ref()?.aio.as_ref()).filter(|call|call.must_finish_on_exit()).cloned() {
                                        if call.exit_waiting() && job.io.as_ref().is_some_and(|io|!io.signal.ready()
                                            && !io.wake_deadline().is_some_and(|deadline|deadline<=Instant::now())) {
                                            parked_io=job.io.take();
                                            break SliceOutcome::Yield { instructions: 0 };
                                        }
                                        let (number,args)=call.entry();
                                        let target=&epoch.as_ref().expect("source AIO wake authority").io_target;
                                        match crate::profile::user(work.memory.as_deref_mut().expect("original exit View"), |memory| snapshot.direct.drain_aio_exit(call,memory,work.pid,target)) {
                                            trames_linux::IoAttempt::Complete(result) => {
                                                job.io=None;job.retry=None;
                                                snapshot.io_signals.io.complete(number,args[3],result);
                                                work.trace.finish(&mut work.cpu,result.unwrap_or_else(|error|0u64.wrapping_sub(error.0 as u64)));
                                                syscalls+=1;
                                            }
                                            trames_linux::IoAttempt::Blocked(wait) => {
                                                job.io=None;job.retry=None;parked_io=Some(wait);
                                                break SliceOutcome::Yield { instructions: 0 };
                                            }
                                            trames_linux::IoAttempt::HostError(error) => {
                                                epoch.as_ref().unwrap().fail_host_io(error);maintenance=true;
                                                break SliceOutcome::Yield { instructions: 0 };
                                            }
                                            _=>unreachable!("accepted AIO exit owns no structural import"),
                                        }
                                    }
                                    if snapshot.io_signals.exit_stop_held() || snapshot.io_signals.trace_exit_stop(status, || execution_state(&mut work.cpu, &mut engine)) {
                                        maintenance=true;break SliceOutcome::Yield { instructions: 0 };
                                    }
                                    if let (Some(pending),Some(authority)) = (job.gpu_pending.as_mut(),work.gpu.as_ref()) {
                                        if let Some(compile) = pending.compile.take() { authority.context.abandon(compile.job); }
                                    }
                                    if let Some(crate::run_queue::WaitState::Futex { wait, .. }) = &job.waiting { wait.cancel(); }
                                    if let Some(crate::run_queue::WaitState::Delivery(wait)) = &job.waiting { wait.cancel(); }
                                    if let Some(crate::run_queue::WaitState::Signal(wait)) = &job.waiting { wait.cancel(); }
                                    if let Some(call) = job.io.as_ref().and_then(|io|io.binder.as_ref()).or_else(||job.retry.as_ref()?.binder.as_ref()) { call.cancel(); }
                                    if let Some(io) = &job.io { io.cancel_copies(); }
                                    if let Some(io) = &job.retry {
                                        if let Some(call) = &io.aio { call.cancel(); }
                                        if let Some(call) = &io.uring { call.cancel(); }
                                        if let Some(file) = &io.file { file.cancel_import(); }
                                        if let Some(call) = &io.file_checkpoint { call.cancel(); }
                                    }
                                    thread_exit = crate::profile::user(work.memory.as_deref_mut().expect("exit View"), |memory| snapshot.exit_thread(work.pid, status, memory));
                                    break SliceOutcome::Yield { instructions: 0 };
                                }
                                let retained = crate::run_queue::Retained::new(job.io.as_ref(), job.retry.as_ref());
                                let copying_control = snapshot.io_signals.has_pending_frame()
                                    || job.waiting.as_ref().is_some_and(crate::run_queue::WaitState::copy_pending)
                                    || retained.copying();
                                if !copying_control && snapshot.io_signals.trace_control_point(|| execution_state(&mut work.cpu, &mut engine)) {
                                    maintenance=true;break SliceOutcome::Yield { instructions: 0 };
                                }
                                if let Some(wake) = snapshot.io_wake.as_ref().filter(|s| s.ready()) { wake.reset(); }
                                if !snapshot.quiesced() && matches!(&job.waiting,Some(crate::run_queue::WaitState::ClockSleep(w)) if w.ready()) {
                                    job.waiting=None;
                                    work.trace.finish(&mut work.cpu,0);
                                    continue;
                                }
                                if let Some(crate::run_queue::WaitState::Completion(wait)) = &job.waiting {
                                    if wait.release.resumable(|| snapshot.io_signals.trace_stopped()) {
                                        let stopped = snapshot.io_signals.trace_vfork_done(&wait.release, || execution_state(&mut work.cpu, &mut engine));
                                        // The tracer can switch to SYSCALL at VFORK_DONE even
                                        // when it ran through the clone entry with CONT.
                                        if stopped { work.trace.observe_entry(); }
                                        if wait.release.vfork_child().is_some() { work.trace.record(work.cpu.syscall_result()); }
                                        job.waiting = None;
                                        if stopped { maintenance = true; break SliceOutcome::Yield { instructions: 0 }; }
                                        continue;
                                    }
                                }
                                if let Some(crate::run_queue::WaitState::Custody(wait)) = &job.waiting {
                                    if wait.ready() { job.waiting=None; }
                                    else { maintenance=true;break SliceOutcome::Yield {instructions:0}; }
                                }
                                if let Some(crate::run_queue::WaitState::Signal(wait)) = &job.waiting {
                                    if !snapshot.quiesced() {
                                    if let Some(value) = crate::profile::user(work.memory.as_deref_mut().expect("signal wait View"), |memory| wait.check(&snapshot.io_signals, memory, &snapshot.io_routes.namespace, snapshot.io_wake.as_ref())) {
                                        work.trace.finish(&mut work.cpu, value.unwrap_or_else(|e| 0u64.wrapping_sub(e.0 as u64)));
                                        job.waiting = None;
                                        continue;
                                    }
                                }
                                    }
                                // Completion producers may hold resource locks. Publish a return
                                // stop here, on the owning worker, before the next signal or instruction.
                                if !(snapshot.io_signals.has_pending_frame() || job.waiting.as_ref().is_some_and(crate::run_queue::WaitState::copy_pending)) && work.trace.take_return(|| !snapshot.io_signals.trace_stopped())
                                    && (snapshot.io_signals.trace_syscall_stop(false,||execution_state(&mut work.cpu, &mut engine))
                                        || snapshot.io_signals.trace_single_step() && crate::profile::syscall_step(&snapshot.io_signals, &mut work.cpu, &mut engine)) {
                                    maintenance=true;break SliceOutcome::Yield {instructions:0};
                                }
                                if let Some(crate::run_queue::WaitState::Child(wait)) = &job.waiting {
                                    if !snapshot.quiesced() {
                                    if let Some(value) = crate::profile::user(work.memory.as_deref_mut().expect("child wait View"), |memory| wait.check(&snapshot.children, &snapshot.io_signals, &snapshot.io_routes.namespace, snapshot.io_signals.group(), memory, snapshot.io_wake.as_ref())) {
                                        work.trace.finish(&mut work.cpu, value.unwrap_or_else(|e| 0u64.wrapping_sub(e.0 as u64)));
                                        job.waiting = None;
                                        continue;
                                    }
                                }
                                    }
                                if let Some((sig, shared, action)) = snapshot.next_io_signal() {
                                    let disposition = trames_kernel::signal::disposition(sig, action);
                                    let namespace_init = snapshot.io_routes.namespace.is_nested() && snapshot.task_ids.tgid == 1;
                                    let boundary = retained.boundary(
                                        job.waiting.as_ref(), snapshot.io_signals.has_pending_frame(),
                                        job.pending_cpu.is_some() || job.checkpoint.is_some(),
                                        job.hardware_wait.as_deref(), job.gpu_pending.as_ref(),
                                    );
                                    let stop_held = boundary.holds_stop();
                                    #[cfg(feature = "guest-amd64")]
                                    if sig != 9 && !stop_held && snapshot.io_signals.is_traced()
                                        && work.cpu.syscall_number() == 34
                                        && matches!(job.waiting, Some(crate::run_queue::WaitState::Signal(_)))
                                        && matches!(disposition, trames_kernel::signal::Disposition::Ignore | trames_kernel::signal::Disposition::Handler) {
                                        // Linux exposes the internal pause restart result at
                                        // syscall-exit-stop before the signal-delivery stop.
                                        work.trace.mark_pause_restart();
                                        work.trace.finish(&mut work.cpu, 0u64.wrapping_sub(514));
                                        job.waiting = None;
                                        continue;
                                    }
                                    if sig!=9 && !stop_held && snapshot.io_signals.trace_point(sig,Some(shared),||execution_state(&mut work.cpu, &mut engine)) {
                                        maintenance=true;break SliceOutcome::Yield {instructions:0};
                                    }
                                    if action.handler == 0 && namespace_init && !matches!(sig, 9 | 19) || disposition == trames_kernel::signal::Disposition::Ignore {
                                        snapshot.io_signals.take(sig, shared);
                                        continue;
                                    }
                                    if disposition == trames_kernel::signal::Disposition::Terminate {
                                        snapshot.io_signals.lifecycle().request_exit(sig as i32);
                                        continue;
                                    }
                                    if disposition == trames_kernel::signal::Disposition::Stop && !stop_held {
                                        if sig!=19 && snapshot.io_routes.directory.orphaned(&snapshot.io_signals) {
                                            snapshot.io_signals.take(sig,shared);continue;
                                        }
                                        if snapshot.io_signals.lifecycle().consume_stop(sig,||snapshot.io_signals.take(sig,shared).is_some()) {
                                            maintenance=true;break SliceOutcome::Yield {instructions:0};
                                        }
                                        continue;
                                    }
                                    if disposition == trames_kernel::signal::Disposition::Handler {
                                        if let Some(file) = retained.file() { file.fuse_interrupt(); }
                                    }
                                    if disposition == trames_kernel::signal::Disposition::Handler && boundary.allows_handler() {
                                        if let Err(error) = work.cpu.materialize_execution_state(&mut engine) {
                                            break SliceOutcome::Fault(error);
                                        }
                                        #[cfg(feature = "guest-amd64")]
                                        work.trace.resolve_pause_restart(&mut work.cpu, true);
                                        if let Some((action, info)) = snapshot.actions.take_handler(&snapshot.io_signals, sig, shared) {
                                            let io = job.io.take().as_ref().map(crate::run_queue::IoCall::from).or(job.retry.take());
                                            let delivery = crate::run_queue::Delivery::new(sig, info, action, job.waiting.take(), io);
                                            let Some(delivered) = crate::profile::user(work.memory.as_deref_mut().expect("signal completion View"), |memory| delivery.progress(memory)) else {
                                                if let Some(signal) = &snapshot.io_wake { delivery.bind(signal); }
                                                parked = Some(crate::run_queue::WaitState::Delivery(delivery));
                                                break SliceOutcome::Yield { instructions: 0 };
                                            };
                                            if delivered.completion.as_ref().is_some_and(|completion|completion.io.is_some()) { syscalls += 1; }
                                            match crate::profile::user(work.memory.as_deref_mut().expect("signal View"), |memory| snapshot.finish_delivery(&mut work.cpu, memory, &mut work.trace, delivered)) {
                                                Ok(Some(fault)) => {
                                                    parked=Some(crate::run_queue::WaitState::page(crate::run_queue::PageWait::new(fault.wait)));
                                                    break SliceOutcome::Yield { instructions:0 };
                                                }
                                                Err(_) => { snapshot.io_signals.lifecycle().request_exit(11); },
                                                Ok(None) => {},
                                            }
                                            continue;
                                        }
                                        continue;
                                    }
                                }
                                if let Some(crate::run_queue::WaitState::Delivery(delivery)) = &job.waiting {
                                    if !delivery.ready() {
                                        parked = job.waiting.take();
                                        break SliceOutcome::Yield { instructions: 0 };
                                    }
                                    let delivered = crate::profile::user(work.memory.as_deref_mut().expect("signal completion View"), |memory| delivery.progress(memory));
                                    if let Some(delivered) = delivered {
                                        if let Err(error) = work.cpu.materialize_execution_state(&mut engine) {
                                            break SliceOutcome::Fault(error);
                                        }
                                        job.waiting = None;
                                        if delivered.completion.as_ref().is_some_and(|completion|completion.io.is_some()) { syscalls += 1; }
                                        match crate::profile::user(work.memory.as_deref_mut().expect("signal View"), |memory| snapshot.finish_delivery(&mut work.cpu, memory, &mut work.trace, delivered)) {
                                            Ok(Some(fault)) => {
                                                parked=Some(crate::run_queue::WaitState::page(crate::run_queue::PageWait::new(fault.wait)));
                                                break SliceOutcome::Yield { instructions:0 };
                                            }
                                            Err(_) => { snapshot.io_signals.lifecycle().request_exit(11); },
                                            Ok(None) => {},
                                        }
                                    } else if delivery.external() {
                                        parked = job.waiting.take();
                                        break SliceOutcome::Yield { instructions: 0 };
                                    } else { job.waiting=None; }
                                    continue;
                                }
                                if snapshot.io_signals.has_pending_frame() {
                                    if matches!(&job.waiting, Some(crate::run_queue::WaitState::Page(wait, _)) if !wait.ready()) {
                                        parked=job.waiting.take();
                                        break SliceOutcome::Yield { instructions:0 };
                                    }
                                    job.waiting=None;
                                    if let Err(error) = work.cpu.materialize_execution_state(&mut engine) {
                                        break SliceOutcome::Fault(error);
                                    }
                                    match snapshot.resume_io_frame(&mut work.cpu, work.memory.as_deref_mut().expect("original signal frame View")) {
                                        Ok((Some(fault), _)) => {
                                            parked=Some(crate::run_queue::WaitState::page(crate::run_queue::PageWait::new(fault.wait)));
                                            break SliceOutcome::Yield { instructions:0 };
                                        }
                                        Err((_, true)) => {
                                            snapshot.bad_sigreturn(&mut work.cpu, work.memory.as_deref_mut().expect("original signal return View"));
                                            work.trace.record(work.cpu.syscall_result());
                                        }
                                        Err((_, false)) => { snapshot.io_signals.lifecycle().request_exit(11); },
                                        Ok((None, true)) => work.trace.record(work.cpu.syscall_result()),
                                        Ok((None, false)) => {},
                                    }
                                    continue;
                                }
                            }
                            if let Some(crate::run_queue::WaitState::Cgroup(deadline)) = &job.waiting {
                                if *deadline > Instant::now() {
                                    parked = job.waiting.take();
                                    break SliceOutcome::Yield { instructions: 0 };
                                }
                                job.waiting = None;
                            }
                            work.trace.flush();
                            if let Some(crate::run_queue::WaitState::Page(wait, _)) = &job.waiting {
                                if wait.ready() { job.waiting = None; }
                            }
                            if let Some(crate::run_queue::WaitState::Barrier(wait)) = &job.waiting {
                                if let Some(value) = wait.finish() { work.trace.finish(&mut work.cpu, value); job.waiting=None; continue; }
                                maintenance=true; break SliceOutcome::Yield { instructions:0 };
                            }
                            if let Some(crate::run_queue::WaitState::Policy(wait)) = &job.waiting {
                                if let Some(result)=wait.run() {
                                    work.trace.finish(&mut work.cpu, result.unwrap_or_else(|e|0u64.wrapping_sub(e.0 as u64)));
                                    job.waiting=None;continue;
                                }
                                maintenance=true;break SliceOutcome::Yield {instructions:0};
                            }
                            if let Some(crate::run_queue::WaitState::Namespace(wait)) = &job.waiting {
                                if let Some((state, result)) = wait.run() {
                                    work.finish_namespaces(state, result);
                                    job.waiting = None;
                                    continue;
                                }
                                maintenance = true;
                                break SliceOutcome::Yield { instructions: 0 };
                            }
                            if work.syscalls.as_ref().is_some_and(|s|s.quiesced()) {
                                if job.hardware_wait.as_ref().is_some_and(|w|w.ready()) {job.hardware_wait=None;}
                                let kernel_pending=job.pending_cpu.is_some()
                                    || job.gpu_pending.as_ref().is_some_and(|g|g.compile.is_some())
                                    || crate::run_queue::Retained::new(job.io.as_ref(), job.retry.as_ref()).committed();
                                if !kernel_pending {maintenance=true;break SliceOutcome::Yield {instructions:0};}
                            }
                            if let Some(epoch) = &epoch {
                                if job.uring.is_none() { job.uring = work.syscalls.as_ref().and_then(|snapshot| snapshot.direct.uring_background(work.pid, &epoch.io_target)); }
                                if let Some(ring) = &mut job.uring {
                                    if let Some(perf)=&perf_execution {perf.kernel(true);}
                                    match crate::profile::user(work.memory.as_deref_mut().expect("source task View"), |memory| ring.progress(memory)) {
                                        Ok(true) => {},
                                        Ok(false) => {
                                            job.maintenance_scope = true;
                                            vm_checkpoint = true;
                                            break SliceOutcome::Yield { instructions: 0 };
                                        }
                                        Err(error) => {
                                            epoch.fail_host_io(error);
                                            maintenance = true;
                                            break SliceOutcome::Yield { instructions: 0 };
                                        }
                                    }
                                    if !ring.active() { job.uring = None; }
                                    if let Some(perf)=&perf_execution {perf.kernel(false);}
                                }
                                if job.hardware_wait.as_ref().is_some_and(|wait| !wait.ready())
                                    || job.waiting.is_some()
                                    || job.io.as_ref().is_some_and(|io| !io.signal.ready() && !io.wake_deadline().is_some_and(|d| d <= Instant::now()))
                                    || job.gpu_pending.as_ref().is_some_and(|gpu| gpu.waiting()) {
                                    maintenance = true; break SliceOutcome::Yield { instructions: 0 };
                                }
                                job.hardware_wait = None;
                            }
                            if let Some(pending) = job.gpu_pending.take() {
                                if let Some(perf)=&perf_execution {perf.kernel(false);}
                                let _guest_access = trames_memory::userfault::UserAccessScope::for_memory(work.memory.as_deref().expect("worker view"));
                                let accepted = pending.compile.is_some();
                                let call = pending.call;
                                if !accepted && credit == 0 {
                                    let Some(claimed) = work.control.claim() else { job.gpu_pending = Some(pending); yielded = !work.control.stopped(); break SliceOutcome::Yield { instructions: 0 }; };
                                    credit = claimed;
                                }
                                let epoch = epoch.as_ref().expect("GPU cohort wait");
                                match pending.progress(work.gpu.as_ref().expect("GPU authority"), work.memory.as_deref_mut().expect("worker view"), work.pid, &epoch.io_target, &mut gpu_stats, epoch.progress.load(Ordering::Relaxed)) {
                                    crate::gpu::Attempt::Complete(Ok(value)) => {
                                        if !accepted { instructions += 1; credit = credit.saturating_sub(1); }
                                        crate::profile::complete_native(&mut work.cpu, call.pc, value.value, value.fallback);
                                        continue;
                                    }
                                    crate::gpu::Attempt::Complete(Err(error)) => {
                                        gpu_stats.native_error(call.pc, call.operation, &error);
                                        let fault = native_fault(&mut work.cpu, error, call.pc, trames_vulkan::PROFILE, 1, &mut rejected_native);
                                        if let Some(result) = resolve_fault(work.syscalls.as_ref(), fault, &mut parked, &mut fatal_fault) {
                                            break result;
                                        }
                                        continue;
                                    }
                                    crate::gpu::Attempt::Blocked(pending) => {
                                        if !accepted && pending.compile.is_some() { instructions += 1; credit = credit.saturating_sub(1); }
                                        parked_gpu = Some(pending); break SliceOutcome::Yield { instructions: 0 };
                                    }
                                    crate::gpu::Attempt::Checkpoint => {
                                        assert!(!accepted, "cannot replay an accepted GPU compile");
                                        credit = credit.saturating_sub(1);
                                        vm_checkpoint = source_native(work, Some(epoch));
                                        break SliceOutcome::NativeCall { instructions: 0, pc: call.pc, module: trames_vulkan::PROFILE, function: 1 };
                                    }
                                }
                            }
                            if job.io.is_some() || job.retry.is_some() {
                                let snapshot = work.syscalls.as_ref().expect("retained I/O authority");
                                let began = snapshot.profile.then(Instant::now);
                                let saved_call = job.io.as_ref().map(crate::run_queue::IoCall::from)
                                    .or_else(|| job.retry.clone());
                                let result = crate::profile::user(work.memory.as_deref_mut().expect("retained I/O View"), |memory| { if let Some(pending) = job.io.take() {
                                    snapshot.direct.resume(pending, memory)
                                } else {
                                    let call = job.retry.take().unwrap();
                                    let tcp_handoff=call.tcp_liveness.is_some();
                                    let _tcp_liveness=call.tcp_liveness;
                                    if let Some(message) = call.message {
                                        snapshot.direct.start_retained_message(message, memory, work.pid, &epoch.as_ref().unwrap().io_target)
                                    } else if let Some(binder) = call.binder {
                                        snapshot.direct.start_retained_binder(binder, memory, work.pid, &epoch.as_ref().unwrap().io_target)
                                    } else if let Some(aio) = call.aio {
                                        snapshot.direct.start_retained_aio(aio, memory, work.pid, &epoch.as_ref().unwrap().io_target)
                                    } else if let Some(file) = call.file {
                                        snapshot.direct.start_retained_file(file,call.number,call.args,memory,work.pid,&epoch.as_ref().unwrap().io_target)
                                    } else if let Some(uring) = call.uring {
                                        snapshot.direct.start_retained_uring(uring, call.args, memory, work.pid, &epoch.as_ref().unwrap().io_target)
                                    } else if let Some(socket) = call.retained_socket {
                                        snapshot.direct.start_retained_socket(socket,memory,work.pid,&epoch.as_ref().unwrap().io_target)
                                    } else if let Some(request) = call.flock {
                                        snapshot.direct.start_flock(request, call.args, memory,
                                            work.pid, &epoch.as_ref().unwrap().io_target)
                                    } else if let Some(request) = call.record {
                                        snapshot.direct.start_record_wait(request,call.args,memory,work.pid,&epoch.as_ref().unwrap().io_target)
                                    } else if let Some(file) = call.retained_byte {
                                        snapshot.direct.start_retained_byte(file, call.number, call.args,
                                            memory, work.pid,
                                            &epoch.as_ref().unwrap().io_target)
                                    } else if let Some(poll) = call.retained_poll {
                                        snapshot.direct.start_retained_poll(poll, call.args,
                                            memory, work.pid,
                                            &epoch.as_ref().unwrap().io_target, call.deadline)
                                    } else {
                                        snapshot.direct.start(call.number, call.args, memory,
                                            work.pid, &epoch.as_ref().unwrap().io_target, call.deadline).unwrap_or_else(||if tcp_handoff {trames_linux::IoAttempt::Checkpoint} else {panic!("admitted I/O retry")})
                                    }
                                } });
                                if let Some(began) = began { syscall_time += began.elapsed(); }
                                match result {
                                    trames_linux::IoAttempt::HostError(error) => { epoch.as_ref().expect("native I/O execution epoch").fail_host_io(error); maintenance=true; break SliceOutcome::Yield {instructions:0}; },
                                    trames_linux::IoAttempt::Complete(result) => {
                                        if let Some(call) = &saved_call { snapshot.io_signals.io.complete(call.number, call.args[3], result); }
                                        if saved_call.as_ref().is_some_and(|c|trames_linux::event_wait(c.number)) { snapshot.finish_event_mask(result); }
                                        work.trace.finish(&mut work.cpu, result.unwrap_or_else(|e| 0u64.wrapping_sub(e.0 as u64)));
                                        syscalls += 1;
                                        continue;
                                    }
                                    trames_linux::IoAttempt::Blocked(pending) => {
 if let Some(wait)=&pending.retained_poll {snapshot.begin_wait_mask(wait);}
                                        parked_io = Some(pending);
                                        break SliceOutcome::Yield { instructions: 0 };
                                    }
                                    trames_linux::IoAttempt::FileCheckpoint(file) => {
    let saved = saved_call.as_ref().expect("retained byte call");
    let call = crate::run_queue::IoCall::from_file_checkpoint(file, saved.number, saved.args);
    for (i,value) in call.args.iter().enumerate() {crate::profile::restore_argument(&mut work.cpu, i,*value);}
    crate::profile::restore_number(&mut work.cpu, call.number as u64);
    job.retry=Some(call);
    break SliceOutcome::Syscall {instructions:0};
},
trames_linux::IoAttempt::ByteCheckpoint(file) => {
    let saved = saved_call.as_ref().expect("retained byte call");
    let call = crate::run_queue::IoCall::from_byte(file, saved.number, saved.args);
    for (i,value) in call.args.iter().enumerate() {crate::profile::restore_argument(&mut work.cpu, i,*value);}
    crate::profile::restore_number(&mut work.cpu, call.number as u64);
    job.retry=Some(call);
    break SliceOutcome::Syscall {instructions:0};
},
trames_linux::IoAttempt::SocketCheckpoint(socket) => {
                                        for (i,value) in socket.args.iter().enumerate() {crate::profile::restore_argument(&mut work.cpu, i,*value);}
                                        crate::profile::restore_number(&mut work.cpu, socket.number as u64);
                                        job.retry=Some(crate::run_queue::IoCall::from_socket(socket));
                                        break SliceOutcome::Syscall {instructions:0};
                                    }
                                    trames_linux::IoAttempt::WaitCheckpoint(wait) => {
 let call=crate::run_queue::IoCall::from_wait(wait);
 for(i,value) in call.args.iter().enumerate(){crate::profile::restore_argument(&mut work.cpu, i,*value);}
 crate::profile::restore_number(&mut work.cpu, call.number as u64);job.retry=Some(call);
 break SliceOutcome::Syscall{instructions:0};
},
                                    trames_linux::IoAttempt::Checkpoint => {
                                        // An owner-blocked call can leave -EAGAIN
                                        // in x0. The joined path needs the original
                                        // entry ABI, including when SCM_RIGHTS
                                        // causes an ordinary byte wait to defer.
                                        let call = saved_call.as_ref().expect("accepted I/O arguments");
                                        for (i, value) in call.args.iter().enumerate() {
                                            crate::profile::restore_argument(&mut work.cpu, i, *value);
                                        }
                                        crate::profile::restore_number(&mut work.cpu,  call.number as u64);
                                        // A SIGPIPE/checkpoint must still reach the
                                        // original accepted OFD in the joined kernel.
                                        job.retry = saved_call.filter(|call| call.binder.is_some() || call.retained_socket.is_some() || call.retained_byte.is_some() || call.retained_poll.is_some() || call.tcp_liveness.is_some());
                                        break SliceOutcome::Syscall { instructions: 0 };
                                    }
                                }
                            }
                            // A pending SVC at ptrace entry has no accepted effects yet.
                            // Remote-memory servicing may wake this job while the
                            // debugger still owns that stop; retain the entry until resume.
                            if work.syscalls.as_ref().is_some_and(|s| if job.pending_cpu.is_some() { s.io_signals.trace_stopped() } else { s.quiesced() }) {
                                maintenance=true;break SliceOutcome::Yield {instructions:0};
                            }
                            if job.pending_cpu.is_none() {
                                if let Some(snapshot) = &work.syscalls {
                                    match snapshot.resume_rseq(&mut work.cpu, work.memory.as_deref_mut().expect("rseq View"), index) {
                                        Ok(true) => {},
                                        Ok(false) => continue,
                                        Err(fault) => {
                                            parked = Some(crate::run_queue::WaitState::page(crate::run_queue::PageWait::new(fault.wait)));
                                            break SliceOutcome::Yield { instructions: 0 };
                                        }
                                    }
                                }
                            }
                            if let Some(task) = work.syscalls.as_ref().and_then(|s| s.io_signals.cgroup()).filter(|task| epoch.is_some() && task.resource_limited()) {
                                let now = Instant::now();
                                let elapsed = now.saturating_duration_since(resource_start);
                                resource_start = now;
                                if let Some(deadline) = task.resource_deadline(now, elapsed).filter(|deadline| *deadline > now) {
                                    parked = Some(crate::run_queue::WaitState::Cgroup(deadline));
                                    break SliceOutcome::Yield { instructions: 0 };
                                }
                            }
                            if epoch.as_ref().is_some_and(|epoch| epoch.should_yield(index, began, instructions != 0 || syscalls != 0 || (!C::EXACT_INSTRUCTIONS && chunks != 0))) {
                                yielded = true;
                                break SliceOutcome::Yield { instructions: 0 };
                            }
                            if credit == 0 {
                                let Some(claimed) = work.control.claim() else {
                                    yielded = !work.control.stopped();
                                    break SliceOutcome::Yield { instructions: 0 };
                                };
                                credit = claimed;
                            }
                            #[cfg(feature = "guest-amd64")]
                            work.trace.resolve_pause_restart(&mut work.cpu, false);
                            let stepping = work.syscalls.as_ref().is_some_and(|s| s.io_signals.trace_single_step());
                            if stepping && work.syscalls.as_ref().is_some_and(|s| crate::profile::pending_step(&s.io_signals, &mut work.cpu, &mut engine)) {
                                maintenance=true;break SliceOutcome::Yield {instructions:0};
                            }
                            let budget = if stepping && C::EXACT_INSTRUCTIONS { credit.min(1) } else { credit };
                            work.cpu.set_single_step(stepping);
                            if !running {
                                if profile_native_overlap {
                                    let n = active.fetch_add(1, Ordering::Relaxed) + 1;
                                    peak.fetch_max(n, Ordering::Relaxed);
                                }
                                running = true;
                            }
                            let resumed_policy = matches!(job.pending_cpu,Some(SliceOutcome::Syscall {..})) && job.seccomp_entry.is_some();
                            let already_accounted = job.pending_cpu.is_some() && core::mem::take(&mut job.pending_accounted);
                            let fresh_entry = job.pending_cpu.is_none();
                            let inline_retired = 0;
                            let mut inline_error = None;
                            let mut inline_gpu = None;
                            let mut inline_continue = false;
                            let result = if let Some(pending) = job.pending_cpu.take() {
                                pending
                            } else {
                                if !interrupt_prepared {
                                    let interrupt = match C::begin_execution(&mut engine) {
                                        Ok(interrupt) => interrupt,
                                        Err(error) => break SliceOutcome::Fault(error),
                                    };
                                    if let Some(interrupt) = interrupt {
                                        if control_lease.as_ref().is_some_and(|lease|!lease.bind_interrupt(interrupt.clone()) || work.syscalls.as_ref().is_some_and(|s|s.frozen())) {maintenance=true;break SliceOutcome::Yield {instructions:0};}
                                        if execution_guard.as_ref().is_some_and(|guard| !guard.bind_interrupt(interrupt.clone())) {
                                            yielded = true; break SliceOutcome::Yield { instructions: 0 };
                                        }
                                        if let Some(epoch) = &epoch { epoch.bind_execution(index,began,interrupt); }
                                    }
                                    interrupt_prepared = true;
                                }
                                let perf_budget=perf_execution.as_mut().and_then(trames_vfs::perf::Execution::budget);
                                C::set_execution_deadline(&mut engine,perf_budget.and_then(|budget|Instant::now().checked_add(budget)));
                                let budget=if C::EXACT_INSTRUCTIONS {perf_budget.map_or(budget,|left|perf_pacing.limit(budget,left))} else {budget};
                                if let Some(perf)=&perf_execution {perf.kernel(false);}
                                let _guest_access = trames_memory::userfault::UserAccessScope::for_memory(work.memory.as_deref().expect("worker view"));
                                let perf_run_at=(C::EXACT_INSTRUCTIONS && perf_budget.is_some()).then(Instant::now);
                                let result = if C::EXACT_INSTRUCTIONS && work.cpu.inline_native_calls()
                                    && !stepping && !profile_native_overlap && perf_execution.is_none() {
                                    let mut calls = 0;
                                    let pid = work.pid;
                                    let gpu = &work.gpu;
                                    let mut handler = NativeContinuation(|memory: &mut View, call: trames_engine::NativeCall| {
                                        let trames_engine::NativeCall { pc, module, function, args } = call;
                                        if matches!(module, trames_video::PROFILE | trames_audio::PROFILE) { return None; }
                                        let result = if module == trames_vulkan::PROFILE {
                                            let (Some(epoch), Some(gpu)) = (epoch.as_ref(), gpu.as_ref()) else { return None; };
                                            match crate::profile::authorize_native(&mut registry, memory, pc, module, function) {
                                                Err(error) => Err(error),
                                                Ok(()) => {
                                                    let call = crate::gpu::Call { pc, operation: args[0], args };
                                                    match crate::gpu::Pending::new(call).progress(gpu, memory, pid, &epoch.io_target, &mut gpu_stats, epoch.progress.load(Ordering::Relaxed)) {
                                                        crate::gpu::Attempt::Complete(value) => value,
                                                        pending => { inline_gpu = Some(pending); return None; }
                                                    }
                                                }
                                            }
                                        } else { registry.invoke(memory, pc, module, function, args) };
                                        match result {
                                            Ok(value) => { calls += 1; Some(trames_engine::NativeReturn { value: value.value, fallback: value.fallback }) }
                                            Err(error) => { inline_error = Some(error); None }
                                        }
                                    });
                                    let result = work.cpu.run_scheduled_native(&mut engine,
                                        work.memory.as_deref_mut().expect("worker view"), budget,
                                        stepping || work.control.precise_budget() || perf_budget.is_some(), &mut handler);
                                    inline_continue = calls == 32 && matches!(result, SliceOutcome::Yield { instructions } if instructions < budget);
                                    result
                                } else {
                                    let control = &work.control;
                                    let snapshot = work.syscalls.as_ref();
                                    let continuation = || {
                                        !stepping && perf_budget.is_none() && !control.precise_budget()
                                            && !barrier_pending.load(Ordering::Relaxed)
                                            && snapshot.is_none_or(|s| {
                                                let signals = &s.io_signals;
                                                !s.quiesced() && signals.lifecycle().termination().is_none()
                                                    && !signals.has_pending_frame()
                                                    && !signals.trace_control_pending() && !signals.trace_single_step()
                                                    && signals.effective_affinity() & (1u64 << index) != 0
                                                    && !signals.has_cpu_deadline()
                                                    && signals.next_delivery(!signals.mask()).is_none()
                                                    && signals.cgroup().is_none_or(|task| !task.resource_limited() && !task.memory_controlled())
                                            })
                                    };
                                    let mut pause = crate::run_queue::mm_pause::Pause {
                                        epoch: epoch.as_deref(), domain: domain.as_ref(), slot: index,
                                        #[cfg(not(target_os="none"))]
                                        pid: work.pid,
                                        continuation: &continuation,
                                    };
                                    work.cpu.run_scheduled_memory_pause(&mut engine, &mut work.memory, budget,
                                        stepping || work.control.precise_budget() || perf_budget.is_some(), &mut pause)
                                };
                                if let (Some(at),SliceOutcome::Yield {instructions})=(perf_run_at,&result) {
                                    perf_pacing.observe(*instructions,at.elapsed());
                                }
                                chunks += 1;
                                result
                            };
                            // CPU loans ended before host syscall/native/fault handling.
                            if let Some(memory) = work.memory.as_deref_mut() { memory.refresh_mappings(); }
                            if perf_execution.is_none() {perf_execution=work.syscalls.as_ref().and_then(|snapshot|snapshot.perf_execution(index,work.cpu.program_counter()));}
                            if let (Some(snapshot),Some(perf))=(&work.syscalls,perf_execution.as_mut()) {
                                perf.boundary(work.cpu.program_counter(),snapshot.started.elapsed().as_nanos().min(u64::MAX as u128) as u64,false);
                                perf.kernel(matches!(result,SliceOutcome::Syscall {..}));
                            }
                            // Inspect CPU timers and limits at quantum boundaries and amortize checks
                            // for workloads repeatedly entering the kernel before a quantum.
                            if matches!(result, SliceOutcome::Yield { .. }) || chunks & 255 == 0 {
                                if let Some(snapshot) = &work.syscalls { snapshot.io_signals.check_cpu_timers(); }
                            }
                            if let Some(wait) = C::take_hardware_wait(&mut engine) {
                                let wait=work.syscalls.as_ref().and_then(|s|s.io_signals.cgroup()).and_then(|task|task.memory_pressure_task()).map_or_else(||wait.clone(),|task|task.hardware_wait(wait.clone()));
                                parked_hardware = Some(wait);
                                break result;
                            }
                            let retired = match &result {
                                SliceOutcome::Fault(_) => work.cpu.fault_retired() + inline_retired,
                                SliceOutcome::Yield { instructions }
                                | SliceOutcome::Syscall { instructions }
                                | SliceOutcome::NativeCall { instructions, .. } => *instructions,
                            };
                            pressure_progress |= retired != 0;
                            let retired = if already_accounted { 0 } else { retired };
                            instructions += retired;
                            credit = credit.saturating_sub(retired);
                            if profile_native_overlap {
                                if let Some(epoch) = &epoch { epoch.progress.fetch_add(retired, Ordering::Relaxed); }
                            }
                            if stepping && (matches!(&result, SliceOutcome::Yield { instructions: 1 }) && C::EXACT_INSTRUCTIONS
                                || matches!(&result, SliceOutcome::Fault(fault) if fault.is_single_step()))
                                && work.syscalls.as_ref().is_some_and(|s| s.io_signals.trace_step_stop(|| execution_state(&mut work.cpu, &mut engine))) {
                                maintenance=true;break SliceOutcome::Yield {instructions:0};
                            }
                            if let SliceOutcome::Fault(fault) = result {
                                if let Some(result) = resolve_fault(work.syscalls.as_ref(), fault, &mut parked, &mut fatal_fault) {
                                    break result;
                                }
                                continue;
                            }
                            if matches!(result, SliceOutcome::Syscall { .. }) {
                                if stepping && fresh_entry { work.trace.observe_entry(); }
                                if fresh_entry && work.syscalls.as_ref().is_some_and(|snapshot|snapshot.io_signals.trace_syscall_stop(true,||execution_state(&mut work.cpu, &mut engine))) {
                                    // SVC has advanced PC. Keep the decoded entry pending until CONT;
                                    // retries of this entry must not execute or account the instruction again.
                                    work.trace.observe_entry();
                                    job.pending_cpu=Some(result);
                                    job.pending_accounted=true;
                                    maintenance=true;break SliceOutcome::Yield {instructions:0};
                                }
                                #[cfg(feature = "guest-amd64")]
                                if !fresh_entry && work.syscalls.as_ref().is_some_and(|snapshot| snapshot.io_signals.take_trace_syscall_skip()) {
                                    // SYSEMU resumes after this accepted instruction without
                                    // executing the syscall; preserve the tracer's return value.
                                    work.trace.record(work.cpu.syscall_result());
                                    continue;
                                }
                                // Transfer only the local Box pointer across the
                                // borrow boundary; no View clone or message is made.
                                let mut memory = job.work.memory.take().expect("syscall View");
                                let perf_control=perf_execution.is_none() && matches!(crate::profile::number(&job.work.cpu),241|29);
                                if let Some(perf)=&perf_execution {perf.kernel(true);}
                                let step = crate::syscall_dispatch::execute_deferred(&mut job, &mut *memory, epoch.as_deref(), index, resumed_policy, result, &mut engine);
                                // Own open/enable must attach before the next run.
                                // Remote attachment is discovered at CPU boundaries.
                                if perf_control {perf_execution=job.work.syscalls.as_ref().and_then(|snapshot|snapshot.perf_execution(index,job.work.cpu.program_counter()));}
                                if let (Some(snapshot),Some(perf))=(&job.work.syscalls,perf_execution.as_mut()) {perf.boundary(0,snapshot.started.elapsed().as_nanos().min(u64::MAX as u128) as u64,true);perf.kernel(false);}
                                job.work.memory = Some(memory);
                                syscalls += step.syscalls;
                                syscall_time += step.time;
                                thread_exit = step.thread_exit;
                                parked = step.parked;
                                parked_io = step.io;
                                maintenance = step.maintenance;
                                yielded = step.yielded;
                                vm_checkpoint = step.scoped;
                                if let Some(outcome) = step.outcome { break outcome; }
                                continue;
                            }
                            if let SliceOutcome::NativeCall {
                                pc,
                                module,
                                function,
                                ..
                            } = &result
                            {
                                let _guest_access = trames_memory::userfault::UserAccessScope::for_memory(work.memory.as_deref().expect("worker view"));
                                work.cpu.clear_exclusive();
                                let args = crate::profile::native_arguments(&work.cpu);
                                let gpu = work.gpu.as_ref().filter(|_| *module == trames_vulkan::PROFILE && (epoch.is_some() || !matches!(args[0], 27 | 70 | 110 | 111 | 201 | 202)));
                                let video = work.gpu.as_ref().filter(|_| *module == trames_video::PROFILE);
                                let audio=work.audio.as_ref().filter(|_|*module==trames_audio::PROFILE);
                                let native = if let Some(error) = inline_error.take() { Err(error) } else if let Some(authority)=audio {
                                    crate::profile::authorize_native(&mut registry, work.memory.as_deref().expect("worker view"),*pc,*module,*function)
                                        .and_then(|()|crate::devices::audio_for_guest(&authority.context,Some(&authority.events),work.memory.as_deref_mut().expect("worker view"),args[0],args[1],args[2]).map_err(trames_accel::native::Error::Memory))
                                        .map(|value|trames_accel::native::Return {value,fallback:false})
                                } else if let Some(authority) = video {
                                    crate::profile::authorize_native(&mut registry, work.memory.as_deref().expect("worker view"), *pc, *module, *function)
                                        .and_then(|()| {
                                            let memory=work.memory.as_deref_mut().expect("worker view");
                                            crate::devices::video(&authority.video,authority.events.as_ref(),authority.images.as_ref(),memory,args[0],args[1],args[2])
                                        }
                                        .map(|value| trames_accel::native::Return { value, fallback: false })
                                        .map_err(trames_accel::native::Error::Memory))
                                } else if let Some(authority) = gpu {
                                    match if inline_gpu.is_some() { Ok(()) } else { crate::profile::authorize_native(&mut registry, work.memory.as_deref().expect("worker view"), *pc, *module, *function) } {
                                        Err(error) => Err(error),
                                        Ok(()) => if let Some(epoch) = &epoch {
                                            let call = crate::gpu::Call { pc: *pc, operation: args[0], args };
                                            match inline_gpu.take().unwrap_or_else(|| crate::gpu::Pending::new(call).progress(authority, work.memory.as_deref_mut().expect("worker view"), work.pid, &epoch.io_target, &mut gpu_stats, epoch.progress.load(Ordering::Relaxed))) {
                                                crate::gpu::Attempt::Complete(value) => value,
                                                crate::gpu::Attempt::Blocked(pending) => {
                                                    // An accepted asynchronous request owns its HLT
                                                    // retirement now, exactly like a blocking SVC.
                                                    if pending.compile.is_some() { instructions += 1; credit = credit.saturating_sub(1); }
                                                    parked_gpu = Some(pending); break SliceOutcome::Yield { instructions: 0 };
                                                }
                                                crate::gpu::Attempt::Checkpoint => { credit = credit.saturating_sub(1); vm_checkpoint = source_native(work, Some(epoch)); break result; }
                                            }
                                        } else {
                                            let (value, transfers) = crate::profile::user(work.memory.as_deref_mut().expect("worker view"), |memory| authority.context.invoke(memory, args[0], args[1], args[2], None));
                                            gpu_stats.record(*pc, args[0], &value, transfers);
                                            value.map_err(trames_accel::native::Error::Memory).map(|value| {
                                                let trames_vulkan::Invocation::Complete(value) = value else { unreachable!("test-only compile admission"); };
                                                trames_accel::native::Return { value, fallback: false }
                                            })
                                        }
                                    }
                                } else { registry.invoke_scoped(
                                    work.memory.as_deref_mut().expect("worker view"),
                                    *pc,
                                    *module,
                                    *function,
                                    args,
                                    || {
                                        if profile_native_overlap {
                                            let n =
                                                active_native.fetch_add(1, Ordering::Relaxed) + 1;
                                            peak_native.fetch_max(n, Ordering::Relaxed);
                                            NativeScope(Some(&active_native))
                                        } else {
                                            NativeScope(None)
                                        }
                                    },
                                ) };
                                match native {
                                    Ok(value) => {
                                        crate::profile::complete_native(&mut work.cpu, *pc, value.value, value.fallback);
                                        instructions += 1;
                                        credit = credit.saturating_sub(1);
                                        if !value.fallback && !stepping && !profile_native_overlap && perf_execution.is_none() && work.cpu.native_return(work.memory.as_deref_mut().expect("worker view"), credit) {
                                            instructions += 1;
                                            credit -= 1;
                                        }
                                        if stepping && work.syscalls.as_ref().is_some_and(|s| s.io_signals.trace_step_stop(||execution_state(&mut work.cpu, &mut engine))) {
                                            maintenance=true;break SliceOutcome::Yield {instructions:0};
                                        }
                                        continue;
                                    }
                                    Err(trames_accel::native::Error::Checkpoint) => {
                                        // Reserve the pending HLT before effects.
                                        // Original task/mm custody runs the cold
                                        // body on an existing source executor.
                                        credit = credit.saturating_sub(1);
                                        vm_checkpoint = source_native(work, epoch.as_deref());
                                        break result;
                                    }
                                    Err(error) => {
                                        if *module == trames_vulkan::PROFILE {
                                            gpu_stats.native_error(*pc, args[0], &error);
                                        }
                                        let fault = native_fault(&mut work.cpu, error, *pc, *module, *function, &mut rejected_native);
                                        if let Some(result) = resolve_fault(work.syscalls.as_ref(), fault, &mut parked, &mut fatal_fault) {
                                            break result;
                                        }
                                        continue;
                                    }
                                }
                            }
                            if !C::EXACT_INSTRUCTIONS && matches!(result,SliceOutcome::Yield {instructions:0}) {
                                // A cooperative physical interrupt is latched in
                                // this assignment. Requeue to obtain a fresh token.
                                yielded=true; break result;
                            }
                            if inline_continue { continue; }
                            if !stepping && !work.control.precise_budget()
                                && matches!(result, SliceOutcome::Yield { instructions } if instructions != 0)
                            {
                                // A cooperative backend retired complete blocks.
                                // Return unused credit and request a fresh quantum;
                                // no tiny prefix or VM checkpoint is needed.
                                work.control.refund(credit);
                                credit = 0;
                                continue;
                            }
                            if !matches!(result,
                                SliceOutcome::Yield { instructions } if !C::EXACT_INSTRUCTIONS || instructions == budget
                            ) {
                                break result;
                            }
                        }
                    }))
                    .ok();
                    // Complete on the original engine even after a caught panic;
                    // no parked/migrated task may carry an unobserved FP bank.
                    if let Err(error) = job.work.cpu.materialize_execution_state(&mut engine) {
                        outcome = Some(SliceOutcome::Fault(error));
                    }
                    if let Some(epoch) = &epoch { epoch.unbind_execution(index); }
                    C::finish_execution(&mut engine);
                    let work = &mut job.work;
                    if let Some(epoch) = epoch.as_ref().filter(|_|thread_exit.is_none() && !memory_policy_checkpoint && work.memory.is_some()) {
                        if job.uring.is_none() { job.uring = work.syscalls.as_ref().and_then(|snapshot| snapshot.direct.uring_background(work.pid, &epoch.io_target)); }
                        if let Some(ring) = &mut job.uring {
                            match crate::profile::user(work.memory.as_deref_mut().expect("source task View"), |memory| ring.progress(memory)) {
                                Ok(true) => {},
                                Ok(false) => { job.maintenance_scope = true; vm_checkpoint = true; },
                                Err(error) => epoch.fail_host_io(error),
                            }
                            if !ring.active() { job.uring = None; }
                        }
                    }
                    if matches!(outcome, Some(SliceOutcome::Syscall { .. })) && job.seccomp_entry.is_none() && job.retry.is_none() && thread_exit.is_none() {
                        if let Some(snapshot)=work.syscalls.as_ref() {
                            job.seccomp_entry=Some(snapshot.seccomp.entry_cpu(&work.cpu));
                        }
                    }
                    // Withdraw before requesting a checkpoint: this worker is
                    // already out of guest code and must not kick its next job.
                    if thread_exit.is_none() {
                        if let Some(snapshot) = &work.syscalls { snapshot.io_signals.rseq.preempt(); }
                    }
                    drop(execution_guard);
                    if let Some(epoch) = epoch.as_ref().filter(|epoch| epoch.source_lifecycle()) {
                        match &outcome {
                            None => epoch.fail_execution(crate::RuntimeError::Arguments("CPU worker panicked")),
                            Some(SliceOutcome::Fault(trames_engine::CpuFault::Host(error))) => epoch.fail_execution(crate::RuntimeError::Backend(error.clone())),
                            _ => {}
                        }
                    }
                    // Reuse credits across native returns. Refund only when this
                    // assignment ends, avoiding a global RMW pair per libc call.
                    // Syscall, deferred native, fault and yield request a checkpoint
                    // immediately, before the coordinator receives this message.
                    if thread_exit.is_none() && !maintenance && parked.is_none() && parked_hardware.is_none() && parked_io.is_none() && parked_gpu.is_none() && !yielded && !vm_checkpoint {
                        if epoch.as_ref().is_some_and(|epoch| epoch.source_lifecycle()) && matches!(outcome, Some(SliceOutcome::Syscall { .. } | SliceOutcome::NativeCall { .. })) {
                            if matches!(outcome, Some(SliceOutcome::NativeCall { .. })) { credit = credit.saturating_sub(1); }
                            vm_checkpoint = true;
                        } else if let Some(epoch) = epoch.as_ref().filter(|epoch| epoch.source_session()) {
                            if matches!(outcome, Some(SliceOutcome::Yield { .. })) { yielded = true; }
                            else if let Some(SliceOutcome::Fault(trames_engine::CpuFault::Host(error))) = &outcome { epoch.fail_execution(crate::RuntimeError::Backend(error.clone())); }
                            else if let Some(SliceOutcome::Fault(fault)) = &outcome {
                                epoch.fail_execution(crate::RuntimeError::Backend(format!("pid {} escaped worker fault {fault}", work.pid)));
                            }
                        } else {
                            #[cfg(all(test, trames_interpreter_conformance))]
                            work.control.handoff();
                            #[cfg(not(all(test, trames_interpreter_conformance)))]
                            unreachable!("production CPU execution requires source resources");
                        }
                    }
                    work.control.refund(credit);
                    drop(perf_execution);
                    let elapsed = began.elapsed();
                    if let Some(share) = cpu_share { share.account(elapsed); }
                    let after = work.cpu.decode_stats();
                    if running && profile_native_overlap {
                        active.fetch_sub(1, Ordering::Relaxed);
                    }
                    if let Some(snapshot) = &work.syscalls {
                        snapshot.direct.swap_scratch(&mut direct_scratch);
                        snapshot.direct.swap_disk_cache(&mut file_cache);
                    }
                    let stats = &mut job.stats;
                    if let Some(snapshot) = &work.syscalls {
                        snapshot.io_signals.finish_accounting(began,elapsed,index);
                    }
                    stats.elapsed += elapsed;
                    stats.after = after;
                    stats.worker = index;
                    stats.cpu_times[index] += elapsed;
                    stats.instructions += instructions;
                    stats.chunks += chunks;
                    stats.syscalls += syscalls;
                    stats.syscall_time += syscall_time;
                    stats.assignments += 1;
                    stats.gpu.merge(gpu_stats);
                    if let Some(snapshot) = &work.syscalls {
                        stats.direct_syscalls = snapshot.direct.completed();
                        stats.file_syscalls = snapshot.direct.file_completed();
                        stats.socket_syscalls = snapshot.direct.socket_completed();
                        stats.timer_syscalls = snapshot.direct.timer_completed();
                        stats.poll_syscalls = snapshot.direct.poll_completed();
                        stats.uring_syscalls = snapshot.direct.uring_completed();
                        stats.fd_syscalls = snapshot.direct.fd_control_completed();
                        stats.futex_wakes = snapshot.futex.completed();
                        stats.futex_woken = snapshot.futex.woken();
                        stats.futex_requeues = snapshot.futex.requeues();
                    }
                    registry.metrics.worker_calls = registry.metrics.calls;
                    stats.native.merge(core::mem::take(&mut registry.metrics));
                    stats.rejected_native = rejected_native.or(stats.rejected_native);
                    if let Some(lease)=control_lease {
                        let held=job.stop_hold().map(|held|held || vm_checkpoint || (!maintenance && !yielded && parked.is_none() && parked_hardware.is_none() && parked_io.is_none() && parked_gpu.is_none() && matches!(outcome,Some(SliceOutcome::Syscall{..}|SliceOutcome::NativeCall{..}|SliceOutcome::Fault(_)))));
                        lease.finish(held);
                    }
                    if let Some(task)=job.work.syscalls.as_ref().and_then(|s|s.io_signals.cgroup()) {
                        task.acknowledge();
                        if pressure_progress { task.finish_pressure_execution(); }
                    }
                    if thread_exit.is_some() { job.work.trace.replaced(); }
                    job.work.trace.suspend();
                    if let Some(memory) = job.work.memory.as_deref_mut() { memory.park_mappings(); }
                    // The same allocation retains CPU, translations and View;
                    // only its Box pointer enters the shared queues.
                    if let Some(epoch) = &epoch {
                        if vm_checkpoint {
                            if let Some(wait) = parked.take() { job.waiting = Some(wait); }
                            if let Some(wait) = parked_io.take() { job.io = Some(wait); }
                            if let Some(wait) = parked_hardware.take() { job.hardware_wait = Some(wait); }
                            if let Some(wait) = parked_gpu.take() { job.gpu_pending = Some(wait); }
                            epoch.checkpoint(job, outcome.expect("scoped CPU outcome"));
                            continue;
                        }
                        if maintenance { epoch.park_maintenance(job); continue; }
                        if let Some(wait) = parked_hardware { epoch.park_hardware(job, wait); continue; }
                        if let Some(pending) = parked_io { epoch.park_io(job, pending); continue; }
                        if let Some(pending) = parked_gpu { epoch.park_gpu(job, pending); continue; }
                        if parked.is_some() || yielded { epoch.park(job, parked); continue; }
                        let mut completed = if let Some(status)=thread_exit {
                            job.finish_retired(outcome, epoch.progress.load(Ordering::Relaxed),status)
                        } else {job.finish(outcome, epoch.progress.load(Ordering::Relaxed))};
                        // The returned CPU publishes completion. Original
                        // membership also covers cold Rc/Memory projections;
                        // their actual owner finishes it on the Retired event.
                        completed.fatal_fault = fatal_fault;
                        epoch.finish(completed);
                    } else {
                        if let Some(wait) = parked { job.waiting = Some(wait); }
                        if done.send(Event::<C>::Done(Box::new(job.finish(outcome, 0)))).is_err() { return; }
                    }
                    }
                    // Bound descriptors by host workers, not queued guest
                    // tasks, and release orphan handles at the cohort boundary.
                    file_cache = trames_vfs::DiskReadCache::default();
                    if epoch.is_some() && done.send(Event::<C>::EpochStopped(index)).is_err() { return; }
                }
            }
    }
}

#[cfg(not(target_os = "none"))]
impl<C: Cpu> Drop for Pool<C> {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Relaxed);
        let controls: Vec<_> = self
            .workers
            .iter()
            .filter_map(|slot| {
                slot.lock()
                    .unwrap()
                    .as_ref()
                    .map(|worker| (worker.control.clone(), worker.epoch.clone()))
            })
            .collect();
        for (control, epoch) in controls {
            if let Some(control) = control {
                control.close(crate::execution_control::End::Cancelled);
            }
            if let Some(epoch) = epoch {
                epoch.cancel();
            }
        }
        // Parked resource jobs retain their own completion and original View.
        // Collect the CPU actors before draining the existing native I/O pool.
        while self.workers.iter().any(|slot| {
            slot.lock()
                .unwrap()
                .as_ref()
                .is_some_and(|w| w.control.is_some())
        }) {
            match self.event_timeout(Duration::from_millis(10)) {
                Ok(Some(Event::<C>::Done(_) | Event::<C>::EpochStopped(_))) => {}
                #[cfg(all(test, trames_interpreter_conformance))]
                Ok(Some(Event::<C>::VmReady | Event::<C>::Idle | Event::<C>::Retired)) => {}
                Ok(None) => {
                    for slot in self.workers.iter() {
                        if let Some(worker) = slot.lock().unwrap().as_mut() {
                            if worker.join.is_finished() {
                                worker.control = None;
                            }
                        }
                    }
                }
                Err(()) => break,
            }
        }
        for slot in self.workers.iter() {
            let worker = slot.lock().unwrap().take();
            let Some(worker) = worker else { continue };
            drop(worker.send);
            let _ = worker.join.join();
        }
        self.disk.shutdown();
    }
}

#[cfg(all(test, trames_interpreter_conformance))]
#[path = "workers/tests.rs"]
mod tests;

#[cfg(all(test, trames_interpreter_conformance))]
#[path = "workers_uring_tests.rs"]
mod uring_tests;

#[cfg(test)]
mod perf_pacing_tests {
    use super::*;
    #[test]
    fn deadline_pacing_preserves_instruction_and_single_step_limits() {
        let mut pacing = PerfPacing::default();
        assert_eq!(pacing.limit(1, Duration::from_secs(1)), 1);
        assert_eq!(pacing.limit(0, Duration::from_secs(1)), 0);
        pacing.observe(0, Duration::ZERO);
        pacing.observe(1000, Duration::from_millis(1));
        let count = pacing.limit(10000, Duration::from_micros(100));
        assert!((100..=125).contains(&count));
        assert!(Duration::from_micros(count) <= Duration::from_micros(125));
        assert_eq!(pacing.limit(1, Duration::from_secs(1)), 1);
    }
}
