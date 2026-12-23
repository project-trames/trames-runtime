// SPDX-License-Identifier: GPL-3.0-or-later
//! Independent leases for complete original instance/device object graphs.
use crate::{Backend, Invocation, TransferMetrics};
use alloc::{
    borrow::Cow,
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, Ordering};
use trames_memory::{CpuMemory, MemoryError};
#[cfg(not(target_os = "none"))]
use trames_shared::sync::Mutex;
use trames_shared::{
    collections::CatalogMap,
    state::Catalog,
    sync::{RwLock, RwLockWriteGuard},
    time::Instant,
};
#[cfg(not(target_os = "none"))]
mod retirement;

struct OwnedBackend(Backend);
// SAFETY: control access owns the complete arena exclusively. Parallel recording
// is restricted to the audited Recorder interface under an arena read lease and
// the original command pool's exclusive lease. Native resource capabilities and
// dependencies use Arc; mutable shared descriptor-pool membership has its own
// mutex. Object borrows never escape either admission boundary. Guest View/page
// borrows and native stack pointers never survive an invocation.
#[cfg(not(target_os = "none"))]
unsafe impl Send for OwnedBackend {}
// SAFETY: shared access enters only Backend::try_recording. The arena and native
// resource metadata cannot be changed while this read lease exists. Each mutable
// command graph is protected by its original pool's lease; shared dependencies
// use atomic ownership and object-local borrowing. No Backend/Object reference
// escapes the lease. Control, submit, reset, secondary observation and retirement
// all require the write lease. This does not make Object independently Sync.
#[cfg(not(target_os = "none"))]
unsafe impl Sync for OwnedBackend {}

struct Inner {
    backend: RwLock<OwnedBackend>,
    available: Arc<trames_shared::Readiness>,
    display: crate::Display,
    quiet_unlock: bool,
    #[cfg(not(target_os = "none"))]
    retirement: Mutex<Option<Arc<retirement::Retirement>>>,
    #[cfg(target_os = "none")]
    jobs: Arc<crate::backend::Jobs>,
    domain: u64,
    // Only the original Context owns the routing table. Lookups clone a graph
    // capability and release this metadata lock before acquiring any device.
    graphs: Catalog<CatalogMap<u64, Context>>,
    parent: Weak<Inner>,
    closing: AtomicBool,
}
#[derive(Clone)]
pub struct Context(Arc<Inner>);
pub struct WeakContext(Weak<Inner>);
impl WeakContext {
    pub fn upgrade(&self) -> Option<Context> {
        self.0.upgrade().map(Context)
    }
}
pub type Call = (Result<Invocation, MemoryError>, TransferMetrics);
pub enum RecordingAdmission {
    Fallback,
    Busy,
    Complete(Call),
}

