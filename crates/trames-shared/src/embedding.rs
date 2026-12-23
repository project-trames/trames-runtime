// SPDX-License-Identifier: GPL-3.0-or-later
//! Synchronous boot and embedding calls only. Scheduled requests instead
//! return their original work and subscriptions to the executor.
use crate::{io, time::Instant, IoSignal, IoSubscription, IoWake, Protocol, ResourceWait};
use alloc::{sync::Arc, vec::Vec};
use core::cell::RefCell;

mod resident;
pub use resident::{CpuEvents, Resident};

/// Copy-only snapshot of the last scheduling decision. It is diagnostic
/// information, never an authority for waking a CPU or selecting a task.
#[derive(Clone, Copy, Debug)]
pub enum IdleReason {
    Executor,
    Control,
    Resource,
    // Wire diagnostics use the 64-CPU word containing the reporting CPU.
    Queue {
        running: u64,
        sleeping: u64,
        ready: usize,
        contended: u64,
        completing: usize,
    },
}

/// A CPU may only renew its current task while its own device lane and
/// protocol timers have no work. Never dispatch I/O from a CPU entry.
pub fn io_pending() -> bool {
    CURRENT.with(|state| {
        state
            .borrow()
            .as_ref()
            .is_some_and(|driver| driver.io_pending())
    })
}

/// At a job boundary the current CPU can service one cold request before
/// selecting another user task. Never enter with a job or queue guard.
pub fn service_io() -> io::Result<()> {
    let pending = CURRENT.with(|state| {
        let driver = state.borrow();
        driver.as_ref().filter(|d| d.io_pending()).cloned()
    });
    if let Some(driver) = pending {
        driver.service_io()?;
    }
    Ok(())
}

/// Installed by the resident scheduler. dispatch queues an owned turn on
/// the requested CPU and returns without running it inline. Each turn enters
/// with its own embedding driver and remains on that CPU until return.
/// submit queues cold I/O on an existing executor. Accepted CPU turns run exactly
/// once. Unstarted I/O may be dropped on shutdown. Neither path creates a host thread.
pub trait Executors: Send + Sync {
    /// Hardware event wait for contended scheduler metadata only. Neither
    /// operation dispatches another task or enters a scheduler lock. Observe
    /// ready before sleeping, latch an earlier wake and tolerate spurious
    /// returns. The owner must be able to make progress on its original CPU.
    fn wait_control(&self, signal: &Arc<IoSignal>);
    fn wake_control(&self, signal: &Arc<IoSignal>);
    fn dispatch(&self, slot: usize, turn: alloc::boxed::Box<dyn FnOnce() + Send>)
        -> io::Result<()>;
    fn submit(&self, work: alloc::boxed::Box<dyn FnOnce() + Send>) -> io::Result<()>;
}

pub fn executors() -> Option<Arc<dyn Executors>> {
    CURRENT
        .with(|state| state.borrow().clone())
        .and_then(|driver| driver.executors())
}

/// The embedding owns the event loop on this CPU. A notification racing the
/// last readiness check must either prevent idle or wake the armed CPU.
/// No guest task, object guard, or host descriptor is owned by this driver.
pub trait EmbeddingDriver: IoWake {
    /// A local hint only. Called under the current binding borrow. Must
    /// neither call into the embedding nor consume work.
    fn io_pending(&self) -> bool {
        false
    }
    fn service_io(&self) -> io::Result<()> {
        Ok(())
    }
    fn executors(&self) -> Option<Arc<dyn Executors>> {
        None
    }
    /// Synchronous hint under the binding borrow, like io_pending.
    fn current_slot(&self) -> Option<usize> {
        None
    }
    /// The bootstrap CPU is the only known slot until the platform
    /// advertises the rest of its online set.
    fn execution_slots(&self) -> core::num::NonZeroUsize {
        core::num::NonZeroUsize::MIN
    }
    fn wait(&self, signal: &Arc<IoSignal>, deadline: Option<Instant>) -> io::Result<()>;
    fn wait_for(
        &self,
        signal: &Arc<IoSignal>,
        deadline: Option<Instant>,
        _reason: IdleReason,
    ) -> io::Result<()> {
        self.wait(signal, deadline)
    }
}

crate::thread_local! {
    static CURRENT: RefCell<Option<Arc<dyn EmbeddingDriver>>> = const { RefCell::new(None) };
}

