// SPDX-License-Identifier: GPL-3.0-or-later
//! GPU resource waits retain the original task and notify the shared run queue.
use alloc::{sync::Arc, sync::Weak};
use trames_accel::native::{Error, Return};
use trames_memory::CpuMemory;
use trames_shared::prelude::*;
use trames_shared::time::Instant;
use trames_vfs::{IoSignal, IoSubscription, IoWake, WaylandAuth};
use trames_vulkan::{Context, Invocation};

#[derive(Clone)]
pub(super) struct Authority {
    pub context: Context,
    pub video: trames_video::Context,
    pub images: Option<Arc<dyn trames_graphics::ImageFds>>,
    pub auth: WaylandAuth,
    pub events: Option<trames_vfs::NativeEvents>,
}
impl From<Context> for Authority {
    fn from(context: Context) -> Self {
        Self {
            context,
            video: Default::default(),
            images: None,
            auth: Default::default(),
            events: None,
        }
    }
}
#[derive(Clone, Copy)]
pub(super) struct Call {
    pub pc: u64,
    pub operation: u64,
    pub args: [u64; 3],
}
#[derive(Clone, Copy)]
pub(super) struct Compile {
    pub call: Call,
    pub job: u64,
    pub began: Instant,
    pub peer_instructions: u64,
}
#[derive(Clone, Copy)]
pub(super) struct Submission {
    pub job: u64,
    began: Instant,
    peer_instructions: u64,
}
pub(super) struct Pending {
    pub call: Call,
    pub compile: Option<Submission>,
    signal: Option<Arc<IoSignal>>,
    resource_subscriptions: Option<Vec<IoSubscription>>,
    task_subscription: Option<trames_vulkan::JobSubscription>,
    peer_started: u64,
    deadline: Option<Instant>,
}
// Move the pending record into the existing task; boxing this result would
// allocate on every parked GPU call just to reduce the transient enum size.
#[allow(clippy::large_enum_variant)]
pub(super) enum Attempt {
    Complete(Result<Return, Error>),
    Blocked(Pending),
    Checkpoint,
}
impl Pending {
    pub fn new(call: Call) -> Self {
        Self {
            call,
            compile: None,
            signal: None,
            resource_subscriptions: None,
            task_subscription: None,
            peer_started: 0,
            deadline: None,
        }
    }
    pub fn adopted(compile: Compile) -> Self {
        Self {
            compile: Some(Submission {
                job: compile.job,
                began: compile.began,
                peer_instructions: compile.peer_instructions,
            }),
            ..Self::new(compile.call)
        }
    }
    pub fn signal(&self) -> &Arc<IoSignal> {
        self.signal.as_ref().expect("armed GPU wait")
    }
    pub fn waiting(&self) -> bool {
        // An adopted compile has not registered a wake yet. Give it a worker
        // turn to subscribe and poll before any VM checkpoint can park it.
        self.signal.as_ref().is_some_and(|signal| !signal.ready())
            && self
                .deadline()
                .is_none_or(|deadline| Instant::now() < deadline)
    }
    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    pub fn timed_for_test(deadline: Instant, pid: u32, target: &Weak<dyn IoWake>) -> Self {
        let mut pending = Self::new(Call {
            pc: 0,
            operation: 201,
            args: [0; 3],
        });
        pending.arm(pid, target);
        pending.deadline = Some(deadline);
        pending
    }
    pub fn checkpoint(self, peer: u64) -> Option<Compile> {
        let accepted = self.compile?;
        Some(Compile {
            call: self.call,
            job: accepted.job,
            began: accepted.began,
            peer_instructions: accepted.peer_instructions + peer.saturating_sub(self.peer_started),
        })
    }
    fn arm(&mut self, pid: u32, target: &Weak<dyn IoWake>) {
        if self.signal.is_none() {
            self.signal = Some(IoSignal::new(pid, target.clone()));
        }
    }
    /// The user ABI covers records, nested pointers and parked-job completion.
    /// ARM's selected view is the original provider, with no runtime ISA branch.
    pub fn progress(
        self,
        authority: &Authority,
        memory: &mut impl CpuMemory,
        pid: u32,
        target: &Weak<dyn IoWake>,
        stats: &mut crate::workers::GpuStats,
        peer: u64,
    ) -> Attempt {
        crate::profile::user(memory, |memory| {
            self.progress_user(authority, memory, pid, target, stats, peer)
        })
    }
    fn progress_user(
        mut self,
        authority: &Authority,
        memory: &mut impl CpuMemory,
        pid: u32,
        target: &Weak<dyn IoWake>,
        stats: &mut crate::workers::GpuStats,
        peer: u64,
    ) -> Attempt {
        if let Some(signal) = &self.signal {
            signal.reset();
        }
        let call = if let Some(compile) = self.compile {
            authority.context.prepare_job(compile.job)
        } else {
            match authority.context.prepare(
                memory,
                self.call.operation,
                self.call.args[1],
                self.call.args[2],
            ) {
                Ok(call) => call,
                Err(error) => return Attempt::Complete(Err(Error::Memory(error))),
            }
        };
        if self.compile.is_none() {
            let mut recording = call.try_recording(memory);
            if matches!(recording, trames_vulkan::RecordingAdmission::Busy) {
                self.arm(pid, target);
                self.deadline = None;
                self.resource_subscriptions = Some(call.subscribe(self.signal()));
                recording = call.try_recording(memory);
            }
            match recording {
                trames_vulkan::RecordingAdmission::Complete((value, transfers)) => {
                    stats.record(self.call.pc, self.call.operation, &value, transfers);
                    let value = value.map_err(Error::Memory).map(|value| {
                        let Invocation::Complete(value) = value else {
                            unreachable!("recording cannot park a GPU job")
                        };
                        Return {
                            value,
                            fallback: false,
                        }
                    });
                    return Attempt::Complete(value);
                }
                trames_vulkan::RecordingAdmission::Busy => return Attempt::Blocked(self),
                trames_vulkan::RecordingAdmission::Fallback => {}
            }
        }
        let mut lease = if let Some(lease) = call.try_lock() {
            lease
        } else {
            self.arm(pid, target);
            self.deadline = None;
            self.resource_subscriptions = Some(call.subscribe(self.signal()));
            let Some(lease) = call.try_lock() else {
                return Attempt::Blocked(self);
            };
            lease
        };
        // Do not wake ourselves on this lease's release. Only tasks still
        // waiting for the context subscribe to its unlock notification.
        self.resource_subscriptions = None;
        if self.compile.is_none() {
            // Compact records still carry the fd in their second word; only
            // resolve it when that word belongs to the declared wire extent.
            let authenticated = if matches!(self.call.operation, 110 | 111)
                && (16..=128).contains(&self.call.args[2])
                && self.call.args[2].is_multiple_of(8)
            {
                let fd = call.argument(1).expect("validated argument extent");
                u32::try_from(fd)
                    .ok()
                    .and_then(|fd| authority.auth.resolve(fd).ok())
            } else {
                None
            };
            let (value, transfers) = call.invoke(
                &mut lease,
                memory,
                authenticated.as_ref().map(|grant| {
                    let (session, token) = grant.connection();
                    let session: trames_vulkan::DisplaySession = session;
                    (session, token)
                }),
                authority.images.as_ref(),
            );
            stats.record(self.call.pc, self.call.operation, &value, transfers);
            match value {
                Ok(Invocation::Checkpoint) => return Attempt::Checkpoint,
                Ok(Invocation::Complete(value)) => {
                    return Attempt::Complete(Ok(Return {
                        value,
                        fallback: false,
                    }));
                }
                Err(e) => return Attempt::Complete(Err(Error::Memory(e))),
                Ok(Invocation::Pending(job)) => {
                    stats.compiles += u64::from(lease.is_compile(job));
                    self.compile = Some(Submission {
                        job,
                        began: Instant::now(),
                        peer_instructions: 0,
                    });
                    self.peer_started = peer;
                }
            }
        }
        self.arm(pid, target);
        let compile = self.compile.unwrap();
        // Subscription and the deciding result check share the same context
        // lease; publish/disconnect also wakes on panic or owner cancellation.
        self.task_subscription = lease.subscribe_compile(compile.job, self.signal());
        let (value, transfers) = lease.poll_with_transfers(memory, compile.job);
        stats.transfers.merge(transfers);
        match value {
            Ok(None) => {
                // The deciding poll can rearm the job with a new deadline.
                self.deadline = lease.job_deadline(compile.job);
                Attempt::Blocked(self)
            }
            Err(trames_memory::MemoryError::Pending(page))
                if lease.retains_page_wait(compile.job) =>
            {
                // The device already owns the operation. Keep both its
                // cancellation wake and all page sources, then recheck.
                self.deadline = page.wait.deadline();
                self.resource_subscriptions = Some(page.wait.subscribe(self.signal()));
                if page.wait.ready() {
                    self.signal().notify();
                }
                Attempt::Blocked(self)
            }
            value => {
                stats.wait_time += compile.began.elapsed();
                stats.peer_instructions +=
                    compile.peer_instructions + peer.saturating_sub(self.peer_started);
                let value = value
                    .map_err(Error::Memory)
                    .map(|v| v.expect("completed GPU result"));
                if let Ok(value) = value {
                    stats.record_error(self.call.pc, self.call.operation, value);
                }
                Attempt::Complete(value.map(|value| Return {
                    value,
                    fallback: false,
                }))
            }
        }
    }
}
