// SPDX-License-Identifier: GPL-3.0-or-later
//! Resource-generated signals: shared mailboxes, task-local frames and weak PID
//! ownership. Resource callbacks never borrow a CPU or call a coordinator.
use super::*;
use alloc::{collections::BTreeMap, collections::BTreeSet, sync::Arc, sync::Weak};
use core::{
    sync::atomic::AtomicBool, sync::atomic::AtomicU32, sync::atomic::AtomicU64,
    sync::atomic::AtomicU8, sync::atomic::Ordering,
};
use trames_shared::sync::{ControlMutex, ControlRwLock as RwLock};
use trames_vfs::{AsyncOwner, AsyncOwners, IoSignal, PidNamespace};
#[path = "io_guest.rs"]
mod guest;
#[cfg(all(test, not(feature = "guest-amd64")))]
#[path = "mask_tests.rs"]
mod mask_tests;
pub use guest::SendCall;
#[path = "io_fd_control_call.rs"]
mod fd_control;
pub use fd_control::FdControlCall;
#[path = "io_job.rs"]
mod job;
#[path = "io_proc.rs"]
mod proc_views;
#[path = "io_ptrace.rs"]
mod ptrace;
pub use ptrace::ExecPeerExit;
#[path = "io_scheduling.rs"]
mod scheduling;
pub use scheduling::Call as SchedulingCall;
#[path = "io_terminal.rs"]
mod terminal;

pub struct Inbox {
    // Sighand precedes the inbox. When both queues are needed, the
    // thread precedes the process. Wakes follow the quiet insertion.
    queue: Mailbox<trames_vfs::PidReference, ControlMutex<Pending>>,
    namespace: Arc<trames_shared::Published<PidNamespace>>,
    readiness: Arc<trames_vfs::Readiness>,
}
impl Default for Inbox {
    fn default() -> Self {
        Self::with_namespace(Default::default())
    }
}
impl Inbox {
    fn with_namespace(namespace: Arc<trames_shared::Published<PidNamespace>>) -> Self {
        Self {
            queue: Default::default(),
            namespace,
            readiness: Default::default(),
        }
    }
    fn retain_sender(&self, pid: u32) -> Option<trames_vfs::PidReference> {
        self.namespace.get()?.retain(pid)
    }
    fn timer_quiet(&self, sig: u32, info: Info) -> (i32, bool) {
        self.queue
            .timer_quiet(sig, info, |pid| self.retain_sender(pid))
    }
    #[cfg(test)]
    fn timer(&self, sig: u32, info: Info) -> i32 {
        self.timer_with_commit(sig, info, |_| {})
    }
    fn timer_with_commit(&self, sig: u32, info: Info, commit: impl FnOnce(i32)) -> i32 {
        let (overrun, queued) = self.timer_quiet(sig, info);
        commit(overrun);
        if queued {
            self.changed();
        }
        overrun
    }
    pub fn bits(&self) -> u64 {
        self.queue.bits()
    }
    pub fn enqueue(&self, sig: u32, info: Info) -> Result<(), Errno> {
        if self.enqueue_quiet(sig, info)? {
            self.changed();
        }
        Ok(())
    }
    pub(super) fn enqueue_quiet(&self, sig: u32, info: Info) -> Result<bool, Errno> {
        self.queue
            .push_quiet(sig, info, |pid| self.retain_sender(pid))
            .map_err(Errno)
    }
    pub(super) fn replace_fault_quiet(&self, sig: u32, info: Info) {
        self.queue.replace_fault_quiet(sig, info);
    }
    pub fn next(&self, mask: u64) -> Option<u32> {
        self.queue.next(mask)
    }
    pub fn take(&self, sig: u32) -> Option<RetainedInfo> {
        self.queue.take(sig)
    }
    fn resume_observed_quiet(&self, sig: u32, info: RetainedInfo) {
        self.queue.resume_observed_quiet(sig, info);
    }
    fn restore_delivery(&self, sig: u32, info: RetainedInfo) {
        self.queue.restore_quiet(sig, info);
        self.changed();
    }
    pub fn discard(&self, sig: u32) {
        self.queue.discard(sig);
    }
    pub(super) fn changed(&self) {
        self.queue.changed();
        self.readiness.notify_atomic();
    }
    pub fn subscribe(&self, signal: &Arc<IoSignal>) -> trames_vfs::IoSubscription {
        self.readiness.subscribe(signal)
    }
    pub fn epoch(&self) -> u64 {
        self.queue.epoch()
    }
    pub fn contains_key(&self, sig: &u32) -> bool {
        self.bits() & (1u64 << (*sig - 1)) != 0
    }
    pub fn is_empty(&self) -> bool {
        self.bits() == 0
    }
    pub fn peek(&self, sig: u32) -> Option<Info> {
        self.queue.peek(sig)
    }
    pub fn first_fault(&self) -> Option<u32> {
        self.queue.first_fault()
    }
    pub fn clear(&self) {
        self.queue.clear();
    }
    pub fn dequeue(&self, mask: u64) -> Option<(u32, RetainedInfo)> {
        self.queue.dequeue(mask)
    }
}
pub struct IoTask {
    /// Follows the original thread through worker migration and exec.
    pub kernel_stack: trames_shared::kernel_stack::TaskStack,
    pub(crate) posix_timers: trames_shared::Published<Arc<crate::timers::CpuSchedule>>,
    // Synchronous task control, including exec rebind and tracer exit.
    // A competing vCPU must observe the completed transition. No tracee
    // runs or waits for a debugger while holding these object locks.
    // When nested, the tracer list precedes the tracee's slot.
    trace: trames_shared::Published<ControlMutex<ptrace::TraceSlot>>,
    thread_wait: ControlMutex<ThreadWait>,
    tracees: ControlMutex<ptrace::Tracees>,
    trace_stop: AtomicU8,
    trace_control: AtomicBool,
    trace_update: AtomicBool,
    trace_step: AtomicBool,
    trace_run_generation: AtomicU64,
    ptracer: trames_shared::Published<ControlMutex<Option<ptrace::Exception>>>,
    parents: trames_shared::Published<Weak<crate::task_parent::Parents>>,
    pub io: crate::usage::TaskIo,
    pub proc_view: trames_vfs::ProcessView,
    proc_pid: RwLock<Option<Arc<proc_views::ProcPid>>>,
    proc_limits: trames_shared::Published<Arc<crate::limits::Limits>>,
    proc_group: trames_shared::Published<Arc<Group>>,
    pub scheduling: crate::scheduling::Attributes,
    pub inbox: Inbox,
    process: trames_shared::Published<Arc<Inbox>>,
    pub(crate) execution: crate::task_control::Execution,
    lifecycle: trames_shared::Published<Arc<crate::task_control::Group>>,
    cgroup: trames_shared::Published<trames_vfs::CgroupTask>,
    // Only the winner of try_exit and then its retirement job can advance
    // this cursor. Allocate on a real conflict, never on ordinary entry.
    pub futex_exit: trames_shared::state::Slot<Option<alloc::boxed::Box<FutexExit>>>,
    thread_addresses: trames_shared::Published<Arc<trames_execution::ThreadAddresses>>,
    pub rseq: crate::rseq::Rseq,
    parentage: trames_shared::Published<Arc<crate::task_parent::Parentage>>,
    family: trames_shared::Published<Arc<crate::family::Family>>,
    terminal_task: trames_shared::Published<Weak<dyn trames_vfs::TerminalTask>>,
    published_session: AtomicU32,
    pub context: ControlMutex<IoContext>,
    pub(super) frame: FrameSlot<crate::sync::TaskLocks, super::frame_entry::Entry>,
    mask: AtomicU64,
    live: AtomicBool,
    presence: trames_shared::Published<crate::task::Visibility>,
    policy: RwLock<Option<Policy>>,
    pid: AtomicU32,
    tgid: AtomicU32,
    published_group: AtomicU32,
    pid_references: ControlMutex<[Option<trames_vfs::PidReference>; 4]>,
    wake: crate::wake::Binding<crate::sync::TaskLocks, IoSignal>,
}
#[derive(Default)]
enum ThreadWait {
    #[default]
    Unopened,
    Open(Arc<crate::children::Child>),
    Retired,
}
// Keep the original provider request alive through worker-to-retirement
// handoff. A mapping demand can have only weak references in its provider.
type FutexExit = (
    crate::futex::queue::Retirement,
    Arc<trames_memory::PageWait>,
);

