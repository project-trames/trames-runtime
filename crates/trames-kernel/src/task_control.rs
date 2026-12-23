// SPDX-License-Identifier: GPL-3.0-or-later
//! Process-wide job control over original tasks, independent of CPU custody.
//! No control lock covers guest execution, native work or a readiness callback.
use crate::{
    children::{Child, Notice},
    signal::{Info, IoTask},
};
use alloc::{sync::Arc, sync::Weak};
use core::{sync::atomic::AtomicUsize, sync::atomic::Ordering};
use trames_shared::prelude::*;
use trames_shared::sync::ControlMutex as Mutex;

type InterruptTarget = Arc<dyn trames_execution::ExecutionInterrupt>;
pub(crate) type Execution =
    crate::lifecycle::group::Execution<crate::completion::Completion, InterruptTarget>;
type Release = crate::lifecycle::group::Release<crate::completion::Completion, InterruptTarget>;

fn complete(release: Release) {
    drop(release.interrupt);
    if let Some(wait) = release.migration {
        wait.finish();
    }
}

#[derive(Default)]
pub struct Group {
    pub(crate) posix_timers: trames_shared::Published<Arc<crate::timers::CpuSchedule>>,
    pub(crate) cpu_intervals: crate::timers::CpuIntervals<Mutex<[crate::timers::State; 2]>>,
    job_ids: crate::lifecycle::job::Ids,
    wait_children: trames_shared::Published<Weak<crate::children::Children>>,
    image_peak: AtomicUsize,
    controlling: trames_shared::Published<Weak<trames_vfs::ControllingTerminal>>,
    stops: crate::lifecycle::job::Stops,
    termination: crate::lifecycle::group::Termination,
    state: Mutex<State>,
    exit_ready: Arc<trames_shared::Readiness>,
    job_ready: trames_shared::Published<Arc<trames_shared::Readiness>>,
}
#[derive(Default)]
struct State {
    group: crate::lifecycle::group::TaskGroup<IoTask>,
    child: Weak<Child>,
    tgid: u32,
}
// ExecutionInterrupt is supplied by the backend; no CPU itself crosses here.
pub struct Lease {
    group: Arc<Group>,
    task: Arc<IoTask>,
    held: Option<bool>,
}
struct Publication {
    event: Option<Notice>,
    info: Info,
}
impl Publication {
    fn publish(self) {
        if let Some(event) = self.event {
            event.signal(17, self.info);
        }
    }
}
impl crate::lifecycle::group::Participant for IoTask {
    type Wait = crate::completion::Completion;
    type Interrupt = InterruptTarget;
    fn execution(&self) -> &Execution {
        &self.execution
    }
    fn cpu_time(&self) -> core::time::Duration {
        self.proc_view.elapsed()
    }
    fn io_usage(&self) -> crate::usage::IoUsage {
        self.io.snapshot()
    }
}
impl State {
    fn tasks(&self) -> Vec<Arc<IoTask>> {
        self.group.live_members().map(|(_, t)| t).collect()
    }
    fn acknowledge(&mut self) -> Option<Publication> {
        let signal = self.group.acknowledge()?;
        Some(Publication {
            event: self.child.upgrade().map(|c| c.stopped_quiet(signal)),
            info: Info {
                sender: self.tgid,
                uid: self.child.upgrade().map_or(0, |child| child.uid()),
                status: signal as i32,
                code: 5,
                ..Default::default()
            },
        })
    }
}
impl Group {
    pub fn job_ids(&self) -> (u32, u32) {
        self.job_ids.get()
    }
    pub fn set_job_ids(&self, group: u32, session: u32) {
        self.job_ids.set(group, session);
    }
    pub fn set_job_group(&self, group: u32) {
        self.job_ids.set_group(group);
    }
    pub fn set_job_session(&self, session: u32) {
        self.job_ids.set_session(session);
    }
    pub fn bind_controlling(&self, controlling: &Arc<trames_vfs::ControllingTerminal>) {
        self.controlling
            .get_or_publish(|| Arc::downgrade(controlling));
    }
    pub fn controlling(&self) -> Option<Arc<trames_vfs::ControllingTerminal>> {
        self.controlling.get()?.upgrade()
    }
}
impl Group {
    pub fn survivor(&self) -> Option<(u32, Arc<IoTask>)> {
        self.state.lock().unwrap().group.live_members().next()
    }
    /// Stop accepting signals/execution, but retain membership until the
    /// original resources and executor View have actually returned. Final
    /// completion is published only after every member finishes cleanup.
    pub(crate) fn begin_exit(
        &self,
        pid: u32,
        task: &Arc<IoTask>,
        status: i32,
        nonlast: bool,
        mark: impl FnOnce(),
    ) -> Option<bool> {
        let (notice, last) = {
            let mut state = self.state.lock().unwrap();
            let last = state.group.begin_exit(pid, task, status, nonlast, mark)?;
            (state.acknowledge(), last)
        };
        if let Some(notice) = notice {
            notice.publish();
        }
        Some(last)
    }
    /// Explicit group termination fixes the status before member cleanup;
    /// ordinary individual exits fix it when the last member begins exiting.
    pub fn begin_group_exit(&self, status: i32) {
        self.state.lock().unwrap().group.begin_group_exit(status);
    }
    /// Original members observe one terminal request at their next boundary.
    /// Kicks and readiness target existing executors; no owner RPC is needed.
    pub fn request_exit(&self, status: i32) -> i32 {
        let (status, targets) = self
            .state
            .lock()
            .unwrap()
            .group
            .request_exit(&self.termination, status);
        let Some(targets) = targets else {
            return status;
        };
        targets.deliver(|cpu| cpu.request_exit(), || {}, |task| task.wake_control());
        self.exit_ready.notify_atomic();
        if let Some(ready) = self.job_ready.get() {
            ready.notify_atomic();
        }
        status
    }
    /// Original terminal state also wakes dormant members' existing executor.
    /// Registration precedes the state check, so neither ordering loses a kill.
    pub fn subscribe_exit(
        &self,
        signal: &Arc<trames_shared::IoSignal>,
    ) -> trames_shared::IoSubscription {
        let subscription = self.exit_ready.subscribe(signal);
        if self.termination().is_some() {
            signal.notify();
        }
        subscription
    }
    pub fn subscribe_job(
        &self,
        signal: &Arc<trames_shared::IoSignal>,
    ) -> trames_shared::IoSubscription {
        self.job_ready
            .get_or_publish(Arc::default)
            .subscribe(signal)
    }
    pub fn termination(&self) -> Option<i32> {
        self.termination.pending()
    }
    /// Task birth checks the original fatal-group state at publication. A kill
    /// accepted after this check is ordered after that birth decision.
    pub fn permits_birth(&self) -> bool {
        !self.state.lock().unwrap().group.killed()
    }
    /// Namespace admission needs a predicate, not a retained task snapshot.
    pub fn has_other_member(&self, pid: u32) -> bool {
        self.state
            .lock()
            .unwrap()
            .group
            .live_members()
            .any(|(id, _)| id != pid)
    }
    pub fn members(&self) -> Vec<(u32, Arc<IoTask>)> {
        self.state.lock().unwrap().group.live_members().collect()
    }
    pub(crate) fn finish_exit(&self, pid: u32, task: &Arc<IoTask>) -> Option<i32> {
        let (notice, cleanup) = {
            let mut state = self.state.lock().unwrap();
            let cleanup = state.group.finish_exit(pid, task)?;
            (state.acknowledge(), cleanup)
        };
        task.kernel_stack.retire();
        complete(cleanup.release);
        if let Some(notice) = notice {
            notice.publish();
        }
        cleanup.status
    }
    pub fn pidfd(&self) -> Option<Arc<trames_vfs::PidFd>> {
        let state = self.state.lock().unwrap();
        let (child, id) = (state.child.upgrade()?, state.tgid);
        drop(state);
        Some(child.pidfd(id))
    }
    pub fn exit_status(&self) -> Option<i32> {
        let state = self.state.lock().unwrap();
        state.group.exit_status()
    }
    pub(crate) fn wait_child(&self) -> Option<Arc<Child>> {
        self.state.lock().unwrap().child.upgrade()
    }
    pub fn has_live_members(&self) -> bool {
        self.state.lock().unwrap().group.has_live_members()
    }
    /// Mask publication and execution entry meet on the original task. An
    /// already assigned caller waits for departure without holding a CPU.
    pub fn affinity(
        &self,
        task: &Arc<IoTask>,
        mask: impl Into<crate::placement::CpuSet>,
    ) -> Option<Arc<crate::completion::Completion>> {
        let mut mask = Some(mask.into());
        let migration = task.execution.migrate(
            || task.scheduling.exchange_affinity(&mut mask),
            Arc::default,
        )?;
        drop(mask);
        if let Some(target) = migration.target {
            target.request_exit();
        }
        task.wake_affinity();
        migration.wait
    }
    /// End a tickless user slice when another member arms CPU accounting.
    /// The interrupt may synchronously re-enter the group.
    pub(crate) fn cpu_deadline_changed(&self, caller: Option<&IoTask>) {
        let active = self.state.lock().unwrap().group.accounting_targets(caller);
        active.drain(|target| target.request_exit());
    }
    pub fn interrupt_member(&self, task: &IoTask) {
        let target = task.execution.interrupt_target();
        if let Some(target) = target {
            target.request_exit();
        }
    }
    pub fn quiescent(&self, task: &IoTask) -> bool {
        task.execution.quiescent()
    }
    /// Counts actual guest group-stop transitions, never host execution yields.
    pub fn stop_generation(&self) -> u64 {
        self.stops.generation()
    }
    pub(crate) fn current_stop(&self) -> Option<u64> {
        self.stops.current()
    }
    pub(crate) fn stop_event(&self) -> Option<(u32, u64)> {
        let state = self.state.lock().unwrap();
        let (signal, _) = state.group.stop()?;
        Some((signal, self.stops.generation()))
    }
    pub fn stopped(&self) -> bool {
        self.current_stop().is_some()
    }
    /// Orphan notifications require a completed job stop, after all active
    /// members have acknowledged it. A running member can still be quiescing.
    pub(crate) fn job_stop_complete(&self) -> bool {
        self.stopped() && matches!(self.state.lock().unwrap().group.stop(), Some((_, true)))
    }
    pub fn bind(&self, child: &Arc<Child>, parent: Option<&Arc<Group>>, tgid: u32, uid: u32) {
        child.bind_credentials(Arc::new(trames_vfs::CredentialState::new(
            trames_vfs::Credentials::user(uid, 0),
        )));
        self.bind_metadata(child, tgid);
        child.bind_parent_group(parent);
    }
    pub(crate) fn bind_metadata(&self, child: &Arc<Child>, tgid: u32) {
        let mut state = self.state.lock().unwrap();
        state.child = Arc::downgrade(child);
        state.tgid = tgid;
    }
    pub fn register(&self, task: &Arc<IoTask>, pid: u32) {
        let displaced = self.state.lock().unwrap().group.register(task, pid);
        if let Some(release) = displaced.and_then(|old| old.release) {
            complete(release);
        }
    }
    pub fn enter(self: &Arc<Self>, task: &Arc<IoTask>, pid: u32) -> Lease {
        self.enter_with_interrupt(task, pid, None).0
    }
    pub fn enter_with_interrupt(
        self: &Arc<Self>,
        task: &Arc<IoTask>,
        pid: u32,
        interrupt: Option<InterruptTarget>,
    ) -> (Lease, bool) {
        let binding = interrupt.is_some();
        let pending = match task.execution.enter(interrupt) {
            Ok(target) => target,
            Err(interrupt) => {
                // Only a previously unpublished thread needs membership.
                // The directory, initial hold and first lease are one birth.
                let mut state = self.state.lock().unwrap();
                state.group.hold(pid, task, false);
                task.execution
                    .enter(interrupt)
                    .unwrap_or_else(|_| panic!("unregistered execution"))
            }
        };
        let ready = !binding || !task.job_stopped();
        if let Some(target) = pending {
            target.request_exit();
        }
        (
            Lease {
                group: self.clone(),
                task: task.clone(),
                held: None,
            },
            ready,
        )
    }
    /// The stop publisher visits each member slot after publishing the
    /// generation. It either sees the returned hold or the returning CPU
    /// observes that generation and retries group acknowledgement.
    fn acknowledge_stop(&self) {
        if self.stopped() {
            let notice = self.state.lock().unwrap().acknowledge();
            if let Some(notice) = notice {
                notice.publish();
            }
        }
    }
    pub fn publish_hold(&self, pid: u32, task: &Arc<IoTask>, held: bool) {
        if !task.execution.hold(held) {
            self.state.lock().unwrap().group.hold(pid, task, held);
        }
        if !held {
            self.acknowledge_stop();
        }
    }
    pub(crate) fn retire(&self, pid: u32, original: &IoTask, mark: impl FnOnce()) {
        let (notice, removed) = {
            let mut s = self.state.lock().unwrap();
            mark();
            let Some(removed) = s.group.retire(pid, original) else {
                return;
            };
            (s.acknowledge(), removed)
        };
        if let Some(release) = removed.release {
            complete(release);
        }
        if let Some(notice) = notice {
            notice.publish();
        }
    }
    pub fn consume_stop(&self, signal: u32, take: impl FnOnce() -> bool) -> bool {
        let (targets, notice) = {
            let mut state = self.state.lock().unwrap();
            let Some(first) = state.group.begin_stop(signal, take) else {
                return false;
            };
            if first {
                self.stops.begin();
            }
            (state.group.targets(), state.acknowledge())
        };
        targets.deliver(
            |cpu| cpu.request_exit(),
            || {
                if let Some(notice) = notice {
                    notice.publish();
                }
            },
            |task| {
                task.trace_job_event(false);
                task.wake_control();
            },
        );
        true
    }
    /// Generation and enqueue share the group lock. CONT cannot discard a stop
    /// before a concurrent sender has actually put it in its original queue.
    pub fn generate<T>(&self, signal: u32, enqueue: impl FnOnce() -> T) -> T {
        self.generate_with_commit(signal, enqueue, |_| {})
    }
    /// Commit the producer's result after the group transaction but before
    /// parent notification, trace events, or a reentrant executor callback.
    pub(crate) fn generate_with_commit<T>(
        &self,
        signal: u32,
        enqueue: impl FnOnce() -> T,
        commit: impl FnOnce(&T),
    ) -> T {
        // Only stop/continue discard opposing signals. SIGKILL closes
        // admission after enqueue. Other signals need only the original
        // disposition and mailbox transaction, not a membership snapshot.
        if !crate::signal::group_transition(signal) {
            let value = enqueue();
            commit(&value);
            return value;
        }
        let (value, tasks, notice) = {
            let mut state = self.state.lock().unwrap();
            let tasks = state.tasks();
            for task in &tasks {
                crate::signal::discard_opposing(signal, |other| {
                    task.inbox.discard(other);
                    task.process().discard(other);
                });
            }
            let notice = if signal == 18 {
                self.stops.resume();
                state.group.resume().map(|resume| {
                    // An interrupted group stop reports STOPPED SIGCHLD, while
                    // its wait status records the subsequent continuation.
                    let event = state.child.upgrade().map(|child| {
                        if let Some(sig) = resume.interrupted {
                            let _ = child.stopped_quiet(sig);
                        }
                        child.continued_quiet()
                    });
                    Publication {
                        event,
                        info: Info {
                            sender: state.tgid,
                            uid: state.child.upgrade().map_or(0, |child| child.uid()),
                            status: resume.status,
                            code: resume.code,
                            ..Default::default()
                        },
                    }
                })
            } else {
                None
            };
            let value = enqueue();
            if signal == 9
                && tasks
                    .iter()
                    .any(|t| crate::lifecycle::Task::kill_pending(&**t))
            {
                state.group.kill();
            }
            (value, tasks, notice)
        };
        commit(&value);
        let resumed = notice.is_some();
        if let Some(notice) = notice {
            notice.publish();
        }
        if signal == 18 {
            // LISTEN observes CONT even without a completed group stop.
            // A cancelled pending STOP alone does not release a sleeper.
            for task in tasks {
                task.trace_job_event(true);
                if resumed || task.trace_control_pending() {
                    task.wake_control();
                }
            }
        }
        if matches!(signal, 9 | 18) {
            if let Some(ready) = self.job_ready.get() {
                ready.notify_atomic();
            }
        }
        value
    }
    pub(crate) fn auto_reap_children(&self) -> bool {
        self.live_task()
            .is_some_and(|task| task.auto_reap_children())
    }
    pub(crate) fn bind_wait_children(&self, children: &Arc<crate::children::Children>) {
        self.wait_children
            .get_or_publish(|| Arc::downgrade(children));
    }
    pub(crate) fn wait_children(&self) -> Option<Arc<crate::children::Children>> {
        self.wait_children.get()?.upgrade()
    }
    pub(crate) fn notify_child(&self, signo: u32, info: Info) {
        if signo != 17 {
            if let Some(task) = self.live_task() {
                let _ = task.job_signal(signo, true, info, false);
            }
            return;
        }
        let tasks = self.state.lock().unwrap().tasks();
        if let Some(first) = tasks.first() {
            if first.child_signal(info) {
                if let Some(task) = tasks.iter().find(|t| t.ready()) {
                    task.wake_control();
                }
            }
        }
    }
    /// Original process accounting includes retired threads; no host-wide clock
    /// or stopped-task wall time is charged to this process.
    pub fn cpu_time(&self) -> core::time::Duration {
        self.state.lock().unwrap().group.cpu_time()
    }
    pub(crate) fn io_usage(&self) -> crate::usage::IoUsage {
        self.state.lock().unwrap().group.io_usage()
    }
    pub fn retain_image_peak(&self, bytes: usize) {
        if bytes > self.image_peak() {
            self.image_peak.fetch_max(bytes, Ordering::Relaxed);
        }
    }
    pub(crate) fn image_peak(&self) -> usize {
        self.image_peak.load(Ordering::Relaxed)
    }
    pub(crate) fn usage(&self) -> crate::usage::Usage {
        self.state.lock().unwrap().group.usage(self.image_peak())
    }
    pub fn tasks(&self) -> Vec<Arc<IoTask>> {
        self.state.lock().unwrap().tasks()
    }
    pub fn parent(&self) -> Option<Arc<Group>> {
        let child = self.state.lock().unwrap().child.upgrade();
        child.and_then(|child| child.parent_group())
    }
    pub fn live_task(&self) -> Option<Arc<IoTask>> {
        let state = self.state.lock().unwrap();
        let task = state.group.live_members().next();
        task.map(|(_, t)| t)
    }
    pub(crate) fn any_masked(&self, bit: u64) -> bool {
        let state = self.state.lock().unwrap();
        let mut members = state.group.live_members();
        members.any(|(_, task)| task.mask() & bit != 0)
    }
    pub(crate) fn first_ready(&self) -> Option<Arc<IoTask>> {
        let state = self.state.lock().unwrap();
        let mut members = state.group.live_members();
        members.find(|(_, task)| task.ready()).map(|(_, task)| task)
    }
}
impl Lease {
    pub fn bind_interrupt(&self, interrupt: InterruptTarget) -> bool {
        let Ok(binding) = self.task.execution.bind_interrupt(interrupt) else {
            return false;
        };
        let ready = !self.task.job_stopped();
        if let Some(target) = binding.pending {
            target.request_exit();
        }
        ready
    }
    pub fn finish(mut self, held: Option<bool>) {
        self.held = held;
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(release) = self.task.execution.finish(self.held) {
            complete(release);
            self.group.acknowledge_stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signal::Signals;
    use core::sync::atomic::AtomicBool;

    #[test]
    fn cgroup_callbacks_follow_the_original_in_the_exec_rekey_window() {
        use trames_vfs::TaskSignal;
        let (leader, survivor, _) = family();
        let directory = crate::signal::IoDirectory::default();
        directory.publish(&leader, 42, 42, 1, 0, 0);
        directory.publish(&survivor, 43, 42, 1, 0, 0);
        let group = leader.lifecycle();
        let running = group.enter(&survivor, 43);
        let kick = Arc::new(Interrupt(AtomicBool::new(false)));
        assert!(running.bind_interrupt(kick.clone()));
        // Membership changes before the directory's numeric projection.
        group.register(&survivor, 42);
        leader.scheduling_changed();
        assert!(
            !kick.0.load(Ordering::Relaxed),
            "displaced leader kicked the successor"
        );
        assert!(leader.quiescent());
        assert!(!survivor.quiescent());
        survivor.scheduling_changed();
        assert!(kick.0.swap(false, Ordering::Relaxed));
        running.finish(Some(true));
        assert!(!survivor.quiescent());
        group.publish_hold(42, &leader, false);
        assert!(!survivor.quiescent(), "stale hold displaced the new leader");
        group.publish_hold(43, &survivor, false);
        assert!(survivor.quiescent());
        let members = group.members();
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].0, 42);
        assert!(Arc::ptr_eq(&members[0].1, &survivor));
    }