/// A single immutable argument snapshot selects its original graph. The same
/// words are invoked after admission; guest mutations cannot retarget a lease.
pub struct PreparedCall<'a> {
    owner: &'a Context,
    context: Cow<'a, Context>,
    surface: Option<Cow<'a, Context>>,
    operation: u64,
    arguments: Option<[u64; 16]>,
}
impl PreparedCall<'_> {
    #[cfg(not(target_os = "none"))]
    pub(crate) fn mapping_inputs(&self, memory: &impl CpuMemory, limit: usize) -> Option<Vec<u8>> {
        let args = self.arguments?;
        let mut lease = self.lock();
        lease
            .backend
            .as_mut()?
            .0
            .mapping_inputs(memory, self.operation, args, limit)
    }

    pub fn try_recording(&self, memory: &mut impl CpuMemory) -> RecordingAdmission {
        let Some(args) = self.arguments else {
            return RecordingAdmission::Fallback;
        };
        if !Backend::parallel_recording(self.operation) {
            return RecordingAdmission::Fallback;
        }
        let backend = match self.context.0.backend.try_read() {
            Ok(backend) if !self.context.0.display.suspended() => backend,
            Ok(_) => return RecordingAdmission::Busy,
            #[cfg(target_os = "none")]
            Err(_) => return RecordingAdmission::Busy,
            #[cfg(not(target_os = "none"))]
            Err(std::sync::TryLockError::WouldBlock) => return RecordingAdmission::Busy,
            #[cfg(not(target_os = "none"))]
            Err(std::sync::TryLockError::Poisoned(_)) => panic!("GPU context poisoned"),
        };
        let result = backend.0.try_recording(memory, self.operation, args);
        drop(backend);
        // A failed pool try-lock did not release that pool. Waking its waiter
        // here would turn subscribe/retry into a self-notifying busy loop.
        // Fallback continues through the ordinary write lease and its unlock.
        if matches!(result, RecordingAdmission::Complete(_)) {
            if self.context.0.quiet_unlock {
                self.context.0.available.notify_mutex_unlock();
            } else {
                self.context.0.available.notify_atomic();
            }
        }
        result
    }
    pub fn argument(&self, index: usize) -> Option<u64> {
        self.arguments.as_ref().and_then(|a| a.get(index)).copied()
    }
    pub fn try_lock(&self) -> Option<Lease<'_>> {
        let surface = if let Some(parent) = &self.surface {
            let lease = parent.try_lock()?;
            Some(
                lease
                    .backend
                    .as_ref()
                    .unwrap()
                    .0
                    .surface_lease(self.arguments.as_ref().unwrap()[1]),
            )
        } else {
            None
        };
        let mut lease = self.context.try_lock()?;
        lease.surface = surface;
        Some(lease)
    }
    #[cfg(not(target_os = "none"))]
    pub(crate) fn lock(&self) -> Lease<'_> {
        let surface = self.surface.as_ref().map(|parent| {
            parent
                .lock()
                .backend
                .as_ref()
                .unwrap()
                .0
                .surface_lease(self.arguments.as_ref().unwrap()[1])
        });
        let mut lease = self.context.lock();
        lease.surface = surface;
        lease
    }
    pub fn subscribe(
        &self,
        signal: &Arc<trames_shared::IoSignal>,
    ) -> Vec<trames_shared::IoSubscription> {
        let mut subscriptions = vec![self.context.subscribe(signal)];
        if let Some(surface) = &self.surface {
            subscriptions.push(surface.subscribe(signal));
        }
        subscriptions
    }
    pub fn invoke(
        &self,
        lease: &mut Lease<'_>,
        memory: &mut impl CpuMemory,
        authenticated: Option<(crate::DisplaySession, u64)>,
        images: Option<&Arc<dyn trames_graphics::ImageFds>>,
    ) -> Call {
        assert!(Arc::ptr_eq(&self.context.0, &lease.context.0));
        let Some(args) = self.arguments else {
            return (
                Ok(Invocation::Complete(
                    -13i64 as u64, /* VK_ERROR_UNKNOWN */
                )),
                TransferMetrics::default(),
            );
        };
        let backend = &mut lease.backend.as_mut().unwrap().0;
        let before = backend.transfers;
        #[cfg(not(target_os = "none"))]
        let result = {
            if let Some(surface) = lease.surface.take() {
                backend.install_surface(args[1], surface);
            }
            if matches!(self.operation, 110 | 111) {
                backend.authenticate_wayland(authenticated);
            }
            let image_call = matches!(self.operation, 14 | 240..=242 | 272..=275);
            if image_call {
                backend.authenticate_images(images.cloned());
            }
            let result = backend.invoke_graph(memory, self.operation, args);
            if image_call {
                backend.authenticate_images(None);
            }
            if matches!(self.operation, 110 | 111) {
                backend.authenticate_wayland(None);
            }
            if self.surface.is_some() {
                backend.release_surface(args[1]);
            }
            result
        };
        #[cfg(target_os = "none")]
        let result = backend.invoke_graph(
            memory,
            self.operation,
            args,
            authenticated,
            images,
            lease.surface.take(),
        );
        let transfers = backend.transfers.since(before);
        self.owner.publish(backend.take_graphs());
        (result, transfers)
    }
}
/// One exclusive original graph. Other devices may run on their own workers.
pub struct Lease<'a> {
    backend: Option<RwLockWriteGuard<'a, OwnedBackend>>,
    context: &'a Context,
    surface: Option<crate::backend::SurfaceLease>,
}
impl Drop for Lease<'_> {
    fn drop(&mut self) {
        let backend = &mut self.backend.as_mut().unwrap().0;
        #[cfg(not(target_os = "none"))]
        let completions = backend.take_completion_notices();
        let finished = backend.graph_finished();
        drop(self.backend.take());
        if finished {
            self.context.0.prune();
        }
        #[cfg(not(target_os = "none"))]
        for completion in completions {
            completion.notify_atomic();
        }
        if self.context.0.quiet_unlock {
            self.context.0.available.notify_mutex_unlock();
        } else {
            self.context.0.available.notify_atomic();
        }
    }
}
impl Lease<'_> {
    #[cfg(not(target_os = "none"))]
    pub(crate) fn clean_device(&self) -> u64 {
        self.backend.as_ref().unwrap().0.clean_device()
    }
    #[cfg(not(target_os = "none"))]
    pub(crate) fn mapping_inputs(
        &mut self,
        memory: &impl CpuMemory,
        op: u64,
        args: [u64; 16],
        limit: usize,
    ) -> Option<Vec<u8>> {
        self.backend
            .as_mut()
            .unwrap()
            .0
            .mapping_inputs(memory, op, args, limit)
    }
    pub fn job_deadline(&self, job: u64) -> Option<Instant> {
        self.backend.as_ref().unwrap().0.job_deadline(job)
    }
    pub fn is_compile(&self, job: u64) -> bool {
        self.backend.as_ref().unwrap().0.is_compile(job)
    }
    pub fn poll(
        &mut self,
        memory: &mut impl CpuMemory,
        job: u64,
    ) -> Result<Option<u64>, MemoryError> {
        self.backend.as_mut().unwrap().0.poll(memory, job)
    }
    pub fn poll_with_transfers(
        &mut self,
        memory: &mut impl CpuMemory,
        job: u64,
    ) -> (Result<Option<u64>, MemoryError>, TransferMetrics) {
        let backend = &mut self.backend.as_mut().unwrap().0;
        let before = backend.transfers;
        let result = backend.poll(memory, job);
        (result, backend.transfers.since(before))
    }
    /// A suspended result is owned by the job even after the device has
    /// finished. Other, pre-submit faults follow normal access recovery.
    pub fn retains_page_wait(&self, job: u64) -> bool {
        #[cfg(target_os = "none")]
        {
            // The Guest reply cursor lives in the transport job.
            let _ = job;
            true
        }
        #[cfg(not(target_os = "none"))]
        self.backend.as_ref().unwrap().0.retains_page_wait(job)
    }
    pub fn subscribe_compile(
        &self,
        job: u64,
        signal: &Arc<trames_shared::IoSignal>,
    ) -> Option<crate::JobSubscription> {
        self.backend.as_ref().unwrap().0.subscribe_job(job, signal)
    }
}
#[cfg(not(target_os = "none"))]
impl crate::display::SuspensionFence for Inner {
    fn quiesce(&self) {
        drop(self.backend.write().expect("GPU context poisoned"));
    }
    fn resume(&self) {
        self.available.notify_atomic();
    }
}
impl Inner {
    fn prune(self: &Arc<Self>) {
        if let Some(parent) = self.parent.upgrade() {
            parent.graphs.edit(|graphs| {
                if graphs
                    .get(&self.domain)
                    .is_some_and(|graph| Arc::ptr_eq(&graph.0, self))
                {
                    graphs.remove(&self.domain);
                }
            });
        }
    }
    fn subscribe_available(
        self: &Arc<Self>,
        signal: &Arc<trames_shared::IoSignal>,
    ) -> trames_shared::IoSubscription {
        if self.quiet_unlock {
            self.available.subscribe_mutex(signal)
        } else {
            self.available.subscribe(signal)
        }
    }
}
impl Context {
    pub fn downgrade(&self) -> WeakContext {
        WeakContext(Arc::downgrade(&self.0))
    }
    pub fn new(backend: Backend) -> Self {
        Self::graph(backend, Weak::new())
    }
    fn graph(mut backend: Backend, parent: Weak<Inner>) -> Self {
        let children = backend.take_graphs();
        let display = backend.host_display();
        let domain = backend.graph_domain();
        let inner = Arc::new(Inner {
            #[cfg(target_os = "none")]
            jobs: backend.jobs.clone(),
            #[cfg(target_os = "none")]
            quiet_unlock: true,
            backend: RwLock::new(OwnedBackend(backend)),
            available: Arc::default(),
            display: display.clone(),
            #[cfg(not(target_os = "none"))]
            quiet_unlock: cfg!(target_arch = "aarch64") && crate::acceleration::enabled(),
            #[cfg(not(target_os = "none"))]
            retirement: Mutex::default(),
            domain,
            graphs: Catalog::default(),
            parent,
            closing: AtomicBool::new(false),
        });
        #[cfg(not(target_os = "none"))]
        display.register_context(&(inner.clone() as Arc<dyn crate::display::SuspensionFence>));
        #[cfg(target_os = "none")]
        display.register(&inner.available);
        let context = Self(inner);
        context.publish(children);
        context
    }
    fn publish(&self, graphs: Vec<Backend>) {
        if graphs.is_empty() {
            return;
        }
        let owner = self
            .0
            .parent
            .upgrade()
            .map(Self)
            .unwrap_or_else(|| self.clone());
        for backend in graphs {
            let graph = Self::graph(backend, Arc::downgrade(&owner.0));
            owner
                .0
                .graphs
                .edit(|routes| routes.insert(graph.0.domain, graph.clone()));
            let closing = owner.0.closing.load(Ordering::Acquire);
            if closing {
                graph.retire();
            }
        }
    }
    fn route(&self, domain: u64) -> Cow<'_, Self> {
        if domain == self.0.domain {
            return Cow::Borrowed(self);
        }
        self.0
            .graphs
            .inspect(|routes| routes.get(&domain).cloned())
            .map(Cow::Owned)
            .unwrap_or(Cow::Borrowed(self))
    }
    pub fn prepare(
        &self,
        memory: &impl CpuMemory,
        operation: u64,
        address: u64,
        size: u64,
    ) -> Result<PreparedCall<'_>, MemoryError> {
        let arguments = if size <= 128 && size.is_multiple_of(8) {
            Some(Backend::arguments(memory, address, size)?)
        } else {
            None
        };
        Ok(self.prepare_arguments(operation, arguments))
    }
    pub(crate) fn prepare_arguments(
        &self,
        operation: u64,
        arguments: Option<[u64; 16]>,
    ) -> PreparedCall<'_> {
        let context = if matches!(operation, 1 | 79 | 109) {
            Cow::Borrowed(self)
        } else {
            self.route(arguments.map_or(0, |a| a[0] >> 32))
        };
        let surface = arguments
            .filter(|a| operation == 87 && a[1] >> 32 != context.0.domain)
            .map(|a| self.route(a[1] >> 32));
        PreparedCall {
            owner: self,
            context,
            surface,
            operation,
            arguments,
        }
    }
    pub fn prepare_job(&self, job: u64) -> PreparedCall<'_> {
        PreparedCall {
            owner: self,
            context: self.route(job >> 32),
            surface: None,
            operation: 0,
            arguments: None,
        }
    }
    pub fn try_lock(&self) -> Option<Lease<'_>> {
        match self.0.backend.try_write() {
            Ok(backend) if !self.0.display.suspended() => Some(Lease {
                backend: Some(backend),
                context: self,
                surface: None,
            }),
            Ok(_) => None,
            #[cfg(target_os = "none")]
            Err(_) => None,
            #[cfg(not(target_os = "none"))]
            Err(std::sync::TryLockError::WouldBlock) => None,
            #[cfg(not(target_os = "none"))]
            Err(std::sync::TryLockError::Poisoned(_)) => panic!("GPU context poisoned"),
        }
    }
    #[cfg(not(target_os = "none"))]
    fn lock(&self) -> Lease<'_> {
        Lease {
            backend: Some(self.0.backend.write().expect("GPU context poisoned")),
            context: self,
            surface: None,
        }
    }
    pub fn subscribe(
        &self,
        signal: &Arc<trames_shared::IoSignal>,
    ) -> trames_shared::IoSubscription {
        self.0.subscribe_available(signal)
    }
    pub fn invoke(
        &self,
        memory: &mut impl CpuMemory,
        operation: u64,
        address: u64,
        size: u64,
        authenticated: Option<(crate::DisplaySession, u64)>,
    ) -> Call {
        self.invoke_with_images(memory, operation, address, size, authenticated, None)
    }
    pub fn invoke_with_images(
        &self,
        memory: &mut impl CpuMemory,
        operation: u64,
        address: u64,
        size: u64,
        authenticated: Option<(crate::DisplaySession, u64)>,
        images: Option<&Arc<dyn trames_graphics::ImageFds>>,
    ) -> Call {
        let call = match self.prepare(memory, operation, address, size) {
            Ok(call) => call,
            Err(error) => return (Err(error), TransferMetrics::default()),
        };
        if let RecordingAdmission::Complete(result) = call.try_recording(memory) {
            return result;
        }
        #[cfg(not(target_os = "none"))]
        let mut lease = call.lock();
        #[cfg(target_os = "none")]
        let Some(mut lease) = call.try_lock() else {
            return (Ok(Invocation::Checkpoint), TransferMetrics::default());
        };
        call.invoke(&mut lease, memory, authenticated, images)
    }
    pub fn poll(&self, memory: &mut impl CpuMemory, job: u64) -> Result<Option<u64>, MemoryError> {
        #[cfg(not(target_os = "none"))]
        {
            self.prepare_job(job).lock().poll(memory, job)
        }
        #[cfg(target_os = "none")]
        {
            let call = self.prepare_job(job);
            let Some(mut lease) = call.try_lock() else {
                return Ok(None);
            };
            lease.poll(memory, job)
        }
    }
    #[cfg(target_os = "none")]
    pub fn abandon(&self, job: u64) {
        let call = self.prepare_job(job);
        call.context.0.jobs.abandon(job);
        // A pending job may have kept a destroyed device routable. If busy,
        // the current lease will perform this check when it releases.
        drop(call.try_lock());
    }
    #[cfg(not(target_os = "none"))]
    pub fn abandon(&self, job: u64) {
        let call = self.prepare_job(job);
        let mut lease = call.lock();
        let backend = lease.backend.as_mut().unwrap();
        backend.0.abandon(job);
        if backend.0.has_abandoned() {
            retirement::Retirement::arm(&call.context.0, backend, false);
        }
    }
    pub fn retire(&self) {
        self.0.closing.store(true, Ordering::Release);
        #[cfg(target_os = "none")]
        self.0.jobs.close();
        let graphs: Vec<_> = self
            .0
            .graphs
            .inspect(|routes| routes.values().cloned().collect());
        for graph in graphs {
            graph.retire();
        }
        #[cfg(not(target_os = "none"))]
        retirement::Retirement::close(&self.0);
    }
}

