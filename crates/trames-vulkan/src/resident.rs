// SPDX-License-Identifier: GPL-3.0-or-later
//! In-kernel side of a Vulkan device. The connector runs locally and must
//! marshal owned records before crossing a device boundary. Never send a
//! Rust capability, a guest address as a host pointer, or a memory loan.
use crate::{Budget, Invocation, JobSubscription, RecordingAdmission, TransferMetrics};
use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    any::Any,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};
use trames_graphics::ImageFds;
use trames_memory::{Access, CpuMemory, MemoryError};
use trames_shared::{collections::CatalogMap, state::Catalog, time::Instant, IoSignal, Readiness};

const INITIALIZATION_FAILED: u64 = -3i64 as u64;
const DEVICE_LOST: u64 = -4i64 as u64;

pub trait Buffers {
    fn read(&self, address: u64, out: &mut [u8]) -> Result<(), MemoryError>;
    fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), MemoryError>;
    fn check(&self, address: u64, len: usize, access: Access) -> Result<(), MemoryError>;
}
impl<M: CpuMemory> Buffers for M {
    fn read(&self, address: u64, out: &mut [u8]) -> Result<(), MemoryError> {
        CpuMemory::read(self, address, out)
    }
    fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), MemoryError> {
        CpuMemory::write(self, address, bytes)
    }
    fn check(&self, address: u64, len: usize, access: Access) -> Result<(), MemoryError> {
        CpuMemory::check(self, address, len, access)
    }
}

/// Preserve the original display identity alongside the VFS-issued token.
pub type DisplaySession = Arc<dyn Send + Sync>;
pub type SurfaceLease = Option<Arc<dyn Any + Send + Sync>>;

pub trait Device: Send + Sync {
    fn open(&self, budget: Budget) -> Result<Arc<dyn Graph>, i32>;
}
pub enum Submission {
    Complete(u64),
    Pending(Arc<dyn Job>),
    Checkpoint,
}
/// A recording can only finish inline or defer to control admission.
pub enum Recording {
    Fallback,
    Busy,
    Complete(u64),
}
pub trait Graph: Send + Sync {
    fn invoke(
        &self,
        request: &mut Request<'_>,
        memory: &mut dyn Buffers,
    ) -> Result<Submission, MemoryError>;
    fn surface(&self, id: u64) -> SurfaceLease;
    fn try_recording(
        &self,
        _op: u64,
        _args: [u64; 16],
        _memory: &mut dyn Buffers,
        _metrics: &mut TransferMetrics,
    ) -> Result<Recording, MemoryError> {
        Ok(Recording::Fallback)
    }
}
/// Created by the device before returning Pending. The original producer
/// owns its resources through completion even when the caller disappears.
/// subscribe precedes the deciding poll. A deadline also schedules a poll.
/// Cancellation may race a poll and must wake the original subscribers.
pub trait Job: Send + Sync {
    fn subscribe(&self, signal: &Arc<IoSignal>) -> JobSubscription;
    fn poll(
        &self,
        memory: &mut dyn Buffers,
        metrics: &mut TransferMetrics,
    ) -> Result<Option<u64>, MemoryError>;
    fn cancel(&self);
    fn deadline(&self) -> Option<Instant> {
        None
    }
    fn is_compile(&self) -> bool {
        false
    }
}

pub struct Request<'a> {
    pub operation: u64,
    pub args: [u64; 16],
    pub authenticated: Option<(DisplaySession, u64)>,
    pub images: Option<&'a Arc<dyn ImageFds>>,
    pub surface: SurfaceLease,
    pub metrics: &'a mut TransferMetrics,
    domains: &'a AtomicU64,
    children: Vec<(u64, Arc<dyn Graph>)>,
    retiring: bool,
}
impl Request<'_> {
    /// Return the high word of a fresh handle namespace. Publication follows
    /// successful marshalling, before the caller releases the original lease.
    pub fn register(&mut self, graph: Arc<dyn Graph>) -> Option<u64> {
        let id = self
            .domains
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n <= u32::MAX as u64).then_some(n + 1)
            })
            .ok()?;
        self.children.push((id, graph));
        Some(id)
    }
    pub fn retire(&mut self) {
        self.retiring = true;
    }
}