    #[test]
    fn displaced_leader_lease_cannot_finish_the_exec_survivor() {
        let (leader, survivor, _) = family();
        let group = leader.lifecycle();
        let stale = group.enter(&leader, 42);
        let running = group.enter(&survivor, 43);
        let wait = group.affinity(&survivor, 2).unwrap();
        group.register(&survivor, 42);
        #[derive(Default)]
        struct Kick(AtomicBool);
        impl trames_execution::ExecutionInterrupt for Kick {
            fn request_exit(&self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let kick = Arc::new(Kick::default());
        assert!(running.bind_interrupt(kick.clone()));
        assert!(
            kick.0.swap(false, Ordering::Relaxed),
            "migration preceded interrupt binding"
        );
        assert!(!stale.bind_interrupt(Arc::new(Kick::default())));
        drop(stale);
        group.interrupt_member(&survivor);
        assert!(kick.0.load(Ordering::Relaxed));
        assert!(
            !wait.finished(),
            "old lease consumed the survivor's migration"
        );
        assert!(!group.quiescent(&survivor));
        drop(running);
        assert!(wait.finished());
        assert!(group.quiescent(&survivor));
    }

    #[test]
    fn affinity_completion_follows_original_running_lease_across_rekey_and_exit() {
        let (a, b, _) = family();
        let group = a.lifecycle();
        let lease = group.enter(&a, 42);
        let first = group.affinity(&a, 2).unwrap();
        let second = group.affinity(&a, 1).unwrap();
        assert!(group.affinity(&b, 4).is_none());
        assert!(!first.finished() && !second.finished());
        group.register(&a, 99);
        drop(lease);
        assert!(first.finished() && second.finished());
        assert_eq!(a.scheduling.affinity(), 1);
        assert_eq!(b.scheduling.affinity(), 4);
        let lease = group.enter(&a, 99);
        let retiring = group.affinity(&a, 2).unwrap();
        assert!(a.try_exit(99, 0).is_some());
        a.finish_exit(99);
        assert!(retiring.finished());
        drop(lease);
    }

    #[test]
    fn registered_cpus_can_change_affinity_and_return_during_a_membership_transaction() {
        let (a, _b, _child) = family();
        let group = a.lifecycle();
        let directory = group.state.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let owner = group.clone();
        let a = a.clone();
        let actor = std::thread::spawn(move || {
            let lease = owner.enter(&a, 42);
            let one = owner.affinity(&a, 2).unwrap();
            let two = owner.affinity(&a, 4).unwrap();
            assert!(Arc::ptr_eq(&one, &two));
            assert!(!two.finished());
            lease.finish(Some(true));
            assert!(two.finished());
            assert!(!owner.quiescent(&a));
            owner.publish_hold(42, &a, false);
            assert!(owner.quiescent(&a));
            let next = owner.enter(&a, 42);
            let three = owner.affinity(&a, 1).unwrap();
            assert!(!Arc::ptr_eq(&one, &three));
            one.finish();
            assert!(!three.finished());
            drop(next);
            assert!(three.finished());
            let _ = tx.send(());
        });
        let result = rx.recv_timeout(core::time::Duration::from_secs(3));
        drop(directory);
        actor.join().unwrap();
        result.expect("an existing execution required the membership transaction");
    }

    #[test]
    fn affinity_wait_callbacks_can_reenter_the_original_group_after_departure() {
        struct Wake {
            group: Arc<Group>,
            task: Arc<IoTask>,
            seen: core::sync::atomic::AtomicUsize,
        }
        impl trames_vfs::IoWake for Wake {
            fn wake_io(&self, _: &Arc<trames_vfs::IoSignal>) {
                assert!(self.group.quiescent(&self.task));
                self.seen.fetch_add(1, Ordering::Relaxed);
            }
        }
        let (a, _, _) = family();
        let group = a.lifecycle();
        let lease = group.enter(&a, 42);
        let wait = group.affinity(&a, 2).unwrap();
        let wake = Arc::new(Wake {
            group: group.clone(),
            task: a.clone(),
            seen: Default::default(),
        });
        let erased: Arc<dyn trames_vfs::IoWake> = wake.clone();
        let signal = trames_vfs::IoSignal::new(7, Arc::downgrade(&erased));
        let _subscription = wait.listen(&signal).unwrap();
        let second = group.affinity(&a, 4).unwrap();
        let other = trames_vfs::IoSignal::new(8, Arc::downgrade(&erased));
        let cancelled = trames_vfs::IoSignal::new(9, Arc::downgrade(&erased));
        let _observer = second.listen(&other).unwrap();
        drop(second.listen(&cancelled).unwrap());
        drop(lease);
        assert!(signal.ready() && other.ready() && !cancelled.ready());
        assert!(wait.finished());
        signal.reset();
        assert!(wait.listen(&signal).is_none());
        wait.finish();
        assert!(!signal.ready());
        assert_eq!(wake.seen.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn late_displaced_leader_exit_preserves_successor_and_its_current_usage() {
        use core::time::Duration;
        let (a, b, _child) = family();
        let routes = crate::signal::IoRoutes::default();
        routes.directory.publish(&a, 42, 42, 42, 1000, 1000);
        routes.directory.publish(&b, 43, 42, 42, 1000, 1000);
        let group = a.lifecycle();
        a.proc_view.account(Duration::from_secs(2), 0);
        b.proc_view.account(Duration::from_secs(3), 1);
        a.io.complete(63, 0, Ok(7));
        b.io.complete(64, 0, Ok(8));
        routes.directory.publish(&b, 42, 42, 42, 1000, 1000);
        assert_eq!(group.cpu_time(), Duration::from_secs(5));
        a.exit();
        assert!(group.has_live_members());
        assert!(Arc::ptr_eq(&group.live_task().unwrap(), &b));
        b.proc_view.account(Duration::from_secs(1), 1);
        b.io.complete(63, 0, Ok(3));
        assert_eq!(group.usage().cpu, Duration::from_secs(6));
        assert_eq!(
            group.usage().io.text(),
            b"rchar: 10\nwchar: 8\nsyscr: 2\nsyscw: 1\n"
        );
        b.exit();
        assert!(!group.has_live_members());
        assert_eq!(group.usage().cpu, Duration::from_secs(6));
    }
    #[test]
    fn execution_interrupts_and_released_handles_run_after_unlock() {
        struct Probe {
            group: Weak<Group>,
            calls: Arc<AtomicUsize>,
            drops: Arc<AtomicUsize>,
            blocked: Arc<AtomicUsize>,
        }
        impl Probe {
            fn check(&self) {
                let group = self.group.upgrade().unwrap();
                if group.state.try_lock().is_err() {
                    self.blocked.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        impl trames_execution::ExecutionInterrupt for Probe {
            fn request_exit(&self) {
                self.check();
                self.calls.fetch_add(1, Ordering::Relaxed);
            }
        }
        impl Drop for Probe {
            fn drop(&mut self) {
                self.check();
                self.drops.fetch_add(1, Ordering::Relaxed);
            }
        }
        let (a, b, _child) = family();
        let group = a.lifecycle();
        let (calls, drops, blocked) = (
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
        );
        let probe = || {
            Arc::new(Probe {
                group: Arc::downgrade(group),
                calls: calls.clone(),
                drops: drops.clone(),
                blocked: blocked.clone(),
            })
        };
        let first = group.enter(&a, 42);
        let second = group.enter(&b, 43);
        assert!(first.bind_interrupt(probe()));
        assert!(first.bind_interrupt(probe()));
        assert!(second.bind_interrupt(probe()));
        group.interrupt_member(&a);
        let wait = group.affinity(&a, 2).unwrap();
        assert!(!wait.finished());
        assert!(group.consume_stop(19, || true));
        group.request_exit(9);
        assert_eq!(calls.load(Ordering::Relaxed), 6);
        drop(first);
        assert!(wait.finished());
        drop(second);
        assert_eq!(drops.load(Ordering::Relaxed), 3);
        assert_eq!(blocked.load(Ordering::Relaxed), 0);
    }
    fn family() -> (Arc<IoTask>, Arc<IoTask>, Arc<Child>) {
        let a = Arc::new(IoTask::default());
        let b = Arc::new(IoTask::default());
        b.share_process(&a);
        let group = a.lifecycle();
        group.register(&a, 42);
        group.register(&b, 43);
        let child = Arc::new(Child::default());
        group.bind(&child, None, 42, 1000);
        (a, b, child)
    }
    #[test]
    fn normal_generation_skips_group_transaction_but_job_control_remains_serialized() {
        let (a, _b, _child) = family();
        let group = a.lifecycle();
        for sig in 1..=64 {
            let free = group.generate(sig, || group.state.try_lock().is_ok());
            assert_eq!(free, !matches!(sig, 9 | 18..=22), "signal {sig}");
        }
    }

    #[test]
    fn ordinary_and_control_wakes_allow_rebinding_and_skip_masked_peers() {
        struct Target {
            task: Arc<IoTask>,
            next: std::sync::OnceLock<Arc<trames_shared::IoSignal>>,
            calls: AtomicUsize,
        }
        impl trames_shared::IoWake for Target {
            fn wake_io(&self, _: &Arc<trames_shared::IoSignal>) {
                assert!(self.task.lifecycle().state.try_lock().is_ok());
                self.calls.fetch_add(1, Ordering::Relaxed);
                self.task.set_wake(self.next.get().unwrap());
            }
        }
        let (first, task, _child) = family();
        first.publish_mask(1 << 9);
        let target = Arc::new(Target {
            task: task.clone(),
            next: Default::default(),
            calls: AtomicUsize::new(0),
        });
        let wake: Arc<dyn trames_shared::IoWake> = target.clone();
        let original = trames_shared::IoSignal::new(1, Arc::downgrade(&wake));
        let replacement = trames_shared::IoSignal::new(2, Arc::downgrade(&wake));
        assert!(target.next.set(replacement.clone()).is_ok());
        task.set_wake(&original);
        first.job_signal(10, true, Info::default(), false).unwrap();
        assert!(original.ready());
        assert!(!replacement.ready());
        task.wake_control();
        assert!(replacement.ready());
        assert_eq!(target.calls.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn group_exit_request_preserves_every_status_bit_and_notifies_once() {
        for status in [0, 9, 255 << 8, i32::MAX, i32::MIN, -1] {
            let (a, _peer, _) = family();
            let group = a.lifecycle();
            let running = group.enter(&a, 42);
            let kick = Arc::new(Interrupt(AtomicBool::new(false)));
            assert!(running.bind_interrupt(kick.clone()));
            group.begin_group_exit(status);
            assert_eq!(group.termination(), None);
            assert_eq!(group.request_exit(9), status);
            assert!(kick.0.swap(false, Ordering::Relaxed));
            assert_eq!(group.termination(), Some(status));
            assert_eq!(group.request_exit(1), status);
            assert!(!kick.0.load(Ordering::Relaxed));
            assert_eq!(group.exit_status(), None);
        }
    }

    #[test]
    fn accepted_group_exit_closes_new_task_publication() {
        let (a, _, _) = family();
        let group = a.lifecycle();
        assert!(group.permits_birth());
        assert_eq!(group.request_exit(17), 17);
        assert!(!group.permits_birth());
        assert_eq!(group.request_exit(23), 17);
        assert!(!group.permits_birth());
    }
    #[test]
    fn stop_acknowledgement_waits_for_running_members_and_original_kernel_work() {
        let (a, b, child) = family();
        let group = a.lifecycle();
        let first = group.enter(&a, 42);
        let second = group.enter(&b, 43);
        assert!(group.consume_stop(19, || true));
        assert!(group.stopped());
        assert_eq!(child.pending(), None);
        first.finish(Some(false));
        assert_eq!(child.pending(), None);
        second.finish(Some(true)); // accepted disk work still owns this task
        assert_eq!(child.pending(), None);
        group.publish_hold(43, &b, false);
        assert_eq!(child.pending(), Some((19 << 8) | 0x7f));
        a.job_signal(18, true, Info::default(), false).unwrap();
        assert!(!group.stopped());
        assert_eq!(child.pending(), Some(0xffff));
    }
    struct Interrupt(AtomicBool);
    impl trames_execution::ExecutionInterrupt for Interrupt {
        fn request_exit(&self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    #[test]
    fn process_clock_activation_interrupts_only_running_peers_and_retires_the_wait() {
        let (a, b, _) = family();
        let group = a.lifecycle();
        let caller = group.enter(&a, 42);
        let peer = group.enter(&b, 43);
        let local = Arc::new(Interrupt(AtomicBool::new(false)));
        let remote = Arc::new(Interrupt(AtomicBool::new(false)));
        assert!(caller.bind_interrupt(local.clone()));
        assert!(peer.bind_interrupt(remote.clone()));
        let wait =
            crate::timers::CpuSleep::new(&a, core::time::Duration::from_secs(4), false).unwrap();
        assert!(b.has_cpu_deadline());
        assert!(remote.0.swap(false, Ordering::Relaxed));
        assert!(!local.0.load(Ordering::Relaxed));
        drop(wait);
        assert!(!b.has_cpu_deadline());
        drop(peer);
        let _wait =
            crate::timers::CpuSleep::new(&a, core::time::Duration::from_secs(1), false).unwrap();
        assert!(!remote.0.load(Ordering::Relaxed));
    }
    #[test]
    fn backend_interrupt_binding_closes_both_stop_entry_races_without_stopping_peers() {
        let (a, b, child) = family();
        let group = a.lifecycle();
        let first = group.enter(&a, 42);
        let second = group.enter(&b, 43);
        let interrupt = Arc::new(Interrupt(AtomicBool::new(false)));
        assert!(first.bind_interrupt(interrupt.clone()));
        let unrelated = Arc::new(IoTask::default());
        let peer = unrelated.lifecycle().enter(&unrelated, 80);
        assert!(group.consume_stop(19, || true));
        assert!(interrupt.0.load(Ordering::Relaxed));
        assert!(!second.bind_interrupt(Arc::new(Interrupt(AtomicBool::new(false)))));
        assert!(!unrelated.lifecycle().stopped());
        drop(first);
        drop(second);
        assert_eq!(child.pending(), Some((19 << 8) | 0x7f));
        drop(peer);
    }
    #[test]
    fn pending_kill_prevents_a_late_stop_acknowledgement() {
        let (a, _, child) = family();
        let lease = a.lifecycle().enter(&a, 42);
        a.lifecycle().consume_stop(19, || true);
        a.job_signal(9, true, Info::default(), true).unwrap();
        lease.finish(Some(false));
        assert_eq!(child.pending(), None);
    }
    #[test]
    fn continuation_during_group_stop_preserves_latest_wait_event_and_notification() {
        let (a, _, child) = family();
        let parent = Signals::default();
        parent.publish_policy(&Default::default(), false);
        parent.io.lifecycle().register(&parent.io, 7);
        a.lifecycle()
            .bind(&child, Some(parent.io.lifecycle()), 42, 1000);
        let lease = a.lifecycle().enter(&a, 42);
        a.lifecycle().consume_stop(19, || true);
        assert_eq!(child.pending(), None);
        a.job_signal(18, true, Info::default(), false).unwrap();
        let info = parent.io.process().take(17).unwrap();
        assert_eq!((info.sender, info.status, info.code), (42, 19, 5));
        assert_eq!(child.pending(), Some(0xffff));
        lease.finish(Some(false));
        assert_eq!(child.pending(), Some(0xffff));
        assert!(!a.lifecycle().stopped());
    }
    #[test]
    fn exec_rekeys_the_original_member_and_replaces_the_retired_leader() {
        let (a, b, child) = family();
        let lease = b.lifecycle().enter(&b, 43);
        a.lifecycle().register(&b, 42);
        assert_eq!(
            a.lifecycle()
                .state
                .lock()
                .unwrap()
                .group
                .originals()
                .count(),
            1
        );
        b.lifecycle().consume_stop(19, || true);
        assert_eq!(child.pending(), None);
        drop(lease);
        assert_eq!(child.pending(), Some((19 << 8) | 0x7f));
    }
    #[test]
    fn concurrent_stop_and_continue_generation_never_leave_opposing_pending_signals() {
        let (a, b, _) = family();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for _ in 0..500 {
                    a.job_signal(19, true, Info::default(), false).unwrap();
                }
            });
            scope.spawn(|| {
                for _ in 0..500 {
                    b.job_signal(18, false, Info::default(), false).unwrap();
                }
            });
        });
        let pending = a.pending_bits() | b.pending_bits();
        assert_ne!(pending & ((1 << 17) | (1 << 18)), (1 << 17) | (1 << 18));
    }
    #[test]
    fn final_status_waits_for_original_cleanup_and_ignores_finish_order() {
        for group_exit in [false, true] {
            let (leader, peer, _) = family();
            let group = leader.lifecycle();
            leader.begin_exit(42, 11 << 8);
            if group_exit {
                group.begin_group_exit(31 << 8);
                group.begin_group_exit(9);
            }
            peer.begin_exit(43, 37 << 8);
            assert!(group.survivor().is_none());
            assert_eq!(peer.finish_exit(43), None);
            assert_eq!(group.exit_status(), None);
            let expected = if group_exit { 31 } else { 37 } << 8;
            assert_eq!(leader.finish_exit(42), Some(expected));
            assert_eq!(group.exit_status(), Some(expected));
            assert_eq!(leader.finish_exit(42), None, "one completion publication");
        }
    }
    #[test]
    fn stale_cleanup_cannot_retire_a_rekeyed_original_member() {
        let (leader, peer, _) = family();
        leader.begin_exit(42, 11 << 8);
        leader.lifecycle().register(&peer, 42);
        assert_eq!(leader.finish_exit(42), None);
        assert_eq!(leader.lifecycle().survivor().unwrap().0, 42);
        assert!(peer.live());
    }
    #[test]
    fn late_owner_hold_publication_cannot_resurrect_a_retired_member() {
        let (leader, peer, _) = family();
        let group = leader.lifecycle();
        leader.begin_exit(42, 11 << 8);
        assert_eq!(leader.finish_exit(42), None);
        group.publish_hold(42, &leader, false);
        peer.begin_exit(43, 37 << 8);
        assert_eq!(peer.finish_exit(43), Some(37 << 8));
        assert_eq!(group.exit_status(), Some(37 << 8));
    }
}

#[cfg(test)]
mod cpu_clock_regression {
    use super::*;
    #[test]
    fn process_clock_keeps_retired_original_threads_and_does_not_charge_other_groups() {
        let group = Group::default();
        let a = Arc::new(IoTask::default());
        let b = Arc::new(IoTask::default());
        let unrelated = IoTask::default();
        group.register(&a, 1);
        group.register(&b, 2);
        a.proc_view.account(core::time::Duration::from_secs(2), 0);
        b.proc_view.account(core::time::Duration::from_secs(3), 1);
        unrelated
            .proc_view
            .account(core::time::Duration::from_secs(99), 2);
        assert_eq!(group.cpu_time(), core::time::Duration::from_secs(5));
        assert_eq!(group.begin_exit(2, &b, 0, false, || {}), Some(false));
        group.finish_exit(2, &b);
        drop(b);
        assert_eq!(group.cpu_time(), core::time::Duration::from_secs(5));
        a.proc_view.account(core::time::Duration::from_secs(1), 1);
        assert_eq!(group.cpu_time(), core::time::Duration::from_secs(6));
    }
}