impl Default for IoTask {
    fn default() -> Self {
        Self {
            kernel_stack: Default::default(),
            posix_timers: Default::default(),
            trace: Default::default(),
            thread_wait: Default::default(),
            tracees: Default::default(),
            trace_stop: Default::default(),
            trace_control: Default::default(),
            trace_update: Default::default(),
            trace_step: Default::default(),
            trace_run_generation: Default::default(),
            ptracer: Default::default(),
            parents: Default::default(),
            io: Default::default(),
            proc_view: Default::default(),
            proc_pid: Default::default(),
            proc_limits: Default::default(),
            proc_group: Default::default(),
            scheduling: Default::default(),
            inbox: Default::default(),
            process: Default::default(),
            execution: Default::default(),
            lifecycle: Default::default(),
            cgroup: Default::default(),
            futex_exit: Default::default(),
            thread_addresses: Default::default(),
            rseq: Default::default(),
            parentage: Default::default(),
            family: Default::default(),
            terminal_task: Default::default(),
            published_session: AtomicU32::new(0),
            context: Default::default(),
            frame: Default::default(),
            mask: AtomicU64::new(0),
            live: AtomicBool::new(true),
            presence: Default::default(),
            policy: RwLock::default(),
            pid: AtomicU32::new(0),
            tgid: AtomicU32::new(0),
            published_group: AtomicU32::new(0),
            pid_references: ControlMutex::new(Default::default()),
            wake: Default::default(),
        }
    }
}
impl IoTask {
    /// Bind original task/TGID/PGID/SID translations before publishing new IDs.
    /// The ordinary root namespace has no translation references to maintain.
    pub fn retain_pid_references(&self, namespace: &PidNamespace, ids: [u32; 4]) {
        if !namespace.is_nested()
            || ids
                == [
                    self.pid.load(Ordering::Relaxed),
                    self.tgid(),
                    self.published_group.load(Ordering::Relaxed),
                    self.published_session.load(Ordering::Relaxed),
                ]
        {
            return;
        }
        let references = ids.map(|id| namespace.retain(id));
        *self.pid_references.lock().unwrap() = references;
    }
    pub fn credentials(&self) -> &Arc<trames_vfs::CredentialState> {
        self.scheduling.credentials()
    }
    fn identifies(&self, kind: u32, id: u32) -> bool {
        self.presence.get().map_or_else(
            || self.live.load(Ordering::Relaxed),
            crate::task::Visibility::present,
        ) && match kind {
            0 => self.pid.load(Ordering::Relaxed) == id,
            1 => self.tgid() == id,
            _ => self.group() == id,
        }
    }
    pub fn set_group(&self, group: u32) {
        self.lifecycle().set_job_group(group);
    }
    pub fn tid(&self) -> u32 {
        self.pid.load(Ordering::Relaxed)
    }
    pub fn local_tid(&self) -> u32 {
        self.inbox
            .namespace
            .get()
            .map_or(self.tid(), |ns| ns.local(self.tid()))
    }
    pub fn tgid(&self) -> u32 {
        self.tgid.load(Ordering::Relaxed)
    }
    pub fn group(&self) -> u32 {
        self.lifecycle().job_ids().0
    }
    fn belongs(&self, kind: u32, id: u32) -> bool {
        self.live.load(Ordering::Relaxed) && self.identifies(kind, id)
    }
    pub fn process(&self) -> &Arc<Inbox> {
        self.process
            .get_or_publish(|| Arc::new(Inbox::with_namespace(self.inbox.namespace.clone())))
    }
    pub fn share_process(&self, parent: &Self) {
        assert!(self.process.set(parent.process().clone()).is_ok());
        assert!(self.lifecycle.set(parent.lifecycle().clone()).is_ok());
    }
    pub fn lifecycle(&self) -> &Arc<crate::task_control::Group> {
        self.lifecycle.get_or_publish(Arc::default)
    }
    pub fn cpuset(&self) -> Option<crate::placement::CpuSet> {
        self.cgroup().and_then(trames_vfs::CgroupTask::cpus)
    }
    pub fn effective_affinity(&self) -> crate::placement::CpuSet {
        let requested = self.scheduling.affinity();
        let Some(cpus) = self.cpuset() else {
            return requested;
        };
        let mask = requested.intersection(&cpus);
        if mask.is_empty() {
            cpus
        } else {
            mask
        }
    }
    pub fn cgroup(&self) -> Option<&trames_vfs::CgroupTask> {
        self.cgroup.get()
    }
    pub fn thread_addresses(&self) -> Option<&Arc<trames_execution::ThreadAddresses>> {
        self.thread_addresses.get()
    }
    pub fn bind_thread_addresses(&self, addresses: &Arc<trames_execution::ThreadAddresses>) {
        self.thread_addresses.get_or_publish(|| addresses.clone());
    }
    pub fn parentage(&self) -> Option<&Arc<crate::task_parent::Parentage>> {
        self.parentage.get()
    }
    pub fn family(&self) -> Option<&Arc<crate::family::Family>> {
        self.family.get()
    }
    pub fn bind_family(&self, family: &Arc<crate::family::Family>) {
        let original = self.family.get_or_publish(|| family.clone());
        debug_assert!(Arc::ptr_eq(original, family));
    }
    pub fn bind_parentage(&self, parentage: &Arc<crate::task_parent::Parentage>) {
        let original = self.parentage.get_or_publish(|| parentage.clone());
        debug_assert!(Arc::ptr_eq(original, parentage));
    }
    pub fn bind_cgroup(self: &Arc<Self>, task: trames_vfs::CgroupTask) {
        self.proc_view.bind_perf_cgroup(task.clone());
        if self.cgroup.set(task).is_ok() {
            let target: Arc<dyn trames_vfs::TaskSignal> = self.clone();
            self.cgroup.get().unwrap().bind(&target);
        }
        if let Some(pressure) = self.cgroup.get().unwrap().memory_pressure_task() {
            self.proc_view.bind_pressure(pressure);
        }
    }
    pub fn session(&self) -> u32 {
        self.lifecycle().job_ids().1
    }
    pub fn set_session(&self, session: u32) {
        self.lifecycle().set_job_session(session);
    }
    pub fn live(&self) -> bool {
        self.live.load(Ordering::Relaxed) && self.presence.get().is_none_or(|p| p.present())
    }
    pub fn eligible_mask(&self, mask: u64) -> u64 {
        self.allowed(mask)
    }
    pub fn ready(&self) -> bool {
        (self.inbox.bits() | self.process().bits())
            & self.eligible_mask(!self.mask.load(Ordering::Relaxed))
            != 0
    }
    pub(crate) fn wake_affinity(&self) {
        self.wake.notify(IoSignal::notify_affinity);
    }
    pub(crate) fn wake_control(&self) {
        self.wake.notify(IoSignal::notify_control);
    }
    fn job_enqueue<T>(
        &self,
        sig: u32,
        shared: bool,
        forced: bool,
        enqueue: impl FnOnce() -> T,
        ignored: impl FnOnce() -> T,
        commit: impl FnOnce(&T),
    ) -> T {
        let bit = 1u64.checked_shl(sig.wrapping_sub(1)).unwrap_or(0);
        let masked = if shared {
            self.lifecycle().any_masked(bit)
        } else {
            self.mask() & bit != 0
        };
        // Capture tracing before the lifecycle/action locks; ptrace controls
        // also publish child status and must not invert that object-lock order.
        let traced = self.is_traced();
        self.lifecycle().generate_with_commit(
            sig,
            || {
                let policy = self.policy.read().unwrap();
                let Some(policy) = policy.as_ref() else {
                    return enqueue();
                };
                policy.actions.with_action(sig, |action| {
                    let init =
                        policy.namespace.is_nested() && policy.namespace.local(self.tgid()) == 1;
                    let protected = init && !(matches!(sig, 9 | 19) && forced);
                    // Group continuation and cancellation of opposing signals
                    // already ran, even when no userspace delivery is needed.
                    if !action.admits(masked, traced, protected)
                        || (sig == 18 && action.handler == 0 && !masked && !traced)
                    {
                        ignored()
                    } else {
                        enqueue()
                    }
                })
            },
            commit,
        )
    }
    fn wake_job(&self, shared: bool) {
        if shared {
            if let Some(task) = self.lifecycle().first_ready() {
                task.wake();
            }
        } else {
            self.wake();
        }
    }
    pub fn job_signal(
        &self,
        sig: u32,
        shared: bool,
        info: Info,
        forced: bool,
    ) -> Result<(), Errno> {
        let queue = if shared {
            self.process().as_ref()
        } else {
            &self.inbox
        };
        if self.job_enqueue(
            sig,
            shared,
            forced,
            || queue.enqueue_quiet(sig, info),
            || Ok(false),
            |_| {},
        )? {
            queue.changed();
        }
        // CPU sampling prefers the interrupted task. Keep the signal shared so
        // another eligible thread can take it when this task masks it or exits.
        if shared
            && matches!(sig, 26 | 27)
            && info.code == 128
            && self.live()
            && self.eligible_mask(!self.mask()) & (1 << (sig - 1)) != 0
        {
            self.wake();
        } else {
            self.wake_job(shared);
        }
        Ok(())
    }
    fn job_timer(&self, sig: u32, shared: bool, info: Info, commit: impl FnOnce(i32)) -> i32 {
        let queue = if shared {
            self.process().as_ref()
        } else {
            &self.inbox
        };
        let (overrun, queued) = self.job_enqueue(
            sig,
            shared,
            false,
            || queue.timer_quiet(sig, info),
            || (0, false),
            |&(overrun, _)| commit(overrun),
        );
        if queued {
            queue.changed();
        }
        self.wake_job(shared);
        overrun
    }
    pub fn ancestor_sender(&self, sender: u32) -> bool {
        self.policy
            .read()
            .unwrap()
            .as_ref()
            .is_some_and(|p| p.namespace.local(sender) == 0)
    }
    pub(crate) fn auto_reap_children(&self) -> bool {
        self.policy
            .read()
            .unwrap()
            .as_ref()
            .is_some_and(|policy| policy.actions.with_action(17, Action::auto_reap))
    }
    pub(crate) fn child_signal(&self, info: Info) -> bool {
        let queued = {
            let policy = self.policy.read().unwrap();
            let Some(policy) = policy.as_ref() else {
                return false;
            };
            policy.actions.with_action(17, |action| {
                if !action.child_notice(info.code) {
                    false
                } else {
                    self.process().enqueue_quiet(17, info).unwrap_or(false)
                }
            })
        };
        if queued {
            self.process().changed();
        }
        queued
    }
    pub fn set_wake(&self, signal: &Arc<IoSignal>) {
        self.wake.bind(signal);
    }
    fn wake(&self) {
        if self.ready() {
            self.wake_control();
        }
    }
    pub fn exit(&self) {
        self.discard_frame();
        self.rseq.clear();
        self.trace_thread_exit(0);
        self.lifecycle()
            .retire(self.pid.load(Ordering::Relaxed), self, || {
                self.live.store(false, Ordering::Relaxed);
                self.proc_view.retire_perf();
            });
    }
    pub fn begin_exit(self: &Arc<Self>, pid: u32, status: i32) {
        if self.live() {
            self.lifecycle().register(self, pid);
            self.try_exit(pid, status);
        }
    }
    pub fn try_exit_nonlast(self: &Arc<Self>, pid: u32, status: i32) -> bool {
        let retired = self
            .lifecycle()
            .begin_exit(pid, self, status, true, || {
                self.live.store(false, Ordering::Relaxed);
                self.proc_view.retire_perf();
            })
            .is_some();
        if retired && pid != self.tgid() {
            self.trace_thread_exit(status);
        }
        retired
    }
    pub fn try_exit(self: &Arc<Self>, pid: u32, status: i32) -> Option<bool> {
        let last = self.lifecycle().begin_exit(pid, self, status, false, || {
            self.live.store(false, Ordering::Relaxed);
            self.proc_view.retire_perf();
        });
        if last.is_some() && pid != self.tgid() {
            self.trace_thread_exit(status);
        }
        last
    }
    pub fn finish_exit(self: &Arc<Self>, pid: u32) -> Option<i32> {
        let status = self.lifecycle().finish_exit(pid, self);
        if status.is_some() {
            if let (Some(task), Some(pair)) = (
                self.terminal_task.get().and_then(Weak::upgrade),
                self.lifecycle().controlling().and_then(|c| c.pair()),
            ) {
                let _ = task.detach(&pair, true);
            }
        }
        status
    }
    pub fn bind_terminal_task(&self, task: &Arc<dyn trames_vfs::TerminalTask>) {
        self.terminal_task.get_or_publish(|| Arc::downgrade(task));
    }
    pub fn reap_thread_presence(&self) {
        if self.pid.load(Ordering::Relaxed) != self.tgid() {
            if let Some(presence) = self.presence.get() {
                presence.reap();
            }
        }
    }
    pub fn publish_mask(&self, mask: u64) {
        self.inbox
            .queue
            .publish_mask(|| &self.process().queue, &self.mask, mask);
    }
    pub fn mask(&self) -> u64 {
        self.mask.load(Ordering::Relaxed)
    }
    pub fn next(&self, mask: u64) -> Option<(u32, bool)> {
        self.select_pending(mask)
    }
    pub fn next_frozen_signal(&self, actions: &Actions) -> Option<(u32, bool, Action)> {
        self.frozen(self.mask(), |sig| actions.get(sig as usize))
    }
    pub fn next_delivery(&self, mask: u64) -> Option<(u32, bool)> {
        self.delivery(|| mask, || !self.lifecycle().stopped())
    }
    pub fn take(&self, sig: u32, shared: bool) -> Option<RetainedInfo> {
        if shared {
            self.process().take(sig)
        } else {
            self.inbox.take(sig)
        }
    }
    pub fn restore_delivery(&self, sig: u32, shared: bool, info: RetainedInfo) {
        if shared {
            self.process().restore_delivery(sig, info);
        } else {
            self.inbox.restore_delivery(sig, info);
        }
    }
}
impl DeliverySource for IoTask {
    fn thread_bits(&self) -> u64 {
        self.inbox.bits()
    }
    fn process_bits(&self) -> u64 {
        self.process().bits()
    }
    fn next_thread(&self, mask: u64) -> Option<u32> {
        self.inbox.next(mask)
    }
    fn next_process(&self, mask: u64) -> Option<u32> {
        self.process().next(mask)
    }
    fn fault(&self) -> Option<u32> {
        self.inbox.first_fault()
    }
    fn tracing_stop(&self) -> bool {
        self.trace_stopped()
    }
    fn job_stop(&self) -> bool {
        self.job_stopped()
    }
}