#[derive(Clone, Default)]
pub struct Display(Arc<Activity>);
#[derive(Default)]
struct Activity {
    device: Option<Arc<dyn Device>>,
    suspended: AtomicBool,
    contexts: Catalog<Vec<Weak<Readiness>>>,
}
impl Display {
    pub fn with_device(device: Arc<dyn Device>) -> Self {
        Self(Arc::new(Activity {
            device: Some(device),
            ..Default::default()
        }))
    }
    pub(crate) fn register(&self, ready: &Arc<Readiness>) {
        self.0.contexts.edit(|live| {
            live.retain(|r| r.strong_count() != 0);
            live.push(Arc::downgrade(ready));
        });
    }
    pub fn suspended(&self) -> bool {
        self.0.suspended.load(Ordering::Acquire)
    }
    /// Fence new admissions. Already submitted work belongs to the device,
    /// which must drain it before actually suspending the hardware.
    pub fn set_suspended(&self, value: bool) {
        if self.0.suspended.swap(value, Ordering::AcqRel) && !value {
            self.0.contexts.with_snapshot(|live| {
                for ready in live.iter().filter_map(Weak::upgrade) {
                    ready.notify_atomic();
                }
            });
        }
    }
}

#[derive(Clone, Default)]
struct Table {
    closed: bool,
    entries: CatalogMap<u64, Arc<dyn Job>>,
}
#[derive(Default)]
pub(crate) struct Jobs(Catalog<Table>);
impl Jobs {
    fn get(&self, id: u64) -> Option<Arc<dyn Job>> {
        self.0.inspect(|t| t.entries.get(&id).cloned())
    }
    fn remove(&self, id: u64) -> Option<Arc<dyn Job>> {
        self.0.edit(|t| t.entries.remove(&id))
    }
    pub(crate) fn abandon(&self, id: u64) {
        if let Some(job) = self.remove(id) {
            job.cancel();
        }
    }
    pub(crate) fn close(&self) {
        let old = self.0.edit(|t| {
            t.closed = true;
            core::mem::take(&mut t.entries)
        });
        for (_, job) in old.iter() {
            job.cancel();
        }
    }
}
impl Drop for Jobs {
    fn drop(&mut self) {
        self.close();
    }
}

