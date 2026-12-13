// SPDX-License-Identifier: GPL-3.0-or-later
//! Virtual processes and continuous parallel CPU execution. Guest fork/exec stay virtual.
use super::{Exit, Runtime, RuntimeError};
use crate::profile::{Cpu, SliceOutcome};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};
#[cfg(all(test, trames_interpreter_conformance))]
use trames_engine::Cpu as CpuBackend;
#[cfg(all(test, trames_interpreter_conformance))]
use trames_linux::{OutputFd, TerminalEvent};
#[path = "process_host.rs"]
mod host;
/// The same guest fault classification is used by source and owner delivery.
pub(super) fn fault_info(fault: &crate::profile::CpuFault) -> Option<trames_kernel::signal::Fault> {
    fault_info_for(fault)
}
fn fault_info_for<A: trames_execution::ExecutionArchitecture>(
    fault: &trames_engine::CpuFault<A>,
) -> Option<trames_kernel::signal::Fault> {
    use trames_engine::CpuFault as F;
    use trames_execution::ArchitecturalException;
    use trames_kernel::signal::Fault;
    if fault.pending_page().is_some() {
        return None;
    }
    Some(match fault {
        F::Host(_) => return None,
        F::Exception(exception) => {
            let (signal, code, address) = exception.signal_info();
            Fault {
                signal,
                code,
                address,
            }
        }
        F::Trap {
            pc, signal, code, ..
        } => Fault {
            signal: *signal,
            code: *code,
            address: *pc,
        },
        F::Instruction { pc, .. } => Fault {
            signal: 4,
            code: 1,
            address: *pc,
        },
        F::Memory { pc, error } => Fault::memory(*pc, error),
    })
}

#[cfg(all(test, trames_interpreter_conformance))]
use trames_linux::SyscallOutcome;
use trames_linux::{execution_io::Output as GuestOutput, HostState, Linux};
use trames_memory::{Access, Memory};
use trames_vfs::capabilities;
#[cfg(all(test, trames_interpreter_conformance))]
use trames_vfs::FdKind;
use trames_vfs::{Errno, AT_FDCWD};
#[cfg(all(test, trames_interpreter_conformance))]
use trames_vfs::{MAX_FDS, O_NONBLOCK};

#[cfg(all(test, trames_interpreter_conformance))]
const TOTAL_MAPPED_LIMIT: usize = 1024 * 1024 * 1024;
use trames_kernel::scheduling::assign_cpus;
#[cfg(all(test, trames_interpreter_conformance))]
pub(crate) use trames_kernel::signal::UNBLOCKABLE;
#[path = "process_birth.rs"]
mod birth;
#[path = "process_caps.rs"]
mod caps;
#[path = "process_compat.rs"]
mod compat;
#[path = "process_dispatch.rs"]
mod dispatch;
#[path = "process_events.rs"]
mod events;
#[path = "process_exec.rs"]
pub(crate) mod exec;
#[path = "process_exit.rs"]
mod exit;
#[path = "process_lifecycle.rs"]
pub(crate) mod lifecycle;
#[path = "process_pid.rs"]
mod pid_namespace;
#[path = "process_prctl.rs"]
pub(crate) mod prctl;
#[path = "process_proc.rs"]
mod proc;
#[path = "process_return.rs"]
mod returns;
#[path = "process_signals.rs"]
mod signals;
#[path = "process_tasks.rs"]
pub(crate) mod tasks;
use trames_kernel::signal::AltStack;
#[path = "process_file_io.rs"]
mod file_io;
#[path = "process_scheduling.rs"]
mod scheduling;
#[path = "process_seccomp.rs"]
pub(crate) mod seccomp;
#[path = "process_vm.rs"]
mod vm;
#[cfg(all(test, trames_interpreter_conformance))]
use crate::signal_actions::Action;

use trames_kernel::signal::{Info, Signals};
#[derive(Clone)]
enum State {
    Ready,
    Gpu {
        retired: bool,
        peer_instructions: u64,
        job: u64,
        pc: u64,
        operation: u64,
        instructions: u64,
        began: Instant,
    },
    Blocked(u32, [u64; 6]),
    #[expect(
        dead_code,
        reason = "Legacy state; original child waits use State::Child."
    )]
    PidfdWait(trames_kernel::children::Wait),
    Sleep(Instant, u64),
    ClockSleep(Arc<crate::clock_sleep::ClockSleep>),
    #[cfg_attr(
        not(all(test, trames_interpreter_conformance)),
        expect(
            dead_code,
            reason = "Legacy fixture state; production retains typed Signal waits."
        )
    )]
    Suspend(u64),
    Completion(Arc<trames_kernel::completion::Completion>),
    Namespace(Arc<crate::run_queue::NamespaceWait>),
    Policy(Arc<crate::run_queue::PolicyWait>),
    Barrier(Arc<crate::barrier::Wait>),
    Page(Arc<crate::run_queue::PageWait>),
    Signal(Arc<crate::run_queue::SignalWait>),
    Child(Arc<crate::run_queue::ChildWait>),
    Delivery(Arc<crate::run_queue::Delivery>),
    Futex {
        wait: std::sync::Arc<crate::futex::Wait>,
        deadline: Option<crate::futex::Deadline>,
    },
    #[cfg_attr(
        not(all(test, trames_interpreter_conformance)),
        expect(
            dead_code,
            reason = "Legacy fixture state; production retains typed Signal waits."
        )
    )]
    Sigwait {
        mask: u64,
        info: u64,
        deadline: Option<Instant>,
    },
    Zombie(i32),
}
pub(super) struct Continuation {
    started: Instant,
    outcome: Option<SliceOutcome>,
    futex2: Option<Box<crate::futex2::Call>>,
    context_calls: crate::profile::ContextCalls,
    policy: seccomp::Seccomp,
    entry: Option<seccomp::EntryDecision>,
}
pub(crate) struct Process<C: Cpu> {
    cpu: C,
    pending_cpu: Option<SliceOutcome>,
    futex2: Option<Box<crate::futex2::Call>>,
    context_calls: crate::profile::ContextCalls,
    last_cpu: usize,
    memory: Memory,
    linux: Linux,
    family: Arc<trames_kernel::family::Family>,
    parentage: Arc<trames_kernel::task_parent::Parentage>,
    initial_group: u32,
    initial_session: u32,
    state: State,
    signals: Signals,
    wait_event: Arc<trames_kernel::children::Child>,
    children: Arc<trames_kernel::children::Children>,
    poll_deadline: Option<Instant>,
    socket_deadline: Option<Instant>,
    uring_wait: Option<trames_linux::UringEnter>,
    retained_file: Option<trames_linux::FilePending>,
    retained_aio: Option<trames_linux::RetainedAio>,
    retained_binder: Option<trames_linux::RetainedBinder>,
    retained_message: Option<trames_linux::RetainedMessage>,
    file_checkpoint: Option<trames_linux::FileCheckpoint>,
    file_entry: Option<(u64, u32, [u64; 6])>,
    layout_wait: Option<tasks::AdmissionWait>,
    flock_wait: Option<(trames_vfs::FlockRequest, Option<trames_vfs::RetainedFd>)>,
    record_wait: Option<trames_vfs::RecordWait>,
    byte_wait: Option<trames_linux::PendingIo>,
    retained_byte: Option<trames_linux::RetainedByte>,
    retained_socket: Option<trames_linux::RetainedSocket>,
    tcp_liveness: Option<trames_net::TcpLease>,
    retained_poll: Option<Arc<trames_linux::RetainedWait>>,
    pending_open: Option<trames_vfs::FifoOpen>,
    exec_pending: Option<exec::Preparation<C>>,
    auto_reap: bool,
    vfork: Option<Arc<trames_kernel::vfork::Release>>,
    tgid: u32,
    started: Instant,
    cpu_time: Duration,
    vm_id: u64,
    space: crate::space::Native,
    #[cfg(all(test, trames_interpreter_conformance))]
    rekey: Option<u32>,
    membarrier_registered: Arc<std::sync::atomic::AtomicU32>,
    limits: Arc<trames_kernel::limits::Limits>,
    oom: Arc<trames_vfs::OomTask>,
    seccomp: seccomp::Seccomp,
    seccomp_entry: Option<seccomp::EntryDecision>,
    trace: crate::syscall_trace::Trace,
}
impl<C: Cpu> Process<C> {
    fn aio_must_finish_on_exit(&self) -> bool {
        self.retained_aio
            .as_ref()
            .or_else(|| self.byte_wait.as_ref()?.aio.as_ref())
            .is_some_and(|call| call.must_finish_on_exit())
    }
    fn stopped(&self) -> bool {
        self.signals.io.trace_stopped() || self.signals.io.job_stopped()
    }
    fn runnable(&self) -> bool {
        matches!(self.state, State::Ready) && !self.stopped()
    }
    fn stop_held(&self) -> bool {
        matches!(
            self.state,
            State::Gpu { .. }
                | State::Blocked(2, _)
                | State::Namespace(_)
                | State::Policy(_)
                | State::Barrier(_)
                | State::Page(_)
                | State::Delivery(_)
        ) || matches!(&self.state, State::Completion(release) if !release.finished())
            || matches!(&self.state, State::Signal(wait) if !wait.interruptible())
            || matches!(&self.state, State::Child(wait) if !wait.interruptible())
            || self.exec_pending.is_some()
            || self
                .retained_aio
                .as_ref()
                .is_some_and(|call| !call.interruptible())
            || self
                .retained_binder
                .as_ref()
                .is_some_and(|call| !call.interruptible())
            || self.linux.has_pending_mmap()
            || self.file_checkpoint.is_some()
            || self
                .retained_file
                .as_ref()
                .is_some_and(|f| !f.interruptible())
            || self
                .byte_wait
                .as_ref()
                .and_then(trames_linux::PendingIo::interruptible_file_wait)
                .is_some_and(|interruptible| !interruptible)
    }
    fn control_candidate(&self, id: u32) -> bool {
        matches!(
            self.state,
            State::Ready
                | State::Futex { .. }
                | State::Sleep(..)
                | State::ClockSleep(_)
                | State::Sigwait { .. }
                | State::Signal(_)
                | State::Child(_)
                | State::Suspend(_)
                | State::Completion(_)
                | State::Namespace(_)
                | State::Policy(_)
                | State::Barrier(_)
                | State::Page(_)
                | State::Delivery(_)
                | State::Blocked(95 | 260, _)
                | State::PidfdWait(_)
        ) || self.worker_io_candidate(id)
            || self.worker_gpu_candidate()
    }
    fn publish_stop_hold(&self, id: u32) {
        self.signals.io.lifecycle().register(&self.signals.io, id);
        self.signals.io.lifecycle().hold(id, self.stop_held());
        if let Some(task) = self.signals.io.cgroup() {
            task.acknowledge();
        }
    }

    fn bind_signals(&self) {
        self.signals
            .io
            .scheduling
            .publish_credentials(&self.linux.vfs.credentials);
        self.signals.publish_policy(
            self.linux.vfs.pid_namespace(),
            self.linux.vfs.credentials.has_cap(capabilities::KILL),
        );
        self.linux
            .vfs
            .bind_signal_reader(self.signals.reader(self.linux.vfs.pid_namespace()));
    }
    fn group(&self) -> u32 {
        let group = self.signals.io.group();
        if group == 0 {
            self.initial_group
        } else {
            group
        }
    }
    fn session(&self) -> u32 {
        let session = self.signals.io.session();
        if session == 0 {
            self.initial_session
        } else {
            session
        }
    }
    fn set_group(&mut self, group: u32) {
        self.initial_group = group;
        self.signals.io.set_group(group);
    }
    fn set_session(&mut self, session: u32) {
        self.initial_session = session;
        self.signals.io.set_session(session);
    }
    fn share_process_context(&mut self, original: &Self) {
        self.signals.io.share_process(&original.signals.io);
        self.linux.vfs.share_controlling(&original.linux.vfs);
    }
    fn shares_wait_resources(&self, fds: &trames_vfs::DirectFds) -> bool {
        self.retained_socket
            .as_ref()
            .or_else(|| {
                self.byte_wait
                    .as_ref()
                    .and_then(|w| w.retained_socket.as_ref())
            })
            .is_some_and(|socket| socket.shares_resources(fds))
            || self
                .retained_poll
                .as_ref()
                .is_some_and(|poll| poll.shares_resources(fds))
            || self
                .retained_byte
                .as_ref()
                .is_some_and(|byte| byte.shares_resources(fds))
            || self
                .byte_wait
                .as_ref()
                .and_then(|wait| wait.retained_byte.as_ref())
                .is_some_and(|byte| byte.shares_resources(fds))
    }
    /// Original accepted calls can rearm their actual event source. New calls
    /// still use Snapshot::admit and evaluate policy only at their SVC entry.
    fn worker_event_wait(&self, id: u32) -> bool {
        if self
            .byte_wait
            .as_ref()
            .is_some_and(|w| w.message.is_some() || w.binder.is_some())
        {
            return true;
        }
        if self.retained_file.is_some()
            || self.retained_aio.is_some()
            || self.retained_binder.is_some()
            || self.retained_message.is_some()
        {
            return true;
        }
        if self.retained_socket.is_some()
            || self
                .byte_wait
                .as_ref()
                .is_some_and(|w| w.retained_socket.is_some())
        {
            return true;
        }
        let owner = self.memory.instruction_identity().0;
        if let Some(call) = &self.uring_wait {
            return call.result().is_some()
                || call.ring().is_some_and(|ring| {
                    trames_linux::UringEpoch::has_event_wait(&ring, owner, id, call.deadline())
                });
        }
        if let Some(poll) = &self.retained_poll {
            return poll.owner_controls().into_iter().any(|(fd, original)| {
                self.linux.vfs.matches_open_description(fd, &original)
                    && self.linux.vfs.uring(fd).is_ok_and(|ring| {
                        trames_linux::UringEpoch::has_event_wait(&ring, owner, id, None)
                    })
            });
        }
        if let State::Blocked(number, args) = self.state {
            return trames_linux::UringEpoch::poll_rings(
                &self.linux.vfs,
                number,
                args,
                &self.memory,
                id,
            )
            .is_some_and(|rings| {
                rings
                    .iter()
                    .any(|ring| trames_linux::UringEpoch::has_event_wait(ring, owner, id, None))
            });
        }
        false
    }