struct Policy {
    actions: Actions,
    namespace: PidNamespace,
}
struct TemporaryMask {
    task: Arc<IoTask>,
    generation: u64,
    active: AtomicBool,
}
impl trames_vfs::TemporaryMask for TemporaryMask {
    fn signal_pending(&self) -> bool {
        self.task.ready()
    }
    fn interrupted(&self) {
        self.active.store(false, Ordering::Relaxed);
    }
    fn finish(&self) {
        if !self.active.swap(false, Ordering::Relaxed) {
            return;
        }
        let mut context = self.task.context.lock().unwrap();
        if let Some(mask) = context.finish_temporary(self.generation) {
            self.task.publish_mask(mask);
        }
    }
}
impl Drop for TemporaryMask {
    fn drop(&mut self) {
        trames_vfs::TemporaryMask::finish(self);
    }
}
impl trames_vfs::TaskSignal for IoTask {
    fn temporary_mask(self: Arc<Self>, mask: u64) -> Option<Arc<dyn trames_vfs::TemporaryMask>> {
        let generation = {
            let mut context = self.context.lock().unwrap();
            let generation = context.temporary(mask);
            self.publish_mask(context.mask);
            generation
        };
        Some(Arc::new(TemporaryMask {
            task: self,
            generation,
            active: AtomicBool::new(true),
        }))
    }
    fn cpu_elapsed(&self) -> core::time::Duration {
        self.proc_view.elapsed()
    }
    fn terminate_process(&self) {
        // The resource already accepted a kill of this original process. Its
        // leader may have retired during exec; its shared inbox/group did not.
        let _ = self.job_signal(
            9,
            true,
            Info {
                code: 128,
                ..Default::default()
            },
            true,
        );
    }
    fn scheduling_changed(&self) {
        self.lifecycle().interrupt_member(self);
        self.wake_control();
    }
    fn quiescent(&self) -> bool {
        self.lifecycle().quiescent(self)
    }
    fn raise(&self, signal: u32) {
        if !self.live.load(Ordering::Relaxed) {
            return;
        }
        let info = if signal == 25 {
            // Linux FSIZE uses send_sig(..., current, 0): SI_USER, tgid/ruid.
            Info {
                code: 0,
                sender: self.tgid(),
                uid: self.credentials().read().uid,
                ..Info::default()
            }
        } else {
            Info {
                code: 128,
                ..Info::default()
            }
        };
        if matches!(signal, 9 | 18..=22) {
            let _ = self.job_signal(signal, false, info, self.ancestor_sender(info.sender));
            return;
        }
        let enqueue = || self.inbox.enqueue_quiet(signal, info).unwrap_or(false);
        let policy = self.policy.read().unwrap();
        let changed = policy.as_ref().map_or_else(enqueue, |p| {
            p.actions
                .with_action(signal, |action| !ignored(signal, action) && enqueue())
        });
        drop(policy);
        if changed {
            self.inbox.changed();
            self.wake();
        }
    }
}
#[derive(Default)]
pub struct IoDirectory {
    pub perf: trames_vfs::perf::Domain,
    pub parents: Arc<crate::task_parent::Parents>,
    groups: ControlMutex<BTreeMap<(u32, u32), Arc<Group>>>,
}
struct Group {
    // Stable per-task identity survives nonleader exec. A numeric PID may
    // already name its replacement when the original wait is consumed.
    members: RwLock<BTreeMap<u64, Weak<IoTask>>>,
}
/// An accepted timer target retains its original process inbox/group incarnation,
/// or a weak reference to the original thread. PID reuse cannot redirect it.
pub struct TimerTarget {
    group: Arc<Group>,
    id: u32,
    thread: Option<Weak<IoTask>>,
    process: Arc<Inbox>,
}
impl TimerTarget {
    pub fn signal(&self, sig: u32, info: Info) -> i32 {
        self.signal_with_commit(sig, info, |_| {})
    }
    /// Complete the overrun update and release the producer lock before
    /// readiness, task, or job-control wakeup may call back into the timer.
    pub(crate) fn signal_with_commit(&self, sig: u32, info: Info, commit: impl FnOnce(i32)) -> i32 {
        if let Some(thread) = &self.thread {
            let Some(task) = thread.upgrade().filter(|t| t.belongs(0, self.id)) else {
                commit(0);
                return 0;
            };
            if group_transition(sig) {
                return task.job_timer(sig, false, info, commit);
            }
            let overrun = task.inbox.timer_with_commit(sig, info, commit);
            task.wake();
            return overrun;
        }
        if group_transition(sig) {
            let target = self
                .group
                .members
                .read()
                .unwrap()
                .values()
                .filter_map(Weak::upgrade)
                .find(|t| t.belongs(1, self.id));
            let Some(task) = target else {
                commit(0);
                return 0;
            };
            return task.job_timer(sig, true, info, commit);
        }
        let overrun = self.process.timer_with_commit(sig, info, commit);
        // A synchronous wake can change membership. End the read guard
        // before entering the callback, including on edition 2021.
        let target = self
            .group
            .members
            .read()
            .unwrap()
            .values()
            .filter_map(Weak::upgrade)
            .find(|t| t.belongs(1, self.id) && t.ready());
        if let Some(task) = target {
            task.wake();
        }
        overrun
    }
}
impl IoDirectory {
    fn tasks(&self, kind: u32, id: u32) -> Vec<Arc<IoTask>> {
        let group = self.groups.lock().unwrap().get(&(kind, id)).cloned();
        group.map_or_else(Vec::new, |g| {
            g.members
                .read()
                .unwrap()
                .values()
                .filter_map(Weak::upgrade)
                .filter(|t| t.identifies(kind, id))
                .collect()
        })
    }
    /// A numeric PID selects a live guest task. Only the original shared mm
    /// permits a transfer through the caller's own execution view.
    pub fn process_memory_target(
        &self,
        ns: &PidNamespace,
        caller: &IoTask,
        local: u32,
    ) -> Result<Option<trames_memory::TransferTarget>, Errno> {
        let global = ns.global(local).ok_or(Errno(3))?;
        if global == caller.tid() {
            return Ok(None);
        }
        let target = self
            .tasks(0, global)
            .into_iter()
            .find(|task| task.live())
            .ok_or(Errno(3))?;
        let remote = target.proc_view.memory_report().ok_or(Errno(3))?;
        if caller
            .proc_view
            .memory_report()
            .is_some_and(|mm| mm.same_resource(&remote))
        {
            return Ok(None);
        }
        let credentials = caller.credentials().read().clone();
        target
            .credentials()
            .admit_process_memory(
                &credentials,
                &remote,
                target.trace_requires_cap(caller.tgid(), ns.ptrace_scope())?,
            )
            .map(Some)
    }
    pub fn orphaned(&self, task: &IoTask) -> bool {
        let pgrp = task.group();
        let session = task.session();
        !self
            .tasks(2, pgrp)
            .into_iter()
            .filter(|t| t.live())
            .any(|member| {
                member
                    .lifecycle()
                    .parent()
                    .and_then(|p| p.live_task())
                    .is_some_and(|parent| {
                        parent.tgid() != 1 && parent.session() == session && parent.group() != pgrp
                    })
            })
    }
    pub fn discard_process(&self, tgid: u32, sig: u32) -> bool {
        let group = self.groups.lock().unwrap().get(&(1, tgid)).cloned();
        let Some(group) = group else { return false };
        let tasks: Vec<_> = group
            .members
            .read()
            .unwrap()
            .values()
            .filter_map(Weak::upgrade)
            .filter(|t| t.belongs(1, tgid))
            .collect();
        for task in &tasks {
            task.inbox.discard(sig);
        }
        if let Some(task) = tasks.first() {
            task.process().discard(sig);
        }
        !tasks.is_empty()
    }
    pub fn timer_target(&self, tgid: u32, thread: Option<u32>) -> Result<TimerTarget, Errno> {
        let key = thread.map_or((1, tgid), |tid| (0, tid));
        let group = self
            .groups
            .lock()
            .unwrap()
            .get(&key)
            .cloned()
            .ok_or(Errno(22))?;
        let task = group
            .members
            .read()
            .unwrap()
            .values()
            .filter_map(Weak::upgrade)
            .find(|t| t.belongs(key.0, key.1) && t.tgid() == tgid)
            .ok_or(Errno(22))?;
        Ok(TimerTarget {
            group,
            id: key.1,
            thread: thread.map(|_| Arc::downgrade(&task)),
            process: task.process().clone(),
        })
    }
    fn unlink(groups: &mut BTreeMap<(u32, u32), Arc<Group>>, key: (u32, u32), task: &IoTask) {
        let Some(group) = groups.get(&key) else {
            return;
        };
        let empty = {
            let mut members = group.members.write().unwrap();
            members.remove(&task.proc_view.identity());
            members.is_empty()
        };
        if empty {
            groups.remove(&key);
        }
    }
    /// Keep zombies addressable through wait. Release weak slots at reap,
    /// including in a process group whose other members may live indefinitely.
    pub fn retire(&self, task: &IoTask) {
        let mut groups = self.groups.lock().unwrap();
        for key in [
            (0, task.tid()),
            (1, task.tgid()),
            (2, task.published_group.load(Ordering::Relaxed)),
        ] {
            Self::unlink(&mut groups, key, task);
        }
    }
    #[cfg(test)]
    pub fn publish(
        &self,
        task: &Arc<IoTask>,
        pid: u32,
        tgid: u32,
        group: u32,
        uid: u32,
        suid: u32,
    ) {
        let mut credentials = task.credentials().read().clone();
        credentials.uid = uid;
        credentials.suid = suid;
        task.credentials().publish(&credentials);
        self.publish_task(task, pid, tgid, group);
    }