pub struct Backend {
    budget: Budget,
    display: Display,
    domain: u64,
    domains: Arc<AtomicU64>,
    graph: Option<Arc<dyn Graph>>,
    children: Vec<Self>,
    retiring: bool,
    next_job: u32,
    pub(crate) jobs: Arc<Jobs>,
    pub(crate) transfers: TransferMetrics,
}
impl Backend {
    pub fn with_budget(budget: Budget) -> Self {
        Self::graph(
            budget,
            Display::default(),
            0,
            Arc::new(AtomicU64::new(1)),
            None,
        )
    }
    fn graph(
        budget: Budget,
        display: Display,
        domain: u64,
        domains: Arc<AtomicU64>,
        graph: Option<Arc<dyn Graph>>,
    ) -> Self {
        Self {
            budget,
            display,
            domain,
            domains,
            graph,
            children: Vec::new(),
            retiring: false,
            next_job: 0,
            jobs: Arc::default(),
            transfers: TransferMetrics::default(),
        }
    }
    pub fn with_display(mut self, display: Display) -> Self {
        self.display = display;
        self
    }
    pub(crate) fn host_display(&self) -> Display {
        self.display.clone()
    }
    pub(crate) fn graph_domain(&self) -> u64 {
        self.domain
    }
    pub(crate) fn take_graphs(&mut self) -> Vec<Self> {
        core::mem::take(&mut self.children)
    }
    pub(crate) fn graph_finished(&self) -> bool {
        self.retiring && self.jobs.0.inspect(|t| t.entries.is_empty())
    }
    pub(crate) fn surface_lease(&self, id: u64) -> SurfaceLease {
        self.graph.as_ref()?.surface(id)
    }
    fn closed(&self) -> bool {
        self.retiring || self.jobs.0.inspect(|t| t.closed)
    }
    pub(crate) fn parallel_recording(op: u64) -> bool {
        crate::protocol::records_only(op) || matches!(op, 39 | 276 | 277)
    }
    pub(crate) fn try_recording(
        &self,
        memory: &mut impl CpuMemory,
        operation: u64,
        args: [u64; 16],
    ) -> RecordingAdmission {
        let Some(graph) = &self.graph else {
            return RecordingAdmission::Fallback;
        };
        if self.closed() {
            return RecordingAdmission::Fallback;
        }
        let mut metrics = TransferMetrics::default();
        let result = match graph.try_recording(operation, args, memory, &mut metrics) {
            Ok(Recording::Busy) => return RecordingAdmission::Busy,
            Ok(Recording::Fallback) => return RecordingAdmission::Fallback,
            Ok(Recording::Complete(value)) => Ok(Invocation::Complete(value)),
            Err(e) => Err(e),
        };
        RecordingAdmission::Complete((result, metrics))
    }
    pub(crate) fn invoke_graph(
        &mut self,
        memory: &mut impl CpuMemory,
        operation: u64,
        args: [u64; 16],
        authenticated: Option<(DisplaySession, u64)>,
        images: Option<&Arc<dyn ImageFds>>,
        surface: Option<SurfaceLease>,
    ) -> Result<Invocation, MemoryError> {
        if self.closed() {
            return Ok(Invocation::Complete(DEVICE_LOST));
        }
        if self.graph.is_none() {
            let Some(device) = &self.display.0.device else {
                return Ok(Invocation::Complete(INITIALIZATION_FAILED));
            };
            self.graph = Some(match device.open(self.budget.clone()) {
                Ok(graph) => graph,
                Err(e) => return Ok(Invocation::Complete(e as i64 as u64)),
            });
        }
        let mut request = Request {
            operation,
            args,
            authenticated: authenticated.filter(|_| matches!(operation, 110 | 111)),
            images: images.filter(|_| matches!(operation,14|240..=242|272..=275)),
            surface: surface.flatten(),
            metrics: &mut self.transfers,
            domains: &self.domains,
            children: Vec::new(),
            retiring: false,
        };
        let result = self.graph.as_ref().unwrap().invoke(&mut request, memory)?;
        if matches!(result, Submission::Checkpoint) {
            return Ok(Invocation::Checkpoint);
        }
        self.retiring |= request.retiring;
        for (id, graph) in request.children {
            self.children.push(Self::graph(
                self.budget.clone(),
                self.display.clone(),
                id,
                self.domains.clone(),
                Some(graph),
            ));
        }
        match result {
            Submission::Complete(value) => Ok(Invocation::Complete(value)),
            Submission::Checkpoint => unreachable!(),
            Submission::Pending(job) => {
                // The graph's exclusive lease serializes producers. Never
                // replace an outstanding ticket when the wire word wraps.
                let id = self.jobs.0.edit(|t| {
                    if t.closed || t.entries.len() == u32::MAX as usize {
                        return None;
                    }
                    let mut n = self.next_job;
                    loop {
                        n = n.wrapping_add(1).max(1);
                        let id = (self.domain << 32) | u64::from(n);
                        if !t.entries.contains_key(&id) {
                            t.entries.insert(id, job.clone());
                            return Some(id);
                        }
                    }
                });
                if let Some(id) = id {
                    self.next_job = id as u32;
                    Ok(Invocation::Pending(id))
                } else {
                    job.cancel();
                    Ok(Invocation::Complete(DEVICE_LOST))
                }
            }
        }
    }
    pub(crate) fn job_deadline(&self, id: u64) -> Option<Instant> {
        self.jobs.get(id)?.deadline()
    }
    pub(crate) fn is_compile(&self, id: u64) -> bool {
        self.jobs.get(id).is_some_and(|j| j.is_compile())
    }
    pub(crate) fn subscribe_job(&self, id: u64, signal: &Arc<IoSignal>) -> Option<JobSubscription> {
        Some(self.jobs.get(id)?.subscribe(signal))
    }
    pub(crate) fn poll(
        &mut self,
        memory: &mut impl CpuMemory,
        id: u64,
    ) -> Result<Option<u64>, MemoryError> {
        let Some(job) = self.jobs.get(id) else {
            return Ok(Some(DEVICE_LOST));
        };
        let result = job.poll(memory, &mut self.transfers);
        if !matches!(result, Ok(None)) {
            self.jobs.remove(id);
        }
        result
    }
}