#[cfg(test)]
mod graphs;

#[cfg(test)]
mod tests {
    use super::*;
    use core::time::Duration;
    use std::{sync::mpsc, thread};
    use trames_memory::{Memory, Permissions, PAGE_SIZE};
    struct Unlocked(Context, mpsc::Sender<()>);
    impl trames_shared::IoWake for Unlocked {
        fn wake_io(&self, _: &Arc<trames_shared::IoSignal>) {
            assert!(
                self.0.try_lock().is_some(),
                "callback must run after unlock"
            );
            self.1.send(()).unwrap();
        }
    }
    #[test]
    fn subscribe_retry_races_unlock_without_losing_the_original_waiter() {
        struct Signal;
        impl trames_shared::IoWake for Signal {
            fn wake_io(&self, _: &Arc<trames_shared::IoSignal>) {}
        }
        let context = Context::new(Backend::new());
        let target: Arc<dyn trames_shared::IoWake> = Arc::new(Signal);
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let other = context.clone();
        let peer_barrier = barrier.clone();
        let worker = thread::spawn(move || {
            for _ in 0..20_000 {
                let lease = other.lock();
                peer_barrier.wait();
                drop(lease);
                peer_barrier.wait();
            }
        });
        for _ in 0..20_000 {
            let signal = trames_shared::IoSignal::new(7, Arc::downgrade(&target));
            barrier.wait();
            let subscription = context.subscribe(&signal);
            let acquired = context.try_lock();
            let retry_succeeded = acquired.is_some();
            drop(acquired);
            barrier.wait();
            assert!(
                retry_succeeded || signal.ready(),
                "unlock and subscription both missed"
            );
            drop(subscription);
        }
        worker.join().unwrap();
    }
    #[test]
    fn retiring_a_busy_original_context_defers_to_its_lease_unlock_without_a_service_thread() {
        let context = Context::new(Backend::new());
        let lease = context.try_lock().unwrap();
        let closing = context.clone();
        let (send, receive) = mpsc::channel();
        let closer = thread::spawn(move || {
            closing.retire();
            send.send(()).unwrap();
        });
        let result = receive.recv_timeout(Duration::from_secs(1));
        assert!(context.0.retirement.lock().unwrap().is_some());
        drop(lease);
        closer.join().unwrap();
        assert!(
            result.is_ok(),
            "retirement waited for another native caller"
        );
        assert!(context.0.retirement.lock().unwrap().is_none());
    }
    #[test]
    fn nonblocking_lease_and_subscribe_retry_notify_only_after_unlock() {
        let context = Context::new(Backend::new());
        let lease = context.try_lock().unwrap();
        assert!(context.try_lock().is_none());
        let (wake, woken) = mpsc::channel();
        let target: Arc<dyn trames_shared::IoWake> = Arc::new(Unlocked(context.clone(), wake));
        let signal = trames_shared::IoSignal::new(7, Arc::downgrade(&target));
        let sub = context.subscribe(&signal);
        assert!(context.try_lock().is_none());
        drop(lease);
        woken.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(signal.ready());
        drop(sub);
        signal.reset();
        drop(context.try_lock().unwrap());
        assert!(!signal.ready());
    }
    #[test]
    fn host_background_fences_entries_and_foreground_wakes_the_original_waiter() {
        let display = crate::Display::default();
        let context = Context::new(Backend::new().with_display(display.clone()));
        let lease = context.try_lock().unwrap();
        let (entered, started) = mpsc::channel();
        let (done, completed) = mpsc::channel();
        let host = display.clone();
        let thread = thread::spawn(move || {
            entered.send(()).unwrap();
            host.set_suspended(true);
            done.send(()).unwrap();
        });
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(completed.recv_timeout(Duration::from_millis(20)).is_err());
        drop(lease);
        completed.recv_timeout(Duration::from_secs(2)).unwrap();
        thread.join().unwrap();
        assert!(context.try_lock().is_none());
        let (wake, woken) = mpsc::channel();
        let target: Arc<dyn trames_shared::IoWake> = Arc::new(Unlocked(context.clone(), wake));
        let signal = trames_shared::IoSignal::new(7, Arc::downgrade(&target));
        let _subscription = context.subscribe(&signal);
        assert!(context.try_lock().is_none());
        display.set_suspended(false);
        woken.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(signal.ready());
        assert!(context.try_lock().is_some());
        display.set_suspended(true);
        let later = Context::new(Backend::new().with_display(display.clone()));
        assert!(later.try_lock().is_none());
        display.set_suspended(false);
        assert!(later.try_lock().is_some());
    }
    fn view() -> (Memory, trames_memory::parallel::View) {
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE * 2, Permissions::RW).unwrap();
        memory.write_array(0x1000, 0x2000u64.to_le_bytes()).unwrap();
        memory.write(0x2000, &[0xa5; 32]).unwrap();
        let view = memory.parallel_view(&mut Default::default()).unwrap();
        (memory, view)
    }
    #[test]
    fn a_complete_graph_moves_between_workers_without_guest_or_rc_aliases_escaping() {
        fn send_sync<T: Send + Sync>() {}
        send_sync::<Context>();
        let context = Context::new(Backend::new());
        let views: Vec<_> = (0..4).map(|_| view()).collect();
        let (mut roots, views): (Vec<_>, Vec<_>) = views.into_iter().unzip();
        let jobs: Vec<_> = views
            .into_iter()
            .map(|mut view| {
                let context = context.clone();
                thread::spawn(move || {
                    for _ in 0..64 {
                        let (r, t) = context.invoke(&mut view, 79, 0x1000, 128, None);
                        assert_eq!(r, Ok(Invocation::Complete(0)));
                        assert_eq!(t.direct_bytes, 0);
                    }
                    assert_eq!(view.read_array::<24>(0x2000).unwrap(), [0; 24]);
                    assert_eq!(view.read_array::<8>(0x2018).unwrap(), [0xa5; 8]);
                })
            })
            .collect();
        for job in jobs {
            job.join().unwrap();
        }
        for root in &mut roots {
            root.publish_joined().unwrap();
            assert_eq!(root.read_array::<24>(0x2000).unwrap(), [0; 24]);
        }
    }
    #[test]
    fn an_occupied_context_does_not_serialize_an_independent_context() {
        let slow = Context::new(Backend::new());
        let guard = slow.lock();
        let peer = slow.clone();
        let (mut root, mut memory) = view();
        let (began, starting) = mpsc::channel();
        let (done, completed) = mpsc::channel();
        let worker = thread::spawn(move || {
            began.send(()).unwrap();
            let r = peer.invoke(&mut memory, 79, 0x1000, 128, None).0;
            done.send(r).unwrap();
        });
        starting.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(completed.try_recv().is_err());
        let fast = Context::new(Backend::new());
        let (_fast_root, mut memory) = view();
        assert_eq!(
            fast.invoke(&mut memory, 79, 0x1000, 128, None).0,
            Ok(Invocation::Complete(0))
        );
        drop(guard);
        assert_eq!(
            completed.recv_timeout(Duration::from_secs(2)).unwrap(),
            Ok(Invocation::Complete(0))
        );
        worker.join().unwrap();
        root.publish_joined().unwrap();
    }
    #[test]
    fn device_calls_keep_original_wire_faults_on_worker_views() {
        let context = Context::new(Backend::new());
        let (_root, mut memory) = view();
        assert!(context.invoke(&mut memory, 79, 0, 128, None).0.is_err());
        assert_eq!(memory.read_array::<32>(0x2000).unwrap(), [0xa5; 32]);
    }
}