    /// Directory membership only. The live task publishes the complete
    /// credential record together with its image and other pidfd resources.
    pub fn publish_task(&self, task: &Arc<IoTask>, pid: u32, tgid: u32, group: u32) {
        task.proc_view.bind_perf_domain(self.perf.clone());
        task.parents
            .get_or_publish(|| Arc::downgrade(&self.parents));
        task.lifecycle().register(task, pid);
        if task.pid.load(Ordering::Relaxed) == pid
            && task.tgid.load(Ordering::Relaxed) == tgid
            && task.published_group.load(Ordering::Relaxed) == group
            && task.published_session.load(Ordering::Relaxed) == task.session()
            && task.group() == group
        {
            return;
        }
        let mut groups = self.groups.lock().unwrap();
        // Refresh may race a source setpgid/setsid. Published projections must
        // never overwrite the original job IDs with an earlier observation.
        if task.tgid() == 0 {
            task.set_group(group);
        }
        let group = task.group();
        if let Some(namespace) = task.inbox.namespace.get() {
            task.retain_pid_references(namespace, [pid, tgid, group, task.session()]);
        }
        if task.tid() != 0 {
            for (kind, old, new) in [
                (0, task.tid(), pid),
                (1, task.tgid(), tgid),
                (2, task.published_group.load(Ordering::Relaxed), group),
            ] {
                if old != new {
                    Self::unlink(&mut groups, (kind, old), task);
                }
            }
        }
        task.bind_proc_pid(pid);
        task.pid.store(pid, Ordering::Relaxed);
        task.tgid.store(tgid, Ordering::Relaxed);
        task.published_group.store(group, Ordering::Relaxed);
        task.published_session
            .store(task.session(), Ordering::Relaxed);
        for key in [(0, pid), (1, tgid), (2, group)] {
            if groups.get(&key).is_some_and(|g| {
                g.members
                    .read()
                    .unwrap()
                    .values()
                    .all(|t| t.upgrade().is_none_or(|t| !t.identifies(key.0, key.1)))
            }) {
                groups.remove(&key);
            }
            let group = groups.entry(key).or_insert_with(|| {
                Arc::new(Group {
                    members: Default::default(),
                })
            });
            if key.0 == 1 {
                task.proc_group.get_or_publish(|| group.clone());
            }
            group
                .members
                .write()
                .unwrap()
                .insert(task.proc_view.identity(), Arc::downgrade(task));
        }
    }
}
#[derive(Clone, Default)]
pub struct IoRoutes {
    pub directory: Arc<IoDirectory>,
    pub namespace: PidNamespace,
    pub uid: u32,
    pub euid: u32,
}
struct Owner {
    group: Weak<Group>,
    kind: u32,
    id: u32,
    uid: u32,
    euid: u32,
    domain: trames_vfs::landlock::Domain,
}
struct ScopedOwners<'a>(&'a IoRoutes, &'a trames_vfs::landlock::Domain);
impl IoRoutes {
    /// Resolve the target once, after the caller's original vectors have
    /// all been imported. A ptrace word uses the original tracer relationship.
    pub fn transfer_target(
        &self,
        caller: &IoTask,
        number: u32,
        args: [u64; 6],
    ) -> Result<Option<trames_memory::TransferTarget>, Errno> {
        if crate::process_vm::trace_word(number, args[0]) {
            return self.trace_read_target(caller, args[1] as u32);
        }
        self.directory
            .process_memory_target(&self.namespace, caller, args[0] as u32)
    }

