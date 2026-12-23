// SPDX-License-Identifier: GPL-3.0-or-later
//! Original host launch resources. Existing execution/disk workers own progress;
//! accepted images and cancellation survive execution-cohort replacement.
use super::*;
use alloc::sync::Weak;
use core::sync::atomic::{AtomicUsize, Ordering};
use trames_kernel::completion::queue::{Entry, Receipt, ResourceQueue};
use trames_shared::{queue::Completed, DriverKey, DriverSlot, IoSignal, IoWake};

pub(super) enum Phase<C: Cpu> {
    Request(Box<trames_linux::HostSpawn>),
    Image(birth::HostChild<C>, exec::Preparation<C>),
    Published(u32, tasks::Handle<C>, crate::run_queue::HostAdmission<C>),
    Taken,
}
pub(super) struct Launch<C: Cpu> {
    pub process: Arc<trames_linux::HostProcess>,
    pub phase: Phase<C>,
}
pub(super) struct Launches<C: Cpu> {
    queue: ResourceQueue<Launch<C>>,
    driver: DriverSlot,
    count: AtomicUsize,
    #[cfg(all(test, trames_interpreter_conformance))]
    owner: std::thread::Thread,
}
impl<C: Cpu> Default for Launches<C> {
    fn default() -> Self {
        Self {
            queue: Default::default(),
            driver: Default::default(),
            count: Default::default(),
            #[cfg(all(test, trames_interpreter_conformance))]
            owner: std::thread::current(),
        }
    }
}
pub(super) struct Driver<C: Cpu> {
    source: Arc<Launches<C>>,
    key: DriverKey,
    pub signal: Arc<IoSignal>,
}
impl<C: Cpu> Driver<C> {
    fn current(&self) -> bool {
        self.source.driver.current(&self.key, &self.signal)
    }
    pub fn ready(&self) -> bool {
        self.current()
            && (self.signal.ready()
                || self
                    .source
                    .queue
                    .deadline()
                    .is_some_and(|at| at <= Instant::now()))
    }
    pub fn deadline(&self) -> Option<Instant> {
        self.current()
            .then(|| self.source.queue.deadline())
            .flatten()
    }
    pub fn timed(&self) -> bool {
        self.source.queue.timed() && self.current()
    }
    pub fn sample(&self) {
        if self.timed() {
            self.source.queue.sample();
        }
    }
}
impl<C: Cpu> Drop for Driver<C> {
    fn drop(&mut self) {
        if self.source.driver.release(&self.key) && self.source.interest() {
            self.source.notify();
        }
    }
}
impl<C: Cpu> Launches<C> {
    pub fn submit(self: &Arc<Self>, request: trames_linux::HostSpawn) {
        self.count.fetch_add(1, Ordering::Relaxed);
        self.requeue(Launch {
            process: request.process.clone(),
            phase: Phase::Request(Box::new(request)),
        });
    }
    pub fn pending(&self) -> bool {
        self.count.load(Ordering::Relaxed) != 0
    }
    fn interest(&self) -> bool {
        self.queue.records.runnable() || self.queue.timed()
    }
    pub fn bind(self: &Arc<Self>, signal: Arc<IoSignal>) -> Driver<C> {
        let key = self.driver.bind(&signal);
        if self.interest() {
            signal.notify();
        }
        Driver {
            source: self.clone(),
            key,
            signal,
        }
    }
    pub fn take(&self, reader: Option<&Driver<C>>) -> Option<Completed<Entry<Launch<C>>>> {
        self.driver
            .select_with(reader.map(|d| (&d.key, d.signal.as_ref())), None, || {
                self.queue.records.take()
            })
    }
    pub fn prepare(self: &Arc<Self>) -> Receipt<Launch<C>> {
        self.queue
            .records
            .prepare(Arc::downgrade(self) as Weak<dyn IoWake>)
    }
    pub fn defer(
        &self,
        work: Launch<C>,
        mut wait: tasks::AdmissionWait,
        receipt: Receipt<Launch<C>>,
    ) {
        // Cancellation and the original dependency compete for the same
        // receipt, including the interval before the last failed recheck.
        wait.subscriptions
            .push(work.process.subscribe(&wait.signal));
        if work.process.cancelled() {
            wait.signal.notify();
        }
        if self
            .queue
            .park(receipt, work, wait.signal, wait.subscriptions)
            .is_some()
        {
            self.notify();
        }
    }
    pub fn requeue(&self, work: Launch<C>) {
        self.queue.push(work);
        self.notify();
    }
    pub fn completed(&self) {
        self.count.fetch_sub(1, Ordering::Relaxed);
    }
    fn notify(&self) {
        if let Some(reader) = self.driver.target() {
            reader.notify();
        } else {
            #[cfg(all(test, trames_interpreter_conformance))]
            self.owner.unpark();
        }
    }
}
impl<C: Cpu> IoWake for Launches<C> {
    fn wake_io(&self, _: &Arc<IoSignal>) {
        self.notify();
    }
}
impl<C: Cpu> Drop for Launches<C> {
    fn drop(&mut self) {
        for (work, registration) in self.queue.records.detach() {
            drop(registration);
            if work.process.status() == trames_linux::HOST_RUNNING {
                work.process.fail(125);
            }
        }
    }
}
