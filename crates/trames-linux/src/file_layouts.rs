// SPDX-License-Identifier: GPL-3.0-or-later
//! Original mapped-file mutations, driven by existing execution slots. This
//! resource owns accepted work across executor changes; it runs no thread.
use crate::{FileExecutor, FileResult, HostFileTask};
use alloc::{sync::Arc, sync::Weak};
use core::sync::atomic::{AtomicUsize, Ordering};
use trames_kernel::completion::queue::{Receipt, ResourceQueue};
use trames_memory::layout::{Layout, LayoutWrite};
use trames_shared::prelude::*;
use trames_shared::queue::{Registration, Requests};
use trames_shared::time::Instant;
use trames_shared::{IoSignal, IoSubscription, IoWake};
use trames_vfs::FileWork;

pub struct FileLayouts {
    this: Weak<Self>,
    layouts: ResourceQueue<PendingLayout>,
    waiting: ResourceQueue<WaitingHost>,
    syncs: Requests<dyn trames_memory::SyncResource>,
    live: AtomicUsize,
    executor: Arc<dyn FileExecutor>,
    driver: trames_shared::DriverSlot,
    owner: trames_shared::Published<Arc<IoSignal>>,
    sync_executor: trames_shared::Published<Arc<dyn trames_memory::SyncExecutor>>,
}
struct WritebackExecutor(Weak<FileLayouts>);
struct BackgroundSync {
    resource: Arc<dyn trames_memory::SyncResource>,
    completion: Option<Box<dyn trames_memory::SyncCompletion>>,
    layouts: Weak<FileLayouts>,
    registration: Option<SyncRegistration>,
}
// An async provider may own the completion that retains the provider itself.
// Keep only a weak resource here so executor retirement can break that cycle.
pub(crate) type SyncRegistration = Registration<dyn trames_memory::SyncResource>;
impl trames_memory::SyncExecutor for WritebackExecutor {
    fn submit(
        &self,
        resource: Arc<dyn trames_memory::SyncResource>,
        completion: Box<dyn trames_memory::SyncCompletion>,
    ) {
        if let Some(layouts) = self.0.upgrade() {
            layouts.submit_host(Box::new(BackgroundSync {
                resource,
                completion: Some(completion),
                layouts: self.0.clone(),
                registration: None,
            }));
        } else {
            resource.failed(trames_memory::MemoryError::BackingIo(5));
            completion.complete(Err(trames_memory::MemoryError::BackingIo(5)));
        }
    }
}
impl Drop for BackgroundSync {
    fn drop(&mut self) {
        drop(self.registration.take());
        if let Some(completion) = self.completion.take() {
            self.resource
                .failed(trames_memory::MemoryError::BackingIo(5));
            completion.complete(Err(trames_memory::MemoryError::BackingIo(5)));
        }
    }
}
impl HostFileTask for BackgroundSync {
    fn layout(&self) -> Option<Arc<Layout>> {
        self.resource.layout()
    }
    fn run(mut self: Box<Self>, admission: Option<crate::HostFileAdmission>) {
        let _writeback = trames_shared::FileTransactionScope::writeback();
        let layouts = self.layouts.upgrade();
        self.registration = layouts
            .as_ref()
            .map(|layouts| layouts.retain_sync(&self.resource));
        let resource = self.resource.clone();
        match resource.sync_async(self) {
            Ok(()) => {
                drop(admission);
                if layouts.is_none() {
                    resource.failed(trames_memory::MemoryError::BackingIo(5));
                }
            }
            Err(completion) => {
                let result = resource.sync();
                drop(admission);
                completion.complete(result);
            }
        }
    }
    fn fail(self: Box<Self>) {
        drop(self);
    }
}
impl trames_memory::SyncCompletion for BackgroundSync {
    fn complete(mut self: Box<Self>, result: Result<(), trames_memory::MemoryError>) {
        drop(self.registration.take());
        if let Err(trames_memory::MemoryError::Pending(fault)) = &result {
            if let Some(layouts) = self.layouts.upgrade() {
                let wait = fault.wait.clone();
                layouts.wait_host(self, wait);
            }
            return;
        }
        if let Some(completion) = self.completion.take() {
            completion.complete(result);
        }
    }
    fn retry(mut self: Box<Self>) {
        drop(self.registration.take());
        if let Some(layouts) = self.layouts.upgrade() {
            layouts.submit_host(self);
        }
    }
}
struct WaitingHost {
    work: Box<dyn HostFileTask>,
    wait: Arc<trames_memory::PageWait>,
}
impl Drop for FileLayouts {
    fn drop(&mut self) {
        // Queued jobs still own their completion. A detached provider owns
        // its callback and can only be failed through the weak registration.
        for (pending, registration) in self.layouts.records.detach() {
            drop(registration);
            drop(pending);
        }
        for (request, registration) in self.waiting.records.detach() {
            drop(registration);
            request.work.fail();
        }
        for resource in self.syncs.drain() {
            resource.failed(trames_memory::MemoryError::BackingIo(5));
        }
    }
}
#[cfg(test)]
#[path = "file_layouts_tests.rs"]
mod tests;
impl IoWake for FileLayouts {
    fn wake_io(&self, _: &Arc<IoSignal>) {
        self.notify();
    }
}