    pub fn async_owners<'a>(
        &'a self,
        domain: &'a trames_vfs::landlock::Domain,
    ) -> impl AsyncOwners + 'a {
        ScopedOwners(self, domain)
    }
}
impl AsyncOwners for ScopedOwners<'_> {
    fn resolve(&self, kind: u32, pid: u32) -> Result<Arc<dyn AsyncOwner>, Errno> {
        let id = self.0.namespace.global(pid).ok_or(Errno(3))?;
        let group = self
            .0
            .directory
            .groups
            .lock()
            .unwrap()
            .get(&(kind, id))
            .cloned()
            .ok_or(Errno(3))?;
        Ok(Arc::new(Owner {
            group: Arc::downgrade(&group),
            kind,
            id,
            uid: self.0.uid,
            euid: self.0.euid,
            domain: self.1.clone(),
        }))
    }
    fn visible(&self, pid: u32) -> u32 {
        self.0.namespace.local(pid)
    }
}
impl AsyncOwner for Owner {
    fn identity(&self) -> (u32, u32) {
        (
            self.kind,
            if self.group.upgrade().is_some_and(|g| {
                g.members
                    .read()
                    .unwrap()
                    .values()
                    .any(|t| t.upgrade().is_some_and(|t| t.belongs(self.kind, self.id)))
            }) {
                self.id
            } else {
                0
            },
        )
    }
    fn signal(&self, signo: u32, fd: u32, band: u32) {
        let Some(group) = self.group.upgrade() else {
            return;
        };
        let sig = if signo == 0 { 29 } else { signo };
        let code = if band & 1 != 0 {
            1
        } else if band & 4 != 0 {
            2
        } else if band & 16 != 0 {
            6
        } else {
            4
        };
        let poll_band = match code {
            1 => 0x41,
            2 => 0x304,
            6 => 0x18,
            _ => 8,
        };
        let info = if signo == 0 {
            Info {
                code: 128,
                ..Info::default()
            }
        } else {
            Info {
                code: if matches!(sig, 4 | 5 | 7 | 8 | 11 | 17 | 31) {
                    -5
                } else {
                    code
                },
                poll: Some((poll_band, fd)),
                ..Info::default()
            }
        };
        let members: Vec<_> = group
            .members
            .read()
            .unwrap()
            .values()
            .filter_map(Weak::upgrade)
            .filter(|t| t.belongs(self.kind, self.id))
            .filter(|t| {
                let c = t.credentials().read();
                (self.euid == 0
                    || [self.uid, self.euid]
                        .iter()
                        .any(|id| *id == c.uid || *id == c.suid))
                    && self
                        .domain
                        .allows_scope(&c.landlock, trames_vfs::landlock::SIGNAL)
            })
            .collect();
        let mut delivered = BTreeSet::new();
        for task in &members {
            let process = task.tgid.load(Ordering::Relaxed);
            if self.kind != 0 && !delivered.insert(process) {
                continue;
            }
            let inbox = if self.kind == 0 {
                &task.inbox
            } else {
                task.process().as_ref()
            };
            let result = if matches!(sig, 9 | 18..=22) {
                task.job_signal(sig, self.kind != 0, info, task.ancestor_sender(info.sender))
            } else {
                inbox.enqueue(sig, info)
            };
            if result.is_err() {
                let _ = inbox.enqueue(
                    29,
                    Info {
                        code: 128,
                        ..Info::default()
                    },
                );
            }
            if self.kind == 0 {
                task.wake();
            } else if let Some(target) = members
                .iter()
                .find(|t| t.tgid.load(Ordering::Relaxed) == process && t.ready())
            {
                target.wake();
            }
        }
    }
}
impl Signals {
    pub fn begin_io(&self) {
        let mut context = self.io.context.lock().unwrap();
        context.commit(self.mask, self.wait_mask, self.frames, self.alt_stack);
        self.io.publish_mask(self.mask);
    }
    pub fn finish_io(&mut self) {
        let state = *self.io.context.lock().unwrap();
        self.mask = state.mask;
        self.wait_mask = state.wait_mask;
        self.frames = state.frames;
        self.alt_stack = state.alt_stack;
    }
}