    fn worker_io_candidate(&self, id: u32) -> bool {
        if self
            .byte_wait
            .as_ref()
            .is_some_and(|w| w.message.is_some() || w.binder.is_some())
        {
            return true;
        }
        if matches!(
            self.state,
            State::Namespace(_)
                | State::Policy(_)
                | State::Barrier(_)
                | State::Page(_)
                | State::Delivery(_)
        ) {
            return true;
        }
        if !matches!(self.state, State::Blocked(..)) {
            return false;
        }
        if self.file_checkpoint.is_some() {
            return false;
        }
        if self.retained_file.is_some()
            || self.retained_aio.is_some()
            || self.retained_binder.is_some()
            || self.retained_message.is_some()
        {
            return true;
        }
        if let Some(poll) = &self.retained_poll {
            // This original wait has already passed its entry policy. A
            // cohort handoff must not turn an admitted wait into a new SVC.
            return poll.supports_worker(&self.linux.vfs);
        }
        if self.retained_socket.is_some()
            || self
                .byte_wait
                .as_ref()
                .is_some_and(|w| w.retained_socket.is_some())
        {
            return true;
        }
        if self.retained_byte.is_some() || self.byte_wait.is_some() {
            if self
                .retained_byte
                .as_ref()
                .or_else(|| {
                    self.byte_wait
                        .as_ref()
                        .and_then(|w| w.retained_byte.as_ref())
                })
                .is_some_and(|file| file.local_message_entry().is_some() || file.is_pty())
            {
                return true;
            }
            return self.seccomp.mode() == 0;
        }
        if matches!(self.state, State::Blocked(116, a) if a[0] as u32 == 2) {
            return self.seccomp.mode() == 0;
        }
        if matches!(self.state, State::Blocked(32, _)) {
            return self.seccomp.mode() == 0 && self.flock_wait.is_some();
        }
        if matches!(self.state, State::Blocked(25,args) if matches!(args[1],7|38)) {
            return self.record_wait.is_some();
        }
        if let State::Blocked(426, a) = self.state {
            return self.seccomp.mode() == 0
                && a[3] as u32 & !(1 | 2 | 4 | 8 | 32) == 0
                && self.uring_wait.as_ref().is_some_and(|call| {
                    call.result().is_some()
                        || call
                            .ring()
                            .is_some_and(|ring| trames_linux::UringEpoch::can_adopt(&ring))
                });
        }
        if let State::Blocked(number @ (22 | 72 | 73 | 441), args) = self.state {
            if self.seccomp.mode() == 0
                && trames_linux::UringEpoch::poll_rings(
                    &self.linux.vfs,
                    number,
                    args,
                    &self.memory,
                    id,
                )
                .is_some()
            {
                return true;
            }
        }
        let State::Blocked(
            number @ (0..=4 | 22 | 63..=66 | 72 | 73 | 206 | 207 | 211 | 212 | 292 | 441),
            args,
        ) = self.state
        else {
            return false;
        };
        if self.seccomp.mode() != 0 {
            return false;
        }
        // Cold legacy event waits need actual source admission, not only the
        // broad entry classifier (which also accepts invalid-FD results). An
        // absent original provider must retain its real owner-side deadline.
        if trames_linux::event_wait(number) {
            let fds = self
                .linux
                .vfs
                .direct_descriptors()
                .with_signal_reader(Some(self.signals.reader(self.linux.vfs.pid_namespace())));
            return trames_linux::RetainedWait::prepare_worker(
                &fds,
                &self.memory,
                number,
                args,
                self.poll_deadline,
            )
            .is_some_and(|prepared| match prepared {
                Ok(wait) => wait.fully_bound(),
                Err(_) => true,
            });
        }
        // Most retained waits are pipes or Unix sockets. Their eligibility
        // never depends on scanning every native TCP socket.
        trames_linux::DirectSyscalls::new(self.linux.vfs.direct_descriptors())
            .with_aio(self.linux.aio.clone(), self.linux.vfs.native_events())
            .supports_call(number, args)
            || matches!(number, 63..=66) && self.linux.vfs.direct_tcp_fd(args[0] as u32).is_some()
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn byte_wait_deadline(&self) -> Option<Instant> {
        if matches!(self.state, State::Blocked(..)) && (!self.stopped() || self.stop_held()) {
            self.byte_wait
                .as_ref()
                .and_then(|wait| wait.wake_deadline())
        } else {
            None
        }
    }

    /// Preserve the complete OFD before owner-side close/dup can resume.
    fn retain_worker_flock(&mut self, call: Option<&crate::run_queue::IoCall>) {
        self.record_wait = call.and_then(|call| call.record.clone());
        if let Some(request) = call.and_then(|call| call.flock.as_ref()) {
            if request.retains_file() {
                // Already accepted on the executing worker. Numeric membership
                // may have changed before this join, so never look it up again.
                self.flock_wait = Some((request.clone(), None));
                return;
            }
            match self.flock_wait.as_mut() {
                Some((saved, _)) if saved.same_owner(request) => {
                    // The previous wait may have completed and this same OFD
                    // started a different lock operation before the join.
                    // Reuse the full file lease, but always update the request.
                    *saved = request.clone();
                }
                _ => {
                    // Every worker has stopped; no cold close/dup has run yet.
                    // Retain the original OFD before table mutation becomes legal.
                    let call = call.unwrap();
                    let (current, file) = self
                        .linux
                        .vfs
                        .retain_flock(call.args[0] as u32, call.args[1] as u32)
                        .expect("frozen flock descriptor");
                    assert!(current.same_owner(request));
                    self.flock_wait = Some((request.clone(), file));
                }
            }
        } else {
            self.flock_wait = None;
        }
    }

    fn worker_gpu_candidate(&self) -> bool {
        matches!(self.state, State::Gpu { retired: true, .. })
    }

    fn frozen(&self, pid: u32) -> bool {
        self.layout_wait
            .as_ref()
            .is_some_and(|wait| !wait.signal.ready())
            || self.signals.io.cgroup().map_or_else(
                || self.linux.vfs.cgroup_frozen(pid),
                trames_vfs::CgroupTask::frozen,
            ) && self
                .signals
                .io
                .next_frozen_signal(&self.signals.actions)
                .is_none()
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn fork(&self) -> Box<Self> {
        let child = self.fork_state(self.memory.clone(), false, false, false, Default::default());
        child.bind_signals();
        child
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn fork_with_memory(&self, memory: Memory) -> Box<Self> {
        let child = self.fork_state(memory, true, true, true, Default::default());
        child.bind_signals();
        child
    }
    fn fork_state(
        &self,
        memory: Memory,
        shared_files: bool,
        shared_fs: bool,
        shared_actions: bool,
        presence: Arc<trames_kernel::task::Presence>,
    ) -> Box<Self> {
        // Bind allocation metadata to actual Memory identity, including test
        // and embedding clones; a copied address space must not share a cursor.
        let shared_vm = memory.coordinator_ownership().0 == self.memory.coordinator_ownership().0;
        let mut linux = self
            .linux
            .clone_with_resources(shared_files, shared_fs, shared_vm);
        linux.vfs.sem_undo = Default::default();
        linux.vfs.credentials.caps.no_new_privs =
            self.linux.vfs.credentials.caps.no_new_privs.fork();
        let limits = self.limits.fork(&linux.vfs);
        let mut signals = self.signals.fork(shared_actions);
        signals.presence = presence;
        Box::new(Self {
            trace: Default::default(),
            pending_cpu: None,
            futex2: None,
            context_calls: Default::default(),
            cpu: self.cpu.fork_cpu(shared_vm),
            last_cpu: self.last_cpu,
            memory,
            linux,
            family: Arc::default(),
            parentage: Arc::default(),
            initial_group: self.group(),
            initial_session: self.session(),
            state: State::Ready,
            signals,
            wait_event: Default::default(),
            children: Default::default(),
            poll_deadline: None,
            socket_deadline: None,
            uring_wait: None,
            retained_file: None,
            retained_aio: None,
            retained_binder: None,
            retained_message: None,
            file_checkpoint: None,
            file_entry: None,
            layout_wait: None,
            flock_wait: None,
            record_wait: None,
            byte_wait: None,
            retained_socket: None,
            retained_byte: None,
            tcp_liveness: None,
            retained_poll: None,
            pending_open: None,
            exec_pending: None,
            auto_reap: false,
            vfork: None,
            tgid: self.tgid,
            started: Instant::now(),
            cpu_time: Duration::ZERO,
            vm_id: self.vm_id,
            space: if shared_vm {
                self.space.share()
            } else {
                Default::default()
            },
            #[cfg(all(test, trames_interpreter_conformance))]
            rekey: None,
            membarrier_registered: Arc::new(std::sync::atomic::AtomicU32::new(
                self.membarrier_registered
                    .load(std::sync::atomic::Ordering::Relaxed),
            )),
            limits,
            oom: Arc::new(self.oom.fork()),
            seccomp: self.seccomp.fork(),
            seccomp_entry: None,
        })
    }
}
impl<C: Cpu> Process<C> {
    fn audio_context(&self) -> trames_audio::Context {
        self.space
            .audio(|| {
                let caps = self
                    .linux
                    .auxiliary
                    .chunks_exact(16)
                    .find_map(|pair| {
                        (pair[..8] == trames_audio::CAPS_KEY.to_le_bytes())
                            .then(|| u64::from_le_bytes(pair[8..].try_into().unwrap()))
                    })
                    .unwrap_or(0);
                trames_audio::Context::new(caps)
            })
            .expect("live native address space")
    }
    fn video_context(&self) -> trames_video::Context {
        self.space.video().expect("live native address space")
    }
    fn gpu_context(
        &self,
        budget: &trames_vulkan::Budget,
        display: &trames_vulkan::Display,
    ) -> trames_vulkan::Context {
        self.space
            .gpu(|| {
                trames_vulkan::Context::new(
                    trames_vulkan::Backend::with_budget(budget.clone())
                        .with_native_pointer_imports(C::NATIVE_POINTER_IMPORTS)
                        .with_native_images()
                        .with_display(display.clone())
                        .with_wayland(self.linux.vfs.wayland_server()),
                )
            })
            .expect("live native address space")
    }
}

// Joined shared resources notify through guest execution or a worker. Timers
// also resume at the accepted wait's deadline. Host-backed resources retain
// their host event path.
#[cfg(all(test, trames_interpreter_conformance))]
struct JoinedByteWake(std::thread::Thread);
#[cfg(all(test, trames_interpreter_conformance))]
impl trames_vfs::IoWake for JoinedByteWake {
    fn wake_io(&self, _: &Arc<trames_vfs::IoSignal>) {
        self.0.unpark();
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum ExecutionMode {
    Source,
    #[cfg(all(test, trames_interpreter_conformance))]
    Bounded,
}
struct HostContext {
    // Bound before source execution. Retain the environment's original host
    // resources, never task/mm custody across an embedding callback. A slow
    // host pipe/clipboard poll must not park guest mmap on a task admission.
    vfs: trames_vfs::Vfs,
    root: Arc<trames_kernel::signal::IoTask>,
    directory: Arc<trames_kernel::signal::IoDirectory>,
}
#[cfg(all(test, trames_interpreter_conformance))]
type EpochObserver<C> = Arc<std::sync::OnceLock<std::sync::Weak<crate::run_queue::Epoch<C>>>>;

pub(crate) struct Kernel<C: Cpu> {
    host_launches: Arc<host::Launches<C>>,
    #[cfg(all(test, trames_interpreter_conformance))]
    byte_target: Arc<dyn trames_vfs::IoWake>,
    exits: exit::Retirements,
    layout_work: std::sync::OnceLock<Arc<trames_linux::FileLayouts>>,
    families: Arc<trames_kernel::family::Families>,
    limit_directory: Arc<trames_kernel::limits::Directory>,
    memory_limits: super::MemoryLimits,
    cpu_count: usize,
    task_capacity: Arc<trames_kernel::task::Capacity>,
    workers: crate::workers::Pool<C>,
    backend_error: Option<String>,
    completed: Option<Exit>,
    source_completed: bool,
    futexes: crate::futex::Futexes,
    #[cfg(all(test, trames_interpreter_conformance))]
    futex_ready: Vec<std::sync::Arc<crate::futex::Ticket>>,
    parallel_memory: trames_memory::parallel::Registry,
    parallel_rounds: u64,
    cohort_return_syscalls: BTreeMap<u32, u64>,
    cohort_return_native: BTreeMap<(u64, u64), u64>,
    vm_checkpoint_groups: u64,
    vm_checkpoint_spaces: u64,
    vm_checkpoint_calls: [u64; 10],
    vm_checkpoint_time: [Duration; 7],
    vm_checkpoint_wait_bins: [u64; 8],
    vm_checkpoint_batch: [u64; 3],
    vm_local_syscalls: u64,
    persistent_control_checks: u64,
    worker_slices: u64,
    worker_chunks: u64,
    worker_syscalls: u64,
    worker_direct_syscalls: u64,
    worker_futex_wakes: u64,
    worker_futex_woken: u64,
    worker_futex_requeues: u64,
    worker_futex_waits: u64,
    worker_task_resumes: u64,
    worker_task_yields: u64,
    worker_io_waits: u64,
    worker_service_waits: u64,
    worker_file_syscalls: u64,
    worker_socket_syscalls: u64,
    worker_timer_syscalls: u64,
    worker_poll_syscalls: u64,
    worker_uring_syscalls: u64,
    worker_fd_syscalls: u64,
    worker_gpu_calls: u64,
    worker_gpu_waits: u64,
    service_requests: u64,
    disk_reads: u64,
    peak_disk_reads: usize,
    disk_read_bytes: u64,
    #[cfg(all(test, trames_interpreter_conformance))]
    write_buffer: Vec<u8>,
    serviced_syscalls: u64,
    service_wait: Duration,
    parallel_memory_time: Duration,
    parallel_dispatch_time: Duration,
    parallel_stop_time: Duration,
    next_parallel_pid: u32,
    per_cpu: Vec<Duration>,
    // Scheduler passes remove/reinsert tasks while invoking Kernel methods.
    // Keep the large CPU/Linux/VFS state stationary: B-tree node compaction
    // must move only pointers, including when most guest threads are asleep.
    processes: tasks::Table<C>,
    task_ids: Arc<trames_kernel::task::Ids>,
    started: Instant,
    instructions: u64,
    boot_time: u64,
    context_switches: u64,
    decode_lookups: u64,
    instructions_decoded: u64,
    decode_misses: u64,
    cpu_total: Duration,
    syscall_total: Duration,
    syscalls: u64,
    proc_refreshes: u64,
    proc_source: Option<Arc<crate::proc_views::Source>>,
    guest_shutdown: std::sync::OnceLock<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(all(test, trames_interpreter_conformance))]
    proc_owner_waits: Vec<proc::ProcReadWait<C>>,
    host_wait: Option<trames_linux::HostWait>,
    host_context: Option<HostContext>,
    #[cfg(all(test, trames_interpreter_conformance))]
    execution_epoch_for_test: Option<EpochObserver<C>>,
    profile_syscalls: bool,
    idle: Duration,
    load: Arc<std::sync::Mutex<crate::proc_views::Load>>,
    next_resource: Arc<std::sync::atomic::AtomicU64>,
    timers: Arc<trames_kernel::timers::Timers>,
    native: trames_accel::native::Registry,
    gpu_budget: trames_vulkan::Budget,
    gpu_display: trames_vulkan::Display,
    gpu_compiles: u64,
    gpu_peak_pending: usize,
    gpu_peer_instructions: u64,
    gpu_wait_time: Duration,
    gpu_transfers: trames_vulkan::TransferMetrics,
}
fn error(e: Errno) -> u64 {
    0u64.wrapping_sub(e.0 as u64)
}
fn accelerated<C: Cpu>(p: &Process<C>, key: u64, profile: u64) -> bool {
    p.linux
        .auxiliary
        .chunks_exact(16)
        .any(|pair| pair[..8] == key.to_le_bytes() && pair[8..] == profile.to_le_bytes())
}
fn args<C: Cpu>(cpu: &C) -> [u64; 6] {
    crate::profile::arguments(cpu)
}
fn put_args<C: Cpu>(cpu: &mut C, a: [u64; 6]) {
    for (i, value) in a.into_iter().enumerate() {
        crate::profile::restore_argument(cpu, i, value);
    }
}
#[cfg(all(test, trames_interpreter_conformance))]
fn read_u32(m: &Memory, a: u64) -> Result<u32, Errno> {
    let mut b = [0; 4];
    m.read(a, &mut b).map_err(|_| Errno(14))?;
    Ok(u32::from_le_bytes(b))
}
#[cfg(all(test, trames_interpreter_conformance))]
fn read_u64(m: &Memory, a: u64) -> Result<u64, Errno> {
    m.read_u64(a).map_err(|_| Errno(14))
}
#[cfg(all(test, trames_interpreter_conformance))]
fn write_u32(m: &mut Memory, a: u64, v: u32) -> Result<(), Errno> {
    m.write(a, &v.to_le_bytes()).map_err(|_| Errno(14))
}
#[cfg(all(test, trames_interpreter_conformance))]
fn write_u64(m: &mut Memory, a: u64, v: u64) -> Result<(), Errno> {
    m.write(a, &v.to_le_bytes()).map_err(|_| Errno(14))
}

fn strings(
    m: &impl trames_memory::CpuMemory,
    address: u64,
    remaining: &mut usize,
) -> Result<Vec<Vec<u8>>, Errno> {
    if address == 0 {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let mut slot = address;
    loop {
        let a = m.read_u64(slot).map_err(|_| Errno(14))?;
        if a == 0 {
            return Ok(out);
        }
        *remaining = remaining.checked_sub(8).ok_or(Errno(7))?;
        let limit = (*remaining).min(trames_linux::image::EXEC_STRING_BYTES);
        let value = m.read_c_string(a, limit).map_err(|e| match e {
            trames_memory::MemoryError::Limit => Errno(7),
            _ => Errno(14),
        })?;
        *remaining -= value.len() + 1;
        out.push(value);
        slot = slot.checked_add(8).ok_or(Errno(14))?;
    }
}
impl<C: Cpu> Kernel<C> {
    fn publish_task(&self, id: u32, p: &Process<C>) {
        self.publish_task_core(id, p);
        if id == 1 {
            self.guest_shutdown.get_or_init(|| {
                let group = p.signals.io.lifecycle().clone();
                Arc::new(move || {
                    group.request_exit(0);
                })
            });
        }
        birth::Birth::capture(self).publish_family(id, p);
        self.bind_task_cgroup(id, p);
    }
    fn bind_task_cgroup(&self, id: u32, p: &Process<C>) {
        birth::Birth::capture(self).bind_task_cgroup(id, p);
    }
    fn publish_task_core(&self, id: u32, p: &Process<C>) {
        birth::Birth::capture(self).publish_task_core(id, p);
    }
    fn publish_io_tasks(&self, current: Option<(u32, &Process<C>)>) {
        self.limit_directory.prune();
        for (id, p) in self.processes.iter() {
            self.publish_task(id, &p);
        }
        if let Some((id, p)) = current {
            self.publish_task(id, p);
        }
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn native_call(
        &mut self,
        p: &mut Process<C>,
        pc: u64,
        module: u64,
        function: u64,
        a: [u64; 3],
    ) -> Result<Option<trames_accel::native::Return>, trames_accel::native::Error> {
        let _guest_access = trames_memory::userfault::UserAccessScope::for_memory(&p.memory);
        if module == trames_audio::PROFILE {
            if !accelerated(p, trames_audio::AUXV_KEY, trames_audio::PROFILE) {
                return Err(trames_accel::native::Error::InvalidEntry);
            }
            self.native
                .authorize_stateful(&p.memory, pc, module, function)?;
            let value = crate::devices::audio(
                &p.audio_context(),
                Some(&p.linux.vfs.native_events()),
                &mut p.memory,
                a[0],
                a[1],
                a[2],
            )
            .map_err(trames_accel::native::Error::Memory)?;
            return Ok(Some(trames_accel::native::Return {
                value,
                fallback: false,
            }));
        }
        if module == trames_video::PROFILE {
            if !accelerated(p, trames_video::AUXV_KEY, trames_video::PROFILE) {
                return Err(trames_accel::native::Error::InvalidEntry);
            }
            self.native
                .authorize_stateful(&p.memory, pc, module, function)?;
            let images = p.linux.vfs.image_fds();
            let value = crate::devices::video(
                &p.video_context(),
                Some(&p.linux.vfs.native_events()),
                Some(&images),
                &mut p.memory,
                a[0],
                a[1],
                a[2],
            )
            .map_err(trames_accel::native::Error::Memory)?;
            return Ok(Some(trames_accel::native::Return {
                value,
                fallback: false,
            }));
        }
        if module != trames_vulkan::PROFILE {
            return self
                .native
                .invoke(&mut p.memory, pc, module, function, a)
                .map(Some);
        }
        if !accelerated(p, trames_vulkan::AUXV_KEY, trames_vulkan::PROFILE) {
            return Err(trames_accel::native::Error::InvalidEntry);
        }
        self.native
            .authorize_stateful(&p.memory, pc, module, function)?;
        let backend = self.gpu_context(p);
        let call = backend
            .prepare(&p.memory, a[0], a[1], a[2])
            .map_err(trames_accel::native::Error::Memory)?;
        let Some(mut lease) = call.try_lock() else {
            // Zero is not a backend job (IDs start at one). No native body has
            // run; retain the original HLT/registers and retry after availability.
            p.state = State::Gpu {
                retired: false,
                peer_instructions: 0,
                job: 0,
                pc,
                operation: a[0],
                instructions: self.instructions,
                began: Instant::now(),
            };
            return Ok(None);
        };
        // The fd is the second word in both compact and legacy records.
        let authenticated =
            if matches!(a[0], 110 | 111) && (16..=128).contains(&a[2]) && a[2].is_multiple_of(8) {
                let fd = call.argument(1).expect("validated argument extent");
                u32::try_from(fd)
                    .ok()
                    .and_then(|fd| p.linux.vfs.wayland_connection(fd).ok())
            } else {
                None
            };
        let images = matches!(a[0], 14 | 240..=242 | 272..=275).then(|| p.linux.vfs.image_fds());
        let (value, transfers) = call.invoke(
            &mut lease,
            &mut p.memory,
            authenticated.as_ref().map(|grant| grant.connection()),
            images.as_ref(),
        );
        self.gpu_transfers.merge(transfers);
        let value = value.map_err(trames_accel::native::Error::Memory)?;
        let value = match value {
            trames_vulkan::Invocation::Checkpoint => {
                unreachable!("joined GPU call requested a mapping checkpoint")
            }
            trames_vulkan::Invocation::Complete(value) => value,
            trames_vulkan::Invocation::Pending(job) => {
                self.gpu_compiles += u64::from(matches!(a[0], 27 | 70));
                let retired = matches!(a[0], 201 | 202);
                if retired {
                    self.instructions += 1;
                }
                let pending = 1 + self
                    .processes
                    .values()
                    .filter(|other| matches!(other.state, State::Gpu { .. }))
                    .count();
                self.gpu_peak_pending = self.gpu_peak_pending.max(pending);
                p.state = State::Gpu {
                    retired,
                    peer_instructions: 0,
                    job,
                    pc,
                    operation: a[0],
                    instructions: self.instructions,
                    began: Instant::now(),
                };
                return Ok(None);
            }
        };
        if (value as i64) < 0 {
            p.linux.vfs.log(
                4,
                &format!(
                    "pid={} Vulkan op={} result={} pc={pc:#x} comm={:?}",
                    p.tgid,
                    a[0],
                    value as i64,
                    String::from_utf8_lossy(&p.linux.command_name.get())
                ),
            );
        }
        Ok(Some(trames_accel::native::Return {
            value,
            fallback: false,
        }))
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn gpu_context(&self, p: &Process<C>) -> trames_vulkan::Context {
        p.gpu_context(&self.gpu_budget, &self.gpu_display)
    }
    fn existing_gpu(p: &Process<C>) -> Option<trames_vulkan::Context> {
        p.space.existing_gpu()
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn resume_gpu(&mut self, pid: u32, p: &mut Process<C>) -> bool {
        let State::Gpu {
            retired,
            peer_instructions,
            job,
            pc,
            operation,
            instructions,
            began,
        } = p.state
        else {
            return false;
        };
        if job == 0 {
            let context = self.gpu_context(p);
            if let Ok(call) = context.prepare(
                &p.memory,
                crate::profile::argument(&p.cpu, 0),
                crate::profile::argument(&p.cpu, 1),
                crate::profile::argument(&p.cpu, 2),
            ) {
                if call.try_lock().is_none() {
                    return false;
                }
            }
            p.state = State::Ready;
            return true;
        }
        let result = Self::existing_gpu(p).map_or(Ok(Some((-4i64) as u64)), |backend| {
            backend.poll(&mut p.memory, job)
        });
        if matches!(result, Ok(None)) {
            return false;
        }
        self.gpu_peer_instructions +=
            peer_instructions + self.instructions.saturating_sub(instructions);
        self.gpu_wait_time += began.elapsed();
        p.state = State::Ready;
        match result {
            Ok(Some(value)) => {
                if (value as i64) < 0 {
                    p.linux.vfs.log(
                        4,
                        &format!(
                            "pid={} Vulkan op={operation} result={} pc={pc:#x} comm={:?}",
                            p.tgid,
                            value as i64,
                            String::from_utf8_lossy(&p.linux.command_name.get())
                        ),
                    );
                }
                p.cpu.set_syscall_result(value);
                crate::profile::restore_argument(&mut p.cpu, 1, 0);
                p.cpu.set_pc(pc + 4);
                if !retired {
                    self.instructions += 1;
                }
            }
            Err(error) => {
                self.synchronous_fault(pid, p, &trames_engine::CpuFault::Memory { pc, error })
            }
            Ok(None) => unreachable!(),
        }
        true
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn resource_id(&self) -> u64 {
        self.next_resource
            .try_update(
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
                |id| id.checked_add(1),
            )
            .expect("resource identity overflow")
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn other_memory(&self, vm_id: u64) -> usize {
        let mut spaces = BTreeMap::new();
        for p in self
            .processes
            .values()
            .filter(|p| p.vm_id != vm_id && !matches!(p.state, State::Zombie(_)))
        {
            spaces
                .entry(p.memory.instruction_identity().0)
                .or_insert_with(|| p.memory.resident_bytes());
        }
        spaces.values().sum()
    }
    fn bind_host_context(&mut self) {
        if self.host_context.is_none() {
            self.host_context = self.processes.get(&1).map(|root| HostContext {
                vfs: root.linux.vfs.host_control_view(),
                root: root.signals.io.clone(),
                directory: root.signals.io_directory.clone(),
            });
        }
    }
    fn host_poll(&mut self, io: &mut impl GuestOutput) -> Result<(), RuntimeError> {
        self.bind_host_context();
        let Some(host) = &self.host_context else {
            return Ok(());
        };
        let state = io
            .poll_host(&host.vfs)
            .map_err(|_| RuntimeError::Arguments("host session poll failed"))?;
        host.vfs.monotonic.runtime_pause(io.paused());
        if state == HostState::Cancelled || io.cancellation_requested() {
            return Err(RuntimeError::Cancelled);
        }
        if let Some(signal) = io.root_signal() {
            host.root.host_signal(signal);
        }
        while let Some(request) = io.host_spawn() {
            self.host_launches.submit(request);
        }
        while let Some((group, signal)) = io.host_signal() {
            self.host_signal_group(group, signal);
        }
        Ok(())
    }
    fn host_signal_group(&self, group: u32, signal: u32) {
        self.publish_io_tasks(None);
        if let Some(root) = self.processes.get(&1) {
            root.signals.io_directory.host_signal_group(group, signal);
        }
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn spawn_host(&mut self, request: trames_linux::HostSpawn) -> Result<u32, Errno> {
        self.reap_waited();
        let root = self.processes.get(&1).ok_or(Errno(3))?;
        self.publish_task(1, &root);
        let (child, request) = birth::Birth::capture(self).prepare_host(&root, request)?;
        drop(root);
        let image = request.load().map_err(exec::ImageError::launch_errno)?;
        let child = birth::Birth::capture(self).finish_host(child, image)?;
        let id = child.id;
        self.processes.insert(id, child.process);
        Ok(id)
    }
    fn process_maps(&self, p: &Process<C>) -> Vec<u8> {
        p.memory.memory_report().maps().to_vec()
    }
    fn process_info(
        &self,
        pid: u32,
        p: &Process<C>,
        resident_bytes: usize,
        demand: trames_vfs::ProcRefresh,
    ) -> trames_vfs::ProcessInfo {
        let maps = if demand.mappings() {
            self.process_maps(p)
        } else {
            Vec::new()
        };
        p.info(
            pid,
            self.started,
            self.memory_limits,
            resident_bytes,
            demand,
            maps,
        )
    }
    fn refresh_proc(
        &self,
        pid: u32,
        p: &mut Process<C>,
        host: Option<trames_linux::HostMemoryInfo>,
    ) {
        self.refresh_proc_observed(pid, p, host, trames_vfs::ProcRefresh::Full);
    }
    fn refresh_proc_observed(
        &self,
        pid: u32,
        p: &mut Process<C>,
        host: Option<trames_linux::HostMemoryInfo>,
        demand: trames_vfs::ProcRefresh,
    ) {
        // Residency belongs to an address space, not each task. A native
        // provider may query the host pager: take one live observation per
        // real owner and reuse it for both totals and every thread's proc row.
        // Do not cache across requests; hardware can populate/reclaim pages
        // without changing the guest mapping generation.
        let mut resident = BTreeMap::new();
        let mut live = std::collections::BTreeSet::new();
        let mut observe = |task: &Process<C>| {
            let owner = task.memory.instruction_identity().0;
            resident.entry(owner).or_insert_with(|| {
                if demand.residency() {
                    task.memory.resident_bytes()
                } else {
                    0
                }
            });
            if !matches!(task.state, State::Zombie(_)) {
                live.insert(owner);
            }
        };
        for task in self.processes.values() {
            observe(&task);
        }
        observe(p);
        let used: usize = live.iter().map(|owner| resident[owner]).sum();
        let memory = self.memory_limits.reported(used, host);
        let mut processes: Vec<_> = self
            .processes
            .iter()
            .filter(|(_, other)| other.signals.presence.present())
            .map(|(id, other)| {
                self.process_info(
                    id,
                    &other,
                    resident[&other.memory.instruction_identity().0],
                    demand,
                )
            })
            .collect();
        processes.push(self.process_info(
            pid,
            p,
            resident[&p.memory.instruction_identity().0],
            demand,
        ));
        p.linux.vfs.set_runtime_info(
            pid,
            trames_vfs::RuntimeInfo {
                cpu_count: self.cpu_count,
                task_limit: self.task_capacity.limit(),
                per_cpu_ticks: self
                    .per_cpu
                    .iter()
                    .map(|t| (t.as_millis() / 10) as u64)
                    .collect(),
                cpu_features: C::feature_names(),
                cpu_counter_hz: C::counter_frequency(),
                processes,
                uptime: self.started.elapsed(),
                monotonic_origin: Some(self.started),
                boot_time: self.boot_time,
                context_switches: self.context_switches,
                cpu_user_ticks: (self.cpu_total.as_millis() / 10) as u64,
                idle: self.idle,
                memory_limit: memory.total,
                available_memory: Some(memory.available),
                load: self.load.lock().unwrap().sample(
                    Instant::now(),
                    self.processes
                        .values()
                        .filter(|task| task.runnable())
                        .count()
                        + usize::from(p.runnable()),
                ),
                processes_created: self.task_ids.created(),
                used_memory: memory.total.saturating_sub(memory.free),
            },
        );
    }
    fn cancel_native_task(p: &Process<C>) {
        // Cold exit/exec paths can publish Zombie before owning the old mm.
        // Invalidate retained user-copy handoffs before replacing that state.
        Self::cancel_task_waits(p);
        if let State::Gpu { job, .. } = p.state {
            if let Some(context) = Self::existing_gpu(p) {
                context.abandon(job);
            }
        }
    }
    fn cancel_task_waits(p: &Process<C>) {
        match &p.state {
            State::Signal(wait) => wait.cancel(),
            State::Delivery(wait) => wait.cancel(),
            State::Futex { wait, .. } => wait.cancel(),
            _ => {}
        }
        if let Some(call) = p
            .retained_binder
            .as_ref()
            .or_else(|| p.byte_wait.as_ref()?.binder.as_ref())
        {
            call.cancel();
        }
        if let Some(call) = p
            .uring_wait
            .as_ref()
            .cloned()
            .or_else(|| p.byte_wait.as_ref()?.uring_enter())
        {
            call.cancel();
        }
        if let Some(wait) = &p.byte_wait {
            wait.cancel_copies();
        }
        if let Some(call) = &p.retained_aio {
            call.cancel();
        }
        if let Some(file) = &p.retained_file {
            file.cancel_import();
        }
        if let Some(call) = &p.file_checkpoint {
            call.cancel();
        }
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn close_exit_files(&self, p: &mut Process<C>) {
        p.linux.vfs.sync_task_namespaces();
        p.linux.executing_file = None;
        p.linux.executable_file = None;
        p.space.retire();
        {
            let task = &mut *p;
            task.linux.vfs.set_lock_owner(task.tgid);
        }
        if !p.signals.io.lifecycle().has_live_members() {
            p.linux.vfs.release_process_locks();
        }
        p.linux.vfs.release_descriptors();
        p.linux.vfs.retire_sem_undo(p.tgid);
        p.linux.vfs.retire_context();
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn exit_one(&mut self, pid: u32, p: &mut Process<C>, status: i32) {
        if p.family.registry().is_none() {
            birth::Birth::capture(self).publish_family(pid, p);
        }
        if p.aio_must_finish_on_exit() {
            self.wait_exit_aio(pid, p, status);
            return;
        }
        p.signals.io.begin_exit(pid, status);
        {
            let task = &mut *p;
            task.linux.cancel_uring(&mut task.memory, pid)
        };
        Self::parent_thread_exited(p, None);
        p.linux.vfs.cgroup_exit(pid);
        Self::cancel_native_task(p);
        if let State::Futex { wait, .. } = &p.state {
            wait.cancel();
        }
        // Cancel the original wait before clear_tid can wake a successor.
        p.state = State::Zombie(status);
        let address = p.linux.clear_tid_address();
        {
            let task = &mut *p;
            task.linux.exit_tid(&mut task.memory)
        };
        self.wake_futex(p, address, 1, u32::MAX);
        self.close_exit_files(p);
        self.collect_exit_projection(pid, p, status);
    }
    /// Source exits already retired original resources. Only the owner-local
    /// CPU/Memory/VFS projections return here; never replay accepted effects.
    #[cfg(all(test, trames_interpreter_conformance))]
    fn collect_source_exit(&mut self, pid: u32, p: &mut Process<C>, status: i32) {
        {
            let task = &mut *p;
            task.linux.vfs.set_lock_owner(task.tgid);
        }
        p.linux.vfs.collect_retired_descriptors();
        self.collect_exit_projection(pid, p, status);
    }
    fn clear_exit_resources(p: &mut Process<C>) {
        p.futex2 = None;
        p.context_calls = Default::default();
        Self::cancel_task_waits(p);
        p.linux.cancel_pending_mmap();
        p.layout_wait = None;
        p.uring_wait = None;
        p.flock_wait = None;
        p.record_wait = None;
        p.byte_wait = None;
        p.retained_file = None;
        p.retained_aio = None;
        p.retained_binder = None;
        p.retained_message = None;
        p.pending_open = None;
        p.exec_pending = None;
        p.file_checkpoint = None;
        p.file_entry = None;
        p.retained_socket = None;
        p.retained_byte = None;
        p.tcp_liveness = None;
        p.retained_poll = None;
        p.linux.executing_file = None;
        p.linux.executable_file = None;
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn collect_exit_projection(&mut self, pid: u32, p: &mut Process<C>, status: i32) {
        Self::clear_exit_resources(p);
        p.signals
            .io
            .lifecycle()
            .retain_image_peak(p.memory.peak_resident_bytes());
        if p.memory.coordinator_ownership().1 == 1 {
            p.memory.retire_memory_report();
        }
        if pid != 1 {
            p.linux.vfs.retire_task_namespace();
            p.memory = Memory::default();
        }
        p.state = State::Zombie(status);
        p.signals.io.finish_exit(pid);
        Self::release_vfork(p);
        if pid != p.tgid {
            p.auto_reap = true;
            self.finish_group(p.tgid);
            return;
        }
        p.signals.io.inbox.clear();

        if let Some(status) = p.signals.io.lifecycle().exit_status() {
            p.state = State::Zombie(status);
            self.reap_namespace_children(
                pid,
                p.linux.vfs.pid_namespace(),
                &p.family,
                &p.signals.io_directory.parents,
            );
            self.timers.clear_process(p.tgid, false);
            p.auto_reap = self.families.complete(&p.family, status);
        } else {
            p.auto_reap = false;
        }
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn finish_group(&mut self, tgid: u32) {
        if let Some(mut leader) = self.processes.get_mut(&tgid) {
            if let Some(status) = leader.signals.io.lifecycle().exit_status() {
                leader.state = State::Zombie(status);
                self.timers.clear_process(tgid, false);
                let family = leader.family.clone();
                let directory = leader.signals.io_directory.clone();
                let namespace = leader.linux.vfs.pid_namespace().clone();
                drop(leader);
                self.reap_namespace_children(tgid, &namespace, &family, &directory.parents);
                if self.families.complete(&family, status) && tgid != 1 {
                    self.processes.remove(&tgid);
                }
            }
        }
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn exit(&mut self, pid: u32, p: &mut Process<C>, status: i32) {
        p.signals.io.lifecycle().begin_group_exit(status);
        if p.aio_must_finish_on_exit()
            || self
                .processes
                .values()
                .any(|peer| peer.tgid == p.tgid && peer.aio_must_finish_on_exit())
        {
            let group = p.signals.io.lifecycle().clone();
            group.request_exit(status);
            self.queue_exit_group(group);
            self.exit_one(pid, p, status);
            return;
        }
        p.signals.io.begin_exit(pid, status);

        let members: Vec<_> = self
            .processes
            .iter()
            .filter(|(_, t)| t.tgid == p.tgid)
            .map(|(id, _)| id)
            .collect();
        for id in members.iter().copied().filter(|id| *id != p.tgid) {
            if let Some(mut thread) = self.processes.remove(&id) {
                thread.signals.io.begin_exit(id, status);
                Self::cancel_native_task(&thread);
                {
                    let task = &mut *thread;
                    task.linux.cancel_uring(&mut task.memory, id)
                };
                Self::parent_thread_exited(&thread, None);
                thread.linux.vfs.cgroup_exit(id);
                let address = thread.linux.clear_tid_address();
                {
                    let task = &mut *thread;
                    task.linux.exit_tid(&mut task.memory)
                };
                self.wake_futex(&thread, address, 1, u32::MAX);
                self.close_exit_files(&mut thread);
                thread
                    .signals
                    .io
                    .lifecycle()
                    .retain_image_peak(thread.memory.peak_resident_bytes());
                thread.memory = Memory::default();
                Self::release_vfork(&mut thread);
                thread.signals.io.finish_exit(id);
            }
        }
        if pid != p.tgid {
            if let Some(mut leader) = self.processes.checkout(&p.tgid) {
                self.exit_one(p.tgid, &mut leader, status);
                self.processes.insert(p.tgid, leader);
            }
        }
        self.exit_one(pid, p, status);
    }
    fn release_vfork(p: &mut Process<C>) {
        if let Some(release) = p.vfork.take() {
            release.finish();
        }
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn prepare_signal(p: &mut Process<C>, sig: u32, sender: u32) -> bool {
        if sig == 0 || matches!(p.state, State::Zombie(_)) {
            return false;
        }
        p.signals.clear_opposing(sig);
        // Unblocked default dispositions are ignored by namespace init. Blocked
        // signals remain available to signalfd/sigwait. Ancestor KILL/STOP and
        // synchronous faults retain their forced-delivery behavior.
        if p.linux.vfs.pid_namespace().is_nested()
            && p.linux.vfs.visible_pid(p.tgid) == 1
            && p.signals.actions.get(sig as usize).handler <= 1
            && p.signals.mask & (1 << (sig - 1)) == 0
            && !(matches!(sig, 9 | 19) && p.linux.vfs.visible_pid(sender) == 0)
        {
            return false;
        }
        p.signals.should_queue(sig)
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn queue_one(pid: u32, p: &mut Process<C>, sig: u32, sender: u32) {
        if matches!(sig, 9 | 18..=22) {
            p.bind_signals();
            p.signals.begin_io();
            p.signals.io.lifecycle().register(&p.signals.io, pid);
            let _ = p.signals.io.job_signal(
                sig,
                false,
                Info {
                    sender,
                    ..Default::default()
                },
                p.signals.io.ancestor_sender(sender),
            );
            return;
        }
        if Self::prepare_signal(p, sig, sender) {
            let _ = p.signals.io.inbox.enqueue(
                sig,
                Info {
                    user: None,
                    sender,
                    uid: 0,
                    status: 0,
                    code: 0,
                    timer: None,
                    fault: None,
                    poll: None,
                },
            );
        }
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn may_signal(source: &Process<C>, target: &Process<C>, sig: u32) -> bool {
        let a = &source.linux.vfs.credentials;
        let b = &target.linux.vfs.credentials;
        a.has_ns_cap(&b.user_namespace, capabilities::KILL)
            || [a.uid, a.euid]
                .iter()
                .any(|id| *id == b.uid || *id == b.suid)
            || sig == 18 && source.session() == target.session()
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn thread_signal(
        &mut self,
        pid: u32,
        p: &mut Process<C>,
        tid: u32,
        tgid: Option<u32>,
        sig: u32,
    ) -> Result<u64, Errno> {
        if matches!(sig, 9 | 18..=22) {
            self.publish_io_tasks(Some((pid, p)));
            let routes = trames_kernel::signal::IoRoutes {
                directory: p.signals.io_directory.clone(),
                namespace: p.linux.vfs.pid_namespace().clone(),
                uid: p.linux.vfs.credentials.uid,
                euid: p.linux.vfs.credentials.euid,
            };
            return routes
                .send(
                    &p.signals.io,
                    if tgid.is_some() { 131 } else { 130 },
                    if let Some(tgid) = tgid {
                        [tgid as u64, tid as u64, sig as u64, 0, 0, 0]
                    } else {
                        [tid as u64, sig as u64, 0, 0, 0, 0]
                    },
                )
                .expect("job control route");
        }
        if sig > 64 {
            return Err(Errno(22));
        }
        if tid == 0 || tid > i32::MAX as u32 {
            return Err(Errno(22));
        }
        let tid = p.linux.vfs.global_pid(tid)?;
        let tgid = tgid.map(|id| p.linux.vfs.global_pid(id)).transpose()?;
        let allowed = if tid == pid {
            if tgid.is_some_and(|id| id != p.tgid) {
                return Err(Errno(3));
            }
            Self::may_signal(p, p, sig)
        } else {
            let target = self.processes.get(&tid).ok_or(Errno(3))?;
            if tgid.is_some_and(|id| id != target.tgid) {
                return Err(Errno(3));
            }
            Self::may_signal(p, &target, sig)
        };
        if !allowed {
            return Err(Errno(1));
        }
        let sender = p.tgid;
        let uid = p.linux.vfs.credentials.uid;
        let target = if tid == pid {
            p
        } else {
            &mut *self.processes.get_mut(&tid).ok_or(Errno(3))?
        };
        if Self::prepare_signal(target, sig, sender) {
            target.signals.io.inbox.enqueue(
                sig,
                Info {
                    user: None,
                    sender,
                    uid,
                    status: 0,
                    code: -6,
                    timer: None,
                    fault: None,
                    poll: None,
                },
            )?;
        }
        Ok(0)
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn signal(
        &mut self,
        pid: u32,
        p: &mut Process<C>,
        target: i32,
        sig: u32,
    ) -> Result<u64, Errno> {
        if matches!(sig, 9 | 18..=22) {
            self.publish_io_tasks(Some((pid, p)));
            let routes = trames_kernel::signal::IoRoutes {
                directory: p.signals.io_directory.clone(),
                namespace: p.linux.vfs.pid_namespace().clone(),
                uid: p.linux.vfs.credentials.uid,
                euid: p.linux.vfs.credentials.euid,
            };
            return routes
                .send(
                    &p.signals.io,
                    129,
                    [target as u32 as u64, sig as u64, 0, 0, 0, 0],
                )
                .expect("job control route");
        }
        if sig > 64 {
            return Err(Errno(22));
        }
        let positive = if target > 0 {
            let target = p.linux.vfs.global_pid(target as u32)?;
            if target == pid {
                p.tgid
            } else {
                self.processes.get(&target).ok_or(Errno(3))?.tgid
            }
        } else {
            0
        };
        let matches = |id: u32, group: u32| {
            if p.linux.vfs.visible_pid(id) == 0 {
                return false;
            }
            if target > 0 {
                id == positive
            } else if target == 0 {
                group == p.group()
            } else if target == -1 {
                p.linux.vfs.visible_pid(id) != 1 && id != p.tgid
            } else {
                p.linux.vfs.visible_pid(group) == target.unsigned_abs()
            }
        };
        // One process-directed pending signal per thread group; stop/continue
        // state changes must reach every member, not just the group leader.
        let mut groups = Vec::new();
        let mut found = false;
        if pid == p.tgid && matches(p.tgid, p.group()) {
            found = true;
            if Self::may_signal(p, p, sig) {
                groups.push(p.tgid);
            }
        }
        for (id, other) in self.processes.iter() {
            if id == other.tgid && matches(other.tgid, other.group()) {
                found = true;
                if Self::may_signal(p, &other, sig) {
                    groups.push(other.tgid);
                }
            }
        }
        if groups.is_empty() {
            return Err(Errno(if found { 1 } else { 3 }));
        }
        let sender = p.tgid;
        let uid = p.linux.vfs.credentials.uid;
        let mut queued = Vec::new();
        let mut queue = |other: &mut Process<C>| -> Result<(), Errno> {
            if groups.contains(&other.tgid)
                && Self::prepare_signal(other, sig, sender)
                && !queued.contains(&other.tgid)
            {
                other.signals.io.process().enqueue(
                    sig,
                    Info {
                        user: None,
                        sender,
                        uid,
                        status: 0,
                        code: 0,
                        timer: None,
                        fault: None,
                        poll: None,
                    },
                )?;
                queued.push(other.tgid);
            }
            Ok(())
        };
        queue(p)?;
        for mut other in self.processes.values_mut() {
            queue(&mut other)?;
        }
        Ok(0)
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn synchronous_fault(
        &mut self,
        pid: u32,
        p: &mut Process<C>,
        fault: &crate::profile::CpuFault,
    ) {
        if let Some(pending) = fault.pending_page() {
            let wait = crate::run_queue::PageWait::new(pending.wait.clone());
            wait.bind(&trames_shared::IoSignal::new(
                pid,
                Arc::downgrade(&self.byte_target),
            ));
            p.state = State::Page(wait);
            return;
        }
        p.linux.vfs.log(
            4,
            &format!(
                "pid={pid} tgid={} {fault} comm={:?}",
                p.tgid,
                String::from_utf8_lossy(&p.linux.command_name.get())
            ),
        );
        let Some(fault_info) = fault_info(fault) else {
            if let trames_engine::CpuFault::Host(error) = fault {
                self.backend_error = Some(error.clone());
            }
            return;
        };
        let traced = p.signals.io.is_traced();
        if traced {
            p.signals.io.inbox.discard(fault_info.signal);
            let _ = p.signals.io.inbox.enqueue(
                fault_info.signal,
                trames_kernel::signal::Info {
                    code: fault_info.code,
                    fault: Some(fault_info.address),
                    ..Default::default()
                },
            );
        }
        if !traced && !p.signals.force_fault(fault_info) {
            if pid == 1 {
                eprintln!("trames: {fault}");
            }
            self.exit(pid, p, fault_info.signal as i32);
            return;
        }
        if self.deliver(pid, p).is_err() {
            self.exit(pid, p, 11);
        }
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn deliver(&mut self, pid: u32, p: &mut Process<C>) -> Result<bool, Errno> {
        loop {
            if let Some(state) = (!(p.signals.io.has_pending_frame()
                || matches!(p.state, State::Delivery(_))))
            .then(|| p.signals.io.take_trace_update())
            .flatten()
            {
                p.cpu.restore_architectural_state(&state);
            }
            let stopped = p.stopped();
            let mut selected = p
                .signals
                .select(stopped, matches!(p.state, State::Gpu { .. }));
            if selected.is_none()
                && matches!(p.state, State::Ready)
                && !p.signals.io.has_pending_frame()
            {
                if let Some(mask) = p.signals.wait_mask.take() {
                    p.signals.set_mask(mask);
                    p.signals.begin_io();
                    selected = p.signals.select(stopped, false);
                }
            }
            let Some((sig, shared)) = selected else {
                if matches!(p.state, State::Delivery(_)) {
                    return self.resume_delivery(pid, p);
                }
                return self.resume_signal_frame(pid, p);
            };
            if stopped && sig != 9 && sig != 18 {
                return Ok(false);
            }
            let action = p.signals.actions.get(sig as usize);
            if matches!(p.state, State::Delivery(_))
                && !matches!(
                    trames_kernel::signal::disposition(sig, action),
                    trames_kernel::signal::Disposition::Terminate
                        | trames_kernel::signal::Disposition::Ignore
                )
            {
                return self.resume_delivery(pid, p);
            }
            if p.signals.io.has_pending_frame()
                && !matches!(
                    trames_kernel::signal::disposition(sig, action),
                    trames_kernel::signal::Disposition::Terminate
                        | trames_kernel::signal::Disposition::Ignore
                )
            {
                return self.resume_signal_frame(pid, p);
            }
            if action.handler > 1
                && matches!(&p.state, State::Signal(wait) if !wait.interruptible())
            {
                return Ok(false);
            }
            if action.handler > 1 && matches!(&p.state, State::Child(wait) if !wait.interruptible())
            {
                return Ok(false);
            }
            if action.handler > 1
                && matches!(
                    p.state,
                    State::Namespace(_)
                        | State::Policy(_)
                        | State::Barrier(_)
                        | State::Page(_)
                        | State::Delivery(_)
                )
            {
                return Ok(false);
            }
            // Submitted regular-file work is not restarted from a guest pointer.
            // Caught signals wait for its accepted result/copyout, like ordinary
            // non-interruptible disk I/O. KILL/STOP keep their existing disposition.
            if action.handler > 1
                && (p.exec_pending.is_some()
                    || p.file_entry.is_some()
                        && !p
                            .retained_file
                            .as_ref()
                            .map(trames_linux::FilePending::interruptible)
                            .or_else(|| {
                                p.byte_wait
                                    .as_ref()
                                    .and_then(trames_linux::PendingIo::interruptible_file_wait)
                            })
                            .unwrap_or(false)
                    || p.retained_aio
                        .as_ref()
                        .is_some_and(|call| !call.interruptible())
                    || p.retained_binder
                        .as_ref()
                        .is_some_and(|call| !call.interruptible())
                    || p.byte_wait
                        .as_ref()
                        .and_then(|wait| wait.aio.as_ref())
                        .is_some_and(|call| !call.interruptible())
                    || matches!(p.state, State::Blocked(2, _)))
                && matches!(p.state, State::Blocked(..))
            {
                return Ok(false);
            }
            if p.stop_held()
                && trames_kernel::signal::disposition(sig, action)
                    == trames_kernel::signal::Disposition::Stop
            {
                return Ok(false);
            }
            let disposition = trames_kernel::signal::disposition(sig, action);
            if sig != 9
                && !p.stop_held()
                && p.signals
                    .io
                    .trace_point(sig, Some(shared), || p.cpu.architectural_state())
            {
                return Ok(true);
            }
            if disposition == trames_kernel::signal::Disposition::Stop {
                self.publish_io_tasks(Some((pid, p)));
                if sig == 19 || !p.signals.io_directory.orphaned(&p.signals.io) {
                    return Ok(p
                        .signals
                        .io
                        .lifecycle()
                        .consume_stop(sig, || p.signals.io.take(sig, shared).is_some()));
                }
                return Ok(p.signals.io.take(sig, shared).is_some());
            }
            let (info, action) = if disposition == trames_kernel::signal::Disposition::Handler {
                let Some((action, info)) =
                    p.signals.actions.take_handler(&p.signals.io, sig, shared)
                else {
                    continue;
                };
                (info, action)
            } else {
                let Some(info) = p.signals.io.take(sig, shared) else {
                    return Ok(false);
                };
                (info, action)
            };
            // Timer-generated signals also reach this queue without queue_one.
            // Namespace init ignores default dispositions, except forced ancestor
            // KILL/STOP and synchronous faults, which must still make progress.
            if p.linux.vfs.pid_namespace().is_nested()
                && p.linux.vfs.visible_pid(p.tgid) == 1
                && action.handler == 0
                && info.fault.is_none()
                && !(matches!(sig, 9 | 19) && info.timer.is_none())
            {
                return Ok(true);
            }
            let disposition = trames_kernel::signal::disposition(sig, action);
            if disposition == trames_kernel::signal::Disposition::Terminate {
                self.exit(pid, p, sig as i32);
                return Ok(true);
            }
            if disposition == trames_kernel::signal::Disposition::Ignore {
                return Ok(true);
            }
            let (waiting, io) = self.interrupted_delivery(pid, p);
            let delivery = crate::run_queue::Delivery::new(sig, info, action, waiting, io);
            if let Some(delivered) = delivery.progress(&mut p.memory) {
                return self.finish_delivery(pid, p, delivered);
            }
            delivery.bind(&trames_shared::IoSignal::new(
                pid,
                Arc::downgrade(&self.byte_target),
            ));
            p.state = State::Delivery(delivery);
            return Ok(true);
        }
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn interrupted_delivery(
        &self,
        pid: u32,
        p: &mut Process<C>,
    ) -> (
        Option<crate::run_queue::WaitState>,
        Option<crate::run_queue::IoCall>,
    ) {
        use crate::run_queue::{ChildWait, IoCall, WaitState};
        let mut io = None;
        let waiting = match p.state.clone() {
            State::Child(wait) => Some(WaitState::Child(wait)),
            State::PidfdWait(request) => Some(WaitState::Child(ChildWait::new(request))),
            State::Blocked(number @ (95 | 260), args) => Some(WaitState::Child(
                ChildWait::accepted(trames_kernel::children::WaitCall::prepare(
                    pid,
                    number,
                    args,
                    &p.linux.vfs.fd_flags_snapshot(),
                    p.linux.vfs.pid_namespace(),
                )),
            )),
            State::Blocked(number, args) => {
                io = Some(if let Some(wait) = p.byte_wait.take() {
                    IoCall::from(&wait)
                } else {
                    IoCall {
                        binder: p.retained_binder.take(),
                        number,
                        args,
                        deadline: p.socket_deadline.or(p.poll_deadline),
                        aio: p.retained_aio.take(),
                        message: p.retained_message.take(),
                        retained_byte: p.retained_byte.take(),
                        retained_socket: p.retained_socket.take(),
                        retained_poll: p.retained_poll.take(),
                        tcp_liveness: p.tcp_liveness.take(),
                        file: p.retained_file.take(),
                        file_checkpoint: p.file_checkpoint.take(),
                        flock: p.flock_wait.take().map(|(wait, _)| wait),
                        record: p.record_wait.take(),
                        uring: None,
                    }
                });
                None
            }
            State::Sleep(deadline, remaining) => Some(WaitState::Sleep {
                deadline,
                remaining,
            }),
            State::ClockSleep(wait) => Some(WaitState::ClockSleep(wait)),
            State::Futex { wait, deadline } => Some(WaitState::Futex { wait, deadline }),
            State::Signal(wait) => Some(WaitState::Signal(wait)),
            State::Sigwait { .. } => Some(WaitState::OwnerEvent),
            State::Suspend(old) => {
                p.signals.wait_mask = Some(old);
                Some(WaitState::OwnerEvent)
            }
            _ => None,
        };
        if io.as_ref().is_some_and(|io| {
            io.retained_poll
                .as_ref()
                .is_some_and(|wait| wait.native_mask())
                || io.uring.as_ref().is_some_and(|call| call.native_mask())
                || io.aio.as_ref().is_some_and(|call| call.native_mask())
        }) {
            p.signals.finish_io();
        } else {
            p.signals.begin_io();
        }
        p.pending_open = None;
        p.poll_deadline = None;
        p.socket_deadline = None;
        p.uring_wait = None;
        p.flock_wait = None;
        p.record_wait = None;
        p.byte_wait = None;
        p.retained_file = None;
        p.retained_aio = None;
        p.retained_binder = None;
        p.retained_message = None;
        p.file_checkpoint = None;
        p.file_entry = None;
        p.retained_socket = None;
        p.retained_byte = None;
        p.tcp_liveness = None;
        p.retained_poll = None;
        (waiting, io)
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn resume_delivery(&self, pid: u32, p: &mut Process<C>) -> Result<bool, Errno> {
        let State::Delivery(delivery) = &p.state else {
            return Ok(false);
        };
        if !delivery.ready() {
            return Ok(false);
        }
        let delivered = delivery.progress(&mut p.memory);
        if let Some(delivered) = delivered {
            self.finish_delivery(pid, p, delivered)
        } else if !delivery.external() {
            p.state = State::Ready;
            Ok(true)
        } else {
            Ok(false)
        }
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn finish_delivery(
        &self,
        pid: u32,
        p: &mut Process<C>,
        delivered: crate::run_queue::Delivered,
    ) -> Result<bool, Errno> {
        p.signals.finish_io();
        if let Some(completion) = delivered.completion {
            if completion.restart {
                p.trace.restart();
                put_args(&mut p.cpu, completion.args);
                p.cpu.set_pc(p.cpu.program_counter().wrapping_sub(4));
            } else {
                if completion.account_io {
                    p.signals.io.io.complete(
                        completion.number.expect("original I/O entry"),
                        completion.args[3],
                        completion.result,
                    );
                }
                p.cpu
                    .set_syscall_result(completion.result.unwrap_or_else(error));
                p.trace.record(p.cpu.syscall_result());
            }
        }
        let (sig, info, action) = (delivered.sig, delivered.info, delivered.action);
        let state = p.cpu.architectural_state();
        let sme = p.cpu.sme_config().map(|config| {
            (
                config,
                p.cpu.sme_state(),
                C::features().hwcap2 & (1 << 37) != 0,
            )
        });
        let mut visible_info = *info;
        if visible_info.fault.is_none() && visible_info.poll.is_none() {
            visible_info.sender = p.linux.vfs.visible_pid(visible_info.sender);
        }
        let progress = p.signals.io.start_frame(
            p.signals.pending_frame_state(),
            &state,
            sig,
            visible_info,
            action,
            sme,
            p.signals.wait_mask,
            &mut p.memory,
        );
        self.finish_signal_frame(pid, p, progress)?;
        Ok(true)
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn park_signal_frame(&self, pid: u32, p: &mut Process<C>, fault: trames_memory::PageFault) {
        let wait = crate::run_queue::PageWait::new(fault.wait);
        wait.bind(&trames_shared::IoSignal::new(
            pid,
            Arc::downgrade(&self.byte_target),
        ));
        p.state = State::Page(wait);
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn resume_signal_frame(&self, pid: u32, p: &mut Process<C>) -> Result<bool, Errno> {
        if !p.signals.io.has_pending_frame() {
            return Ok(false);
        }
        if matches!(&p.state, State::Page(wait) if !wait.ready()) {
            return Ok(false);
        }
        let progress = p
            .signals
            .io
            .resume_frame(&mut p.memory)
            .expect("original signal continuation");
        self.finish_signal_frame(pid, p, progress)?;
        Ok(true)
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn finish_signal_frame(
        &self,
        pid: u32,
        p: &mut Process<C>,
        progress: trames_kernel::signal::FrameProgress,
    ) -> Result<(), Errno> {
        match progress {
            trames_kernel::signal::FrameProgress::Page(fault) => {
                self.park_signal_frame(pid, p, fault)
            }
            trames_kernel::signal::FrameProgress::EntryPage { fault, pc } => {
                if pc != p.cpu.program_counter() {
                    p.cpu.clear_exclusive();
                    p.cpu.set_pc(pc);
                }
                self.park_signal_frame(pid, p, fault);
            }
            trames_kernel::signal::FrameProgress::Rseq(progress) => {
                let (pc, fault, failed) = match progress {
                    trames_kernel::rseq::ResumeProgress::Complete(pc) => (pc, None, false),
                    trames_kernel::rseq::ResumeProgress::Page { fault, pc } => {
                        (pc, Some(fault), false)
                    }
                    trames_kernel::rseq::ResumeProgress::Error { pc, .. } => (pc, None, true),
                };
                if pc != p.cpu.program_counter() {
                    p.cpu.clear_exclusive();
                    p.cpu.set_pc(pc);
                }
                if failed {
                    p.signals.actions.force_frame_signal(
                        &p.signals.io,
                        None,
                        trames_kernel::signal::Fault {
                            signal: 11,
                            code: 128,
                            address: 0,
                        },
                    );
                    p.signals.finish_io();
                }
                if let Some(fault) = fault {
                    self.park_signal_frame(pid, p, fault);
                } else {
                    p.state = State::Ready;
                }
            }
            trames_kernel::signal::FrameProgress::ReturnPage { fault, partial } => {
                p.cpu.restore_architectural_state(&partial.state);
                if let Some(registers) = partial.restored_sme {
                    p.cpu.set_sme_state(registers);
                }
                p.signals.commit_partial_frame(partial.frame);
                self.park_signal_frame(pid, p, fault);
            }
            trames_kernel::signal::FrameProgress::Error { signal, pc, .. } => {
                if let Some(pc) = pc {
                    if pc != p.cpu.program_counter() {
                        p.cpu.clear_exclusive();
                        p.cpu.set_pc(pc);
                    }
                }
                p.signals.actions.failed_frame(&p.signals.io, signal);
                p.signals.finish_io();
                p.state = State::Ready;
            }
            trames_kernel::signal::FrameProgress::ReturnError { fault, partial, .. } => {
                p.cpu.restore_architectural_state(&partial.state);
                if let Some(registers) = partial.restored_sme {
                    p.cpu.set_sme_state(registers);
                }
                p.signals.commit_partial_frame(partial.frame);
                p.signals
                    .actions
                    .force_frame_signal(&p.signals.io, None, fault);
                p.signals.finish_io();
                p.cpu.set_syscall_result(0);
                p.trace.record(p.cpu.syscall_result());
                p.state = State::Ready;
            }
            trames_kernel::signal::FrameProgress::Complete(completed) => {
                p.cpu.restore_architectural_state(&completed.state);
                if let Some(registers) = completed.restored_sme {
                    p.cpu.set_sme_state(registers);
                } else if completed.clear_sme {
                    p.cpu.set_sme_state(None);
                }
                p.signals.commit_pending_frame(completed.frame);
                if completed.returned {
                    p.trace.record(p.cpu.syscall_result());
                }
                p.state = State::Ready;
            }
        }
        Ok(())
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn sigreturn_pending(&self, pid: u32, p: &mut Process<C>) -> Result<(), Errno> {
        let progress = p.signals.io.start_frame_return(
            p.signals.pending_frame_state(),
            p.cpu.architectural_state(),
            p.cpu.sme_config(),
            C::features().hwcap2 & (1 << 37) != 0,
            p.cpu.sme_state(),
            &mut p.memory,
        );
        self.finish_signal_frame(pid, p, progress)
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn sigreturn(p: &mut Process<C>) -> Result<(), Errno> {
        p.signals.begin_io();
        let progress = p.signals.io.start_frame_return(
            p.signals.pending_frame_state(),
            p.cpu.architectural_state(),
            p.cpu.sme_config(),
            C::features().hwcap2 & (1 << 37) != 0,
            p.cpu.sme_state(),
            &mut p.memory,
        );
        let (completed, error) = match progress {
            trames_kernel::signal::FrameProgress::Complete(completed) => (completed, None),
            trames_kernel::signal::FrameProgress::ReturnError {
                error,
                partial,
                fault,
            } => {
                p.cpu.restore_architectural_state(&partial.state);
                if let Some(registers) = partial.restored_sme {
                    p.cpu.set_sme_state(registers);
                }
                p.signals.commit_partial_frame(partial.frame);
                p.signals
                    .actions
                    .force_frame_signal(&p.signals.io, None, fault);
                p.signals.finish_io();
                p.cpu.set_syscall_result(0);
                return Err(error);
            }
            trames_kernel::signal::FrameProgress::ReturnPage { fault, partial } => {
                p.state = State::Page(crate::run_queue::PageWait::new(fault.wait));
                (partial, Some(Errno(14)))
            }
            _ => unreachable!("original sigreturn boundary"),
        };
        p.cpu.restore_architectural_state(&completed.state);
        if let Some(registers) = completed.restored_sme {
            p.cpu.set_sme_state(registers);
        }
        if let Some(error) = error {
            p.signals.commit_partial_frame(completed.frame);
            return Err(error);
        }
        p.signals.commit_pending_frame(completed.frame);
        p.state = State::Ready;
        Ok(())
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn reap_waited(&mut self) {
        self.families.prune();
        self.processes
            .retain(|id, p| *id != p.tgid || p.signals.presence.present());
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn wait(&mut self, pid: u32, p: &mut Process<C>, a: [u64; 6]) -> Result<Option<u64>, Errno> {
        let request = trames_kernel::children::Wait::prepare(pid, 260, a)?;
        self.begin_child_call(pid, p, trames_kernel::children::WaitCall::accepted(request))
    }
    trames_shared::syscall_dispatch! {
        number number, args a;
        #[cfg(all(test, trames_interpreter_conformance))]
        fn syscall(
        &mut self,
        pid: u32,
        p: &mut Process<C>,
        number: u32,
        a: [u64; 6],
        io: &mut impl GuestOutput,
    ) -> Result<Option<u64>, Errno>;
        pub(super) fn has_session_syscall;
        {
            241 => {
                self.publish_io_tasks(Some((pid, p)));
                self.begin_perf_call(pid,p,a)
            },
            @dynamic number if trames_linux::credential_entry(number, a) => self.credential_call(pid, p, number, a).map(Some),
            444..=446 => {
                let result = p.linux.vfs.landlock_call(number, a, &p.memory)?;
                if number == 446 {
                    p.signals.io.credentials().publish(&p.linux.vfs.credentials);
                }
                Ok(Some(result))
            },
            25 | 29
                if number == 25 && a[1] as u32==4 || trames_kernel::signal::FdControlCall::entry(number,a) =>
            {
                if number==25 && a[1] as u32==4 {
                    return p.linux.vfs.descriptor_control(a[0] as u32)?.short(a[0] as u32,4,a[2],&p.linux.vfs.credentials).map(Some);
                }
                if number==25 && matches!(a[1] as u32,8|15) || number==29 && matches!(a[1] as u32,0x8901|0x8902) {
                    self.publish_io_tasks(Some((pid,p)));
                }
                self.begin_fd_control_call(pid,p,number,a)
            },
            // The joined path uses the same bounded scratch as an existing
            // service call. Keep capacity across syscalls instead of allocating
            // and zeroing a new transfer buffer for every positioned write.
            67 | 68 => p
                .linux
                .positioned_scratch(
                    a,
                    &mut p.memory,
                    number == 68,
                    &mut self.write_buffer,
                )
                .map(Some),
            69 | 70 => p
                .linux
                .positioned_vector_scratch(
                    a,
                    &mut p.memory,
                    number == 70,
                    &mut self.write_buffer,
                )
                .map(Some),
            32 => {
                let (request, file) = match p.flock_wait.take() {
                    Some(wait) => wait,
                    None => {
                        // Uncontended calls need no persistent request/extra
                        // OFD lease. Retain only when this invocation parks.
                        match p.linux.vfs.flock(a[0] as u32, a[1] as u32) {
                            Err(Errno(11)) if a[1] as u32 & 4 == 0 => {
                                p.flock_wait =
                                    Some(p.linux.vfs.retain_flock(a[0] as u32, a[1] as u32)?);
                                p.state = State::Blocked(number, a);
                                return Ok(None);
                            }
                            result => return result.map(|()| Some(0)),
                        }
                    }
                };
                match request.try_lock() {
                    Err(Errno(11)) if !request.nonblocking() => {
                        p.flock_wait = Some((request, file));
                        p.state = State::Blocked(number, a);
                        Ok(None)
                    }
                    result => result.map(|()| Some(0)),
                }
            },
            426 => self.uring_call(pid, p, a),
            277 => self.seccomp(p, a).map(Some),
            167 if a[0] as u32 == 21 => Ok(Some(p.seccomp.mode() as u64)),
            167 if a[0] as u32 == 22 => match a[1] {
                // PR_SET_SECCOMP uses mode 1/2, while seccomp(2) uses
                // operation 0/1. Keep validation and actual filters shared.
                1 => self.seccomp(p, [0, 0, 0, 0, 0, 0]).map(Some),
                2 => self.seccomp(p, [1, 0, a[2], 0, 0, 0]).map(Some),
                _ => Err(Errno(22)),
            },
            @dynamic number if trames_kernel::scheduling::call(number) => {
                self.scheduling_call(pid,p,number,a)
            },
            100|153|165=>self.begin_query_call(pid,p,number,a),
            236 => Self::mempolicy(p, a),
            142 => self.reboot_guest(pid, p, a),
            93 | 94 => {
                if number == 93 {
                    self.exit_one(pid, p, (a[0] as u8 as i32) << 8);
                } else {
                    self.exit(pid, p, (a[0] as u8 as i32) << 8);
                }
                Ok(None)
            },
            97 | 268 | 436 => {
                let single_threaded = pid == p.tgid && p.signals.io.lifecycle().members().iter().all(|(other, _)| *other == pid);
                let attempt = if number == 97 {
                    let allowed = pid == p.tgid
                        && p.signals
                            .io
                            .lifecycle()
                            .members()
                            .iter()
                            .all(|(other, _)| *other == pid);
                    p.linux
                        .vfs
                        .task_namespaces()
                        .unshare(a[0], allowed)
                        .run_owner(&mut p.linux.vfs)
                } else if number == 436 {
                    p.linux
                        .vfs
                        .close_range_task(a[0] as u32, a[1] as u32, a[2] as u32)
                } else {
                    let routes = trames_kernel::signal::IoRoutes {
                        directory: p.signals.io_directory.clone(),
                        namespace: p.linux.vfs.pid_namespace().clone(),
                        uid: p.linux.vfs.credentials.uid,
                        euid: p.linux.vfs.credentials.euid,
                    };
                    p.linux.vfs.setns_task_with_pidfd(a[0] as u32, a[1] as u32 as u64, single_threaded,
                        |pidfd, flags| routes.pidfd_namespaces(&p.signals.io, pidfd, flags))
                };
                match attempt {
                    trames_vfs::TaskNamespaceOwnerAttempt::Complete(result) => {
                        if result.is_ok() && (number != 436 || a[2] & 2 != 0) {
                            p.signals.io.credentials().publish_pidfd_resources(&p.linux.vfs.credentials,
                                &p.linux.vfs.shared_files(), p.linux.vfs.dumpable_state(), p.linux.vfs.pidfd_namespace_source());
                        }
                        result.map(Some)
                    },
                    trames_vfs::TaskNamespaceOwnerAttempt::Waiting(work) => {
                        p.state = State::Namespace(crate::run_queue::NamespaceWait::new(*work));
                        Ok(None)
                    }
                }
            },
            number @ (270 | 271 | 117 | 448) if number != 117 || matches!(a[0],1|2|4|5) => {
                let direct = trames_linux::DirectSyscalls::new(p.linux.vfs.direct_descriptors());
                let attempt = if let Some(wait) = p.byte_wait.take() {
                    direct.resume(wait, &mut p.memory)
                } else {
                    if number == 448 {
                        let routes = trames_kernel::signal::IoRoutes {
                            directory: p.signals.io_directory.clone(), namespace: p.linux.vfs.pid_namespace().clone(),
                            uid: p.linux.vfs.credentials.uid, euid: p.linux.vfs.credentials.euid,
                        };
                        direct.start_mm_control(number, a, pid, &Arc::downgrade(&self.byte_target), || {
                            routes.process_mrelease(&p.linux.vfs.fd_flags_snapshot(), a)
                        })
                    } else { direct.start_process_vm(number, a, &mut p.memory, pid, &Arc::downgrade(&self.byte_target), || {
                        if number == 117 {
                            let routes = trames_kernel::signal::IoRoutes {
                                directory: p.signals.io_directory.clone(), namespace: p.linux.vfs.pid_namespace().clone(),
                                uid: p.linux.vfs.credentials.uid, euid: p.linux.vfs.credentials.euid,
                            };
                            return routes.trace_read_target(&p.signals.io,a[1] as u32);
                        }
                        p.signals.io_directory.process_memory_target(p.linux.vfs.pid_namespace(), &p.signals.io, a[0] as u32)
                    }) }
                };
                match attempt {
                    trames_linux::IoAttempt::Complete(result) => result.map(Some),
                    trames_linux::IoAttempt::Blocked(wait) => { p.byte_wait = Some(wait); Ok(None) }
                    _ => unreachable!("process memory transfer"),
                }
            },
            172 | 178 => {
                let ids = trames_kernel::identity::TaskIds { tgid: p.tgid, tid: pid };
                Ok(ids.query(number).map(|id| u64::from(p.linux.vfs.visible_pid(id))))
            },
            173 => Ok(Some(p.linux.vfs.visible_pid(p.family.parent()) as u64)),
            96 => {
                p.linux.dispatch_untraced(&mut p.cpu, &mut p.memory, io);
                Ok(Some(p.linux.vfs.visible_pid(pid) as u64))
            },
            220 | 435 => {
                self.reap_waited();
                birth::Birth::capture(self).publish_family(pid, p);
                let child = birth::Birth::capture(self).clone_entry(pid, p, number, a)?;
                Ok(child.publish(&self.processes.directory()))
            },
            221 | 281 => {
                let Some(image) = Self::prepare_exec_request(
                    p,
                    number,
                    a,
                    self.memory_limits.per_process,
                    self.started,
                )?
                else {
                    return Ok(None);
                };
                if let Err(error) = self.commit_exec_task(pid, p, image) {
                    // A post-commit backing failure is a host execution error,
                    // never a guest errno suggesting the old image survived.
                    self.backend_error = Some(format!("{error:?}"));
                }
                Ok(None)
            },
            98 | 102 | 103 | 107..=111 | 449 | 454..=456 => self.event_call(pid, p, number, a),
            260 => self.wait(pid, p, a),
            95 => self.waitid(pid, p, a),
            219=>{
                let call=trames_linux::TaskCopyCall::keys(p.linux.session_keys.clone(),p.linux.vfs.key_registry(),p.linux.vfs.credentials.clone(),a);
                self.begin_task_copy_call(pid,p,call)
            },
            167 if a[0] as u32 == 0x4155_5856 => {
                if a[3] != 0 || a[4] != 0 { return Err(Errno(22)); }
                let call = trames_linux::TaskCopyCall::auxiliary(a[1],a[2],&p.linux.auxiliary);
                self.begin_task_copy_call(pid,p,call)
            },
            167 if matches!(a[0] as u32,2|15|16|37|40)=>{
                let call=match a[0] as u32 {
                    2=>trames_linux::TaskCopyCall::scalar(a[1],p.parentage.death_signal()),
                    40=>trames_linux::TaskCopyCall::pointer(a[1],p.linux.clear_tid_address()),
                    37=>trames_linux::TaskCopyCall::scalar(a[1],u32::from(p.family.subreaper())),
                    _=>trames_linux::TaskCopyCall::name(p.linux.command_name.clone(),a),
                };
                self.begin_task_copy_call(pid,p,call)
            },
            167 if prctl::entry(a) => prctl::call(
                &mut p.cpu, &p.linux.command_name, Some(&p.parentage), Some(&p.family), (&p.signals.io, p.linux.vfs.pid_namespace()), a, &mut p.memory
            ).expect("original task controls").map(Some),
            72 | 73 => self.poll(pid, p, number, a, io),
            22 | 441 => self.epoll(pid, p, number, a, io),
            74 => self.signalfd(p, a),
            85..=87 => self.timerfd(pid,p, number, a),
            132..=137 | 293 => {
                if number == 134 && a[1] != 0 { self.publish_io_tasks(Some((pid, p))); }
                self.begin_signal_call(pid, p, number, a)
            },
            139 => {
                self.sigreturn_pending(pid, p)?;
                Ok(None)
            },
            129 => self.signal(pid, p, a[0] as i32, a[1] as u32).map(Some),
            130 => self
                .thread_signal(pid, p, a[0] as u32, None, a[1] as u32)
                .map(Some),
            131 => {
                if a[0] == 0 || a[0] > i32::MAX as u64 {
                    return Err(Errno(22));
                }
                self.thread_signal(pid, p, a[1] as u32, Some(a[0] as u32), a[2] as u32)
                    .map(Some)
            },
            number @ (117 | 154..=157) => {
                if p.signals.io.tgid() == 0 || matches!(number,154|157) && p.family.registry().is_none() {
                    self.publish_io_tasks(Some((pid, p)));
                }
                if matches!(number,155|156) && a[0] as u32 == 0 {
                    return Ok(Some(p.signals.io.job_query(p.linux.vfs.pid_namespace(),number==156)));
                }
                let routes = trames_kernel::signal::IoRoutes {
                    directory: p.signals.io_directory.clone(),
                    namespace: p.linux.vfs.pid_namespace().clone(),
                    uid: p.linux.vfs.credentials.uid,
                    euid: p.linux.vfs.credentials.euid,
                };
                if number == 117 {
                    routes.ptrace(&p.signals.io, a, &mut p.memory).map(Some)
                } else {
                    routes.job_call(&p.signals.io, number, a).expect("original job authority").map(Some)
                }
            },
            101 | 115 => {
                p.state = match crate::worker_syscalls::sleep_wait(&p.memory,number,a,self.started,&p.linux.vfs.monotonic,Some(p.linux.boot_clock()),&p.signals.io,None)? {
                    crate::run_queue::WaitState::Sleep{deadline,remaining}=>State::Sleep(deadline,remaining),
                    crate::run_queue::WaitState::ClockSleep(wait)=>State::ClockSleep(wait),
                    _=>unreachable!(),
                };
                Ok(None)
            },
            99 => trames_kernel::signal::IoRoutes { directory: p.signals.io_directory.clone(), namespace: p.linux.vfs.pid_namespace().clone(), uid: p.linux.vfs.credentials.uid, euid: p.linux.vfs.credentials.euid }.robust_list(&p.signals.io, number, a, &mut p.memory).map(Some),
            113|114|168|169 => self.metadata_call(pid,p,number,a,None),
            160..=162 | 278 => self.metadata_call(pid,p,number,a,None),
            179 => {
                if p.byte_wait.is_some() || p.retained_file.is_some() {
                    return self.metadata_call(pid,p,number,a,None);
                }
                let vm_id = p.vm_id;
                let runnable = p.runnable();
                let info = self.proc_source.as_ref().and_then(|source|
                    trames_linux::SystemStatistics::observe(&**source)).unwrap_or_else(|| {
                    let used = self.other_memory(vm_id) + p.memory.resident_bytes();
                    let memory = self.memory_limits.reported(used,
                        self.proc_source.as_ref().and_then(|source| source.host.as_ref().map(|host| host())));
                    trames_linux::SystemInfo {
                        uptime: self.started.elapsed(),
                        load: self.load.lock().unwrap().sample(Instant::now(), self.processes.values().filter(|task| task.runnable()).count() + usize::from(runnable)),
                        total: memory.total,
                        free: memory.free,
                        tasks: self.processes.len() + 1,
                    }
                });
                self.metadata_call(pid,p,number,a,Some(info))
            },
            283 => Self::membarrier(p, a[0], a[1]).map(Some),
            163 | 164 | 261 => self.rlimit_call(pid,p,number,a),
            124 => Ok(Some(0)),
            203 if matches!(p.state, State::Blocked(203, _))
                && p.linux.vfs.local_socket(a[0] as u32)?.is_none() =>
            {
                if p.linux.resume_connect(a[0] as u32)? {
                    Ok(Some(0))
                } else if p
                    .socket_deadline
                    .is_some_and(|deadline| Instant::now() >= deadline)
                {
                    Err(Errno(115))
                } else {
                    Ok(None)
                }
            },
            25 if matches!(a[1], 7 | 38) => {
                let request = match p.record_wait.take() {
                    Some(r) => r,
                    None => {
                        let request=crate::profile::prepare_record_lock(&p.linux,&mut p.memory,a)?;
                        match request.try_lock() {
                            Ok(())=>return Ok(Some(0)),
                            Err(Errno(11))=>request.wait()?,
                            Err(error)=>return Err(error),
                        }
                    },
                };
                match request.try_lock() {
                    Ok(()) => Ok(Some(0)),
                    Err(Errno(11)) => {
                        p.record_wait = Some(request);
                        Ok(None)
                    }
                    Err(e) => Err(e),
                }
            },
            63 | 64 | 65 | 66 | 29
                if (number != 29 || a[1] as u32 != 0x5421)
                    && p.linux.vfs.fd_kind(a[0] as u32)? == FdKind::Terminal =>
            {
                self.terminal_call(pid, p, number, a, io)
            },
            @fallback => {
                if number == 56 {
                    if let Some(wait) = &mut p.pending_open {
                        let Some(result) = wait.finish() else { return Ok(None) };
                        p.pending_open = None;
                        return result.map(|fd| Some(u64::from(fd)));
                    }
                }
                if number == 222 {
                    if let Err(layout) = p.linux.admit_mmap_for::<crate::profile::GuestAbi>(a, &p.memory) {
                        let signal =
                            trames_shared::IoSignal::new(pid, Arc::downgrade(&self.byte_target));
                        let mut subscriptions = vec![layout.subscribe(&signal)];
                        subscriptions.push(p.memory.subscribe_parallel_idle(&signal));
                        p.memory.commit_retired_parallel().map_err(|_| Errno(5))?;
                        if p.linux.admit_mmap_for::<crate::profile::GuestAbi>(a, &p.memory).is_err() {
                            p.linux.retain_mmap_wait(signal, subscriptions);
                            return Ok(None);
                        }
                    }
                }
                let outcome = p.linux.dispatch_task_untraced(pid, &mut p.cpu, &mut p.memory, io);
                if let SyscallOutcome::Exit(code) = outcome {
                    self.exit(pid, p, (code as i32) << 8);
                    return Ok(None);
                }
                if outcome == SyscallOutcome::Deferred {
                    if let Some(call)=p.linux.take_task_copy(pid) {return self.begin_task_copy_call(pid,p,call);}
                    p.byte_wait = p.linux.take_ioctl_wait(pid).or_else(||p.linux.take_uring_wait(pid));
                    p.retained_file = p.byte_wait.as_ref().and_then(|wait|wait.file_pending());
                    p.uring_wait = p.byte_wait.as_ref().and_then(|wait|wait.uring_enter());
                    p.file_checkpoint = p.linux.take_ioctl_checkpoint(pid).or_else(||p.linux.take_uring_checkpoint(pid));
                    return Ok(None);
                }
                let raw = crate::profile::argument(&p.cpu, 0);
                // A blocking FIFO open reserves a hidden descriptor. Resolve its
                // rendezvous before descriptor-based PTY inspection, which must
                // reject that descriptor while the open is still pending.
                if number == 56 && raw < MAX_FDS as u64 {
                    if let Some(mut wait) = p.linux.vfs.shared_files().pending_fifo_open(raw as u32) {
                        match wait.finish() {
                            Some(result) => { result?; }
                            None => {
                                p.pending_open = Some(wait);
                                return Ok(None);
                            }
                        }
                    }
                }
                let per_call_nonblock = match number {
                    77 => a[3] & 2 != 0 || p.linux.vfs.flags(a[1] as u32)? & O_NONBLOCK != 0,
                    76 => a[5] & 2 != 0 || p.linux.vfs.flags(a[2] as u32)? & O_NONBLOCK != 0,
                    206 => a[3] & 0x40 != 0,
                    207 => a[3] & (0x40 | 0x2000) != 0,
                    211 => a[2] & 0x40 != 0,
                    269 => a[3] & 0x40 != 0,
                    212 => a[2] & (0x40 | 0x2000) != 0,
                    _ => false,
                };
                if number == 116 && a[0] as u32 == 2 && raw == error(Errno(11)) {
                    return Ok(None);
                }
                if ((raw == error(Errno(11))
                    && matches!(
                        number,
                        63 | 64 | 65 | 66 | 71 | 76 | 77 | 202 | 203 | 242 | 206 | 207 | 211 | 212 | 269
                    )
                    && !per_call_nonblock)
                    || (raw == error(Errno(115)) && number == 203))
                    && (number == 25 || p.linux.vfs.flags(a[0] as u32)? & O_NONBLOCK == 0)
                {
                    if !matches!(p.state, State::Blocked(..)) {
                        p.socket_deadline = match number {
                            63 | 65 | 202 | 242 | 207 | 212 => Some(true),
                            64 | 66 | 203 | 206 | 211 | 269 => Some(false),
                            _ => None,
                        }
                        .and_then(|receive| {
                            p.linux
                                .vfs
                                .socket_fd(a[0] as u32)
                                .ok()
                                .and_then(|socket| socket.io_timeout(receive))
                        })
                        .and_then(|duration| Instant::now().checked_add(duration));
                    }
                    if p.socket_deadline
                        .is_some_and(|deadline| Instant::now() >= deadline)
                    {
                        return Ok(Some(raw));
                    }
                    Ok(None)
                } else {
                    Ok(Some(raw))
                }
            }

        }
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn call(
        &mut self,
        pid: u32,
        p: &mut Process<C>,
        number: u32,
        a: [u64; 6],
        io: &mut impl GuestOutput,
    ) {
        self.call_with(pid, p, number, a, io, |kernel, pid, p, io| {
            // The legacy conformance oracle predates queued signals. Exercise
            // their canonical resource implementation here too; production
            // calls stay on their original worker through WorkerSnapshot.
            if matches!(number, 138 | 240 | 424 | 434 | 438) {
                kernel.publish_io_tasks(Some((pid, p)));
                let routes = trames_kernel::signal::IoRoutes {
                    directory: p.signals.io_directory.clone(),
                    namespace: p.linux.vfs.pid_namespace().clone(),
                    uid: p.linux.vfs.credentials.uid,
                    euid: p.linux.vfs.credentials.euid,
                };
                if number == 438 {
                    return routes
                        .pidfd_getfd(
                            &p.signals.io,
                            &p.linux.vfs.fd_flags_snapshot(),
                            &p.linux.vfs.descriptor_factory(),
                            a,
                        )
                        .map(Some);
                }
                if number == 434 {
                    return routes
                        .pidfd_open(&p.linux.vfs.descriptor_factory(), a[0] as i32, a[1] as u32)
                        .map(Some);
                }
                return kernel.begin_send_call(pid, p, number, a);
            }
            kernel.syscall(pid, p, number, a, io)
        });
        self.proc_after_call(pid, p, number, a);
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn call_with<I: GuestOutput>(
        &mut self,
        pid: u32,
        p: &mut Process<C>,
        number: u32,
        a: [u64; 6],
        io: &mut I,
        syscall: impl FnOnce(&mut Self, u32, &mut Process<C>, &mut I) -> Result<Option<u64>, Errno>,
    ) {
        let _file_actor = trames_vfs::FileActorScope::enter_with_sync(
            p.signals.io.credentials().clone(),
            pid,
            Some(self.file_layout_work().sync_executor()),
        );
        p.linux.vfs.sync_task_namespaces();
        if p.byte_wait.as_ref().is_some_and(|wait| {
            !wait.signal.ready()
                && !wait.external_wait()
                && !wait
                    .wake_deadline()
                    .is_some_and(|deadline| Instant::now() >= deadline)
        }) {
            return;
        }
        p.trace.enable(p.linux.trace);
        p.trace.begin(pid, number, a);
        let began = self.profile_syscalls.then(Instant::now);
        self.syscalls += 1;
        if !matches!(p.state, State::Blocked(..)) && self.filter_syscall(pid, p, number, a) {
            p.tcp_liveness = None;
            if matches!(p.state, State::Zombie(_))
                || p.signals.io.lifecycle().termination().is_some()
            {
                p.trace.replaced();
            } else {
                p.trace.record(p.cpu.syscall_result());
            }
            p.trace.flush();
            return;
        }
        p.linux.vfs.set_process_context(pid);
        {
            let task = &mut *p;
            task.linux.vfs.set_lock_owner(task.tgid);
        }
        let mut prepared_stat = (number == 79).then(|| p.linux.prepare_stat(a, &p.memory));
        // The installed provider resolves demand on the actual path walk. Only
        // legacy embeddings need this extra discovery walk and joined snapshot.
        let legacy_proc = self.proc_source.as_ref().is_none_or(|source| {
            !trames_vfs::ProcSource::available(&**source, trames_vfs::ProcRefresh::Full)
        });
        let proc_path = if legacy_proc {
            match number {
                27 => Some((trames_vfs::AT_FDCWD, a[1])),
                39 | 41 | 43 | 45 | 221 => Some((trames_vfs::AT_FDCWD, a[0])),
                40 => Some((trames_vfs::AT_FDCWD, a[1])),
                48 | 53 | 54 | 56 | 78 | 79 | 88 | 281 | 291 | 437 | 439 | 452 => {
                    Some((a[0] as i32, a[1]))
                }
                _ => None,
            }
        } else {
            None
        };
        use trames_vfs::ProcRefresh;
        let mut proc_observation = if !legacy_proc {
            None
        } else if number == 79 {
            prepared_stat.as_ref().and_then(|(_, demand)| *demand)
        } else {
            matches!(number, 39..=41).then_some(ProcRefresh::Metadata)
        };
        let proc_lookup = proc_path
            .filter(|_| number != 79 || proc_observation.is_some())
            .and_then(|(dirfd, address)| {
                p.memory
                    .read_c_string(address, 4096)
                    .ok()
                    .map(|path| (dirfd, path))
            });
        if let Some((dirfd, path)) = proc_lookup.as_ref().filter(|_| number != 79) {
            if let Some(demand) = p.linux.vfs.proc_observation(*dirfd, path) {
                proc_observation = Some(proc_observation.map_or(demand, |old| old.merge(demand)));
            }
        }
        let second_mount_path = if !legacy_proc {
            None
        } else if number == 40 && a[3] & (4096 | 8192) != 0 {
            Some(a[0])
        } else if number == 41 {
            Some(a[1])
        } else {
            None
        };
        if let Some(path) =
            second_mount_path.and_then(|address| p.memory.read_c_string(address, 4096).ok())
        {
            if let Some(demand) = p.linux.vfs.proc_observation(trames_vfs::AT_FDCWD, &path) {
                proc_observation = Some(proc_observation.map_or(demand, |old| old.merge(demand)));
            }
        }
        if legacy_proc && matches!(number, 44 | 61 | 63 | 65 | 67 | 69 | 78 | 80) {
            if let Ok(FdKind::Node(path)) = p.linux.vfs.fd_kind(a[0] as u32) {
                if path == b"/proc" || path.starts_with(b"/proc/") {
                    let demand = ProcRefresh::for_path(&path);
                    proc_observation =
                        Some(proc_observation.map_or(demand, |old| old.merge(demand)));
                }
            }
        }
        if let Some(demand) = proc_observation.filter(|d| {
            *d != ProcRefresh::Independent
                && self
                    .proc_source
                    .as_ref()
                    .is_none_or(|source| !trames_vfs::ProcSource::available(&**source, *d))
        }) {
            prepared_stat = None;
            self.proc_refreshes += 1;
            self.refresh_proc_observed(
                pid,
                p,
                (demand.host_memory() && self.memory_limits.is_host_managed())
                    .then(|| {
                        self.proc_source
                            .as_ref()
                            .and_then(|source| source.host.as_ref().map(|host| host()))
                    })
                    .flatten(),
                demand,
            );
            // A missing pid/task directory can stop the first traversal before
            // the requested payload. Publish identities, then resolve aliases
            // again so new processes receive live arguments/FDs/residency too.
            if let Some(refined) = proc_lookup
                .as_ref()
                .and_then(|(dirfd, path)| p.linux.vfs.proc_observation(*dirfd, path))
                .filter(|&refined| refined != demand && refined > ProcRefresh::Metadata)
            {
                self.proc_refreshes += 1;
                self.refresh_proc_observed(
                    pid,
                    p,
                    (refined.host_memory() && self.memory_limits.is_host_managed())
                        .then(|| {
                            self.proc_source
                                .as_ref()
                                .and_then(|source| source.host.as_ref().map(|host| host()))
                        })
                        .flatten(),
                    demand.merge(refined),
                );
            }
        }
        crate::profile::restore_number(&mut p.cpu, number as u64);
        put_args(&mut p.cpu, a);
        let ids = |c: &trames_vfs::Credentials| {
            [
                c.euid, c.egid, c.fsuid, c.fsgid, c.uid, c.gid, c.suid, c.sgid,
            ]
        };
        let before_ids =
            (!trames_linux::credential_entry(number, a)).then(|| ids(&p.linux.vfs.credentials));
        let socket = p
            .byte_wait
            .as_ref()
            .and_then(|wait| wait.retained_socket.clone())
            .or_else(|| p.retained_socket.take());
        let socket_signal_source = socket.clone();
        let local = p
            .byte_wait
            .as_ref()
            .and_then(|wait| wait.retained_byte.as_ref())
            .or(p.retained_byte.as_ref())
            .filter(|file| file.local_message_entry().is_some())
            .cloned();
        let batch_signal_source = local.clone();
        let packet_unix = if matches!(number, 64 | 66 | 206 | 211 | 269) {
            local
                .as_ref()
                .map(trames_linux::RetainedByte::packet_unix)
                .unwrap_or_else(|| {
                    p.linux
                        .vfs
                        .direct_descriptors()
                        .get(a[0] as u32)
                        .is_some_and(|fd| matches!(fd.local_kind(), 2 | 5))
                })
        } else {
            false
        };
        let accepted_file = p.file_entry == Some((p.cpu.program_counter(), number, a));
        let file_boundary = accepted_file && p.file_checkpoint.is_some();
        let retained_file = if accepted_file {
            p.retained_file.take().or_else(|| {
                p.byte_wait
                    .as_ref()
                    .and_then(trames_linux::PendingIo::file_pending)
            })
        } else {
            None
        };
        let owned_file = if !accepted_file {
            trames_linux::DirectSyscalls::default()
                .with_file_executor(self.workers.file_executor())
                .with_file_layouts(self.file_layout_work())
                .start_owned_file(
                    &mut p.linux.vfs,
                    number,
                    a,
                    &mut p.memory,
                    pid,
                    &Arc::downgrade(&self.byte_target),
                )
        } else {
            None
        };
        if owned_file.is_some() {
            p.file_entry = Some((p.cpu.program_counter(), number, a));
        }
        let byte = if file_boundary {
            Some(trames_linux::IoAttempt::FileCheckpoint(
                p.file_checkpoint.take().unwrap(),
            ))
        } else if let Some(file) = retained_file {
            p.byte_wait = None;
            let event = trames_linux::event_wait(number);
            if event {
                p.signals.finish_io();
            }
            let direct = if event {
                trames_linux::DirectSyscalls::new(p.linux.vfs.direct_descriptors())
                    .with_task_signal(p.signals.io.clone())
            } else {
                trames_linux::DirectSyscalls::default()
            };
            let attempt = direct
                .with_file_executor(self.workers.file_executor())
                .with_file_layouts(self.file_layout_work())
                .start_retained_file(
                    file,
                    number,
                    a,
                    &mut p.memory,
                    pid,
                    &Arc::downgrade(&self.byte_target),
                );
            if event {
                p.signals.finish_io();
            }
            Some(attempt)
        } else if owned_file.is_some() {
            owned_file
        } else if let Some(file) = local {
            p.byte_wait = None;
            p.retained_byte = None;
            Some(
                trames_linux::DirectSyscalls::default()
                    .start_local_transfer(
                        Some(file),
                        number,
                        a,
                        &p.linux.vfs,
                        &mut p.memory,
                        pid,
                        &Arc::downgrade(&self.byte_target),
                    )
                    .expect("accepted original Unix message"),
            )
        } else if let Some(socket) = socket {
            p.byte_wait = None;
            Some(
                trames_linux::DirectSyscalls::default().retry_owned_socket_vfs(
                    socket,
                    &mut p.linux.vfs,
                    &mut p.memory,
                    pid,
                    &Arc::downgrade(&self.byte_target),
                ),
            )
        } else if trames_linux::DirectSyscalls::aio_call(number)
            || matches!(number, 182 | 183 | 185..=193)
        {
            let direct = trames_linux::DirectSyscalls::new(p.linux.vfs.direct_descriptors())
                .with_aio(p.linux.aio.clone(), p.linux.vfs.native_events())
                .with_resources(p.linux.vfs.descriptor_factory())
                .with_task_signal(p.signals.io.clone())
                .with_paths(p.linux.vfs.path_queries())
                .with_file_executor(self.workers.file_executor())
                .with_file_layouts(self.file_layout_work());
            if let Some(wait) = p.byte_wait.take() {
                Some(direct.resume(wait, &mut p.memory))
            } else if let Some(call) = p.retained_message.take() {
                Some(direct.start_retained_message(
                    call,
                    &mut p.memory,
                    pid,
                    &Arc::downgrade(&self.byte_target),
                ))
            } else if let Some(call) = p.retained_aio.take() {
                Some(direct.start_retained_aio(
                    call,
                    &mut p.memory,
                    pid,
                    &Arc::downgrade(&self.byte_target),
                ))
            } else {
                direct.start(
                    number,
                    a,
                    &mut p.memory,
                    pid,
                    &Arc::downgrade(&self.byte_target),
                    None,
                )
            }
        } else if matches!(number, 200 | 202 | 203 | 242) {
            trames_linux::DirectSyscalls::default()
                .with_resources(p.linux.vfs.descriptor_factory())
                .start_owned_socket_control(
                    number,
                    a,
                    &mut p.memory,
                    pid,
                    &Arc::downgrade(&self.byte_target),
                )
        } else if matches!(number, 206 | 207 | 211 | 212) {
            trames_linux::DirectSyscalls::default()
                .with_resources(p.linux.vfs.descriptor_factory())
                .with_local_identity([
                    p.tgid,
                    p.linux.vfs.credentials.uid,
                    p.linux.vfs.credentials.gid,
                ])
                .start_local_transfer(
                    None,
                    number,
                    a,
                    &p.linux.vfs,
                    &mut p.memory,
                    pid,
                    &Arc::downgrade(&self.byte_target),
                )
        } else if number == 29
            && trames_memory::CpuMemory::async_faults_possible(&p.memory)
            && !trames_vfs::DescriptorControl::status_ioctl_request(a[1] as u32)
        {
            let direct = trames_linux::DirectSyscalls::new(p.linux.vfs.direct_descriptors())
                .with_paths(p.linux.vfs.path_queries())
                .with_resources(p.linux.vfs.descriptor_factory())
                .with_terminal_task(p.linux.vfs.terminal_task());
            if let Some(wait) = p.byte_wait.take() {
                Some(direct.resume(wait, &mut p.memory))
            } else if let Some(call) = p.retained_binder.take() {
                Some(direct.start_retained_binder(
                    call,
                    &mut p.memory,
                    pid,
                    &Arc::downgrade(&self.byte_target),
                ))
            } else {
                direct.start(
                    number,
                    a,
                    &mut p.memory,
                    pid,
                    &Arc::downgrade(&self.byte_target),
                    None,
                )
            }
        } else if number == 29
            && (p.retained_binder.is_some()
                || p.byte_wait
                    .as_ref()
                    .is_some_and(trames_linux::PendingIo::is_binder)
                || p.linux
                    .vfs
                    .binder_file(a[0] as u32)
                    .ok()
                    .flatten()
                    .is_some())
        {
            let direct = trames_linux::DirectSyscalls::new(p.linux.vfs.direct_descriptors())
                .with_resources(p.linux.vfs.descriptor_factory());
            if let Some(wait) = p.byte_wait.take() {
                Some(direct.resume(wait, &mut p.memory))
            } else if let Some(call) = p.retained_binder.take() {
                Some(direct.start_retained_binder(
                    call,
                    &mut p.memory,
                    pid,
                    &Arc::downgrade(&self.byte_target),
                ))
            } else {
                direct.start(
                    number,
                    a,
                    &mut p.memory,
                    pid,
                    &Arc::downgrade(&self.byte_target),
                    None,
                )
            }
        } else if number == 29 && trames_linux::terminal_query_request(a[1] as u32) {
            match (p.linux.vfs.pty(a[0] as u32), p.linux.vfs.terminal_task()) {
                (Ok(Some(end)), Some(task)) => Some(trames_linux::IoAttempt::Complete(
                    trames_linux::terminal_query(
                        &end,
                        a[1] as u32,
                        a[2],
                        task.as_ref(),
                        &mut p.memory,
                    ),
                )),
                _ => None,
            }
        } else if matches!(number, 63..=66)
            || number == 29
                && (p
                    .retained_byte
                    .as_ref()
                    .is_some_and(trames_linux::RetainedByte::is_pty)
                    || p.byte_wait
                        .as_ref()
                        .and_then(|w| w.retained_byte.as_ref())
                        .is_some_and(trames_linux::RetainedByte::is_pty)
                    || p.linux.vfs.pty(a[0] as u32).ok().flatten().is_some())
                && p.linux.vfs.terminal_task().is_some()
        {
            let direct = trames_linux::DirectSyscalls::new(p.linux.vfs.direct_descriptors())
                .with_membership(p.linux.vfs.shared_files())
                .with_resources(p.linux.vfs.descriptor_factory())
                .with_terminal_task(p.linux.vfs.terminal_task())
                .with_local_identity([
                    p.tgid,
                    p.linux.vfs.credentials.uid,
                    p.linux.vfs.credentials.gid,
                ]);
            if let Some(wait) = p.byte_wait.take() {
                Some(direct.resume_owned_byte(wait, &mut p.memory))
            } else {
                direct.start_owned_byte(
                    p.retained_byte.take(),
                    number,
                    a,
                    &mut p.memory,
                    pid,
                    &Arc::downgrade(&self.byte_target),
                )
            }
        } else {
            None
        };
        let byte = match byte {
            Some(trames_linux::IoAttempt::SocketCheckpoint(call)) => Some(
                trames_linux::DirectSyscalls::default().retry_owned_socket_vfs(
                    call,
                    &mut p.linux.vfs,
                    &mut p.memory,
                    pid,
                    &Arc::downgrade(&self.byte_target),
                ),
            ),
            Some(trames_linux::IoAttempt::ByteCheckpoint(file)) if file.is_unix() => Some(
                trames_linux::DirectSyscalls::default()
                    .with_resources(p.linux.vfs.descriptor_factory())
                    .with_paths(p.linux.vfs.path_queries())
                    .with_local_identity([
                        p.tgid,
                        p.linux.vfs.credentials.uid,
                        p.linux.vfs.credentials.gid,
                    ])
                    .start_retained_byte(
                        file,
                        number,
                        a,
                        &mut p.memory,
                        pid,
                        &Arc::downgrade(&self.byte_target),
                    ),
            ),
            other => other,
        };
        let result = match byte {
            Some(trames_linux::IoAttempt::HostError(error)) => {
                self.backend_error
                    .get_or_insert_with(|| format!("host event backend: {error}"));
                Ok(None)
            }
            Some(trames_linux::IoAttempt::Complete(result)) => result.map(Some),
            Some(trames_linux::IoAttempt::Blocked(wait)) => {
                if wait.retained_socket.is_some() {
                    p.socket_deadline = wait.deadline;
                }
                p.byte_wait = Some(wait);
                Ok(None)
            }
            Some(trames_linux::IoAttempt::FileCheckpoint(checkpoint)) => {
                p.file_checkpoint = Some(checkpoint);
                p.file_entry = Some((p.cpu.program_counter(), number, a));
                self.start_file_checkpoint(pid, p, number, a)
            }
            Some(trames_linux::IoAttempt::ByteCheckpoint(file)) => {
                // Capability-less/bootstrap callers bind their originals once;
                // production PTY job-control never takes this checkpoint.
                assert!(file.pty_endpoint().is_some(), "owner local message retry");
                p.retained_byte = Some(file);
                self.terminal_call(pid, p, number, a, io)
            }
            Some(trames_linux::IoAttempt::SocketCheckpoint(_)) => {
                unreachable!("owner socket retry")
            }
            Some(trames_linux::IoAttempt::WaitCheckpoint(wait)) => {
                p.retained_poll = Some(wait);
                self.poll(pid, p, number, a, io)
            }
            Some(trames_linux::IoAttempt::Checkpoint) => {
                unreachable!("joined shared byte call")
            }
            None => match prepared_stat {
                Some((stat, _)) => Linux::finish_stat(a, &mut p.memory, stat).map(Some),
                None => syscall(self, pid, p, io),
            },
        };
        let after_ids = ids(&p.linux.vfs.credentials);
        if let Some(before_ids) = before_ids.filter(|before| *before != after_ids) {
            if after_ids[..4] != before_ids[..4] {
                p.parentage.set_death_signal(0);
            }
            self.publish_task(p.rekey.unwrap_or(pid), p);
        }
        let raw = match result {
            Ok(Some(raw)) => {
                if trames_linux::event_wait(number) {
                    p.poll_deadline = None;
                    p.retained_poll = None;
                    if let Some(mask) = p.signals.wait_mask.take() {
                        p.signals.set_mask(mask);
                    }
                }
                p.cpu.set_syscall_result(raw);
                p.state = State::Ready;
                p.socket_deadline = None;
                Some(raw)
            }
            Ok(None) => {
                if matches!(p.state, State::Ready) && !matches!(number, 221 | 281 | 139 | 93 | 94) {
                    p.state = State::Blocked(number, a);
                    put_args(&mut p.cpu, a);
                }
                None
            }
            Err(e) => {
                p.socket_deadline = None;
                if matches!(number, 22 | 72 | 73 | 441) {
                    // A failed poll ends its wait just as a successful return
                    // does. Do not leak its deadline or temporary signal mask
                    // into a later read, poll, or runnable CPU epoch.
                    p.poll_deadline = None;
                    p.retained_poll = None;
                    if e.0 != 4 {
                        if let Some(mask) = p.signals.wait_mask.take() {
                            p.signals.set_mask(mask);
                        }
                    }
                }
                if matches!(e.0, 38 | 95) {
                    p.linux.vfs.log_syscall(
                        number as u64,
                        p.cpu.program_counter().saturating_sub(4),
                        a,
                        e.0,
                        &p.linux.command_name.get(),
                    );
                }
                let raw = error(e);
                p.cpu.set_syscall_result(raw);
                p.state = State::Ready;
                Some(raw)
            }
        };
        if raw.is_some() {
            p.seccomp_entry = None;
            p.file_entry = None;
            p.retained_file = None;
            p.file_checkpoint = None;
            p.tcp_liveness = None;
            p.retained_byte = None;
        }
        let signal_pipe = match number {
            64 | 66 | 71 | 76 | 77 => true,
            206 => a[3] & 0x4000 == 0,
            211 => a[2] & 0x4000 == 0,
            269 => a[3] & 0x4000 == 0,
            _ => false,
        };
        let batch_pipe_signal = p.linux.take_batch_pipe_signal()
            || socket_signal_source
                .as_ref()
                .is_some_and(|call| call.pipe_signal())
            || batch_signal_source
                .as_ref()
                .is_some_and(|file| file.batch_pipe_signal());
        if signal_pipe && !packet_unix && raw == Some(error(Errno(32))) || batch_pipe_signal {
            Self::queue_one(pid, p, 13, pid);
        }
        if p.linux.take_file_size_signal() {
            trames_vfs::TaskSignal::raise(&*p.signals.io, 25);
        }
        for target in p.linux.vfs.take_cgroup_kills() {
            if target == pid {
                Self::queue_one(pid, p, 9, 0);
            } else if let Some(mut task) = self.processes.get_mut(&target) {
                Self::queue_one(target, &mut task, 9, 0);
            }
        }
        if let Some(value) = raw {
            p.signals.io.io.complete_return(number, a[3], value);
            p.trace.record(value);
            p.trace.flush();
        } else if matches!(p.state, State::Ready | State::Zombie(_)) {
            p.seccomp_entry = None;
            p.trace.replaced();
            p.trace.flush();
        } else {
            p.trace.suspend();
        }
        if let Some(began) = began {
            self.syscall_total += began.elapsed();
        }
        p.publish_stop_hold(p.rekey.unwrap_or(pid));
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn waits_for_host_stdin(p: &Process<C>) -> bool {
        match p.state {
            State::Blocked(63 | 65, a) => {
                p.linux.vfs.fd_kind(a[0] as u32).ok() == Some(FdKind::Stdin)
            }
            State::Blocked(73, _) => p
                .retained_poll
                .as_ref()
                .is_some_and(|poll| poll.waits_for_stdin(&p.linux.vfs)),
            State::Blocked(72, _) => p
                .retained_poll
                .as_ref()
                .is_some_and(|select| select.waits_for_stdin(&p.linux.vfs)),
            State::Blocked(22 | 441, a) => p
                .linux
                .vfs
                .epoll_waits_for_stdin(a[0] as u32)
                .unwrap_or(false),
            _ => false,
        }
    }

    #[cfg(all(test, trames_interpreter_conformance))]
    fn poll(
        &mut self,
        pid: u32,
        p: &mut Process<C>,
        number: u32,
        a: [u64; 6],
        io: &mut impl GuestOutput,
    ) -> Result<Option<u64>, Errno> {
        if p.retained_poll.is_none()
            && (trames_memory::CpuMemory::async_faults_possible(&p.memory)
                || trames_linux::WaitInput::masked(number, a))
        {
            p.signals.begin_io();
            let source = trames_linux::DirectSyscalls::new(p.linux.vfs.direct_descriptors())
                .with_task_signal(p.signals.io.clone());
            let attempt = Box::new(trames_linux::WaitInput::new(number, a, p.poll_deadline))
                .resume_joined(
                    &source,
                    &mut p.linux,
                    &mut p.memory,
                    pid,
                    &Arc::downgrade(&self.byte_target),
                );
            p.signals.finish_io();
            match attempt {
                trames_linux::IoAttempt::Complete(result) => return result.map(Some),
                trames_linux::IoAttempt::Blocked(wait) => {
                    p.retained_file = wait.file_pending();
                    p.file_entry = Some((p.cpu.program_counter(), number, a));
                    p.byte_wait = Some(wait);
                    return Ok(None);
                }
                trames_linux::IoAttempt::WaitCheckpoint(wait) => {
                    p.retained_poll = Some(wait);
                }
                trames_linux::IoAttempt::FileCheckpoint(file) => {
                    p.file_checkpoint = Some(file);
                    p.file_entry = Some((p.cpu.program_counter(), number, a));
                    return Ok(None);
                }
                trames_linux::IoAttempt::HostError(error) => {
                    self.backend_error = Some(error.to_string());
                    return Err(Errno(5));
                }
                _ => unreachable!("original poll input"),
            }
        }
        let wait = if let Some(retained) = p.retained_poll.take() {
            retained
        } else {
            Arc::new(
                trames_linux::RetainedWait::prepare_joined(
                    &p.linux.vfs,
                    &p.memory,
                    number,
                    a,
                    p.poll_deadline,
                )
                .expect("owner event resource admitted")?,
            )
        };
        let pending = p.pending_bits();
        let result = wait.check_owned(&mut p.memory, &p.linux.vfs, pending, |kind, events| {
            Ok(if *kind == FdKind::Stdin {
                Some((
                    if io.stdin_ready().map_err(|_| Errno(5))? {
                        events & 1
                    } else {
                        0
                    },
                    [0; 2],
                ))
            } else {
                None
            })
        });
        if self.park_poll_output(pid, p, &wait) {
            return Ok(None);
        }
        if result == Err(Errno(11)) {
            if let Some(mask) = wait.outer_mask() {
                if p.signals.wait_mask.is_none() {
                    p.signals.wait_mask = Some(p.signals.mask);
                }
                p.signals.set_mask(mask & !UNBLOCKABLE);
            }
            p.poll_deadline = wait.deadline;
            p.retained_poll = Some(wait);
            Ok(None)
        } else {
            let result = wait.finish(&mut p.memory, result);
            if wait.native_mask() {
                p.signals.finish_io();
            }
            if self.park_poll_output(pid, p, &wait) {
                return Ok(None);
            }
            if result != Err(Errno(4)) {
                if let Some(mask) = p.signals.wait_mask.take() {
                    p.signals.set_mask(mask);
                }
            }
            p.poll_deadline = None;
            result.map(Some)
        }
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn park_poll_output(
        &mut self,
        pid: u32,
        p: &mut Process<C>,
        call: &Arc<trames_linux::RetainedWait>,
    ) -> bool {
        if call.native_mask() {
            p.signals.finish_io();
        }
        let Some(wait) = trames_linux::DirectSyscalls::default().interrupted_page(
            None,
            None,
            Some(call),
            call.number,
            call.args,
            pid,
            &Arc::downgrade(&self.byte_target),
        ) else {
            return false;
        };
        if let Some(mask) = call.outer_mask() {
            if p.signals.wait_mask.is_none() {
                p.signals.wait_mask = Some(p.signals.mask);
            }
            p.signals.set_mask(mask & !UNBLOCKABLE);
        }
        p.poll_deadline = None;
        p.retained_poll = Some(call.clone());
        p.retained_file = wait.file_pending();
        p.file_entry = Some((p.cpu.program_counter(), call.number, call.args));
        p.byte_wait = Some(wait);
        true
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn terminal_call(
        &mut self,
        pid: u32,
        p: &mut Process<C>,
        number: u32,
        a: [u64; 6],
        io: &mut impl GuestOutput,
    ) -> Result<Option<u64>, Errno> {
        if p.retained_byte
            .as_ref()
            .and_then(|file| file.pty_endpoint())
            .is_some()
            || p.byte_wait.is_some()
            || p.linux.vfs.pty(a[0] as u32)?.is_some()
        {
            // Bootstrap/test callers bind the same original resources. Live
            // worker calls already carry this authority and never enter here.
            self.publish_io_tasks(Some((pid, p)));
            let direct = trames_linux::DirectSyscalls::new(p.linux.vfs.direct_descriptors())
                .with_membership(p.linux.vfs.shared_files())
                .with_resources(p.linux.vfs.descriptor_factory())
                .with_terminal_task(p.linux.vfs.terminal_task());
            let attempt = if let Some(wait) = p.byte_wait.take() {
                direct.resume_owned_byte(wait, &mut p.memory)
            } else {
                direct
                    .start_owned_byte(
                        p.retained_byte.take(),
                        number,
                        a,
                        &mut p.memory,
                        pid,
                        &Arc::downgrade(&self.byte_target),
                    )
                    .expect("original PTY operation")
            };
            return match attempt {
                trames_linux::IoAttempt::HostError(error) => {
                    self.backend_error
                        .get_or_insert_with(|| format!("host event backend: {error}"));
                    Ok(None)
                }
                trames_linux::IoAttempt::Complete(result) => result.map(Some),
                trames_linux::IoAttempt::Blocked(wait) => {
                    p.byte_wait = Some(wait);
                    Ok(None)
                }
                _ => unreachable!("original PTY control/bytes never need an owner checkpoint"),
            };
        }
        let _ = io;
        Err(Errno(
            if p.linux.vfs.flags(a[0] as u32)? & trames_vfs::O_PATH != 0 {
                9
            } else {
                25
            },
        ))
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn pump_guest_ptys(&mut self) {
        let pairs = self
            .processes
            .values()
            .next()
            .map(|p| p.linux.vfs.live_ptys())
            .unwrap_or_default();
        for pair in pairs.into_iter().filter(|pair| !pair.has_signal_route()) {
            pair.flush_echo();
            if pair
                .host_resize_pending
                .swap(false, std::sync::atomic::Ordering::Relaxed)
            {
                pair.host_signals
                    .fetch_or(1 << 27, std::sync::atomic::Ordering::Relaxed);
            }
            let signals = pair
                .host_signals
                .swap(0, std::sync::atomic::Ordering::Relaxed);
            if signals != 0 {
                let tty = pair.terminal.borrow();
                for (pid, mut process) in self.processes.iter_mut() {
                    if tty.session != 0
                        && process.session() == tty.session
                        && process.group() == tty.foreground
                    {
                        for sig in 1..=64 {
                            if signals & (1 << (sig - 1)) != 0 {
                                Self::queue_one(pid, &mut process, sig, 0);
                            }
                        }
                    }
                }
            }
            if pair.master_alive.load(std::sync::atomic::Ordering::Relaxed)
                || pair
                    .hangup_notified
                    .swap(true, std::sync::atomic::Ordering::Relaxed)
            {
                continue;
            }
            let mut tty = pair.terminal.borrow_mut();
            let (session, group) = (tty.session, tty.foreground);
            tty.flush_input();
            tty.eof = true;
            tty.session = 0;
            tty.foreground = 0;
            drop(tty);
            for (pid, mut process) in self.processes.iter_mut() {
                if process.linux.vfs.controlling_terminal() == Some(pair.id) {
                    process
                        .linux
                        .vfs
                        .set_controlling_terminal(None)
                        .expect("detach");
                }
                if session != 0
                    && process.session() == session
                    && (pid == session || process.group() == group)
                {
                    Self::queue_one(pid, &mut process, 1, 0);
                    Self::queue_one(pid, &mut process, 18, 0);
                }
            }
        }
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn finish_slice(
        &mut self,
        id: u32,
        p: &mut Process<C>,
        outcome: SliceOutcome,
        io: &mut impl GuestOutput,
        account: bool,
    ) -> bool {
        let mut immediate_return = false;
        match outcome {
            SliceOutcome::Fault(e) => {
                if p.linux.trace {
                    eprintln!("trames pid {id}: {e}");
                }
                if account {
                    self.instructions += p.cpu.fault_retired();
                }
                self.synchronous_fault(id, p, &e);
            }
            SliceOutcome::Yield { instructions } => {
                if account {
                    self.instructions += instructions
                }
            }
            SliceOutcome::NativeCall {
                instructions,
                pc,
                module,
                function,
            } => {
                p.cpu.clear_exclusive();
                if account {
                    self.instructions += instructions
                };
                let began = Instant::now();
                p.signals.io.proc_view.begin_accounting(began, p.last_cpu);
                let a = [
                    crate::profile::argument(&p.cpu, 0),
                    crate::profile::argument(&p.cpu, 1),
                    crate::profile::argument(&p.cpu, 2),
                ];
                // Views can defer before effects when code changes during
                // validation or backing writes need coordinator authority. A
                // joined coordinator revalidates with a bounded retry.
                let mut result = self.native_call(p, pc, module, function, a);
                for _ in 0..2 {
                    if !matches!(result, Err(trames_accel::native::Error::Checkpoint)) {
                        break;
                    }
                    result = self.native_call(p, pc, module, function, a);
                }
                match result {
                    Ok(Some(value)) => {
                        p.cpu.set_syscall_result(value.value);
                        crate::profile::restore_argument(&mut p.cpu, 1, u64::from(value.fallback));
                        p.cpu.set_pc(pc + 4);
                        self.instructions += 1;
                        immediate_return = true;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        use trames_accel::native::Error;
                        let fault = match error {
                            Error::Memory(error) => trames_engine::CpuFault::Memory { pc, error },
                            Error::InvalidEntry | Error::Checkpoint => {
                                p.linux.vfs.log(4, &format!("pid={id} NativeCall rejected module={module:#x} function={function} pc={pc:#x} comm={:?}", String::from_utf8_lossy(&p.linux.command_name.get())));
                                trames_engine::CpuFault::Trap {
                                    pc,
                                    instruction: trames_accel::native::INSTRUCTION,
                                    signal: 4,
                                    code: 1,
                                }
                            }
                        };
                        self.synchronous_fault(id, p, &fault);
                    }
                }
                let elapsed = began.elapsed();
                p.cpu_time += elapsed;
                self.cpu_total += elapsed;
                self.per_cpu[p.last_cpu] += elapsed;
                p.signals.io.finish_accounting(began, elapsed, p.last_cpu);
            }
            SliceOutcome::Syscall { instructions } => {
                p.cpu.clear_exclusive();
                if account {
                    self.instructions += instructions
                };
                let number = crate::profile::number(&p.cpu);
                let a = args(&p.cpu);
                let return_pc = p.cpu.program_counter();
                self.call(id, p, number, a, io);
                // Queries and shared timer controls have no task/FD/mapping
                // publication effects. Keep the serial quantum just as workers keep theirs, rather than scan
                // every blocked task after each TimeStamp/getpid query. The
                // normal time/instruction/return bounds still poll control and
                // timers; a delivered/pending signal must return to the kernel.
                immediate_return = (matches!(number, 113 | 114 | 168 | 172..=178)
                    || trames_kernel::timers::timer_call(number))
                    && matches!(p.state, State::Ready)
                    && p.cpu.program_counter() == return_pc
                    && p.pending_bits() & (!p.signals.mask | UNBLOCKABLE) == 0;
            }
        }
        immediate_return
    }
    fn prepare_parallel_views(
        &mut self,
        chosen: &[(u32, usize)],
    ) -> Option<Vec<(u32, usize, Box<trames_memory::parallel::View>)>> {
        self.prepare_views(chosen, false)
    }
    fn prepare_views(
        &mut self,
        chosen: &[(u32, usize)],
        reuse_retained: bool,
    ) -> Option<Vec<(u32, usize, Box<trames_memory::parallel::View>)>> {
        dispatch::prepare_views(
            &self.processes.directory(),
            &mut self.parallel_memory,
            chosen,
            reuse_retained,
            &mut self.backend_error,
        )
    }
    fn admit_private_views(
        &mut self,
        views: &mut [(u32, usize, Box<trames_memory::parallel::View>)],
    ) {
        // Count actual Memory roots, including blocked/zombie processes. vm_id
        // alone cannot detect a retired handle or an alias in a host callback.
        let mut spaces = BTreeMap::<u64, (usize, usize, bool)>::new();
        for p in self.processes.values() {
            let (identity, owners) = p.memory.coordinator_ownership();
            let counts = spaces.entry(identity).or_insert((0, owners, true));
            counts.0 += 1;
            counts.1 = owners;
            counts.2 &= p.cpu.shared_raw_memory();
        }
        let mut groups = BTreeMap::<u64, Vec<&mut trames_memory::parallel::View>>::new();
        for (id, _, view) in views {
            let (identity, _) = self.processes.read(id).memory.coordinator_ownership();
            groups.entry(identity).or_default().push(view.as_mut());
        }
        for (identity, mut group) in groups {
            let (local, owners, raw) = spaces[&identity];
            if local != owners {
                continue;
            }
            // SAFETY: all Views have been prepared before dispatch, this group
            // contains every chosen CPU of this VM and every coordinate handle
            // belongs to this Kernel. All runnable/parked cohort Views are
            // prepared here; moving their owned Box does not clone a View.
            // Maps/signals and coordinate byte access wait for the whole cohort
            // to stop and release its Views. Worker futex reads use their own
            // View and queue synchronization, never coordinate bytes. Services take
            // this very View while its CPU is parked, never another byte owner;
            // async disk jobs use host buffers only. Admission requires matching
            // snapshots and no external View in any generation. Raw-capable CPUs use the admitted initialized anonymous RAM cohort;
            // custom, backed, monitored and retained fork storage keep their
            // original access protocol. CPU rollback selects legacy admission.
            if unsafe {
                if raw {
                    trames_memory::parallel::View::try_shared_raw_epoch(&mut group)
                } else {
                    trames_memory::parallel::View::try_private_epoch(&mut group)
                }
            } {
                if group.len() == 1 {
                    self.parallel_memory.metrics.exclusive_private_views += 1;
                } else {
                    self.parallel_memory.metrics.readonly_private_views += group.len() as u64;
                }
            }
        }
    }
    fn parallel_candidate(&self, host_events: bool) -> bool {
        if self.processes.iter().any(|(id, p)| {
            !p.frozen(id)
                && matches!(
                    p.state,
                    State::Policy(_) | State::Barrier(_) | State::Page(_) | State::Delivery(_)
                )
        }) {
            return true;
        }
        if self
            .processes
            .iter()
            .any(|(id, p)| !p.frozen(id) && p.linux.worker_uring_pending(&p.memory, id))
        {
            let runnable = self
                .processes
                .iter()
                .any(|(id, p)| !p.frozen(id) && (p.runnable() || p.worker_gpu_candidate()));
            if runnable
                || self
                    .processes
                    .iter()
                    .any(|(id, p)| !p.frozen(id) && p.linux.worker_uring_event(&p.memory, id))
            {
                return true;
            }
        }
        let mut active = self
            .processes
            .iter()
            .filter(|(id, p)| (p.runnable() || p.worker_gpu_candidate()) && !p.frozen(*id));
        let Some((id, first)) = active.next() else {
            // Interactive transports can wake retained I/O while every CPU is
            // parked. The solo-CPU admission branch below remains unchanged.
            if (host_events
                || self.processes.values().any(|p| p.retained_file.is_some())
                || self
                    .processes
                    .get(&1)
                    .is_some_and(|p| p.linux.vfs.has_native_services()))
                && self
                    .processes
                    .iter()
                    .filter(|(id, p)| !p.frozen(*id) && p.worker_io_candidate(*id))
                    .take(2)
                    .count()
                    == 2
            {
                return true;
            }
            // A retained socket/ring with an actual event source or deadline and a
            // related peer can retain event-driven execution with every CPU
            // asleep. Unrelated terminals/timers do not change the solo gate.
            return self.processes.iter().any(|(id, p)| {
                if p.frozen(id) || !p.worker_io_candidate(id) || !p.worker_event_wait(id) {
                    return false;
                }
                let fds = p.linux.vfs.direct_descriptors();
                let network = p.linux.vfs.direct_network();
                self.processes.iter().any(|(other, q)| {
                    other != id
                        && !q.frozen(other)
                        && q.worker_io_candidate(other)
                        && (fds.shares_resources(&q.linux.vfs.direct_descriptors())
                            || q.shares_wait_resources(&fds)
                            || network.shares_resources(&q.linux.vfs.direct_network()))
                })
            });
        };
        if first.worker_gpu_candidate() || active.next().is_some() {
            return true;
        }
        // A sleeping init pipe/idle terminal is not runnable CPU work. Keep
        // solo computation on Memory's direct MMU path unless a related task
        // can actually benefit from worker handoff. This only selects an
        // execution strategy: unmatched waits still use the ordinary kernel.
        let fds = first.linux.vfs.direct_descriptors();
        let network = first.linux.vfs.direct_network();
        self.processes.iter().any(|(other, p)| {
            other != id
                && !p.frozen(other)
                && (p.stopped()
                    || matches!(&p.state, State::Completion(release)
                        if first.vfork.as_ref().is_some_and(|producer| Arc::ptr_eq(producer, release)))
                    || matches!(p.state, State::Blocked(95 | 260, _) | State::PidfdWait(_) | State::Child(_))
                        && first.family.parent() == p.tgid
                    || matches!(p.state, State::Futex { .. }) && p.vm_id == first.vm_id
                    || matches!(p.state, State::Sigwait { .. } | State::Signal(_) | State::Suspend(_))
                    || p.worker_io_candidate(other)
                        && (p
                            .flock_wait
                            .as_ref()
                            .is_some_and(|(r, _)| first.linux.vfs.shares_flock(r))
                            || p.record_wait.as_ref().is_some_and(|wait|first.linux.vfs.shares_record_wait(wait))
                            || matches!(p.state, State::Blocked(116, _))
                                && first.linux.vfs.can_write_kernel_log_for(&p.linux.vfs)
                            || fds.shares_resources(&p.linux.vfs.direct_descriptors())
                            || p.shares_wait_resources(&fds)
                            || network.shares_resources(&p.linux.vfs.direct_network())))
        })
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn parallel_round(
        &mut self,
        io: &mut impl GuestOutput,
        limit: u64,
    ) -> Result<bool, RuntimeError> {
        self.parallel_epoch(io, limit, false)
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn parallel_epoch(
        &mut self,
        io: &mut impl GuestOutput,
        limit: u64,
        persistent: bool,
    ) -> Result<bool, RuntimeError> {
        self.execution_epoch(io, limit, persistent, ExecutionMode::Bounded)
    }
    fn execution_epoch(
        &mut self,
        io: &mut impl GuestOutput,
        limit: u64,
        persistent: bool,
        mode: ExecutionMode,
    ) -> Result<bool, RuntimeError> {
        let terminal = mode == ExecutionMode::Source;
        let exited = self.processes.get(&1).and_then(|root| match root.state {
            State::Zombie(status)
                if !self
                    .processes
                    .values()
                    .any(|p| p.tgid == 1 && !matches!(p.state, State::Zombie(_))) =>
            {
                Some(status)
            }
            _ => None,
        });
        if let Some(status) = exited {
            if !terminal {
                return Ok(false);
            }
            // A root already retired before admission still uses the existing
            // source completion executor. The host receives only its result.
            let control = Arc::new(crate::workers::Control::with_budget(u64::MAX, true));
            let epoch =
                crate::run_queue::Epoch::with_events(control.clone(), self.workers.events(), true);
            epoch.bind_session(true);
            epoch.bind_lifecycle(lifecycle::Lifecycle::capture(self));
            control.close(crate::execution_control::End::Exited);
            self.workers
                .ensure(0)
                .map_err(|_| RuntimeError::Arguments("cannot start source completion executor"))?;
            self.workers
                .finish_closed(epoch.clone())
                .map_err(|_| RuntimeError::Arguments("source completion executor failed"))?;
            if let Some(error) = epoch.collect_closed(self) {
                return Err(error);
            }
            self.source_completed = true;
            self.completed = Some(Exit {
                code: if status & 127 == 0 {
                    (status >> 8) as u8
                } else {
                    128 + (status & 127) as u8
                },
                instructions: self.instructions,
            });
            self.parallel_rounds += 1;
            return Ok(true);
        }
        if !terminal && (self.cpu_count < 2 || !self.parallel_candidate(io.waits_for_host())) {
            return Ok(false);
        }
        // Standalone embeddings join the same original statistics/resource
        // directory before admission. Keep any custom VFS provider intact.
        if self.proc_source.is_none() {
            self.proc_source = self
                .processes
                .get(&1)
                .map(|root| self.make_proc_source(root.signals.io_directory.clone(), None));
        }
        let console = io.source_console();
        for p in self.processes.values() {
            p.linux.vfs.bind_console(console.clone());
        }
        // Product admission captures original actors before any CPU starts.
        // Standalone compatibility fixtures retain their old bounded contract.
        #[cfg(all(test, trames_interpreter_conformance))]
        if !terminal {
            // Mapping/signal effects precede dispatch. Ready services may take a
            // parked CPU's own View; mapping mutation waits for every CPU to return.
            let ids: Vec<_> = self.processes.keys().collect();
            for id in ids {
                let Some(mut p) = self.processes.checkout(&id) else {
                    continue;
                };
                if !matches!(p.state, State::Zombie(_))
                    && !p.frozen(id)
                    && self.admit_owner_layouts(id, &mut p)?
                {
                    if !p.worker_gpu_candidate() {
                        self.resume_gpu(id, &mut p);
                    }
                    let local_ring = p.worker_io_candidate(id)
                        && match p.state {
                            State::Blocked(426, _) => true,
                            State::Blocked(number @ (22 | 72 | 73 | 441), args) => {
                                trames_linux::UringEpoch::poll_rings(
                                    &p.linux.vfs,
                                    number,
                                    args,
                                    &p.memory,
                                    id,
                                )
                                .is_some()
                            }
                            _ => false,
                        };
                    if !local_ring && !p.linux.worker_uring_pending(&p.memory, id) {
                        {
                            let task = &mut *p;
                            task.linux.progress_uring(&mut task.memory, id)
                        };
                    }
                    if !matches!(p.state, State::Policy(_) | State::Barrier(_)) {
                        self.resume_event(&mut p);
                    }
                    if self.deliver(id, &mut p).is_err() {
                        self.exit(id, &mut p, 11);
                    }
                    // call/control/deliver publish resource changes immediately.
                    p.publish_stop_hold(id);
                    match p.state.clone() {
                        State::Blocked(..) if p.stopped() && !p.stop_held() => {}
                        State::Blocked(..)
                            if p.worker_io_candidate(id)
                                || matches!(
                                    p.state,
                                    State::Blocked(95 | 260, _)
                                        | State::PidfdWait(_)
                                        | State::Child(_)
                                ) =>
                        {
                            // The worker owns the retry; do not perform byte I/O in
                            // the coordinator before preparing its execution View.
                        }
                        State::Blocked(number, a) => self.call(id, &mut p, number, a, io),
                        State::ClockSleep(ref wait) if wait.ready() => {
                            p.state = State::Ready;
                            p.cpu.set_syscall_result(0);
                            p.trace.record(0);
                        }
                        State::Sleep(deadline, _) if Instant::now() >= deadline => {
                            p.state = State::Ready;
                            p.cpu.set_syscall_result(0);
                            p.trace.record(0);
                        }
                        _ => {}
                    }
                }
                let actual = p.rekey.take().unwrap_or(id);
                if !p.auto_reap || actual == 1 {
                    self.processes.insert(actual, p);
                }
            }
        }
        let mut ready: Vec<_> = self
            .processes
            .iter()
            .filter(|(id, p)| (p.runnable() || p.worker_gpu_candidate()) && !p.frozen(*id))
            .map(|(id, _)| id)
            .collect();
        let rotate = ready.partition_point(|id| *id <= self.next_parallel_pid);
        ready.rotate_left(rotate);
        // Freeze a complete execution cohort before launch. Retained blocked
        // Views may move to a worker on wake, but are never cloned mid-epoch.
        let vms: std::collections::BTreeSet<_> = ready
            .iter()
            .map(|id| self.processes.read(id).vm_id)
            .collect();
        let mut members: Vec<_> = ready.iter().map(|&id| (id, 0)).collect();
        if terminal {
            members = self
                .processes
                .iter()
                .filter_map(|(id, p)| (!matches!(p.state, State::Zombie(_))).then_some((id, 0)))
                .collect();
        } else {
            members.extend(self.processes.iter().filter_map(|(id, p)| {
                if p.frozen(id) {
                    return None;
                }
                ((p.stopped() && p.control_candidate(id))
                    || (p.linux.worker_uring_pending(&p.memory, id)
                        && !matches!(p.state, State::Ready | State::Zombie(_))
                        && !p.worker_gpu_candidate())
                    || (matches!(p.state, State::Futex { .. })
                        && (terminal || vms.contains(&p.vm_id)))
                    || (matches!(p.state, State::Sleep(..) | State::ClockSleep(_))
                        && (terminal || vms.contains(&p.vm_id)))
                    || (matches!(
                        p.state,
                        State::Sigwait { .. }
                            | State::Signal(_)
                            | State::Child(_)
                            | State::Suspend(_)
                            | State::Blocked(95 | 260, _)
                            | State::PidfdWait(_)
                            | State::Completion(_)
                            | State::Namespace(_)
                            | State::Policy(_)
                            | State::Barrier(_)
                            | State::Page(_)
                            | State::Delivery(_)
                    ))
                    || p.worker_io_candidate(id))
                .then_some((id, 0))
            }));
        }
        if !terminal
            && members.len() < 2
            && !members.iter().any(|(id, _)| {
                let p = self.processes.read(id);
                p.worker_gpu_candidate()
                    || p.linux.worker_uring_pending(&p.memory, *id)
                    || matches!(p.state, State::Policy(_) | State::Barrier(_))
            })
        {
            return Ok(false);
        }
        let mut chosen = assign_cpus(
            members
                .iter()
                .filter(|(id, _)| {
                    !terminal || {
                        let p = self.processes.read(id);
                        p.runnable()
                            || p.worker_gpu_candidate()
                            || matches!(p.state, State::Blocked(..))
                    }
                })
                .map(|(id, _)| {
                    (
                        *id,
                        self.processes.read(id).signals.io.scheduling.affinity(),
                    )
                }),
            self.cpu_count,
        );
        if terminal && chosen.is_empty() && !members.is_empty() {
            chosen = assign_cpus(
                members.iter().take(1).map(|(id, _)| {
                    (
                        *id,
                        self.processes.read(id).signals.io.scheduling.affinity(),
                    )
                }),
                self.cpu_count,
            );
        }
        if chosen.is_empty() {
            return Ok(false);
        }
        let remaining = limit.saturating_sub(self.instructions);
        if remaining == 0 {
            return if terminal {
                Err(RuntimeError::BudgetExceeded(limit))
            } else {
                Ok(false)
            };
        }
        #[cfg(all(test, trames_interpreter_conformance))]
        let timeout = self.parallel_timeout();
        // Original sleeping actors remain addressable by futexes, deadlines and
        // signals even when no runnable CPU selected their mm. Register their
        // wait metadata now; byte/hardware Views are prepared only on a wake.
        let warm: std::collections::BTreeSet<_> = members.iter().map(|(id, _)| *id).collect();
        let mut dormant: Vec<_> = self
            .processes
            .iter()
            .filter_map(|(id, p)| {
                (!warm.contains(&id)
                    && matches!(
                        p.state,
                        State::Futex { .. } | State::Sleep(..) | State::ClockSleep(_)
                    ))
                .then_some(id)
            })
            .collect();
        let prepare: Vec<_> = members
            .iter()
            .copied()
            .filter(|(id, _)| {
                if !terminal {
                    return true;
                }
                let p = self.processes.read(id);
                !matches!(
                    p.state,
                    State::Futex { .. }
                        | State::Sleep(..)
                        | State::ClockSleep(_)
                        | State::Sigwait { .. }
                        | State::Signal(_)
                        | State::Child(_)
                        | State::Suspend(_)
                        | State::Completion(_)
                        | State::Namespace(_)
                        | State::Policy(_)
                        | State::Barrier(_)
                        | State::Page(_)
                        | State::Delivery(_)
                )
            })
            .collect();
        if terminal {
            dormant.extend(members.iter().filter_map(|(id, _)| {
                (!prepare.iter().any(|(ready, _)| ready == id)).then_some(*id)
            }));
        }
        let began = Instant::now();
        let mut views = self.prepare_parallel_views(&prepare).unwrap_or_default();
        if let Some(error) = self.backend_error.take() {
            return Err(RuntimeError::Backend(error));
        }
        // A busy original mm is admitted as metadata, not run on the host.
        // Its existing release subscription wakes an execution worker to
        // prepare the first byte View under original mm custody.
        let deferred = if views.is_empty() {
            prepare.clone()
        } else {
            Vec::new()
        };
        self.admit_private_views(&mut views);
        self.parallel_memory_time += began.elapsed();
        for &(_, slot) in &chosen {
            self.workers
                .ensure(slot)
                .map_err(|_| RuntimeError::Arguments("cannot start CPU worker"))?;
        }
        let control =
            std::sync::Arc::new(crate::workers::Control::with_budget(remaining, terminal));
        let epoch = crate::run_queue::Epoch::<C>::with_events(
            control.clone(),
            self.workers.events(),
            persistent,
        );
        #[cfg(all(test, trames_interpreter_conformance))]
        if let Some(observer) = &self.execution_epoch_for_test {
            assert!(observer.set(Arc::downgrade(&epoch)).is_ok());
        }
        epoch.bind_session(terminal);
        epoch.bind_host_wait(io.waits_for_host());
        epoch.bind_timers(self.timers.clone());
        self.publish_io_tasks(None);
        epoch.bind_lifecycle(lifecycle::Lifecycle::capture(self));
        let mut file_epoch = trames_vfs::FileEpoch::default();
        let mut uring_epoch = trames_linux::UringEpoch::default();
        let mut network_epoch = trames_vfs::NetworkEpoch::default();
        let began = Instant::now();
        for (id, _, view) in views {
            epoch.add(self.capture_worker(
                id,
                view,
                &control,
                &mut file_epoch,
                &mut uring_epoch,
                &mut network_epoch,
            ));
        }
        for (id, _) in deferred
            .into_iter()
            .chain(dormant.into_iter().map(|id| (id, 0)))
        {
            let memory = self.processes.read(&id).memory.instruction_identity().0;
            let job = self.capture_worker(
                id,
                None,
                &control,
                &mut file_epoch,
                &mut uring_epoch,
                &mut network_epoch,
            );
            epoch.add_dormant(job, memory);
            if !members.iter().any(|&(member, _)| member == id) {
                members.push((id, 0));
            }
        }
        // No cached connection/policy decision survives into guest execution.
        drop(network_epoch);
        #[cfg(all(test, trames_interpreter_conformance))]
        let owned_waiters: std::collections::BTreeSet<_> =
            members.iter().map(|(id, _)| *id).collect();
        epoch.assign(&chosen);
        for &(_, slot) in &chosen {
            self.workers
                .launch(slot, epoch.clone())
                .map_err(|_| RuntimeError::Arguments("CPU worker disconnected"))?;
        }
        self.parallel_dispatch_time += began.elapsed();
        let mut stopped = 0;
        let mut checkpoint_error;
        #[cfg(all(test, trames_interpreter_conformance))]
        let mut proc_waits: Vec<proc::ProcReadWait<C>> = Vec::new();
        if terminal {
            checkpoint_error = self.wait_source(&epoch, io).err();
        } else {
            #[cfg(all(test, trames_interpreter_conformance))]
            {
                checkpoint_error = None;
                let mut deadline = Instant::now() + timeout;
                proc_waits = std::mem::take(&mut self.proc_owner_waits);
                if let Some(source) = &self.proc_source {
                    let reads = source.take_reads();
                    checkpoint_error = self
                        .activate_proc_reads(Some(&epoch), reads, &mut proc_waits)
                        .err();
                }
                loop {
                    if checkpoint_error.is_some() {
                        break;
                    }
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        if !persistent {
                            break;
                        }
                        match self.cohort_live_control(&epoch, &members, io) {
                            Ok(false) => {
                                deadline =
                                    Instant::now() + self.parallel_timeout_for(Some(&owned_waiters))
                            }
                            result => {
                                checkpoint_error = result.err();
                                break;
                            }
                        }
                        continue;
                    }
                    match self
                        .workers
                        .event_timeout(left)
                        .map_err(|_| RuntimeError::Arguments("CPU worker failed"))?
                    {
                        Some(crate::workers::Event::<C>::EpochStopped(_)) => {
                            stopped += 1;
                            break;
                        }
                        Some(crate::workers::Event::<C>::Done(_)) => {
                            unreachable!("cohort completion")
                        }
                        Some(crate::workers::Event::<C>::Retired) => {
                            let result = (|| {
                                for done in epoch.take_retired() {
                                    self.accept_source_return(done)?;
                                }
                                self.process_exits(Some(&epoch))
                            })();
                            if let Err(error) = result {
                                checkpoint_error = Some(error);
                                break;
                            }
                            if self
                                .processes
                                .get(&1)
                                .is_some_and(|p| p.family.status().is_some())
                            {
                                break;
                            }
                        }
                        Some(crate::workers::Event::<C>::VmReady) => {
                            let mut reads = self
                                .proc_source
                                .as_ref()
                                .map_or_else(Vec::new, |s| s.take_reads());
                            let mut retries = Vec::new();
                            let mut index = 0;
                            while index < proc_waits.len() {
                                if proc_waits[index].signal.ready() {
                                    let wait = proc_waits.swap_remove(index);
                                    if let Some(checkpoint) = wait.checkpoint {
                                        retries.push(checkpoint);
                                    }
                                    if let Some(report) = wait.report {
                                        reads.push(report);
                                    }
                                } else {
                                    index += 1;
                                }
                            }
                            if let Err(error) =
                                self.activate_proc_reads(Some(&epoch), reads, &mut proc_waits)
                            {
                                for checkpoint in retries {
                                    epoch.restore_checkpoint(checkpoint, false);
                                }
                                checkpoint_error = Some(error);
                                break;
                            }
                            while !control.stopped() {
                                let Some(checkpoint) =
                                    retries.pop().or_else(|| epoch.take_checkpoint())
                                else {
                                    break;
                                };
                                match self.vm_checkpoint(&epoch, checkpoint, io, &mut proc_waits) {
                                    Ok(true) => {
                                        members = epoch
                                            .member_ids()
                                            .into_iter()
                                            .map(|pid| (pid, 0))
                                            .collect();
                                        let launch = (|| {
                                            for slot in epoch.additional_slots(
                                                epoch.active_slots(),
                                                self.cpu_count,
                                            ) {
                                                self.workers.ensure(slot).map_err(|_| {
                                                    RuntimeError::Arguments(
                                                        "cannot start CPU worker",
                                                    )
                                                })?;
                                                self.workers.launch(slot, epoch.clone()).map_err(
                                                    |_| {
                                                        RuntimeError::Arguments(
                                                            "CPU worker disconnected",
                                                        )
                                                    },
                                                )?;
                                            }
                                            Ok::<_, RuntimeError>(())
                                        })();
                                        if let Err(error) = launch {
                                            checkpoint_error = Some(error);
                                            epoch.fail();
                                            break;
                                        }
                                    }
                                    result => {
                                        checkpoint_error = result.err();
                                        epoch.fail();
                                        break;
                                    }
                                }
                            }
                            for checkpoint in retries {
                                epoch.restore_checkpoint(checkpoint, false);
                            }
                        }
                        Some(crate::workers::Event::<C>::Idle) => {
                            match self.cohort_live_control(&epoch, &members, io) {
                                Ok(false) => {}
                                result => {
                                    checkpoint_error = result.err();
                                    break;
                                }
                            }
                            if !io.waits_for_host()
                                && !self
                                    .processes
                                    .get(&1)
                                    .is_some_and(|p| p.linux.vfs.has_native_services())
                                && epoch.idle()
                            {
                                if terminal {
                                    epoch.fail_execution(RuntimeError::Deadlock);
                                }
                                break;
                            }
                        }
                        None => {}
                    }
                }
            }
            #[cfg(not(all(test, trames_interpreter_conformance)))]
            unreachable!("bounded execution is an interpreter fixture");
        }
        if checkpoint_error.is_some() {
            epoch.fail();
        }
        if terminal && !control.closing() {
            epoch.fail_execution(RuntimeError::Arguments(
                "execution returned without a source completion",
            ));
        }
        epoch.join();
        let began = Instant::now();
        // Native file work owns its resources and publishes directly to its
        // accepted source. Joining CPU Views never waits for unrelated disk I/O.
        while stopped < epoch.active_slots().count_ones() as usize {
            match self
                .workers
                .event_timeout(Duration::from_secs(1))
                .map_err(|_| RuntimeError::Arguments("CPU worker failed"))?
            {
                Some(crate::workers::Event::<C>::EpochStopped(_)) => stopped += 1,
                Some(crate::workers::Event::<C>::Done(_)) => unreachable!("cohort completion"),
                #[cfg(all(test, trames_interpreter_conformance))]
                Some(
                    crate::workers::Event::<C>::VmReady
                    | crate::workers::Event::<C>::Idle
                    | crate::workers::Event::<C>::Retired,
                ) => {}
                None => {}
            }
        }
        self.parallel_stop_time += began.elapsed();
        #[cfg(all(test, trames_interpreter_conformance))]
        for wait in proc_waits {
            if let Some(report) = wait.report {
                if let Some(source) = &self.proc_source {
                    source.request_read(report);
                }
            }
            if let Some(checkpoint) = wait.checkpoint {
                for job in &checkpoint.jobs {
                    if let Some(source) = &self.proc_source {
                        source.request_read(
                            self.processes.read(&job.work.pid).memory.memory_report(),
                        );
                    }
                }
                epoch.restore_checkpoint(checkpoint, false);
            }
        }
        if epoch.activation_failed() {
            checkpoint_error = Some(RuntimeError::Arguments("cannot start CPU worker"));
        }
        // Source creation can extend membership without a VmReady round trip.
        #[cfg(all(test, trames_interpreter_conformance))]
        {
            members = epoch.member_ids().into_iter().map(|id| (id, 0)).collect();
        }
        if control.closing() {
            // The host waits for a source lifecycle result, never restores a
            // CPU or executes an accepted SVC/native call after session close.
            self.workers
                .finish_closed(epoch.clone())
                .map_err(|_| RuntimeError::Arguments("session completion executor failed"))?;
            self.source_completed = true;
            if let Some(error) = epoch.collect_closed(self) {
                checkpoint_error.get_or_insert(error);
            }
            let _ = uring_epoch.finish();
            self.gpu_peak_pending = self.gpu_peak_pending.max(epoch.gpu_peak_pending());
            file_epoch.finish();
            self.parallel_rounds += 1;
            if let Some(error) = checkpoint_error {
                return Err(error);
            }
            let status = self.processes.get(&1).and_then(|p| p.family.status());
            if let Some(status) =
                status.filter(|_| control.end() == Some(crate::execution_control::End::Exited))
            {
                self.completed = Some(Exit {
                    code: if status & 127 == 0 {
                        (status >> 8) as u8
                    } else {
                        128 + (status & 127) as u8
                    },
                    instructions: self.instructions,
                });
                return Ok(true);
            }
            match control.end() {
                Some(crate::execution_control::End::Budget) => {
                    return Err(RuntimeError::BudgetExceeded(limit))
                }
                Some(crate::execution_control::End::Cancelled) => {
                    return Err(RuntimeError::Cancelled)
                }
                _ => {
                    return Err(RuntimeError::Arguments(
                        "session closed without an exit result",
                    ))
                }
            }
        }
        #[cfg(all(test, trames_interpreter_conformance))]
        {
            assert!(
                !terminal,
                "source execution cannot return guest work to the host"
            );
            if let Some(error) = epoch.collect_lifecycle(self) {
                checkpoint_error = Some(error);
            }
            let completed = epoch.drain();
            let _ = uring_epoch.finish();
            self.gpu_peak_pending = self.gpu_peak_pending.max(epoch.gpu_peak_pending());
            file_epoch.finish();
            if let Some(error) = checkpoint_error {
                if matches!(error, RuntimeError::HostIo(_)) {
                    // Host event failure is terminal for this run. Every actual
                    // CPU has returned and its View has drained; cancel accepted
                    // requests against their original task/mm before returning the
                    // host error. No guest operation is replayed by this cleanup.
                    self.cancel_host_io_requests();
                }
                return Err(error);
            }
            if completed.iter().any(|r| r.outcome.is_none()) {
                for done in completed {
                    let mut task =
                        done.task
                            .as_ref()
                            .map(|task| task.write())
                            .unwrap_or_else(|| {
                                self.processes
                                    .get_mut(&done.pid)
                                    .expect("dispatched process")
                            });
                    task.cpu = done.cpu;
                    task.trace = done.trace;
                }
                return Err(RuntimeError::Arguments("CPU worker panicked"));
            }
            let mut outcomes = Vec::new();
            for done in completed {
                if done.thread_exit.is_some() {
                    self.accept_source_return(done)?;
                } else {
                    let (pid, _, outcome) = self.restore_worker_return(done);
                    outcomes.push((pid, outcome));
                }
            }
            self.process_exits(None)?;
            let began = Instant::now();
            // Source returns committed quiescent mms or retained their real idle
            // dependency. Live wrappers publish the remaining ordinary cohort work.
            let mut committed = std::collections::BTreeSet::new();
            for &(id, _) in &members {
                let Some(mut p) = self.processes.get_mut(&id) else {
                    continue;
                };
                if p.signals.io.live()
                    && !self.exits.waiting(id)
                    && committed.insert(p.memory.coordinator_ownership().0)
                {
                    p.memory.commit_parallel()?;
                }
            }
            self.parallel_memory_time += began.elapsed();
            outcomes.retain(|(pid, _)| self.processes.read(pid).signals.io.live());
            self.parallel_rounds += 1;
            self.next_parallel_pid = chosen.last().expect("cohort task").0;
            // Successful worker wakes are already committed. Publish readiness
            // before any returned syscall (requeue/exit/signal) can change tasks.
            self.resume_futex_ready();
            // Source waits already retired PID visibility. Drop their completed
            // owner projections before any returned PID query can inspect them.
            self.reap_waited();
            outcomes.sort_by_key(|v| v.0);
            for (id, _) in &outcomes {
                if let State::Gpu {
                    retired: true,
                    instructions,
                    ..
                } = &mut self.processes.get_mut(id).unwrap().state
                {
                    *instructions = self.instructions;
                }
            }
            for (id, outcome) in outcomes {
                let Some(mut p) = self.processes.checkout(&id) else {
                    continue;
                };
                // A preceding exit_group/exec may have killed this returned peer.
                if !matches!(p.state, State::Zombie(_)) {
                    // KILL queued by a preceding cgroup.kill cannot permit an
                    // uncommitted fork to create a survivor outside its snapshot.
                    if p.pending_bits() & (1 << 8) != 0 {
                        let _ = self.deliver(id, &mut p);
                    } else {
                        self.finish_slice(id, &mut p, outcome, io, false);
                    }
                }
                let actual = p.rekey.take().unwrap_or(id);
                if !p.auto_reap || actual == 1 {
                    self.processes.insert(actual, p);
                }
            }
            self.processes
                .retain(|&pid, p| pid == 1 || !p.auto_reap || self.exits.waiting(pid));
            Ok(true)
        }
        #[cfg(not(all(test, trames_interpreter_conformance)))]
        unreachable!("source execution cannot return guest work to the host");
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn cancel_host_io_requests(&self) {
        for (id, task) in self.processes.iter() {
            if let Some(actor) = task.linux.uring_actor_root().get() {
                actor.cancel_task(task.memory.instruction_identity().0, id);
            }
        }
    }
    fn log_worker_diagnostics(p: &Process<C>, done: &crate::workers::Done<C>) {
        if let Some(fault) = &done.fatal_fault {
            p.linux.vfs.log(
                4,
                &format!(
                    "pid={} tgid={} {fault} comm={:?}",
                    done.pid,
                    p.tgid,
                    String::from_utf8_lossy(&p.linux.command_name.get())
                ),
            );
            if p.linux.trace {
                eprintln!("trames pid {}: {fault}", done.pid);
            }
            if done.pid == 1 {
                eprintln!("trames: {fault}");
            }
        }
        if let Some((pc, module, function)) = done.rejected_native {
            p.linux.vfs.log(4,&format!("pid={} NativeCall rejected module={module:#x} function={function} pc={pc:#x} comm={:?}",done.pid,String::from_utf8_lossy(&p.linux.command_name.get())));
        }
        if let Some((pc, operation, value)) = done.gpu.last_error {
            p.linux.vfs.log(
                4,
                &format!(
                    "pid={} Vulkan op={operation} result={} pc={pc:#x} errors={} comm={:?}",
                    done.pid,
                    value as i64,
                    done.gpu.errors,
                    String::from_utf8_lossy(&p.linux.command_name.get())
                ),
            );
        }
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn restore_worker_return(
        &mut self,
        done: crate::workers::Done<C>,
    ) -> (u32, Option<i32>, SliceOutcome) {
        self.adopt_worker_return(done, true)
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn adopt_worker_return(
        &mut self,
        done: crate::workers::Done<C>,
        joined: bool,
    ) -> (u32, Option<i32>, SliceOutcome) {
        let pid = done.pid;
        let thread_exit = done.thread_exit;
        if joined && self.profile_syscalls && thread_exit.is_none() {
            match &done.outcome {
                Some(SliceOutcome::Syscall { .. }) => {
                    *self
                        .cohort_return_syscalls
                        .entry(crate::profile::number(&done.cpu))
                        .or_default() += 1;
                }
                Some(SliceOutcome::NativeCall {
                    module, function, ..
                }) => {
                    *self
                        .cohort_return_native
                        .entry((*module, *function))
                        .or_default() += 1;
                }
                _ => {}
            }
        }
        let mut custody = done
            .task
            .as_ref()
            .map(|task| task.write())
            .unwrap_or_else(|| self.processes.get_mut(&pid).expect("dispatched process"));
        let published = returns::publish(&mut custody, done, self.instructions);
        drop(custody);
        for group in published.groups {
            self.queue_exit_group(group);
        }
        self.account_worker_stats(published.stats);
        (
            pid,
            thread_exit,
            published.outcome.expect("checked worker completion"),
        )
    }
    fn account_worker_stats(&mut self, stats: crate::run_queue::Stats) {
        self.native.metrics.merge(stats.native);
        self.cpu_total += stats.elapsed;
        for (slot, time) in stats.cpu_times.iter().take(self.cpu_count).enumerate() {
            self.per_cpu[slot] += *time;
        }
        self.decode_lookups += stats.after.lookups - stats.before.lookups;
        self.decode_misses += stats.after.misses - stats.before.misses;
        self.instructions_decoded += stats.after.instructions - stats.before.instructions;
        self.instructions += stats.instructions;
        self.worker_chunks += stats.chunks;
        self.worker_syscalls += stats.syscalls;
        self.worker_direct_syscalls += stats.direct_syscalls;
        self.worker_futex_wakes += stats.futex_wakes;
        self.worker_futex_woken += stats.futex_woken;
        self.worker_futex_requeues += stats.futex_requeues;
        self.serviced_syscalls += stats.serviced_syscalls;
        self.vm_local_syscalls += stats.additive_mmaps + stats.live_mapping_edits;
        self.parallel_memory_time += stats.live_mapping_time;
        self.service_wait += stats.service_wait;
        self.syscalls += stats.syscalls + stats.serviced_syscalls;
        self.syscall_total += stats.syscall_time;
        self.worker_slices += stats.assignments;
        self.context_switches += stats.assignments;
        self.worker_futex_waits += stats.waits;
        self.worker_task_resumes += stats.resumes;
        self.worker_task_yields += stats.yields;
        self.worker_io_waits += stats.io_waits;
        self.worker_service_waits += stats.service_waits;
        self.worker_file_syscalls += stats.file_syscalls;
        self.worker_socket_syscalls += stats.socket_syscalls;
        self.worker_timer_syscalls += stats.timer_syscalls;
        self.worker_poll_syscalls += stats.poll_syscalls;
        self.worker_uring_syscalls += stats.uring_syscalls;
        self.worker_fd_syscalls += stats.fd_syscalls;
        self.worker_gpu_calls += stats.gpu.calls;
        self.worker_gpu_waits += stats.gpu.waits;
        self.gpu_compiles += stats.gpu.compiles;
        self.gpu_wait_time += stats.gpu.wait_time;
        self.gpu_peer_instructions += stats.gpu.peer_instructions;
        self.gpu_transfers.merge(stats.gpu.transfers);
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn parallel_timeout(&self) -> Duration {
        self.parallel_timeout_for(None)
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    fn parallel_timeout_for(
        &self,
        owned_waiters: Option<&std::collections::BTreeSet<u32>>,
    ) -> Duration {
        let now = Instant::now();
        // Bounded host control and affinity fairness even when every guest spins
        // forever. A local instruction poll does not yield to the coordinator.
        let mut timeout = Duration::from_millis(10);
        let worker_vms: std::collections::BTreeSet<_> = self
            .processes
            .iter()
            .filter(|(id, p)| !p.frozen(*id) && (p.runnable() || p.worker_gpu_candidate()))
            .map(|(_, p)| p.vm_id)
            .collect();
        for (id, p) in self.processes.iter() {
            if p.frozen(id) {
                continue;
            }
            // The queue owns these original waits and their changing deadlines.
            // Their cold Process projection can retain an expired old deadline;
            // using it would spin host control instead of collecting its events.
            if owned_waiters.is_some_and(|owned| owned.contains(&id))
                && matches!(
                    p.state,
                    State::Futex { .. }
                        | State::Sleep(..)
                        | State::ClockSleep(_)
                        | State::Sigwait { .. }
                        | State::Signal(_)
                        | State::Child(_)
                )
            {
                continue;
            }
            if matches!(p.state, State::Gpu { .. }) && !p.worker_gpu_candidate() {
                timeout = timeout.min(Duration::from_millis(1));
            }
            // Worker-owned waits schedule their deadlines on the shared run
            // queue. Only owner-side blocked waits need a timerfd scan/cutoff;
            // a runnable process with open timers must not pause every CPU.
            let local_wait = p.worker_io_candidate(id);
            for deadline in [
                (!local_wait).then(|| p.linux.uring_deadline()).flatten(),
                (!local_wait)
                    .then(|| p.uring_wait.as_ref().and_then(|call| call.deadline()))
                    .flatten(),
            ]
            .into_iter()
            .flatten()
            {
                timeout = timeout.min(deadline.saturating_duration_since(now));
            }
            if p.stopped() && !p.stop_held() {
                continue;
            }
            let timerfd = (matches!(p.state, State::Blocked(..)) && !local_wait)
                .then(|| p.linux.vfs.next_timerfd_deadline().filter(|d| *d > now))
                .flatten();
            let poll = (!local_wait && matches!(p.state, State::Blocked(22 | 72 | 73 | 441, _)))
                .then(|| {
                    p.poll_deadline
                        .and_then(|d| p.linux.vfs.monotonic.host_deadline(d))
                })
                .flatten();
            let socket = (!local_wait && matches!(p.state, State::Blocked(..)))
                .then_some(p.socket_deadline)
                .flatten();
            for deadline in [poll, timerfd, socket].into_iter().flatten() {
                timeout = timeout.min(deadline.saturating_duration_since(now));
            }
            if let State::Futex {
                deadline: Some(ref d),
                ..
            } = p.state
            {
                // Same-VM futex waiters are retained by the worker deadline
                // queue. Their owner snapshot can already be expired while a
                // live epoch runs; using it here makes control poll forever.
                if !worker_vms.contains(&p.vm_id) {
                    if let Some(d) = d.host() {
                        timeout = timeout.min(d.saturating_duration_since(now));
                    }
                }
            }
            if let State::Signal(wait) = &p.state {
                if let Some(deadline) = wait.deadline() {
                    timeout = timeout.min(deadline.saturating_duration_since(now));
                }
            }
            if let State::Sigwait {
                deadline: Some(d), ..
            } = p.state
            {
                timeout = timeout.min(d.saturating_duration_since(now));
            }
            if let State::ClockSleep(ref wait) = p.state {
                if let Some(d) = wait.deadline() {
                    timeout = timeout.min(d.saturating_duration_since(now));
                }
            }
            if let State::Sleep(d, _) = p.state {
                let retained = worker_vms.contains(&p.vm_id);
                if !retained {
                    timeout = timeout.min(d.saturating_duration_since(now));
                }
            }
            if !local_wait
                && matches!(p.state, State::Blocked(..))
                && p.linux.vfs.live_sockets() != 0
            {
                timeout = timeout.min(Duration::from_millis(1));
            }
        }
        timeout
    }

    // Bootstrap, actual host events and final output drain only. Guest execution
    // and resource progress belong to source workers; keep that boundary intact.
    fn drive(&mut self, io: &mut impl GuestOutput, limit: u64) -> Result<Exit, RuntimeError> {
        io.bind_host_files(self.workers.file_executor(), self.file_layout_work());
        let mut wait =
            trames_linux::HostWait::new().map_err(|e| RuntimeError::HostIo(Arc::new(e)))?;
        io.bind_host_wake(wait.wake());
        loop {
            wait.begin();
            io.host_interest(&mut wait)
                .map_err(|e| RuntimeError::HostIo(Arc::new(e)))?;
            if let Some(exit) = self.completed.take() {
                io.finish_host();
                loop {
                    if io
                        .flush_output()
                        .map_err(|_| RuntimeError::Arguments("terminal master output failed"))?
                    {
                        return Ok(exit);
                    }
                    wait.wait().map_err(|e| RuntimeError::HostIo(Arc::new(e)))?;
                    wait.begin();
                    io.host_interest(&mut wait)
                        .map_err(|e| RuntimeError::HostIo(Arc::new(e)))?;
                }
            }
            self.host_poll(io)?;
            if io.paused() {
                wait.wait().map_err(|e| RuntimeError::HostIo(Arc::new(e)))?;
                continue;
            }
            self.host_wait = Some(wait);
            let admitted = self.execution_epoch(io, limit, true, ExecutionMode::Source)?;
            wait = self
                .host_wait
                .take()
                .expect("source returns original host wait");
            if !admitted {
                return Err(RuntimeError::Arguments(
                    "original source admission did not create a session",
                ));
            }
        }
    }
}
pub(super) fn run<C: Cpu>(
    runtime: &mut Runtime<C>,
    io: &mut impl GuestOutput,
    limit: u64,
    workers: crate::workers::Pool<C>,
) -> Result<Exit, RuntimeError> {
    runtime.memory_limits.validate()?;
    let host_memory_source = io.host_memory_source();
    let host_memory = if runtime.memory_limits.is_host_managed() {
        Some(host_memory_source.as_ref().ok_or(
            RuntimeError::Configuration("host-managed memory requires a shared host memory source"),
        )?())
    } else {
        None
    };
    runtime
        .memory
        .set_limit(runtime.memory_limits.per_process)?;
    runtime
        .memory
        .set_total_limit(runtime.memory_limits.total)?;
    let pressure_host: Option<trames_memory::PressureSource> =
        runtime.memory_limits.is_host_managed().then(|| {
            let source = host_memory_source
                .as_ref()
                .expect("validated host memory source")
                .clone();
            Arc::new(move || {
                let info = source();
                trames_memory::PressureMemory {
                    total: info.total,
                    free: info.free,
                    available: info.available,
                }
            }) as trames_memory::PressureSource
        });
    let pressure = runtime.memory.memory_pressure(pressure_host);
    runtime.linux.vfs.bind_memory_pressure(pressure.clone());
    io.bind_memory_pressure(pressure);
    let started = runtime.continuation.as_ref().map_or_else(
        || {
            runtime
                .linux
                .vfs
                .wayland_server()
                .map_or_else(Instant::now, |server| server.guest_clock_origin())
        },
        |continuation| continuation.started,
    );
    if !runtime.linux.vfs.monotonic.enabled() {
        runtime.linux.vfs.monotonic = trames_shared::monotonic::Monotonic::session(false, false);
    }
    runtime.linux.vfs.monotonic.epoch(started);
    runtime.linux.set_uring_clock(started);
    super::clock::initialize::<C>(&mut runtime.memory, &mut runtime.linux, started)?;
    let mut linux = std::mem::replace(&mut runtime.linux, Linux::new(0));
    linux.vfs.reset_terminal_task();
    let limits = trames_kernel::limits::Limits::new(&linux.vfs);
    let task_limit = linux.vfs.task_limit_control();
    task_limit.bind_initial(linux.task_limit.max(1));
    let task_capacity = Arc::new(trames_kernel::task::Capacity::with_limit(task_limit));
    let root_presence = Arc::new(
        task_capacity
            .reserve()
            .expect("initial task slot")
            .into_presence(),
    );
    let (pending_cpu, futex2, context_calls, policy, entry) =
        if let Some(continuation) = runtime.continuation.take() {
            let (policy, entry) = continuation.policy.resume_binding(continuation.entry);
            (
                continuation.outcome,
                continuation.futex2,
                continuation.context_calls,
                policy,
                entry,
            )
        } else {
            (
                None,
                None,
                Default::default(),
                seccomp::Seccomp::default(),
                None,
            )
        };
    let mut root = Process::<C> {
        pending_cpu,
        futex2,
        context_calls,
        trace: Default::default(),
        cpu: std::mem::take(&mut runtime.cpu),
        last_cpu: 0,
        memory: std::mem::take(&mut runtime.memory),
        linux,
        family: Arc::default(),
        parentage: Arc::default(),
        initial_group: 1,
        initial_session: 1,
        state: State::Ready,
        signals: Signals {
            presence: root_presence,
            ..Signals::default()
        },
        wait_event: Default::default(),
        children: Default::default(),
        poll_deadline: None,
        socket_deadline: None,
        uring_wait: None,
        retained_file: None,
        retained_aio: None,
        retained_binder: None,
        retained_message: None,
        file_checkpoint: None,
        file_entry: None,
        layout_wait: None,
        flock_wait: None,
        record_wait: None,
        byte_wait: None,
        retained_socket: None,
        retained_byte: None,
        tcp_liveness: None,
        retained_poll: None,
        pending_open: None,
        exec_pending: None,
        auto_reap: false,
        vfork: None,
        tgid: 1,
        started: Instant::now(),
        cpu_time: Duration::ZERO,
        vm_id: 1,
        space: Default::default(),
        #[cfg(all(test, trames_interpreter_conformance))]
        rekey: None,
        membarrier_registered: Arc::new(std::sync::atomic::AtomicU32::new(0)),
        limits,
        oom: Arc::new(trames_vfs::OomTask::default()),
        seccomp: policy,
        seccomp_entry: entry,
    };
    root.signals
        .io
        .scheduling
        .set_affinity((1u64 << runtime.cpu_count.clamp(1, 32)) - 1);
    root.bind_signals();
    let count = runtime.cpu_count.clamp(1, 32);
    let mut kernel = Kernel::<C> {
        host_launches: Default::default(),
        #[cfg(all(test, trames_interpreter_conformance))]
        byte_target: Arc::new(JoinedByteWake(std::thread::current())),
        exits: Default::default(),
        layout_work: Default::default(),
        families: Arc::default(),
        limit_directory: Default::default(),
        memory_limits: runtime.memory_limits,
        cpu_count: count,
        task_capacity,
        workers,
        backend_error: None,
        completed: None,
        source_completed: false,
        futexes: crate::futex::Futexes::with_clock(root.linux.vfs.monotonic.clone()),
        #[cfg(all(test, trames_interpreter_conformance))]
        futex_ready: Vec::new(),
        parallel_memory: trames_memory::parallel::Registry::default(),
        parallel_rounds: 0,
        cohort_return_syscalls: BTreeMap::new(),
        cohort_return_native: BTreeMap::new(),
        vm_checkpoint_groups: 0,
        vm_checkpoint_spaces: 0,
        vm_checkpoint_calls: [0; 10],
        vm_checkpoint_time: [Duration::ZERO; 7],
        vm_checkpoint_wait_bins: [0; 8],
        vm_checkpoint_batch: [0; 3],
        vm_local_syscalls: 0,
        persistent_control_checks: 0,
        worker_slices: 0,
        worker_chunks: 0,
        worker_syscalls: 0,
        worker_direct_syscalls: 0,
        worker_futex_wakes: 0,
        worker_futex_woken: 0,
        worker_futex_requeues: 0,
        worker_futex_waits: 0,
        worker_task_resumes: 0,
        worker_task_yields: 0,
        worker_io_waits: 0,
        worker_service_waits: 0,
        worker_file_syscalls: 0,
        worker_socket_syscalls: 0,
        worker_timer_syscalls: 0,
        worker_poll_syscalls: 0,
        worker_uring_syscalls: 0,
        worker_fd_syscalls: 0,
        worker_gpu_calls: 0,
        worker_gpu_waits: 0,
        service_requests: 0,
        disk_reads: 0,
        peak_disk_reads: 0,
        disk_read_bytes: 0,
        #[cfg(all(test, trames_interpreter_conformance))]
        write_buffer: Vec::new(),
        serviced_syscalls: 0,
        service_wait: Duration::ZERO,
        parallel_memory_time: Duration::ZERO,
        parallel_dispatch_time: Duration::ZERO,
        parallel_stop_time: Duration::ZERO,
        next_parallel_pid: 0,
        per_cpu: vec![Duration::ZERO; count],
        processes: tasks::Table::default(),
        task_ids: Default::default(),
        started,
        instructions: 0,
        boot_time: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
        context_switches: 0,
        decode_lookups: 0,
        instructions_decoded: 0,
        decode_misses: 0,
        cpu_total: Duration::ZERO,
        syscall_total: Duration::ZERO,
        syscalls: 0,
        proc_refreshes: 0,
        proc_source: None,
        guest_shutdown: Default::default(),
        #[cfg(all(test, trames_interpreter_conformance))]
        proc_owner_waits: Vec::new(),
        host_wait: None,
        host_context: None,
        #[cfg(all(test, trames_interpreter_conformance))]
        execution_epoch_for_test: None,
        profile_syscalls: runtime.profile_syscalls,
        idle: Duration::ZERO,
        load: Arc::default(),
        next_resource: Arc::new(std::sync::atomic::AtomicU64::new(2)),
        timers: Arc::new(trames_kernel::timers::Timers::with_clock(
            root.linux.vfs.monotonic.clone(),
        )),
        native: trames_accel::native::Registry::default(),
        gpu_budget: runtime.memory_limits.gpu_budget(),
        gpu_display: runtime.vulkan_display.clone(),
        gpu_compiles: 0,
        gpu_peak_pending: 0,
        gpu_peer_instructions: 0,
        gpu_wait_time: Duration::ZERO,
        gpu_transfers: trames_vulkan::TransferMetrics::default(),
    };
    // Enable all virtual mounts once, including /dev and /sys for programs
    // that never touch /proc. Subsequent full snapshots are demand-driven.
    kernel.refresh_proc(1, &mut root, host_memory);
    kernel.proc_refreshes += 1;
    kernel.install_proc_source(&root, host_memory_source);
    kernel.publish_task(1, &root);
    if let (Some(pair), Some(task)) = (
        root.linux.vfs.embedding_terminal(),
        root.linux.vfs.terminal_task(),
    ) {
        pair.bind_signal_route(task);
    }
    kernel.processes.insert(1, Box::new(root));
    struct HostScope<'a, I: GuestOutput> {
        io: &'a mut I,
        completed: bool,
    }
    impl<I: GuestOutput> Drop for HostScope<'_, I> {
        fn drop(&mut self) {
            if !self.completed {
                self.io.abort_host();
            }
        }
    }
    let result = {
        // Drop this guard before the Kernel/I/O pool on every error/unwind.
        // Native blocking transports can cancel their exact retained operation.
        let mut host = HostScope {
            io,
            completed: false,
        };
        let result = kernel.drive(host.io, limit);
        host.completed = result.is_ok();
        result
    };
    runtime.metrics = super::RuntimeMetrics {
        instructions: kernel.instructions,
        parallel_snapshots: kernel.parallel_memory.metrics,
        cpu_count: kernel.cpu_count,
        parallel_rounds: kernel.parallel_rounds,
        cohort_return_syscalls: kernel.cohort_return_syscalls,
        cohort_return_native: kernel.cohort_return_native,
        vm_checkpoint_groups: kernel.vm_checkpoint_groups,
        vm_checkpoint_spaces: kernel.vm_checkpoint_spaces,
        vm_checkpoint_calls: kernel.vm_checkpoint_calls,
        vm_checkpoint_time: kernel.vm_checkpoint_time,
        vm_checkpoint_wait_bins: kernel.vm_checkpoint_wait_bins,
        vm_checkpoint_batch: kernel.vm_checkpoint_batch,
        vm_local_syscalls: kernel.vm_local_syscalls,
        persistent_control_checks: kernel.persistent_control_checks,
        worker_slices: kernel.worker_slices,
        worker_chunks: kernel.worker_chunks,
        worker_syscalls: kernel.worker_syscalls,
        worker_direct_syscalls: kernel.worker_direct_syscalls,
        worker_futex_wakes: kernel.worker_futex_wakes,
        worker_futex_woken: kernel.worker_futex_woken,
        worker_futex_requeues: kernel.worker_futex_requeues,
        worker_futex_waits: kernel.worker_futex_waits,
        worker_task_resumes: kernel.worker_task_resumes,
        worker_task_yields: kernel.worker_task_yields,
        worker_io_waits: kernel.worker_io_waits,
        worker_service_waits: kernel.worker_service_waits,
        worker_file_syscalls: kernel.worker_file_syscalls,
        worker_socket_syscalls: kernel.worker_socket_syscalls,
        worker_timer_syscalls: kernel.worker_timer_syscalls,
        worker_poll_syscalls: kernel.worker_poll_syscalls,
        worker_uring_syscalls: kernel.worker_uring_syscalls,
        worker_fd_syscalls: kernel.worker_fd_syscalls,
        worker_gpu_calls: kernel.worker_gpu_calls,
        worker_gpu_waits: kernel.worker_gpu_waits,
        service_requests: kernel.service_requests,
        disk_reads: kernel.disk_reads,
        peak_disk_reads: kernel.peak_disk_reads,
        disk_read_bytes: kernel.disk_read_bytes,
        serviced_syscalls: kernel.serviced_syscalls,
        service_wait_time: kernel.service_wait,
        peak_parallel_native_calls: kernel
            .workers
            .peak_native
            .load(std::sync::atomic::Ordering::Relaxed),
        peak_parallel_cpus: kernel
            .workers
            .peak
            .load(std::sync::atomic::Ordering::Relaxed),
        parallel_memory_time: kernel.parallel_memory_time,
        parallel_dispatch_time: kernel.parallel_dispatch_time,
        parallel_stop_time: kernel.parallel_stop_time,
        cpu_time: kernel.cpu_total,
        syscall_time: kernel.syscall_total,
        idle_time: kernel.idle,
        syscalls: kernel.syscalls,
        proc_refreshes: kernel.proc_refreshes,
        context_switches: kernel.context_switches,
        decode_lookups: kernel.decode_lookups,
        instructions_decoded: kernel.instructions_decoded,
        decode_misses: kernel.decode_misses,
        native: kernel.native.metrics,
        gpu_compiles: kernel.gpu_compiles,
        gpu_peak_pending: kernel.gpu_peak_pending,
        gpu_peer_instructions: kernel.gpu_peer_instructions,
        gpu_wait_time: kernel.gpu_wait_time,
        gpu_transfers: kernel.gpu_transfers,
    };
    // Session teardown cancels forked children, including their process locks.
    // Root-thread locks are already released on normal group exit; preserve
    // the root's state when returning a resumable runtime error.
    if !kernel.source_completed {
        for mut p in kernel.processes.values_mut().filter(|p| p.tgid != 1) {
            let task = &mut *p;
            task.linux.vfs.set_lock_owner(task.tgid);
            task.linux.vfs.release_process_locks();
        }
    }
    if let Some(p) = kernel.processes.remove(&1) {
        let p = p.into_inner();
        runtime.cpu = p.cpu;
        runtime.continuation = Some(Continuation {
            started: kernel.started,
            outcome: p.pending_cpu,
            futex2: p.futex2,
            context_calls: p.context_calls,
            policy: p.seccomp,
            entry: p.seccomp_entry,
        });
        runtime.memory = p.memory;
        runtime.linux = p.linux;
    }
    result
}

#[cfg(all(test, trames_interpreter_conformance))]
#[path = "process_completion_tests.rs"]
mod completion_tests;

#[cfg(all(test, trames_interpreter_conformance))]
#[path = "process/tests.rs"]
mod tests;

#[cfg(all(test, trames_interpreter_conformance))]
mod boundary_tests {
    use super::tests::{admitted_process, kernel, process};
    use super::*;
    use crate::PAGE_SIZE;
    use trames_linux::CapturedOutput;
    #[test]
    fn first_touch_quota_failure_kills_the_guest_group_instead_of_segv() {
        let mut p = process();
        let mut k = kernel();
        p.memory.set_total_limit(PAGE_SIZE as usize).unwrap();
        p.memory.write_array(0x1000, [17u8]).unwrap();
        let error = p.memory.write_array(0x2000, [42u8]).unwrap_err();
        assert_eq!(error, trames_memory::MemoryError::Limit);
        p.signals.actions.set_handler(11, 0x4000);
        k.synchronous_fault(
            1,
            &mut p,
            &trames_cpu::CpuFault::Memory { pc: 0x4000, error },
        );
        assert!(matches!(p.state, State::Zombie(9)));
    }
    #[test]
    fn clone_vm_shares_the_full_budget_without_a_temporary_fork_or_mmu_retirement() {
        let mut p = process();
        let mut k = kernel();
        p.memory.write_array(0x1000, [17u8]).unwrap();
        p.memory.set_total_limit(PAGE_SIZE as usize).unwrap();
        assert!(!p.memory.can_fork());
        let before = p.memory.instruction_identity();
        assert_eq!(
            k.syscall(
                1,
                &mut p,
                220,
                [17, 0, 0, 0, 0, 0],
                &mut CapturedOutput::default()
            ),
            Err(Errno(11))
        );
        let result = k
            .syscall(
                1,
                &mut p,
                220,
                [0x10900, 0x8000, 0, 0, 0, 0],
                &mut CapturedOutput::default(),
            )
            .unwrap();
        let id = result.unwrap() as u32;
        let child = &mut *k.processes.get_mut(&id).unwrap();
        child.memory.write_array(0x1000, [42u8]).unwrap();
        assert_eq!(p.memory.read_array::<1>(0x1000), Ok([42]));
        assert_eq!(p.memory.resident_bytes(), PAGE_SIZE as usize);
        assert_eq!(p.memory.instruction_identity(), before);
    }
    #[test]
    fn kill_is_delivered_even_with_an_older_pending_signal_while_stopped() {
        let mut p = process();
        let mut k = kernel();
        Kernel::queue_one(1, &mut p, 19, 0);
        assert!(k.deliver(1, &mut p).unwrap());
        Kernel::queue_one(1, &mut p, 10, 2);
        Kernel::queue_one(1, &mut p, 9, 2);
        k.deliver(1, &mut p).unwrap();
        assert!(matches!(p.state, State::Zombie(9)));
    }
    #[test]
    fn configured_task_capacity_admits_more_than_256_threads_and_reports_the_limit() {
        let mut k = kernel();
        k.task_capacity = Arc::new(trames_kernel::task::Capacity::new(300));
        let mut p = admitted_process(&k);
        let before = p.memory.resident_bytes();
        for _ in 1..300 {
            k.syscall(
                1,
                &mut p,
                220,
                [0x10900, 0x8000, 0, 0, 0, 0],
                &mut CapturedOutput::default(),
            )
            .unwrap();
        }
        assert_eq!(k.processes.len(), 299);
        assert_eq!(p.memory.resident_bytes(), before);
        assert_eq!(
            k.syscall(
                1,
                &mut p,
                220,
                [0x10900, 0x8000, 0, 0, 0, 0],
                &mut CapturedOutput::default()
            ),
            Err(Errno(11))
        );
        k.rlimit(1, &mut p, 163, [6, 0x1000, 0, 0, 0, 0]).unwrap();
        assert_eq!(read_u64(&p.memory, 0x1000).unwrap(), 300);
        k.refresh_proc(1, &mut p, None);
        let fd = p
            .linux
            .vfs
            .open_at(-100, b"/proc/sys/kernel/threads-max", 0, 0)
            .unwrap();
        assert_eq!(p.linux.vfs.read(fd, 64).unwrap(), b"300\n");
        let fd = p.linux.vfs.open_at(-100, b"/proc/1/limits", 0, 0).unwrap();
        let limits = String::from_utf8(p.linux.vfs.read(fd, 4096).unwrap()).unwrap();
        assert!(limits.lines().any(|line| {
            line.starts_with("Max processes")
                && line
                    .split_whitespace()
                    .skip(2)
                    .take(2)
                    .all(|value| value == "300")
        }));
    }
    #[test]
    fn joined_threads_do_not_replace_the_process_wait_events_reap_target() {
        let mut k = kernel();
        let mut root = admitted_process(&k);
        let mut output = CapturedOutput::default();
        k.syscall(1, &mut root, 220, [17, 0, 0, 0, 0, 0], &mut output)
            .unwrap();
        let mut leader = k.processes.remove(&2).unwrap();
        let original = leader.signals.presence.clone();
        for id in 3..=10 {
            k.syscall(2, &mut leader, 220, [0x10f00, 0, 0, 0, 0, 0], &mut output)
                .unwrap();
            let mut thread = k.processes.remove(&id).unwrap();
            k.exit_one(id, &mut thread, 0);
            thread.signals.io.reap_thread_presence();
            assert!(
                original.present(),
                "thread exit preserves process visibility"
            );
            k.processes.insert(id, thread);
        }
        k.exit_one(2, &mut leader, 7 << 8);
        k.processes.insert(2, leader);
        assert!(original.present(), "unreaped leader remains visible");
        let wait = trames_kernel::children::Wait::prepare(1, 260, [2, 0, 0, 0, 0, 0]).unwrap();
        assert_eq!(
            root.children.wait(
                wait,
                root.linux.vfs.pid_namespace(),
                root.group(),
                &mut root.memory
            ),
            Ok(Some(2))
        );
        assert!(
            !original.present(),
            "wait reaps the original leader, even while its body is retained"
        );
        assert!(k.processes.contains_key(&2));
        assert_eq!(
            root.children.wait(
                wait,
                root.linux.vfs.pid_namespace(),
                root.group(),
                &mut root.memory
            ),
            Err(Errno(10))
        );
    }

    #[test]
    fn birth_capacity_rolls_back_failures_and_releases_at_source_wait() {
        let mut k = kernel();
        k.task_capacity = Arc::new(trames_kernel::task::Capacity::new(2));
        let mut parent = admitted_process(&k);
        let mut output = CapturedOutput::default();
        parent.memory.write_array(0x1000, [17u8]).unwrap();
        parent
            .memory
            .set_total_limit(parent.memory.resident_bytes())
            .unwrap();
        for _ in 0..3 {
            assert_eq!(
                k.syscall(1, &mut parent, 220, [17, 0, 0, 0, 0, 0], &mut output),
                Err(Errno(11))
            );
            assert_eq!(k.processes.len(), 0);
            // The root still consumes one slot, failed construction consumes none.
            let available = k.task_capacity.reserve().unwrap();
            assert!(k.task_capacity.reserve().is_none());
            drop(available);
        }
        let id = k
            .syscall(1, &mut parent, 220, [0x111, 0, 0, 0, 0, 0], &mut output)
            .unwrap()
            .unwrap() as u32;
        let mut child = k.processes.remove(&id).unwrap();
        let retained_projection = child.signals.presence.clone();
        k.exit_one(id, &mut child, 0);
        k.processes.insert(id, child);
        assert!(k.task_capacity.reserve().is_none()); // unreaped zombie
        let request =
            trames_kernel::children::Wait::prepare(1, 260, [id as u64, 0, 0, 0, 0, 0]).unwrap();
        assert_eq!(
            parent.children.wait(
                request,
                parent.linux.vfs.pid_namespace(),
                parent.group(),
                &mut parent.memory
            ),
            Ok(Some(id as u64))
        );
        // Original source wait refunds before the owner's Process is removed.
        assert!(k.processes.contains_key(&id));
        assert!(!retained_projection.present());
        let slot = k.task_capacity.reserve().unwrap();
        k.reap_waited();
        drop(retained_projection);
        assert!(k.task_capacity.reserve().is_none()); // never double-refund
        drop(slot);
        assert!(k.task_capacity.reserve().is_some());
    }
    #[test]
    fn failed_host_image_does_not_consume_capacity_or_namespace_init() {
        let mut k = kernel();
        k.task_capacity = Arc::new(trames_kernel::task::Capacity::new(2));
        let mut root = admitted_process(&k);
        k.refresh_proc(1, &mut root, None);
        let master = root.linux.vfs.open_at(-100, b"/dev/ptmx", 2, 0).unwrap();
        let pair = root.linux.vfs.pty(master).unwrap().unwrap().pair.clone();
        pair.locked
            .store(false, std::sync::atomic::Ordering::Relaxed);
        let slave = root.linux.vfs.open_pty_peer(master, 2).unwrap();
        root.linux.vfs.dup3(slave, 0, 0).unwrap();
        {
            let mut terminal = pair.terminal.borrow_mut();
            terminal.session = 9;
            terminal.foreground = 7;
        }
        root.linux
            .vfs
            .import_executable(b"/bad", b"not ELF".to_vec())
            .unwrap();
        root.linux.vfs.unshare_pid().unwrap();
        let namespace = root.linux.vfs.pid_children_namespace().clone();
        k.processes.insert(1, root);
        for _ in 0..3 {
            let request = trames_linux::HostSpawn {
                argv: vec![b"/bad".to_vec()],
                environment: Vec::new(),
                vfs: k.processes.read(&1).linux.vfs.clone(),
                process: Default::default(),
            };
            assert_eq!(k.spawn_host(request), Err(Errno(8)));
            assert_eq!(namespace.global(1), None);
            assert!(k.task_capacity.reserve().is_some());
            let terminal = pair.terminal.borrow();
            assert_eq!((terminal.session, terminal.foreground), (9, 7));
        }
        let mut root = k.processes.remove(&1).unwrap();
        let id = k
            .syscall(
                1,
                &mut root,
                220,
                [17, 0, 0, 0, 0, 0],
                &mut CapturedOutput::default(),
            )
            .unwrap()
            .unwrap() as u32;
        assert_eq!(namespace.global(1), Some(id));
        assert_eq!(namespace.init(), id);
        assert!(k.task_capacity.reserve().is_none());
    }
    #[test]
    fn process_limit_rejects_fork_without_changing_parent_memory() {
        let mut k = kernel();
        k.task_capacity = Arc::new(trames_kernel::task::Capacity::new(8));
        let mut p = admitted_process(&k);
        for id in 2..=8 {
            k.processes.insert(id, admitted_process(&k));
        }
        let before = p.memory.mapped_bytes();
        assert_eq!(
            k.syscall(
                1,
                &mut p,
                220,
                [17, 0, 0, 0, 0, 0],
                &mut CapturedOutput::default()
            ),
            Err(Errno(11))
        );
        assert_eq!(p.memory.mapped_bytes(), before);
    }
    #[test]
    fn clone_user_namespace_publishes_scoped_credentials_and_rejects_shared_fs() {
        let mut p = process();
        let mut k = kernel();
        let mut output = CapturedOutput::default();
        for flags in [
            trames_vfs::CLONE_NEWUSER | 0x200 | 17,
            trames_vfs::CLONE_NEWUSER | 0x10900,
        ] {
            assert_eq!(
                k.syscall(1, &mut p, 220, [flags, 0, 0, 0, 0, 0], &mut output),
                Err(Errno(22))
            );
        }
        let flags = trames_vfs::CLONE_NEWUSER | trames_vfs::CLONE_NEWNET | 17;
        let id = k
            .syscall(1, &mut p, 220, [flags, 0, 0, 0, 0, 0], &mut output)
            .unwrap()
            .unwrap() as u32;
        let child = k.processes.read(&id);
        let c = &child.linux.vfs.credentials;
        assert!(!c.user_namespace.is_initial());
        assert_eq!(c.local_id(false, c.uid), 65534);
        assert!(c.has_local_cap(capabilities::SYS_ADMIN));
        assert!(!c.has_cap(capabilities::SYS_ADMIN));
        assert_eq!(
            child.signals.io.credentials().read().user_namespace,
            c.user_namespace
        );
        assert!(child.linux.vfs.descriptor_factory().can_admin_network());
        assert!(p.linux.vfs.credentials.user_namespace.is_initial());
    }
    #[test]
    fn private_fork_quota_failure_returns_eagain_without_task_birth() {
        let mut p = process();
        let mut k = kernel();
        p.memory = Memory::new(8 * PAGE_SIZE as usize);
        p.memory.set_total_limit(3 * PAGE_SIZE as usize).unwrap();
        p.memory
            .map(0x10000, 4 * PAGE_SIZE, trames_memory::Permissions::RW)
            .unwrap();
        p.memory.write_array(0x10000, [17u8]).unwrap();
        p.memory.write_array(0x11000, [23u8]).unwrap();
        let identity = p.memory.instruction_identity();
        let tasks = k.processes.len();
        let mut output = CapturedOutput::default();
        assert_eq!(
            k.syscall(1, &mut p, 220, [17, 0, 0, 0, 0, 0], &mut output),
            Err(Errno(11))
        );
        assert_eq!(k.processes.len(), tasks);
        assert_eq!(p.memory.instruction_identity(), identity);
        assert_eq!(p.memory.read_array::<1>(0x10000), Ok([17]));
        assert_eq!(p.memory.read_array::<1>(0x11000), Ok([23]));
        // One tentative child page must have been refunded on failure.
        p.memory.write_array(0x12000, [29u8]).unwrap();
        assert_eq!(p.memory.resident_bytes(), 3 * PAGE_SIZE as usize);
    }
    #[test]
    fn failed_exec_preserves_image_and_cloexec_descriptor() {
        let mut p = process();
        p.linux
            .vfs
            .import_executable(b"/bad", b"not ELF".to_vec())
            .unwrap();
        let fd = p.linux.vfs.open_at(-100, b"/bad", 0x80000, 0).unwrap();
        let peer = p.linux.vfs.clone_with_resources(true, true);
        p.memory.write(0x1000, b"/bad\0").unwrap();
        p.memory.write(0x1100, &[0; 8]).unwrap();
        assert_eq!(
            Kernel::exec(
                &mut p,
                [0x1000, 0x1100, 0, 0, 0, 0],
                TOTAL_MAPPED_LIMIT,
                Instant::now()
            ),
            Err(Errno(8))
        );
        assert_eq!(p.cpu.pc, 0x4000);
        assert!(p.linux.vfs.fd_kind(fd).is_ok());
        assert!(p.linux.vfs.shares_context_with(&peer));
        p.linux.vfs.set_umask(0o077);
        assert_eq!(peer.umask(), 0o077);
    }
    #[test]
    fn parked_uring_admission_preserves_idle_mmu_trace_and_fd_authority() {
        let mut k = kernel();
        let mut p = process();
        let (fd, ring) = p.linux.vfs.uring_create(2, 4).unwrap();
        p.state = State::Blocked(426, [fd as u64, 0, 1, 1, 0, 0]);
        p.uring_wait = Some(trames_linux::UringEnter::retained(
            ring.clone(),
            1,
            [fd as u64, 0, 1, 1, 0, 0],
            0,
            None,
        ));
        assert!(p.worker_io_candidate(1));
        p.linux.trace = true;
        assert!(
            p.worker_io_candidate(1),
            "logging preserves the original ring admission"
        );
        p.linux.trace = false;
        p.uring_wait = Some(trames_linux::UringEnter::retained(
            ring.clone(),
            1,
            [fd as u64, 0, 1, 1, 0, 0],
            0,
            Some(Instant::now()),
        ));
        assert!(p.worker_io_candidate(1));
        p.uring_wait = Some(trames_linux::UringEnter::retained(
            ring.clone(),
            1,
            [fd as u64, 0, 1, 1, 0, 0],
            0,
            None,
        ));
        let mut idle = process();
        idle.state = State::Sleep(
            Instant::now() + Duration::from_secs(3600),
            Default::default(),
        );
        k.processes.insert(1, idle);
        k.processes.insert(2, p);
        assert!(!k.parallel_candidate(false));
        k.processes.get_mut(&1).unwrap().state = State::Ready;
        assert!(!k.parallel_candidate(false));
        let p = &mut *k.processes.get_mut(&2).unwrap();
        p.linux.vfs.close(fd).unwrap();
        let (replacement, _) = p.linux.vfs.uring_create(2, 4).unwrap();
        assert_eq!(replacement, fd);
        assert!(p.worker_io_candidate(1));
    }
    #[test]
    fn blocked_uring_ext_arg_retains_deadline_without_reimporting_guest_memory() {
        let mut k = kernel();
        let mut p = process();
        let mut io = trames_linux::CapturedOutput::default();
        let (fd, _ring) = p.linux.vfs.uring_create(2, 4).unwrap();
        p.memory.write(0x1100, &[0; 24]).unwrap();
        p.memory
            .write_array(0x1110, 0x1200u64.to_le_bytes())
            .unwrap();
        p.memory.write_array(0x1200, 3600u64.to_le_bytes()).unwrap();
        p.memory.write_array(0x1208, 0u64.to_le_bytes()).unwrap();
        let args = [fd as u64, 0, 1, 9, 0x1100, 24];
        assert_eq!(k.syscall(1, &mut p, 426, args, &mut io), Ok(None));
        let wait = p.uring_wait.as_mut().unwrap();
        let original_deadline = wait.deadline();
        p.memory.write(0x1100, &[255; 24]).unwrap();
        assert_eq!(k.syscall(1, &mut p, 426, args, &mut io), Ok(None));
        assert_eq!(p.uring_wait.as_ref().unwrap().deadline(), original_deadline);
    }
    #[test]
    fn blocked_uring_enter_retains_original_ring_across_fd_close_and_reuse() {
        let mut k = kernel();
        let mut p = process();
        let mut io = trames_linux::CapturedOutput::default();
        let (fd, ring) = p.linux.vfs.uring_create(2, 4).unwrap();
        let [read, write] = p.linux.vfs.pipe(0).unwrap();
        for (address, offset, len) in [
            (0x10000, 0, ring.ring_bytes),
            (0x20000, 0x10000000, ring.sqe_bytes),
        ] {
            let pages = p
                .linux
                .vfs
                .mapping_pages(fd, offset, len, true, true)
                .unwrap();
            p.memory
                .map_backed(address, pages, true, trames_memory::Permissions::RW, false)
                .unwrap();
        }
        let mut sqe = [0; 64];
        sqe[0] = 22;
        sqe[4..8].copy_from_slice(&read.to_le_bytes());
        sqe[16..24].copy_from_slice(&0x1f00u64.to_le_bytes());
        sqe[24..28].copy_from_slice(&1u32.to_le_bytes());
        p.memory.write(0x20000, &sqe).unwrap();
        p.memory
            .write_array(
                0x10000 + trames_vfs::URING_SQ_ARRAY as u64,
                0u32.to_le_bytes(),
            )
            .unwrap();
        p.memory.write_array(0x10004, 1u32.to_le_bytes()).unwrap();
        let args = [fd as u64, 1, 1, 1, 0, 0];
        assert_eq!(k.syscall(1, &mut p, 426, args, &mut io), Ok(None));
        assert!(p.uring_wait.is_some());
        p.linux.vfs.close(fd).unwrap();
        let replacement = p
            .linux
            .vfs
            .open_at(-100, b"/replacement", 0x42, 0o600)
            .unwrap();
        assert_eq!(replacement, fd);
        assert!(p.linux.vfs.uring(fd).is_err());
        p.linux.vfs.write(write, b"x").unwrap();
        assert_eq!(k.syscall(1, &mut p, 426, args, &mut io), Ok(Some(1)));
        assert!(p.uring_wait.is_none());
        assert_eq!(p.memory.read_array::<1>(0x1f00).unwrap(), *b"x");
        assert_eq!(k.syscall(1, &mut p, 426, args, &mut io), Err(Errno(9)));
    }
    #[test]
    fn terminal_resize_event_is_scoped_to_the_foreground_group() {
        struct Events(Option<TerminalEvent>);
        impl trames_linux::GuestOutput for Events {
            fn source_console(&mut self) -> Arc<dyn trames_vfs::ConsoleIo> {
                Arc::new(
                    trames_vfs::ConsoleCallbacks::new(
                        |_| Err(Errno(11)),
                        |_, bytes| Ok(bytes.len()),
                        |stream, events| {
                            (
                                events
                                    & if stream == trames_vfs::ConsoleStream::Input {
                                        0
                                    } else {
                                        4
                                    },
                                [0; 2],
                            )
                        },
                    )
                    .readiness(Arc::default()),
                )
            }

            fn write(&mut self, _: OutputFd, b: &[u8]) -> std::io::Result<usize> {
                Ok(b.len())
            }
            fn poll_stdin(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::WouldBlock.into())
            }
            fn terminal_event(&mut self) -> Option<TerminalEvent> {
                self.0.take()
            }
        }
        let mut k = kernel();
        let mut root = process();
        root.linux.vfs.enable_terminal().unwrap();
        let pair = root.linux.vfs.embedding_terminal().unwrap();
        k.publish_task(1, &root);
        pair.bind_signal_route(root.linux.vfs.terminal_task().unwrap());
        let mut other = root.fork();
        other.tgid = 2;
        k.processes.insert(1, root);
        other.set_group(2);
        k.processes.insert(2, other);
        k.publish_io_tasks(None);
        let mut events = Events(Some(TerminalEvent::Resize {
            rows: 40,
            columns: 120,
        }));
        let mut adapter = crate::terminal::Adapter::new(
            &mut events,
            Some(pair.clone()),
            k.workers.terminal_executor(),
        );
        adapter.poll_host(&k.processes.read(&1).linux.vfs).unwrap();
        assert_eq!(&pair.terminal.borrow().window[..4], &[40, 0, 120, 0]);
        assert!(k.processes.read(&1).pending_bits() & (1 << 27) != 0);
        assert!(k.processes.read(&2).pending_bits() & (1 << 27) == 0);
    }
}

#[cfg(all(test, trames_interpreter_conformance))]
mod cpu_fault_tests {
    use trames_cpu::Cpu;
    type Kernel = crate::process::Kernel<Cpu>;

    use super::tests::{kernel, process};
    use super::*;
    use trames_cpu::CpuFault;
    use trames_memory::{MemoryError, Permissions};
    #[test]
    fn architectural_exception_keeps_fault_address_and_does_not_require_an_opcode() {
        use trames_execution::{X86_64Abi, X86_64Exception};
        let fault = CpuFault::<X86_64Abi>::Exception(X86_64Exception {
            pc: 0x400003,
            vector: 14,
            error_code: 7,
            address: Some(0x700000),
            signal: 11,
            code: 2,
        });
        let info = fault_info_for(&fault).unwrap();
        assert_eq!((info.signal, info.code, info.address), (11, 2, 0x700000));
        let trap = CpuFault::<X86_64Abi>::Exception(X86_64Exception {
            pc: 0x400003,
            vector: 6,
            error_code: 0,
            address: None,
            signal: 4,
            code: 1,
        });
        assert_eq!(fault_info_for(&trap).unwrap().address, 0x400003);
        assert!(fault_info(&CpuFault::Host("transport".into())).is_none());
    }
    #[test]
    fn synchronous_signal_contains_fault_address_and_resumes_from_edited_context() {
        let mut k = kernel();
        let mut p = process();
        p.signals.actions.set(
            11,
            Action {
                handler: 0x2000,
                flags: 4,
                restorer: 0,
                mask: 0,
            },
        );
        p.cpu.pc = 0x1330;
        p.cpu.set_x(7, 0x123456);
        let fault = CpuFault::Memory {
            pc: 0x1330,
            error: MemoryError::Permission {
                address: 0x3456,
                access: Access::Write,
            },
        };
        Kernel::queue_one(1, &mut p, 11, 2);
        k.synchronous_fault(1, &mut p, &fault);
        assert!(matches!(p.state, State::Ready));
        assert_eq!(p.cpu.x(0), 11);
        assert_eq!(p.cpu.pc, 0x2000);
        let frame = p.cpu.sp();
        assert_eq!(
            p.memory.read_array::<4>(frame + 8).unwrap(),
            2i32.to_le_bytes()
        );
        assert_eq!(p.memory.read_u64(frame + 16).unwrap(), 0x3456);
        assert_eq!(p.memory.read_u64(frame + 304).unwrap(), 0x3456);
        assert_eq!(p.memory.read_u64(frame + 568).unwrap(), 0x1330);
        p.memory
            .write_array(frame + 568, 0x1334u64.to_le_bytes())
            .unwrap();
        Kernel::sigreturn(&mut p).unwrap();
        assert_eq!(p.cpu.pc, 0x1334);
        assert_eq!(p.cpu.x(7), 0x123456);
        assert_eq!(p.signals.frames, 0);
    }
    #[test]
    fn masked_or_ignored_synchronous_faults_terminate_instead_of_looping() {
        for (blocked, handler) in [(false, 1), (true, 0x2000)] {
            let mut k = kernel();
            let mut p = process();
            p.signals.actions.set_handler(5, handler);
            if blocked {
                p.signals.mask |= 1 << 4;
            }
            let fault = CpuFault::Trap {
                pc: 0x1000,
                instruction: 0xd4200020,
                signal: 5,
                code: 1,
            };
            k.synchronous_fault(2, &mut p, &fault);
            assert!(matches!(p.state, State::Zombie(5)));
        }
    }
    #[test]
    fn data_top_byte_tags_work_across_pages_and_fork_copy_on_write() {
        let mut m = Memory::default();
        m.map(0x1000, 8192, Permissions::RW).unwrap();
        let tagged = 0xab00000000001ffc;
        m.write_array(tagged, 12345u64.to_le_bytes()).unwrap();
        assert_eq!(m.read_u64(0x1ffc).unwrap(), 12345);
        let mut child = m.clone();
        child.write_array(tagged, 6789u64.to_le_bytes()).unwrap();
        assert_eq!(m.read_u64(tagged).unwrap(), 12345);
        assert_eq!(child.read_u64(tagged).unwrap(), 6789);
        assert!(
            m.fetch_u32(tagged).is_err(),
            "data tags do not authorize tagged code addresses"
        );
    }
}

#[cfg(all(test, trames_interpreter_conformance))]
#[path = "process_socket_wait.rs"]
mod socket_wait_tests;

#[cfg(all(test, trames_interpreter_conformance))]
#[path = "process_job.rs"]
mod job_tests;

#[cfg(all(test, trames_interpreter_conformance))]
#[path = "process_statistics_tests.rs"]
mod statistics_tests;

#[cfg(all(test, trames_interpreter_conformance))]
#[path = "process_power_tests.rs"]
mod power_tests;

#[cfg(all(test, trames_interpreter_conformance))]
#[path = "process_memory_query_tests.rs"]
mod memory_query_tests;

#[cfg(all(test, trames_interpreter_conformance))]
#[path = "process_mqueue_tests.rs"]
mod mqueue_tests;

#[cfg(all(test, trames_interpreter_conformance))]
#[path = "process_host_io_tests.rs"]
mod host_io_tests;

#[cfg(all(test, trames_interpreter_conformance))]
#[path = "process_uring_authority_tests.rs"]
mod uring_authority_tests;

#[cfg(all(test, trames_interpreter_conformance))]
#[path = "process_dormant_tests.rs"]
mod dormant_tests;

#[cfg(all(test, trames_interpreter_conformance))]
#[path = "process_ioctl_tests.rs"]
mod ioctl_tests;

#[cfg(all(test, trames_interpreter_conformance))]
#[path = "process_prctl_tests.rs"]
mod prctl_tests;

#[cfg(all(test, trames_interpreter_conformance))]
#[path = "process_time_tests.rs"]
mod time_tests;

#[cfg(all(test, trames_interpreter_conformance))]
#[path = "process_published_proc_tests.rs"]
mod published_proc_tests;

#[cfg(all(test, trames_interpreter_conformance))]
#[path = "process_uring_original_tests.rs"]
mod uring_original_tests;

#[cfg(all(test, trames_interpreter_conformance))]
#[path = "process_proc_resources_tests.rs"]
mod proc_resources_tests;

#[cfg(all(test, trames_interpreter_conformance))]
#[path = "process_source_fault_tests.rs"]
mod source_fault_tests;

#[cfg(all(test, trames_interpreter_conformance))]
#[path = "process_fcntl_tests.rs"]
mod fcntl_tests;

#[cfg(all(test, trames_interpreter_conformance))]
#[path = "process_lock_tests.rs"]
mod lock_tests;

#[cfg(all(test, trames_interpreter_conformance))]
#[path = "process_file_advice_tests.rs"]
mod file_advice_tests;
#[cfg(all(test, trames_interpreter_conformance))]
#[path = "process_memfd_tests.rs"]
mod memfd_tests;
#[cfg(all(test, trames_interpreter_conformance))]
#[path = "process_memory_sync_tests.rs"]
mod memory_sync_tests;

#[cfg(all(test, trames_interpreter_conformance))]
#[path = "process_dispatch_tests.rs"]
mod dispatch_tests;

#[cfg(all(test, trames_interpreter_conformance))]
#[path = "process_structural_tests.rs"]
mod structural_tests;
