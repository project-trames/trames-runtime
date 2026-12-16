// SPDX-License-Identifier: GPL-3.0-or-later
//! One original enter: submit first, then import GETEVENTS descriptors. The
//! timespec is part of the input. Lease a mask only if the CQ requires a wait.
use super::*;
#[cfg(test)]
use core::time::Duration;
use trames_shared::sync::Mutex;

pub(super) use trames_kernel::files::uring::enter::normalize;
use trames_kernel::files::uring::enter::{self as shared, Wait as Timing};
pub(super) type Decision = shared::Decision<Instant>;
struct Control {
    ring: Option<Arc<Uring>>,
    lease: Option<Arc<dyn trames_vfs::TemporaryMask>>,
    reader: Option<Arc<dyn trames_vfs::SignalReader>>,
    timing: Timing<Instant>,
    interrupted: bool,
    result: Option<Result<u64>>,
}
/// Shared logical completion, bound to the original task rather than a FD slot.
/// Snapshot handoffs share this receipt and cannot restore a later mask.
pub struct EnterControl {
    task: u32,
    args: [u64; 6],
    submitted: u32,
    state: Mutex<Control>,
}
impl Drop for EnterControl {
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap();
        if let Some(lease) = state.lease.take() {
            lease.finish();
        }
        if state.result.is_none() {
            if let Some(ring) = state.ring.take() {
                ring.state.lock().unwrap().waits.remove(&self.task);
                ring.readiness.notify_locked();
            }
        }
    }
}
impl EnterControl {
    pub(super) fn retained(
        ring: Arc<Uring>,
        task: u32,
        args: [u64; 6],
        submitted: u32,
        deadline: Option<Instant>,
        timeouts: u32,
    ) -> Arc<Self> {
        Arc::new(Self {
            task,
            args,
            submitted,
            state: Mutex::new(Control {
                ring: Some(ring),
                lease: None,
                reader: None,
                timing: Timing {
                    deadline,
                    minimum: None,
                    timeouts,
                },
                interrupted: false,
                result: None,
            }),
        })
    }
    pub fn ring(&self) -> Option<Arc<Uring>> {
        self.state.lock().unwrap().ring.clone()
    }
    pub fn result(&self) -> Option<Result<u64>> {
        self.state.lock().unwrap().result
    }
    pub fn native_mask(&self) -> bool {
        self.state.lock().unwrap().lease.is_some()
    }
    pub(super) fn args(&self) -> [u64; 6] {
        self.args
    }
    pub(super) fn submitted(&self) -> u32 {
        self.submitted
    }
    pub(super) fn deadline(&self) -> Option<Instant> {
        let state = self.state.lock().unwrap();
        state.timing.next()
    }
    pub(super) fn poll(&self, count: u32, minimum: u32, timeouts: u32) -> Decision {
        self.poll_at(count, minimum, timeouts, Instant::now())
    }
    fn poll_at(&self, count: u32, minimum: u32, timeouts: u32, now: Instant) -> Decision {
        let mut state = self.state.lock().unwrap();
        if let Some(result) = state.result {
            return Decision::Ready(result.map(|_| ()));
        }
        let interrupted = state
            .lease
            .as_ref()
            .is_some_and(|lease| lease.signal_pending())
            || state
                .reader
                .as_ref()
                .is_some_and(|reader| reader.interrupted());
        state.interrupted |= interrupted;
        state
            .timing
            .poll(count, minimum, timeouts, now, interrupted)
    }
    pub(super) fn finish(&self, result: Result<u64>, interrupted: bool) -> Result<u64> {
        let mut state = self.state.lock().unwrap();
        if let Some(result) = state.result {
            return result;
        }
        let interrupted = interrupted || state.interrupted;
        if let Some(lease) = state.lease.take() {
            if interrupted {
                lease.interrupted();
            } else {
                lease.finish();
            }
        }
        let result = if self.submitted != 0 {
            Ok(self.submitted as u64)
        } else {
            result
        };
        state.result = Some(result);
        let ring = state.ring.take();
        let reader = state.reader.take();
        drop(state);
        drop(reader);
        if let Some(ring) = ring {
            ring.state.lock().unwrap().waits.remove(&self.task);
            ring.readiness.notify_locked();
        }
        result
    }
}
#[cfg(test)]
#[path = "enter_tests.rs"]
mod tests;
pub(super) fn finish_attempt(control: &Option<Arc<EnterControl>>, attempt: IoAttempt) -> IoAttempt {
    match (control, attempt) {
        (Some(control), IoAttempt::Complete(result)) => {
            IoAttempt::Complete(control.finish(result, false))
        }
        (_, attempt) => attempt,
    }
}
fn user_copy<'a>(
    memory: &'a impl CpuMemory,
    fault: &'a mut Option<trames_memory::PageFault>,
) -> impl FnMut(u64, &mut [u8]) -> Result<()> + 'a {
    move |at, out| {
        memory.read(at, out).map_err(|e| {
            if let trames_memory::MemoryError::Pending(page) = e {
                *fault = Some(page);
            }
            Errno(14)
        })
    }
}