impl IoRoutes {
    fn address_target(&self, caller: &IoTask, local: u32) -> Result<Arc<IoTask>, Errno> {
        let global = self.namespace.global(local).ok_or(Errno(3))?;
        let target = self
            .directory
            .tasks(0, global)
            .into_iter()
            .next()
            .ok_or(Errno(3))?;
        if caller.tgid() != target.tgid() {
            let (uid, euid, suid, namespace) = {
                let c = target.credentials().read();
                (c.uid, c.euid, c.suid, c.user_namespace.clone())
            };
            let caller = caller.credentials().read();
            if !caller.has_ns_cap(&namespace, trames_vfs::capabilities::SYS_PTRACE)
                && !(caller.euid == uid && caller.euid == euid && caller.euid == suid)
            {
                return Err(Errno(1));
            }
        }
        Ok(target)
    }
    pub fn robust_list(
        &self,
        caller: &IoTask,
        number: u32,
        a: [u64; 6],
        memory: &mut impl trames_memory::CpuMemory,
    ) -> Result<u64, Errno> {
        if number == 99 {
            if a[1] != 24 {
                return Err(Errno(22));
            }
            caller.thread_addresses().ok_or(Errno(3))?.set_robust(a[0]);
        } else {
            let head = self.robust_head(caller, a[0] as u32)?;
            crate::query::Snapshot::robust(a[1], a[2], head)
                .advance(&mut crate::user_access::View(memory), || unreachable!())
                .map_err(|_| Errno(14))?;
        }
        Ok(0)
    }
    pub(crate) fn robust_head(&self, caller: &IoTask, pid: u32) -> Result<u64, Errno> {
        if pid == 0 {
            Ok(caller.thread_addresses().ok_or(Errno(3))?.robust())
        } else {
            Ok(self
                .address_target(caller, pid)?
                .thread_addresses()
                .ok_or(Errno(3))?
                .robust())
        }
    }
    pub fn cpu_clock(
        &self,
        caller: &IoTask,
        id: u64,
    ) -> Option<Result<core::time::Duration, Errno>> {
        let id = id as u32 as i32;
        if id == 2 {
            return Some(Ok(caller.lifecycle().cpu_time()));
        }
        if id == 3 {
            return Some(Ok(caller.proc_view.elapsed()));
        }
        if id >= 0 || id & 7 == 7 {
            return None;
        }
        Some((|| {
            if id & 3 == 3 {
                return Err(Errno(22));
            }
            let local = !(id >> 3) as u32;
            if local == 0 {
                return Ok(if id & 4 != 0 {
                    caller.proc_view.elapsed()
                } else {
                    caller.lifecycle().cpu_time()
                });
            }
            let target = self.address_target(caller, local).map_err(|_| Errno(22))?;
            if id & 4 != 0 {
                if target.tgid() != caller.tgid() {
                    return Err(Errno(22));
                }
                Ok(target.proc_view.elapsed())
            } else {
                if self.namespace.local(target.tgid()) != local {
                    return Err(Errno(22));
                }
                Ok(target.lifecycle().cpu_time())
            }
        })())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn frozen_delivery_selects_default_fatal_among_deferred_signals() {
        let signals = Signals::default();
        let task = &signals.io;
        signals.actions.set_handler(1, 0x2000);
        signals.actions.set_handler(2, 1);
        for sig in [1, 2, 3, 10] {
            task.inbox.enqueue(sig, Info::default()).unwrap();
        }
        task.process().enqueue(15, Info::default()).unwrap();
        task.publish_mask(1 << 9);
        let select = || {
            task.next_frozen_signal(&signals.actions)
                .map(|(sig, shared, _)| (sig, shared))
        };
        assert_eq!(select(), Some((15, true)));
        task.take(15, true).unwrap();
        assert_eq!(select(), None);
        task.publish_mask(0);
        assert_eq!(select(), Some((10, false)));
        task.inbox.enqueue(9, Info::default()).unwrap();
        assert_eq!(select(), Some((9, false)));
    }
    #[test]
    fn default_continue_cancels_pending_stop_without_leaving_a_signal() {
        let signals = Signals::default();
        signals.publish_policy(&Default::default(), false);
        signals
            .io_directory
            .publish(&signals.io, 42, 42, 42, 1000, 1000);
        for shared in [true, false] {
            signals
                .io
                .job_signal(19, shared, Info::default(), false)
                .unwrap();
            assert_ne!(signals.io.pending_bits(), 0);
            signals
                .io
                .job_signal(18, shared, Info::default(), false)
                .unwrap();
            assert_eq!(signals.io.pending_bits(), 0);
            assert!(!signals.io.lifecycle().stopped());
        }
        signals.actions.set_handler(18, 0x1000);
        signals
            .io
            .job_signal(18, true, Info::default(), false)
            .unwrap();
        assert!(signals.io.take(18, true).is_some());
    }
    #[test]
    fn timer_job_control_clears_opposing_queues_and_resumes_ignored_or_masked_cont() {
        for thread in [false, true] {
            for ignored in [false, true] {
                let signals = Signals::default();
                signals.publish_policy(&Default::default(), false);
                signals
                    .io_directory
                    .publish(&signals.io, 42, 42, 42, 1000, 1000);
                signals.actions.set_handler(18, if ignored { 1 } else { 0 });
                if !ignored {
                    signals.io.publish_mask(1 << 17);
                }
                let target = signals
                    .io_directory
                    .timer_target(42, thread.then_some(42))
                    .unwrap();
                let info = Info {
                    timer: Some((7, 0, 99)),
                    ..Default::default()
                };
                target.signal(19, info);
                assert!(signals
                    .io
                    .lifecycle()
                    .consume_stop(19, || signals.io.take(19, !thread).is_some()));
                signals
                    .io
                    .job_signal(20, !thread, Info::default(), false)
                    .unwrap();
                assert_ne!(signals.io.pending_bits() & (1 << 19), 0);
                target.signal(18, info);
                assert!(!signals.io.lifecycle().stopped());
                assert_eq!(signals.io.pending_bits() & (0xf << 18), 0);
                if ignored {
                    assert_eq!(signals.io.pending_bits(), 0);
                } else {
                    assert_eq!(target.signal(18, info), 1);
                    assert_eq!(
                        signals.io.take(18, !thread).unwrap().timer,
                        Some((7, 1, 99))
                    );
                }
            }
        }
    }
    #[test]
    fn accepted_process_kill_survives_exec_leader_retirement_and_tid_reuse() {
        let leader = Signals::default();
        let directory = IoDirectory::default();
        let ns = PidNamespace::default();
        leader.publish_policy(&ns, true);
        directory.publish(&leader.io, 42, 42, 42, 1000, 1000);
        let survivor = leader.fork(true);
        survivor.io.share_process(&leader.io);
        survivor.publish_policy(&ns, true);
        directory.publish(&survivor.io, 43, 42, 42, 1000, 1000);
        let accepted: Arc<dyn trames_vfs::TaskSignal> = leader.io.clone();
        leader.io.exit();
        directory.publish(&survivor.io, 42, 42, 42, 1000, 1000);
        let replacement = Signals::default();
        replacement.publish_policy(&ns, true);
        directory.publish(&replacement.io, 43, 43, 43, 1000, 1000);
        accepted.terminate_process();
        assert_eq!(survivor.io.process().bits() & (1 << 8), 1 << 8);
        assert!(!survivor.io.lifecycle().permits_birth());
        assert_eq!(replacement.pending_bits(), 0);
    }
    #[test]
    fn file_size_resource_signal_preserves_origin_ignores_discard_and_retired_targets() {
        let signals = Signals::default();
        let directory = IoDirectory::default();
        directory.publish(&signals.io, 42, 40, 40, 1000, 1000);
        signals.publish_policy(&PidNamespace::default(), false);
        signals.actions.set_handler(25, 0x4000);
        trames_vfs::TaskSignal::raise(&*signals.io, 25);
        let info = signals.io.inbox.take(25).unwrap();
        assert_eq!((info.code, info.sender, info.uid), (0, 40, 1000));
        signals.actions.set_handler(25, 1);
        trames_vfs::TaskSignal::raise(&*signals.io, 25);
        assert!(signals.io.inbox.is_empty());
        signals.actions.set_handler(25, 0x4000);
        signals.io.exit();
        trames_vfs::TaskSignal::raise(&*signals.io, 25);
        assert!(signals.io.inbox.is_empty());
    }

    #[test]
    fn precise_fault_does_not_discard_distinct_posix_timers() {
        let inbox = Inbox::default();
        let actions = Actions::default();
        actions.set_handler(11, 0x2000);
        inbox
            .enqueue(
                11,
                Info {
                    sender: 42,
                    ..Default::default()
                },
            )
            .unwrap();
        for id in [7, 8] {
            inbox.timer(
                11,
                Info {
                    timer: Some((id, 0, 123)),
                    ..Default::default()
                },
            );
        }
        assert!(Fault {
            signal: 11,
            code: 1,
            address: 0x4321
        }
        .queue(&actions, 0, &inbox));
        assert_eq!(inbox.take(11).unwrap().fault, Some(0x4321));
        assert_eq!(inbox.take(11).and_then(|v| v.timer), Some((7, 0, 123)));
        assert_eq!(inbox.take(11).and_then(|v| v.timer), Some((8, 0, 123)));
        assert!(inbox.is_empty());
    }

    #[test]
    fn standard_signal_preserves_sender_and_each_distinct_timer() {
        let inbox = Inbox::default();
        let timer = |id| Info {
            timer: Some((id, 0, 9)),
            ..Info::default()
        };
        inbox
            .enqueue(
                10,
                Info {
                    sender: 42,
                    ..Info::default()
                },
            )
            .unwrap();
        inbox.timer(10, timer(7));
        inbox.timer(10, timer(8));
        assert_eq!(inbox.timer(10, timer(7)), 1);
        assert_eq!(inbox.take(10).unwrap().sender, 42);
        assert_eq!(inbox.take(10).unwrap().timer, Some((7, 1, 9)));
        assert_eq!(inbox.take(10).unwrap().timer, Some((8, 0, 9)));
        assert!(inbox.take(10).is_none());
    }
    #[test]
    fn pending_timer_overrun_does_not_create_another_signalfd_readiness_edge() {
        let inbox = Inbox::default();
        let info = Info {
            timer: Some((7, 0, 123)),
            ..Default::default()
        };
        assert_eq!(inbox.timer(35, info), 0);
        let epoch = inbox.epoch();
        assert_eq!(inbox.timer(35, info), 1);
        assert_eq!(inbox.epoch(), epoch);
        assert_eq!(inbox.take(35).unwrap().timer, Some((7, 1, 123)));
        assert_eq!(inbox.timer(35, info), 0);
        assert!(inbox.epoch() > epoch);
    }
    #[test]
    fn reap_releases_all_signal_routes_without_waiting_for_the_next_birth() {
        let directory = IoDirectory::default();
        let leader = Arc::new(IoTask::default());
        directory.publish(&leader, 1, 1, 1, 0, 0);
        for pid in 2..1026 {
            let child = Arc::new(IoTask::default());
            directory.publish(&child, pid, pid, 1, 0, 0);
            child.exit();
            directory.retire(&child);
        }
        let groups = directory.groups.lock().unwrap();
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[&(2, 1)].members.read().unwrap().len(), 1);
        drop(groups);
        directory.retire(&leader);
        assert!(directory.groups.lock().unwrap().is_empty());
    }

