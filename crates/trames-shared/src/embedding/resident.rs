// SPDX-License-Identifier: GPL-3.0-or-later
//! Resident executor for the original Session. One consumer per online CPU.
//! Only the outer embedding can enter an epoch. While an epoch waits for
//! devices it may make progress on cold work, never recursively run a CPU.
use super::{with_embedding, EmbeddingDriver, Executors, IdleReason};
use crate::{
    io,
    queue::{Record, Records},
    spin::Idle,
    state::Slot,
    time::Instant,
    IoSignal, IoWake, Protocol, Protocols,
};
use alloc::{
    boxed::Box,
    sync::{Arc, Weak},
};
use core::{
    num::NonZeroUsize,
    sync::atomic::{
        AtomicBool,
        Ordering::{Acquire, Relaxed, Release},
    },
};

/// Supplied by the privileged entry. CPU numbers are stable throughout an
/// entry. Sleep with interrupts masked on entry and return. Atomically unmask
/// and idle, or consume an already latched wake. Return on a deadline or a
/// spurious event. An interrupt must not reenter the scheduler on this stack.
pub trait CpuEvents: Send + Sync {
    fn current(&self) -> usize;
    fn interrupt(&self, cpu: usize);
    fn sleep(&self, deadline: Option<Instant>, reason: IdleReason);
    /// Optional bounded adaptive poll before entering architectural idle.
    /// Returns `true` if `ready()` became true within the poll budget.
    fn poll_idle(
        &self,
        _deadline: Option<Instant>,
        _reason: IdleReason,
        _ready: &dyn Fn() -> bool,
    ) -> bool {
        false
    }
}
type Work = Box<dyn FnOnce() + Send>;
type Jobs = Records<Slot<Option<Work>>>;

#[derive(Default)]
struct Queue {
    turns: Jobs,
    devices: Jobs,
    closed: bool,
}

#[derive(Default)]
#[repr(align(64))]
struct Lane {
    queue: Slot<Queue>,
    entered: AtomicBool,
    pending: AtomicBool,
    idle: Idle,
}

pub struct Resident {
    events: Arc<dyn CpuEvents>,
    lanes: Box<[Lane]>,
}
impl Resident {
    /// The platform supplies its actual online set, including the boot CPU.
    pub fn new(count: NonZeroUsize, events: Arc<dyn CpuEvents>) -> Arc<Self> {
        Arc::new(Self {
            events,
            lanes: (0..count.get()).map(|_| Lane::default()).collect(),
        })
    }
    fn notify(&self, cpu: usize) {
        if self.lanes[cpu].idle.notify() {
            self.events.interrupt(cpu);
        }
    }
    fn enqueue(&self, cpu: usize, work: Work, device: bool) -> io::Result<()> {
        let lane = self
            .lanes
            .get(cpu)
            .ok_or_else(|| io::Error::from_raw_os_error(22))?;
        // Rejected work may own a completion that calls back into this lane.
        let mut node = Some(Record::new(Slot::new(Some(work))));
        lane.queue.with(|q| {
            if !q.closed {
                let record = node.take().unwrap();
                if device {
                    q.devices.push(record);
                    lane.pending.store(true, Relaxed);
                } else {
                    q.turns.push(record);
                }
            }
        });
        if node.is_some() {
            return Err(io::Error::from_raw_os_error(108));
        }
        self.notify(cpu);
        Ok(())
    }
    fn enter<T>(self: &Arc<Self>, run: impl FnOnce(&Driver) -> T) -> io::Result<T> {
        let cpu = self.events.current();
        let lane = self
            .lanes
            .get(cpu)
            .ok_or_else(|| io::Error::from_raw_os_error(22))?;
        if lane.entered.swap(true, Acquire) {
            return Err(io::Error::from_raw_os_error(16));
        }
        struct Entry<'a>(&'a Lane);
        impl Drop for Entry<'_> {
            fn drop(&mut self) {
                self.0.entered.store(false, Release);
            }
        }
        let _entry = Entry(lane);
        let driver = Arc::new_cyclic(|me| Driver {
            resident: self.clone(),
            cpu,
            me: me.clone(),
            in_turn: AtomicBool::new(false),
            in_device: AtomicBool::new(false),
            protocols: Protocols::default(),
        });
        Ok(with_embedding(driver.clone(), || run(&driver)))
    }
    /// Run Session on the boot CPU. The owner shuts Session down before
    /// returning. Stop admissions and drain accepted turns even on an error.
    pub fn boot<T>(self: &Arc<Self>, run: impl FnOnce() -> T) -> io::Result<T> {
        self.enter(|driver| {
            if driver.lane().queue.with(|q| q.closed) {
                return Err(io::Error::from_raw_os_error(108));
            }
            let value = run();
            self.shutdown();
            driver.serve()?;
            Ok(value)
        })?
    }
    /// Entry for each other CPU. A late entry must still drain accepted work.
    pub fn serve(self: &Arc<Self>) -> io::Result<()> {
        self.enter(Driver::serve)?
    }
    /// Close each producer queue before cancelling its unclaimed device jobs.
    /// Never run destructors or interrupt another CPU under the link gate.
    pub fn shutdown(&self) {
        // A cancellation can dispatch to a different CPU. Close all lanes
        // before releasing the first captured job. No two gates nest.
        for lane in &self.lanes {
            lane.queue.with(|q| {
                q.closed = true;
                lane.pending.store(false, Relaxed);
            });
        }
        for (cpu, lane) in self.lanes.iter().enumerate() {
            self.notify(cpu);
            let cancelled = lane.queue.with(|q| core::mem::take(&mut q.devices));
            drop(cancelled);
        }
    }
}