pub fn current_slot() -> Option<usize> {
    CURRENT.with(|state| state.borrow().as_ref()?.current_slot())
}

pub fn execution_slots() -> usize {
    CURRENT
        .with(|state| state.borrow().clone())
        .map_or(1, |driver| driver.execution_slots().get())
}

/// Install only during the caller's synchronous turn. Nested embeddings
/// restore the previous driver, including on early return.
pub fn with_embedding<T>(driver: Arc<dyn EmbeddingDriver>, run: impl FnOnce() -> T) -> T {
    struct Restore(Option<Arc<dyn EmbeddingDriver>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            drop(CURRENT.with(|state| state.replace(self.0.take())));
        }
    }
    let _restore = Restore(CURRENT.with(|state| state.replace(Some(driver))));
    run()
}

pub struct EmbeddingWake {
    driver: Arc<dyn EmbeddingDriver>,
    signal: Arc<IoSignal>,
}
impl EmbeddingWake {
    pub fn notify(&self) {
        self.signal.notify();
    }
}
impl IoWake for EmbeddingWake {
    fn wake_io(&self, signal: &Arc<IoSignal>) {
        self.driver.wake_io(signal);
    }
    fn register_protocol(&self, protocol: Arc<dyn Protocol>) -> io::Result<()> {
        self.driver.register_protocol(protocol)
    }
}

pub struct EmbeddingWait {
    wake: Arc<EmbeddingWake>,
    resources: Vec<IoSubscription>,
    deadline: Option<Instant>,
}
impl EmbeddingWait {
    pub fn new() -> io::Result<Self> {
        let driver = CURRENT
            .with(|state| state.borrow().clone())
            .ok_or_else(|| io::Error::from_raw_os_error(19))?;
        let wake = Arc::new_cyclic(|weak: &alloc::sync::Weak<EmbeddingWake>| {
            let target: alloc::sync::Weak<dyn IoWake> = weak.clone();
            EmbeddingWake {
                driver,
                signal: IoSignal::new(0, target),
            }
        });
        Ok(Self {
            wake,
            resources: Vec::new(),
            deadline: None,
        })
    }
    /// Re-arm this executor's private idle signal, never a task subscription.
    /// Only the registered lane and its single selected notifier can acquire
    /// the signal, by strong reference. The lane has been disarmed before
    /// reentry. A sender which already fired cannot fire again, but one
    /// selected during timeout can still be about to send its first edge.
    /// Leave that generation behind in the latter case.
    pub fn arm_idle(slot: &mut Option<Self>, deadline: Option<Instant>) -> io::Result<()> {
        if slot.as_ref().is_none_or(|last| {
            let signal = last.signal();
            !signal.ready() && Arc::strong_count(signal) != 1
        }) {
            *slot = Some(Self::new()?);
        }
        let wait = slot.as_mut().unwrap();
        wait.begin();
        wait.deadline = deadline;
        Ok(())
    }
    pub fn wake(&self) -> Arc<EmbeddingWake> {
        self.wake.clone()
    }
    pub fn signal(&self) -> &Arc<IoSignal> {
        &self.wake.signal
    }
    pub fn begin(&mut self) {
        self.resources.clear();
        self.deadline = None;
        self.signal().reset();
    }
    pub fn retain(&mut self, subscriptions: impl IntoIterator<Item = IoSubscription>) {
        self.resources.extend(subscriptions);
    }
    pub fn until(&mut self, at: Instant) {
        self.deadline = Some(self.deadline.map_or(at, |previous| previous.min(at)));
    }
    pub fn wait(&self) -> io::Result<()> {
        self.wait_for(IdleReason::Resource)
    }
    pub fn wait_for(&self, reason: IdleReason) -> io::Result<()> {
        if self.signal().ready() || self.deadline.is_some_and(|at| Instant::now() >= at) {
            return Ok(());
        }
        self.wake
            .driver
            .wait_for(self.signal(), self.deadline, reason)
    }
    pub fn resource(&mut self, resource: &dyn ResourceWait) -> io::Result<()> {
        while !resource.ready() {
            self.begin();
            self.retain(resource.subscribe(self.signal()));
            if let Some(at) = resource.deadline() {
                self.until(at);
            }
            if !resource.ready() {
                self.wait()?;
            }
        }
        Ok(())
    }
}