    #[test]
    fn delayed_reap_cannot_remove_a_reused_tid_or_a_rekeyed_peer() {
        let directory = IoDirectory::default();
        let old = Arc::new(IoTask::default());
        let next = Arc::new(IoTask::default());
        directory.publish(&old, 7, 7, 7, 0, 0);
        next.share_process(&old);
        directory.publish(&next, 8, 7, 7, 0, 0);
        old.exit();
        directory.publish(&next, 7, 7, 7, 0, 0);
        directory.retire(&old);
        assert!(directory.proc_task(8).is_none());
        assert!(Arc::ptr_eq(&directory.proc_task(7).unwrap(), &next));
        assert_eq!(directory.tasks(1, 7).len(), 1);
        directory.retire(&next);
        assert!(directory.groups.lock().unwrap().is_empty());
    }

    #[test]
    fn process_pending_is_shared_and_old_pid_owners_do_not_retarget_reused_ids() {
        let directory = Arc::new(IoDirectory::default());
        let namespace = PidNamespace::default();
        let leader = Arc::new(IoTask::default());
        let thread = Arc::new(IoTask::default());
        thread.share_process(&leader);
        leader.publish_mask(1 << 34);
        directory.publish(&leader, 42, 42, 42, 1000, 1000);
        directory.publish(&thread, 43, 42, 42, 1000, 1000);
        let routes = IoRoutes {
            directory: directory.clone(),
            namespace,
            uid: 1000,
            euid: 1000,
        };
        let domain = trames_vfs::landlock::Domain::default();
        let owners = routes.async_owners(&domain);
        let owner = owners.resolve(1, 42).unwrap();
        owner.signal(35, 7, 1);
        assert!(!leader.ready());
        assert!(thread.ready());
        let info = thread.take(35, true).unwrap();
        assert_eq!(info.poll, Some((0x41, 7)));
        assert!(leader.process().next(u64::MAX).is_none());
        leader.exit();
        thread.exit();
        let replacement = Arc::new(IoTask::default());
        directory.publish(&replacement, 42, 42, 42, 1000, 1000);
        owner.signal(35, 7, 1);
        assert!(!replacement.ready());
        assert_eq!(owner.identity(), (1, 0));
        owners.resolve(1, 42).unwrap().signal(35, 9, 1);
        assert!(replacement.ready());
    }
    #[test]
    fn blocked_and_ignored_dispositions_keep_linux_sigio_default_termination() {
        assert_eq!(disposition(29, Action::default()), Disposition::Terminate);
        let mut signals = Signals::default();
        signals.io.inbox.enqueue(35, Info::default()).unwrap();
        signals.mask = 1 << 34;
        assert_eq!(signals.pending_bits(), 1 << 34);
        assert!(signals.select(false, false).is_none());
        signals.mask = 0;
        assert_eq!(signals.next_signal(u64::MAX), Some((35, false)));
        signals.take_signal(35, false);
        assert_eq!(signals.pending_bits(), 0);
    }
}