struct Driver {
    resident: Arc<Resident>,
    cpu: usize,
    me: Weak<Self>,
    in_turn: AtomicBool,
    in_device: AtomicBool,
    protocols: Protocols,
}

impl Driver {
    fn lane(&self) -> &Lane {
        &self.resident.lanes[self.cpu]
    }
    fn idle(&self, deadline: Option<Instant>, reason: IdleReason) {
        let _ = self.lane().idle.wait_with_poll(
            |idle| {
                self.resident
                    .events
                    .poll_idle(deadline, reason, &|| idle.has_pending())
            },
            || self.resident.events.sleep(deadline, reason),
        );
    }
    fn run(&self, device: bool) -> bool {
        if self.in_device.load(Relaxed) || (!device && self.in_turn.load(Relaxed)) {
            return false;
        }
        let lane = self.lane();
        let next = lane.queue.with(|q| {
            if device {
                if q.closed {
                    return None;
                }
                let next = q.devices.pop();
                lane.pending.store(!q.devices.is_empty(), Relaxed);
                next
            } else {
                q.turns.pop()
            }
        });
        let Some(node) = next else { return false };
        let work = node.target.take().expect("single executor consumer");
        drop(node);
        let busy = if device {
            &self.in_device
        } else {
            &self.in_turn
        };
        busy.store(true, Relaxed);
        work();
        busy.store(false, Relaxed);
        true
    }
    fn serve(&self) -> io::Result<()> {
        let mut result = Ok(());
        loop {
            // Retire accepted turns even when protocol progress fails. Never
            // restart a device after the producer queues have closed.
            if self.lane().queue.with(|q| q.closed) {
                while self.run(false) {}
                return result;
            }
            if let Err(error) = self.service_io() {
                result = Err(error);
                self.resident.shutdown();
                continue;
            }
            // An outer CPU can outlive the turn that registered a protocol.
            // Recheck after callbacks (including first subscription) and
            // arm the next transport deadline even without a waiting task.
            // A device callback can consume the shutdown edge in a nested
            // control wait. Recheck the actual gate before sleeping.
            if self.run(false) || self.io_pending() || self.lane().queue.with(|q| q.closed) {
                continue;
            }
            self.idle(self.protocols.deadline(), IdleReason::Executor);
        }
    }
}

impl Executors for Driver {
    fn wait_control(&self, signal: &Arc<IoSignal>) {
        // This stack still owns scheduler metadata. Never service other work.
        if !signal.ready() {
            self.idle(None, IdleReason::Control);
        }
    }
    fn wake_control(&self, _: &Arc<IoSignal>) {
        self.resident.notify(self.cpu);
    }
    fn dispatch(&self, slot: usize, work: Work) -> io::Result<()> {
        self.resident.enqueue(slot, work, false)
    }
    fn submit(&self, work: Work) -> io::Result<()> {
        // Device queues may have captured the boot handle. Use the submitting
        // CPU so a busy boot CPU cannot stall a peer's local completions.
        self.resident
            .enqueue(self.resident.events.current(), work, true)
    }
}
impl IoWake for Driver {
    fn wake_io(&self, signal: &Arc<IoSignal>) {
        self.protocols.wake(signal);
        self.resident.notify(self.cpu);
    }
    fn register_protocol(&self, protocol: Arc<dyn Protocol>) -> io::Result<()> {
        self.protocols.register(protocol, self.me.clone());
        self.resident.notify(self.cpu);
        Ok(())
    }
}
impl EmbeddingDriver for Driver {
    fn current_slot(&self) -> Option<usize> {
        Some(self.cpu)
    }
    fn execution_slots(&self) -> NonZeroUsize {
        NonZeroUsize::new(self.resident.lanes.len()).unwrap()
    }
    fn executors(&self) -> Option<Arc<dyn Executors>> {
        self.me.upgrade().map(|owner| owner as Arc<dyn Executors>)
    }
    fn io_pending(&self) -> bool {
        self.lane().pending.load(Relaxed) || self.protocols.due()
    }
    fn service_io(&self) -> io::Result<()> {
        // A runnable CPU may never enter an idle wait. Service ready
        // device protocols at the same guard-free boundary as file I/O.
        if self.protocols.due() {
            self.protocols.progress()?;
        }
        if self.lane().pending.load(Relaxed) {
            self.run(true);
        }
        Ok(())
    }
    fn wait(&self, signal: &Arc<IoSignal>, deadline: Option<Instant>) -> io::Result<()> {
        self.wait_for(signal, deadline, IdleReason::Resource)
    }
    fn wait_for(
        &self,
        signal: &Arc<IoSignal>,
        deadline: Option<Instant>,
        reason: IdleReason,
    ) -> io::Result<()> {
        loop {
            if signal.ready() || deadline.is_some_and(|at| at <= Instant::now()) {
                return Ok(());
            }
            if self.protocols.due() {
                self.protocols.progress()?;
                if signal.ready() {
                    return Ok(());
                }
            }
            let device = self.io_pending() && self.run(true);
            if signal.ready() {
                return Ok(());
            }
            if self.run(false) || device {
                continue;
            }
            if self.lane().queue.with(|q| q.closed) {
                return Err(io::Error::from_raw_os_error(108));
            }
            // A nested control wait can consume an unrelated hardware event.
            // Recheck the producer after the last callback and before idle.
            if self.protocols.due() {
                continue;
            }
            let until = match (deadline, self.protocols.deadline()) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            self.idle(until, reason);
        }
    }
}

#[cfg(test)]
mod tests;