// The same accepted operation moves through the FIFO and reader. Dropping
// a selected request (even before restore) cannot orphan a file result.
struct Accepted {
    owner: Weak<FileLayouts>,
    work: Option<LayoutWork>,
}
impl Accepted {
    fn take(mut self) -> LayoutWork {
        self.work.take().expect("one accepted mutation")
    }
}
impl Drop for Accepted {
    fn drop(&mut self) {
        if let Some(owner) = self.owner.upgrade() {
            owner.live.fetch_sub(1, Ordering::Relaxed);
        }
        if let Some(work) = self.work.take() {
            work.fail(5);
        }
    }
}
struct PendingLayout {
    ticket: LayoutWrite,
    accepted: Accepted,
}
pub struct FileLayoutRequest {
    pending: PendingLayout,
    receipt: Receipt<PendingLayout>,
    pub signal: Arc<IoSignal>,
    waits: Vec<IoSubscription>,
}
#[allow(clippy::large_enum_variant)] // Preserve inline ordinary file jobs; only cold host work allocates.
enum LayoutWork {
    File(FileWork, Arc<FileResult>),
    Host(Box<dyn HostFileTask>),
}
impl LayoutWork {
    fn fail(self, errno: u32) {
        match self {
            Self::File(work, result) => {
                drop(work);
                result.fail(errno);
            }
            Self::Host(work) => work.fail(),
        }
    }
}
impl FileLayoutRequest {
    pub fn cancelled(&self) -> bool {
        matches!(&self.pending.accepted.work, Some(LayoutWork::File(_, result)) if result.cancelled())
    }
    pub fn readers(&self) -> Vec<trames_memory::MemoryReport> {
        self.pending.ticket.readers()
    }
    pub fn layout(&self) -> &Arc<Layout> {
        self.pending.ticket.layout()
    }
    /// Resource subscriptions survive epoch cancellation. Subscribe before
    /// retrying original task/mm admission, then retain here if still busy.
    pub fn retain_wait(&mut self, subscription: IoSubscription) {
        self.waits.push(subscription);
    }
}
pub struct FileLayoutDriver {
    key: trames_shared::DriverKey,
    layouts: Arc<FileLayouts>,
    pub signal: Arc<IoSignal>,
}
impl FileLayoutDriver {
    fn current(&self) -> bool {
        self.layouts.driver.current(&self.key, &self.signal)
    }
    pub fn timed(&self) -> bool {
        self.layouts.timed() && self.current()
    }
    pub fn sample(&self) {
        if self.timed() {
            self.layouts.sample();
        }
    }
    // Only published hints may be read under scheduler gates.
    pub fn ready_hint(&self) -> bool {
        self.current()
            && (self.signal.ready()
                || self
                    .layouts
                    .deadline_hint()
                    .is_some_and(|at| at <= Instant::now()))
    }
    pub fn deadline_hint(&self) -> Option<Instant> {
        self.current()
            .then(|| self.layouts.deadline_hint())
            .flatten()
    }
    pub fn ready(&self) -> bool {
        self.sample();
        self.ready_hint()
    }
    pub fn deadline(&self) -> Option<Instant> {
        self.sample();
        self.deadline_hint()
    }
    pub fn take_ready(&self) -> Vec<FileLayoutRequest> {
        self.layouts.take_selected(Some((&self.key, &self.signal)))
    }
}
impl Drop for FileLayoutDriver {
    fn drop(&mut self) {
        if self.layouts.driver.release(&self.key) && self.layouts.interest() {
            self.layouts.notify();
        }
    }
}
impl FileLayouts {
    pub(crate) fn retain_sync(
        self: &Arc<Self>,
        resource: &Arc<dyn trames_memory::SyncResource>,
    ) -> SyncRegistration {
        self.syncs.register(resource)
    }
    pub fn file_executor(&self) -> Arc<dyn FileExecutor> {
        self.executor.clone()
    }
    pub fn new(executor: Arc<dyn FileExecutor>) -> Arc<Self> {
        Arc::new_cyclic(|this| Self {
            this: this.clone(),
            layouts: Default::default(),
            waiting: Default::default(),
            live: Default::default(),
            syncs: Default::default(),
            executor,
            driver: Default::default(),
            owner: Default::default(),
            sync_executor: Default::default(),
        })
    }
    pub fn bind_owner(&self, signal: Arc<IoSignal>) {
        let _ = self.owner.set(signal);
    }
    pub fn sync_executor(self: &Arc<Self>) -> Arc<dyn trames_memory::SyncExecutor> {
        self.sync_executor
            .get_or_publish(|| Arc::new(WritebackExecutor(Arc::downgrade(self))))
            .clone()
    }
    pub fn bind_reader(self: &Arc<Self>, signal: Arc<IoSignal>) -> FileLayoutDriver {
        let key = self.driver.bind(&signal);
        if self.interest() {
            signal.notify();
        }
        FileLayoutDriver {
            key,
            layouts: self.clone(),
            signal,
        }
    }
    fn notify(&self) {
        let driver = self.driver.target();
        if let Some(signal) = driver.or_else(|| self.owner.get().cloned()) {
            signal.notify();
        }
    }
    fn interest(&self) -> bool {
        self.layouts.records.runnable() || self.waiting.records.runnable() || self.timed()
    }
    fn timed(&self) -> bool {
        self.layouts.timed() || self.waiting.timed()
    }
    fn sample(&self) {
        self.layouts.sample();
        self.waiting.sample();
    }
    fn deadline_hint(&self) -> Option<Instant> {
        self.layouts
            .deadline()
            .into_iter()
            .chain(self.waiting.deadline())
            .min()
    }
    pub fn deadline(&self) -> Option<Instant> {
        self.sample();
        self.deadline_hint()
    }
    pub fn pending(&self) -> bool {
        self.live.load(Ordering::Relaxed) != 0
    }
    /// Enqueue only an already-accepted layout boundary. Neither FD lookup nor
    /// guest input import is repeated. A non-file fallback retains its work.
    #[allow(clippy::result_large_err)] // Return ownership without a fallback-only allocation.
    pub fn submit(
        self: &Arc<Self>,
        work: FileWork,
        result: Arc<FileResult>,
    ) -> Result<(), FileWork> {
        let Some(ticket) = work.begin_layout() else {
            return Err(work);
        };
        result.begin();
        self.enqueue(ticket, LayoutWork::File(work, result));
        Ok(())
    }
    /// Host byte consumers share original mapped-backing admission. Ordinary
    /// imports/timezone updates have no layout dependency and use the pool
    /// directly. No execution slot is retained by either kind of host job.
    pub fn submit_host(self: &Arc<Self>, work: Box<dyn HostFileTask>) {
        if let Some(layout) = work.layout() {
            // The original ticket excludes publications before the try. With
            // no readers, the existing pool can run immediately and retain
            // exactly the same lease; a new mmap cannot slip past a mapped()
            // observation. Only actual readers need the quiescence driver.
            match layout.write().try_enter() {
                Ok(exclusive) => self.executor.submit_host(work, Some(exclusive)),
                Err(ticket) => self.enqueue(ticket, LayoutWork::Host(work)),
            }
        } else {
            self.executor.submit_host(work, None);
        }
    }
    /// Retain an accepted host job after releasing its layout and byte guards.
    /// Resource notifications and deadlines reuse the original layout driver.
    pub fn wait_host(
        self: &Arc<Self>,
        work: Box<dyn HostFileTask>,
        wait: Arc<trames_memory::PageWait>,
    ) {
        self.live.fetch_add(1, Ordering::Relaxed);
        self.park_host(WaitingHost { work, wait });
    }
    fn park_host(&self, request: WaitingHost) {
        let receipt = self
            .waiting
            .records
            .prepare(self.this.clone() as Weak<dyn IoWake>);
        let signal = IoSignal::new(0, receipt.target());
        let subscriptions = request.wait.subscribe(&signal);
        if request.wait.ready() {
            signal.notify();
        }
        if self
            .waiting
            .park(receipt, request, signal, subscriptions)
            .is_some()
        {
            self.notify();
        }
    }
    fn enqueue(&self, ticket: LayoutWrite, work: LayoutWork) {
        self.live.fetch_add(1, Ordering::Relaxed);
        self.layouts.push(PendingLayout {
            ticket,
            accepted: Accepted {
                owner: self.this.clone(),
                work: Some(work),
            },
        });
        self.notify();
    }
    fn claim(&self, pending: PendingLayout) -> FileLayoutRequest {
        let receipt = self
            .layouts
            .records
            .prepare(self.this.clone() as Weak<dyn IoWake>);
        let signal = IoSignal::new(0, receipt.target());
        let mut waits = vec![pending.ticket.layout().subscribe(&signal)];
        if let Some(LayoutWork::File(_, result)) = &pending.accepted.work {
            waits.push(result.subscribe(&signal));
        }
        FileLayoutRequest {
            pending,
            receipt,
            signal,
            waits,
        }
    }
    pub fn take_owner(&self) -> Vec<FileLayoutRequest> {
        self.take_selected(None)
    }
    fn take_selected(
        &self,
        reader: Option<(&trames_shared::DriverKey, &IoSignal)>,
    ) -> Vec<FileLayoutRequest> {
        self.sample();
        // Atomically select this driver and detach the two FIFO heads.
        // Subscriptions, providers and new submissions run after selection.
        let Some((layouts, waiting)) =
            self.driver
                .select_with(reader, self.owner.get().map(Arc::as_ref), || {
                    (self.layouts.records.take(), self.waiting.records.take())
                })
        else {
            return Vec::new();
        };
        let requests = layouts
            .map(|(pending, registration)| {
                drop(registration);
                self.claim(pending)
            })
            .collect();
        for (request, registration) in waiting {
            drop(registration);
            if request.wait.ready() {
                if let Some(layouts) = self.this.upgrade() {
                    layouts.submit_host(request.work);
                } else {
                    request.work.fail();
                }
                self.live.fetch_sub(1, Ordering::Relaxed);
            } else {
                self.park_host(request);
            }
        }
        requests
    }
    pub fn restore(&self, request: FileLayoutRequest) {
        if self
            .layouts
            .park(
                request.receipt,
                request.pending,
                request.signal,
                request.waits,
            )
            .is_some()
        {
            self.notify();
        }
    }
    /// Success transfers the original ticket through native completion. While
    /// waiting, the caller parks the request and gives its CPU slot back.
    #[allow(clippy::result_large_err)] // The original FIFO owns the request by value.
    pub fn try_submit(&self, mut request: FileLayoutRequest) -> Result<(), FileLayoutRequest> {
        if request.cancelled() {
            self.fail(request, 125);
            return Ok(());
        }
        let exclusive = match request.pending.ticket.try_enter() {
            Ok(exclusive) => exclusive,
            Err(ticket) => {
                request.pending.ticket = ticket;
                return Err(request);
            }
        };
        drop(request.receipt);
        drop(request.waits);
        match request.pending.accepted.take() {
            LayoutWork::File(work, result) => {
                result.begin();
                self.executor
                    .submit_file(work.enter_layout(exclusive), result);
            }
            LayoutWork::Host(work) => self.executor.submit_host(work, Some(exclusive)),
        }
        Ok(())
    }
    pub fn fail(&self, request: FileLayoutRequest, errno: u32) {
        drop(request.receipt);
        drop(request.waits);
        drop(request.pending.ticket);
        request.pending.accepted.take().fail(errno);
    }
}