pub struct EnterInput {
    ring: Arc<Uring>,
    args: [u64; 6],
    input: shared::Arguments,
    clock: Instant,
    submitted: Option<u32>,
    descriptor: Option<shared::Descriptor>,
    wait_started: Option<Instant>,
    timeouts: u32,
    control: Option<Arc<EnterControl>>,
    resources: trames_vfs::CgroupResourceContext,
}
impl EnterInput {
    pub(super) fn new(
        ring: Arc<Uring>,
        args: [u64; 6],
        clock: Instant,
        resources: trames_vfs::CgroupResourceContext,
    ) -> Self {
        Self {
            ring,
            args,
            input: Default::default(),
            clock,
            submitted: None,
            descriptor: None,
            wait_started: None,
            timeouts: 0,
            control: None,
            resources,
        }
    }
    pub(crate) fn accepted(
        ring: Arc<Uring>,
        args: [u64; 6],
        clock: Instant,
        submitted: u32,
        resources: trames_vfs::CgroupResourceContext,
    ) -> Box<Self> {
        let mut call = Box::new(Self::new(ring, args, clock, resources));
        call.submitted = Some(submitted);
        call
    }
    pub(crate) fn submitted(&self) -> u32 {
        self.submitted.unwrap_or(0)
    }
    fn complete(self: Box<Self>, source: &DirectSyscalls, result: Result<u64>) -> IoAttempt {
        source.urings.record_completed();
        let result = match self.submitted {
            Some(n) if n != 0 => Ok(n as u64),
            _ => result,
        };
        finish_attempt(&self.control, IoAttempt::Complete(result))
    }
    fn checkpoint(self: Box<Self>) -> IoAttempt {
        IoAttempt::FileCheckpoint(file::FileCheckpoint::new(file::FileBoundary::UringEnter(
            self,
        )))
    }
    fn page(
        self: Box<Self>,
        source: &DirectSyscalls,
        fault: trames_memory::PageFault,
        pid: u32,
        target: &Weak<dyn IoWake>,
    ) -> IoAttempt {
        let args = self.args;
        source.park_input(
            file_input::Accepted::UringEnter(self),
            fault,
            426,
            args,
            pid,
            target,
        )
    }
    pub fn resume(
        mut self: Box<Self>,
        source: &DirectSyscalls,
        memory: &mut impl CpuMemory,
        pid: u32,
        target: &Weak<dyn IoWake>,
    ) -> IoAttempt {
        let _resources = self.resources.enter();
        self.args = match normalize(self.args) {
            Ok(args) => args,
            Err(error) => return self.complete(source, Err(error)),
        };
        source.urings.ensure_context(
            source.paths.as_ref(),
            source.resources.as_ref(),
            &source.files,
            source.file_executor.as_ref(),
            source.file_layouts.as_ref(),
            source.task_signal.as_ref(),
        );
        if self.submitted.is_none() {
            let mut submit = self.args;
            submit[2] = 0;
            submit[3] &= !1;
            match source.urings.start_ring(
                self.ring.clone(),
                submit,
                memory,
                pid,
                target,
                Some(None),
                None,
                false,
            ) {
                Some(IoAttempt::Complete(Ok(count))) => self.submitted = Some(count as u32),
                Some(IoAttempt::Complete(Err(error))) => return self.complete(source, Err(error)),
                Some(IoAttempt::Checkpoint) | None => return self.checkpoint(),
                Some(attempt) => return attempt,
            }
        }
        let submitted = self.submitted.unwrap();
        if !shared::getevents(&self.args, submitted) {
            return self.complete(source, Ok(submitted as u64));
        }
        if self.descriptor.is_none() {
            let mut fault = None;
            let result = self
                .input
                .descriptor(&self.args, user_copy(memory, &mut fault));
            if let Some(fault) = fault {
                return self.page(source, fault, pid, target);
            }
            self.descriptor = Some(match result {
                Ok(descriptor) => descriptor,
                Err(error) => return self.complete(source, Err(error)),
            });
        }
        if self.wait_started.is_none() {
            source.urings.progress(&self.ring, memory, pid);
            let mut state = self.ring.state.lock().unwrap();
            let flushed = self.ring.flush(&mut state);
            let count = state.queue.tail.wrapping_sub(self.ring.load_queue(64));
            self.timeouts = state.queue.timeout_completions;
            let event = self
                .ring
                .completion_event(&state, flushed.as_ref().copied().unwrap_or(0));
            drop(state);
            if flushed.as_ref().is_ok_and(|count| *count != 0) {
                self.ring.notify_completion(event);
            }
            if let Err(error) = flushed {
                return self.complete(source, Err(error));
            }
            if count >= (self.args[2] as u32).min(self.ring.cq_entries) {
                return self.complete(source, Ok(submitted as u64));
            }
            self.wait_started = Some(Instant::now());
        }
        if self.control.is_none() {
            let start = self.wait_started.unwrap();
            let mut fault = None;
            let result = self.input.parameters(
                self.descriptor.unwrap(),
                start.saturating_duration_since(self.clock),
                user_copy(memory, &mut fault),
            );
            if let Some(fault) = fault {
                return self.page(source, fault, pid, target);
            }
            let params = match result {
                Ok(params) => params,
                Err(error) => return self.complete(source, Err(error)),
            };
            let timing = match params.timing(self.timeouts, |d| start.checked_add(d)) {
                Ok(timing) => timing,
                Err(error) => return self.complete(source, Err(error)),
            };
            let lease = if let Some(mask) = params.mask {
                let Some(lease) = source
                    .task_signal
                    .clone()
                    .and_then(|task| task.temporary_mask(mask))
                else {
                    return self.checkpoint();
                };
                Some(lease)
            } else {
                None
            };
            self.control = Some(Arc::new(EnterControl {
                task: pid,
                args: self.args,
                submitted,
                state: Mutex::new(Control {
                    ring: Some(self.ring.clone()),
                    lease,
                    reader: source.signal_reader.clone(),
                    timing,
                    interrupted: false,
                    result: None,
                }),
            }));
        }
        let deadline = self.control.as_ref().unwrap().deadline();
        self.ring
            .state
            .lock()
            .unwrap()
            .waits
            .insert(pid, (submitted, deadline));
        match source.urings.start_ring(
            self.ring.clone(),
            self.args,
            memory,
            pid,
            target,
            Some(deadline),
            self.control.clone(),
            true,
        ) {
            Some(IoAttempt::Checkpoint) | None => self.checkpoint(),
            Some(attempt) => finish_attempt(&self.control, attempt),
        }
    }
}
