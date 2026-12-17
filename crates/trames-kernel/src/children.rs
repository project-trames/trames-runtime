// SPDX-License-Identifier: GPL-3.0-or-later
//! Original parent/child wait relationships, independent of CPU custody.
//! Waiters serialize only against siblings and event consumers of this parent.
use crate::files::pid::descriptor::WaitKey;
pub use crate::lifecycle::wait::{ExitSignal, Wait};
use crate::lifecycle::{
    members::Members,
    wait::{
        exit::{Batch, Completion, Observation},
        output::Output,
        Record,
    },
};
use crate::user_access::{Failure, View};
use alloc::{sync::Arc, sync::Weak};
use core::{sync::atomic::AtomicBool, sync::atomic::Ordering};
use trames_memory::CpuMemory;
use trames_shared::prelude::*;
use trames_shared::sync::ControlMutex as Mutex;
use trames_shared::Readiness;
use trames_vfs::{Errno, IoSignal, IoSubscription, PidNamespace};
mod call;
pub use call::WaitCall;

#[derive(Default)]
pub struct Children {
    entries: Mutex<Members<Child>>,
    changed: Arc<Readiness>,
    reaped: AtomicBool,
    collected: Mutex<crate::usage::Usage>,
}
#[derive(Default)]
pub struct Child(Mutex<State>);
type OnReap = Box<dyn FnOnce() + Send>;
type Cleanup = Completion<Batch<OnReap>, Arc<trames_vfs::PidFd>>;
pub(crate) struct Notice(
    Option<Arc<Children>>,
    Weak<crate::task_control::Group>,
    Cleanup,
);
impl Notice {
    fn deliver(self) -> Weak<crate::task_control::Group> {
        self.2.deliver(
            |batch| batch.drain(|retire| retire()),
            |pid, reaped| pid.publish(reaped),
        );
        if let Some(parent) = self.0 {
            parent.changed.notify_locked();
        }
        self.1
    }
    pub fn notify(self) {
        self.deliver();
    }
    pub fn signal(self, signo: u32, info: crate::signal::Info) {
        let group = self.deliver();
        if signo != 0 {
            if let Some(parent) = group.upgrade() {
                parent.notify_child(signo, info);
            }
        }
    }
}
#[derive(Default)]
struct State {
    record: Record,
    credentials: Arc<trames_vfs::CredentialState>,
    parent: Weak<Children>,
    parent_group: Weak<crate::task_control::Group>,
    observer: Option<Box<Observation<Child>>>,
    on_reap: Batch<OnReap>,
    pidfd: Option<Arc<trames_vfs::PidFd>>,
    presence: crate::task::Visibility,
    group_usage: Weak<crate::task_control::Group>,
    children_usage: Weak<Children>,
    exit_usage: crate::usage::Usage,
}
impl Child {
    /// Allocated only when an application requests a process descriptor.
    pub fn pidfd(&self, id: u32) -> Arc<trames_vfs::PidFd> {
        let mut state = self.0.lock().unwrap();
        let exited = state.record.exited || state.observer.as_ref().is_some_and(|o| o.exited());
        let reaped = state.record.reaped;
        let key = *state.record.pidfd_key.get_or_insert_with(WaitKey::fresh);
        state
            .pidfd
            .get_or_insert_with(|| Arc::new(trames_vfs::PidFd::with_key(id, key, exited, reaped)))
            .clone()
    }

    /// Registration can race wait or automatic reaping. Destroy original resources
    /// outside family/child locks, exactly once in either ordering.
    pub fn on_reap(&self, retire: Box<dyn FnOnce() + Send>) {
        let mut state = self.0.lock().unwrap();
        if state.record.reaped {
            drop(state);
            retire();
        } else {
            // A nonleader exec may replace a retired leader and keep its wait event.
            state.on_reap.append(retire);
        }
    }

    pub fn bind_birth(
        &self,
        presence: &Arc<crate::task::Presence>,
        owner: &Arc<crate::task_parent::Parentage>,
        signal: ExitSignal,
    ) {
        let mut state = self.0.lock().unwrap();
        state.presence = presence.visibility();
        state.record.owner = Some(owner.clone());
        state.record.exit_signal = signal;
    }
    pub fn exit_signal(&self) -> ExitSignal {
        self.0.lock().unwrap().record.exit_signal
    }
    pub fn exec(&self) {
        let mut state = self.0.lock().unwrap();
        if state.record.exec() {
            let parent = state.parent.upgrade();
            drop(state);
            if let Some(parent) = parent {
                parent.changed.notify_locked();
            }
        }
    }
    pub(crate) fn bind_usage(
        &self,
        group: &Arc<crate::task_control::Group>,
        children: &Arc<Children>,
    ) {
        // A nominated debugger can wait on a guest that never forked from it.
        group.bind_wait_children(children);
        let mut state = self.0.lock().unwrap();
        state.group_usage = Arc::downgrade(group);
        state.children_usage = Arc::downgrade(children);
    }
    pub fn uid(&self) -> u32 {
        self.0.lock().unwrap().credentials.read().uid
    }
    pub fn bind_credentials(&self, credentials: Arc<trames_vfs::CredentialState>) {
        self.0.lock().unwrap().credentials = credentials;
    }
    pub(crate) fn parent_group(&self) -> Option<Arc<crate::task_control::Group>> {
        self.0.lock().unwrap().parent_group.upgrade()
    }
    pub(crate) fn bind_parent_group(&self, parent: Option<&Arc<crate::task_control::Group>>) {
        self.0.lock().unwrap().parent_group = parent.map_or_else(Weak::new, Arc::downgrade);
    }
    pub fn bind_presence(&self, presence: &Arc<crate::task::Presence>) {
        self.0.lock().unwrap().presence = presence.visibility();
    }
    /// Parentage changes are structural lifecycle operations. Never hold a
    /// child lock while acquiring a parent's membership lock or calling wakes.
    pub fn attach(self: &Arc<Self>, parent: Option<&Arc<Children>>, id: u32, group: u32, uid: u32) {
        let signal_parent = self.parent_group();
        let credentials = Arc::new(trames_vfs::CredentialState::new(
            trames_vfs::Credentials::user(uid, 0),
        ));
        for notice in self.attach_quiet(
            parent,
            signal_parent.as_ref(),
            id,
            group,
            &credentials,
            None,
        ) {
            notice.notify();
        }
    }
    pub(crate) fn attach_quiet(
        self: &Arc<Self>,
        parent: Option<&Arc<Children>>,
        signal_parent: Option<&Arc<crate::task_control::Group>>,
        id: u32,
        group: u32,
        credentials: &Arc<trames_vfs::CredentialState>,
        adopter: Option<u32>,
    ) -> Vec<Notice> {
        let mut notices = Vec::new();
        let (previous, previous_id) = {
            let mut state = self.0.lock().unwrap();
            if let Some(tid) = adopter {
                if let Some(owner) = &state.record.owner {
                    owner.set_parent_thread(tid);
                }
                state.record.exit_signal = Default::default();
            }
            let previous_id = state.record.id;
            let group_changed = state.record.group != group;
            state.record.id = id;
            state.record.group = group;
            state.credentials = credentials.clone();
            state.parent_group = signal_parent.map_or_else(Weak::new, Arc::downgrade);
            let next = parent.map_or_else(Weak::new, Arc::downgrade);
            if Weak::ptr_eq(&state.parent, &next) {
                drop(state);
                if group_changed || previous_id != id {
                    if let Some(parent) = parent {
                        if previous_id != id {
                            let mut members = parent.entries.lock().unwrap();
                            members.rekey(previous_id, id, self);
                        }
                        notices.push(Notice(Some(parent.clone()), Weak::new(), Cleanup::Empty));
                    }
                }
                return notices;
            }
            state.record.traced_by_parent = false;
            state.record.trap = None;
            (core::mem::replace(&mut state.parent, next), previous_id)
        };
        if let Some(old) = previous.upgrade() {
            old.entries.lock().unwrap().detach(previous_id, self);
            notices.push(Notice(Some(old), Weak::new(), Cleanup::Empty));
        }
        if let Some(parent) = parent {
            if let Some(group) = signal_parent {
                group.bind_wait_children(parent);
            }
            parent.entries.lock().unwrap().attach(id, self);
            notices.push(Notice(Some(parent.clone()), Weak::new(), Cleanup::Empty));
        }
        notices
    }
    fn publish_quiet(&self, status: Option<i32>, exited: bool) -> Notice {
        let parent = {
            let mut state = self.0.lock().unwrap();
            if !state.record.publish(status, exited) {
                return Notice(None, Weak::new(), Cleanup::Empty);
            }
            (
                state.parent.upgrade(),
                state.parent_group.clone(),
                exited.then(|| state.pidfd.clone()).flatten(),
            )
        };
        let mut callbacks = Cleanup::Empty;
        callbacks.push(None, parent.2.map(|pid| (pid, false)));
        Notice(parent.0, parent.1, callbacks)
    }
    fn publish(&self, status: Option<i32>, exited: bool) {
        self.publish_quiet(status, exited).notify();
    }
    pub(crate) fn thread_source(task: &crate::signal::IoTask, tid: u32) -> Arc<Child> {
        Arc::new(Child(Mutex::new(State {
            record: Record {
                id: tid,
                group: task.group(),
                thread_source: true,
                ..Default::default()
            },
            credentials: task.credentials().clone(),
            group_usage: Arc::downgrade(task.lifecycle()),
            ..Default::default()
        })))
    }
    pub(crate) fn observe(
        self: &Arc<Self>,
        tracer: &crate::signal::IoTask,
        family: &Arc<Children>,
    ) -> Result<Arc<Self>, Errno> {
        let mut entries = family.entries.lock().unwrap();
        let mut real = self.0.lock().unwrap();
        if real.record.exited
            || real.record.reaped
            || real.observer.is_some()
            || entries.observed(real.record.id)
        {
            return Err(Errno(3));
        }
        // The debugger has a distinct wait record, but targets the original
        // process even if its first pidfd is opened after ptrace attachment.
        let key = *real.record.pidfd_key.get_or_insert_with(WaitKey::fresh);
        // Keep one PID identity available through an observed thread's exit,
        // including descriptors first opened after the observer was installed.
        if real.record.thread_source && real.pidfd.is_none() {
            real.pidfd = Some(Arc::new(trames_vfs::PidFd::with_key(
                real.record.id,
                key,
                false,
                false,
            )));
        }
        let owner = Arc::new(crate::task_parent::Parentage::default());
        owner.set_parent_thread(tracer.tid());
        let source = Arc::downgrade(self);
        let queue = Arc::downgrade(family);
        let id = real.record.id;
        let wait = Arc::new_cyclic(|observer: &Weak<Child>| {
            let identity = observer.clone();
            Self(Mutex::new(State {
                record: Record {
                    id: real.record.id,
                    pidfd_key: Some(key),
                    group: real.record.group,
                    owner: Some(owner),
                    traced_by_parent: true,
                    observer_only: true,
                    ..Default::default()
                },
                credentials: real.credentials.clone(),
                group_usage: real.group_usage.clone(),
                children_usage: real.children_usage.clone(),
                parent: Arc::downgrade(family),
                parent_group: Arc::downgrade(tracer.lifecycle()),
                on_reap: Batch::One(Box::new(move || {
                    if let Some(queue) = queue.upgrade() {
                        let detached = queue.entries.lock().unwrap().unobserve(id, &identity);
                        drop(detached);
                    }
                    if let (Some(real), Some(wait)) = (source.upgrade(), identity.upgrade()) {
                        real.finish_observation(&wait);
                    }
                })),
                ..Default::default()
            }))
        });
        entries.observe(id, wait.clone());
        real.observer = Some(Box::new(Observation::new(wait.clone())));
        Ok(wait)
    }
    fn finish_observation(&self, wait: &Arc<Child>) {
        let mut real = self.0.lock().unwrap();
        let Some((status, policy)) = Observation::acknowledge(&mut real.observer, wait) else {
            return;
        };
        let info = crate::family::exit_info(real.record.id, real.credentials.read().uid, status);
        let (notice, signo, _) = Self::finish_status(&mut real, status, policy);
        drop(real);
        notice.signal(signo, info);
    }
    pub(crate) fn trace_by_parent(&self, parent: &Arc<Children>) -> Result<Notice, Errno> {
        let mut state = self.0.lock().unwrap();
        if state.record.reaped
            || state.record.exited
            || state.parent.as_ptr() != Arc::as_ptr(parent)
        {
            return Err(Errno(3));
        }
        state.record.traced_by_parent = true;
        Ok(Notice(Some(parent.clone()), Weak::new(), Cleanup::Empty))
    }
    pub(crate) fn detach_trace(&self) -> Notice {
        let mut state = self.0.lock().unwrap();
        let mut cleanup = Cleanup::Empty;
        if state.record.detach_trace() {
            let target = state
                .pidfd
                .as_ref()
                .filter(|_| state.record.exited)
                .map(|pid| (pid.clone(), true));
            cleanup.push(state.on_reap.take(), target);
        }
        Notice(state.parent.upgrade(), Weak::new(), cleanup)
    }
    pub(crate) fn trace_event(&self, signal: Option<i32>) -> Notice {
        let mut state = self.0.lock().unwrap();
        if !state.record.trace_event(signal) {
            return Notice(None, Weak::new(), Cleanup::Empty);
        }
        Notice(
            state.parent.upgrade(),
            state.parent_group.clone(),
            Cleanup::Empty,
        )
    }
    pub(crate) fn stopped_quiet(&self, signal: u32) -> Notice {
        self.publish_quiet(Some(((signal as i32) << 8) | 0x7f), false)
    }
    pub(crate) fn continued_quiet(&self) -> Notice {
        self.publish_quiet(Some(0xffff), false)
    }
    pub fn stopped(&self, signal: u32) {
        self.publish(Some(((signal as i32) << 8) | 0x7f), false);
    }
    pub fn continued(&self) {
        self.publish(Some(0xffff), false);
    }
    pub fn exited(&self, status: i32) {
        self.publish(Some(status), true);
    }
    /// Complete once, or re-notify an already exited child after adoption.
    /// Parent identity, status and automatic reaping form one child transaction.
    pub(crate) fn finish_quiet(
        &self,
        status: Option<i32>,
        parent: Option<(bool, u64)>,
        usage: Option<crate::usage::Usage>,
    ) -> Option<(Notice, u32, i32)> {
        let mut state = self.0.lock().unwrap();
        let thread_pidfd = state
            .record
            .thread_source
            .then(|| state.pidfd.clone())
            .flatten();
        if let Some(observer) = state.observer.as_mut() {
            let (wait, status) = observer.forward(status, parent)?;
            // The observer can remain waitable after the executor and its
            // thread record have been released.
            if let Some(pidfd) = thread_pidfd {
                wait.0.lock().unwrap().pidfd = Some(pidfd);
            }
            state.record.event = None;
            state.record.stopped = false;
            if let Some(usage) = usage {
                state.exit_usage = usage;
            }
            let mut exit = wait.finish_quiet(Some(status), None, usage);
            // A thread observer's own finish already publishes the same
            // descriptor. A process observer has an independent record.
            if !state.record.thread_source {
                if let (Some(pid), Some((notice, _, _))) = (&state.pidfd, exit.as_mut()) {
                    notice.2.push(None, Some((pid.clone(), false)));
                }
            }
            return exit;
        }
        if state.record.reaped || status.is_some() == state.record.exited {
            return None;
        }
        if let Some(usage) = usage {
            state.exit_usage = usage;
        }
        let status = status.or(state.record.event)?;
        Some(Self::finish_status(&mut state, status, parent))
    }
    fn finish_status(
        state: &mut State,
        status: i32,
        parent: Option<(bool, u64)>,
    ) -> (Notice, u32, i32) {
        let signo = state.record.finish(status, parent);
        let auto_reap = state.record.reaped;
        let parent = state.parent.upgrade();
        if auto_reap {
            state.presence.reap();
            if let Some(parent) = &parent {
                parent.reaped.store(true, Ordering::Relaxed);
            }
        }
        let mut cleanup = Cleanup::Empty;
        let retire = if auto_reap {
            state.on_reap.take()
        } else {
            None
        };
        cleanup.push(retire, state.pidfd.clone().map(|pid| (pid, auto_reap)));
        (
            Notice(parent, state.parent_group.clone(), cleanup),
            signo,
            status,
        )
    }
    pub fn clear(&self) {
        self.publish(None, false);
    }
    pub fn pending(&self) -> Option<i32> {
        self.0.lock().unwrap().record.event
    }
    pub fn reaped(&self) -> bool {
        self.0.lock().unwrap().record.reaped
    }
}

impl Wait {
    pub fn prepare(caller: u32, number: u32, args: [u64; 6]) -> Result<Self, Errno> {
        Self::parse(caller, number, args, |_| Err(22)).map_err(Errno)
    }
    pub fn prepare_with_files(
        caller: u32,
        number: u32,
        args: [u64; 6],
        files: &trames_vfs::FdFlags,
        namespace: &PidNamespace,
    ) -> Result<Self, Errno> {
        Self::parse(caller, number, args, |fd| {
            let (target, nonblocking) = files.pidfd(fd).map_err(|e| e.0)?;
            if namespace.local(target.pid()) == 0 {
                return Err(10);
            }
            Ok((target.pid(), target.wait_key(), nonblocking))
        })
        .map_err(Errno)
    }
}
impl Children {
    pub(crate) fn thread_children(
        self: &Arc<Self>,
        tid: u32,
        namespace: &PidNamespace,
    ) -> Vec<u32> {
        let entries = self.entries.lock().unwrap();
        let mut ids = Vec::new();
        for child in entries.iter() {
            let state = child.0.lock().unwrap();
            if !state.record.observer_only
                && !state.record.reaped
                && state.parent.as_ptr() == Arc::as_ptr(self)
                && state
                    .record
                    .owner
                    .as_ref()
                    .is_some_and(|o| o.parent_thread() == tid)
            {
                let local = namespace.local(state.record.id);
                if local != 0 {
                    ids.push(local);
                }
            }
        }
        ids
    }

    /// Include zombies: their original task is already absent from the live
    /// parent-death-signal graph, but their parent thread can still change.
    pub(crate) fn transfer_owner(self: &Arc<Self>, old: u32, new: u32) -> Option<Notice> {
        let entries = self.entries.lock().unwrap();
        let mut moved = false;
        for child in entries.iter() {
            let state = child.0.lock().unwrap();
            if state.parent.as_ptr() == Arc::as_ptr(self) && state.record.transfer_owner(old, new) {
                moved = true;
            }
        }
        moved.then(|| Notice(Some(self.clone()), Weak::new(), Cleanup::Empty))
    }
    pub(crate) fn usage(&self) -> crate::usage::Usage {
        *self.collected.lock().unwrap()
    }
    pub fn take_reaped(&self) -> bool {
        self.reaped.load(Ordering::Relaxed) && self.reaped.swap(false, Ordering::Relaxed)
    }
    pub fn subscribe(&self, signal: &Arc<IoSignal>) -> IoSubscription {
        self.changed.subscribe(signal)
    }
    pub fn ready(self: &Arc<Self>, request: Wait, namespace: &PidNamespace, group: u32) -> bool {
        let entries = self.entries.lock().unwrap();
        let mut found = false;
        for child in request.candidates(&entries, |pid| namespace.global(pid)) {
            let state = child.0.lock().unwrap();
            if state.parent.as_ptr() == Arc::as_ptr(self)
                && request.matches(&state.record, |id| namespace.local(id), group)
            {
                found = true;
                if request.event_code(&state.record).is_some() {
                    return true;
                }
            }
        }
        !found
    }
    /// A terminating PID-namespace init consumes its own exited children after
    /// all original namespace victims have completed. Outer parents' queues
    /// are separate and retain their real wait rights. No callback runs here.
    pub(crate) fn reap_exited(self: &Arc<Self>) -> Option<Notice> {
        let entries = self.entries.lock().unwrap();
        let mut changed = false;
        let mut cleanup = Cleanup::Empty;
        for child in entries.iter() {
            let mut state = child.0.lock().unwrap();
            if state.parent.as_ptr() == Arc::as_ptr(self) && state.record.reap_on_namespace_exit() {
                self.collected.lock().unwrap().include(state.exit_usage);
                state.presence.reap();
                cleanup.push(
                    state.on_reap.take(),
                    state.pidfd.clone().map(|pid| (pid, true)),
                );
                changed = true;
            }
        }
        if changed {
            self.reaped.store(true, Ordering::Relaxed);
            Some(Notice(Some(self.clone()), Weak::new(), cleanup))
        } else {
            None
        }
    }
    pub fn wait(
        self: &Arc<Self>,
        request: Wait,
        namespace: &PidNamespace,
        group: u32,
        memory: &mut impl CpuMemory,
    ) -> Result<Option<u64>, Errno> {
        let Some(mut output) = self.select_output(request, namespace, group) else {
            return Ok(None);
        };
        output
            .synchronous(&mut View(memory))
            .map(Some)
            .map_err(|failure| match failure {
                Failure::Error(errno) => Errno(errno),
                Failure::Page(_) => Errno(14),
            })
    }
    fn select_output(
        self: &Arc<Self>,
        request: Wait,
        namespace: &PidNamespace,
        group: u32,
    ) -> Option<Output> {
        let mut entries = self.entries.lock().unwrap();
        let mut found = false;
        for child in request.candidates(&entries, |pid| namespace.global(pid)) {
            let mut state = child.0.lock().unwrap();
            if state.parent.as_ptr() != Arc::as_ptr(self)
                || !request.matches(&state.record, |id| namespace.local(id), group)
            {
                continue;
            }
            found = true;
            let Some(event) = request.select(&mut state.record) else {
                continue;
            };
            let local = namespace.local(state.record.id);
            let uid = if request.number == 95 && request.args[2] != 0 {
                state.credentials.read().uid
            } else {
                0
            };
            let mut usage = state.exit_usage;
            let usage_pointer = request.usage_pointer();
            let live_usage = (!state.record.exited && usage_pointer != 0)
                .then(|| (state.group_usage.upgrade(), state.children_usage.upgrade()));
            let mut cleanup = None;
            if state.record.reaped {
                if !state.record.observer_only {
                    entries.detach(state.record.id, &child);
                    self.collected.lock().unwrap().include(usage);
                    self.reaped.store(true, Ordering::Relaxed);
                    state.presence.reap();
                }
                cleanup = state.on_reap.take();
            }
            // A second waiting thread must see the consumed event/ECHILD.
            // Callbacks can enter these objects, so release both locks first.
            let pidfd = state.record.reaped.then(|| state.pidfd.clone()).flatten();
            drop(state);
            drop(entries);
            if let Some(pid) = pidfd {
                pid.publish(true);
            }
            if let Some(batch) = cleanup {
                batch.drain(|retire| retire());
            }
            if event.consumed {
                self.changed.notify_locked();
            }
            if let Some((Some(group), children)) = live_usage {
                usage = group.usage();
                if let Some(task) = group.live_task() {
                    if let Some(mm) = task.proc_view.memory_report() {
                        usage.peak_bytes = usage.peak_bytes.max(mm.peak_resident_bytes());
                    }
                }
                if let Some(children) = children {
                    usage.include(children.usage());
                }
            }
            return Some(Output::selected(request, event, local, uid, usage));
        }
        drop(entries);
        request
            .unavailable(found)
            .transpose()
            .map(|result| Output::empty(request.number, request.args, result))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use trames_memory::{Memory, Permissions, PAGE_SIZE};
    fn memory() -> Memory {
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        memory
    }
    fn child(family: &Arc<Children>, id: u32, group: u32) -> Arc<Child> {
        let child = Arc::new(Child::default());
        child.attach(Some(family), id, group, 1234);
        child
    }
    fn wait4(options: u64) -> Wait {
        Wait {
            caller: 1,
            pidfd_target: None,
            nonblocking_pidfd: false,
            number: 260,
            args: [u32::MAX as u64, 0x1000, options, 0x1100, 0, 0],
        }
    }
    fn waitid(options: u64) -> Wait {
        Wait {
            caller: 1,
            pidfd_target: None,
            nonblocking_pidfd: false,
            number: 95,
            args: [0, 0, 0x1000, options, 0x1100, 0],
        }
    }
    #[test]
    fn accepted_wait4_keeps_its_reaped_child_and_copied_status_prefix_through_rusage_wait() {
        let family = Arc::new(Children::default());
        let selected = child(&family, 42, 1);
        selected.exited(7 << 8);
        let mut memory = crate::user_access::faults::Faults::new(0x2000);
        let mut call = WaitCall::accepted(Wait {
            args: [42, 0x1100, 0, 0x1ff8, 0, 0],
            ..wait4(0)
        });
        let namespace = PidNamespace::default();
        assert_eq!(call.check(&family, &namespace, 1, &mut memory), None);
        assert!(selected.reaped());
        assert!(!call.interruptible());
        assert_eq!(
            family.wait(wait4(0), &namespace, 1, &mut memory.memory),
            Err(Errno(10))
        );
        memory
            .memory
            .write_array(0x1100, 99u32.to_le_bytes())
            .unwrap();
        memory
            .memory
            .write_array(0x1ff8, 88u64.to_le_bytes())
            .unwrap();
        memory.wait.finish();
        assert_eq!(
            call.check(&family, &namespace, 9, &mut memory),
            Some(Ok(42))
        );
        assert_eq!(memory.memory.read_u64(0x1ff8).unwrap(), 88);
        assert_eq!(
            memory.memory.read_array::<4>(0x1100).unwrap(),
            99u32.to_le_bytes()
        );
    }
    #[test]
    fn waitid_nowait_output_keeps_its_original_event_while_another_waiter_reaps_it() {
        let family = Arc::new(Children::default());
        let selected = child(&family, 42, 1);
        selected.exited(7 << 8);
        let mut memory = crate::user_access::faults::Faults::new(0x2000);
        let mut call = WaitCall::accepted(Wait {
            args: [0, 0, 0x1ff0, 4 | 0x01000000, 0, 0],
            ..waitid(4)
        });
        let namespace = PidNamespace::default();
        memory.memory.write(0x1ff0, &[0x55; 128]).unwrap();
        assert_eq!(call.check(&family, &namespace, 1, &mut memory), None);
        assert!(!selected.reaped());
        assert_eq!(
            family.wait(wait4(0), &namespace, 1, &mut memory.memory),
            Ok(Some(42))
        );
        memory
            .memory
            .write_array(0x1ff0, 99u32.to_le_bytes())
            .unwrap();
        memory.wait.finish();
        assert_eq!(call.check(&family, &namespace, 1, &mut memory), Some(Ok(0)));
        assert_eq!(
            memory.memory.read_array::<4>(0x1ff0).unwrap(),
            99u32.to_le_bytes()
        );
        assert_eq!(
            memory.memory.read_array::<4>(0x2000).unwrap(),
            42u32.to_le_bytes()
        );
        assert_eq!(memory.memory.read_array::<4>(0x1ffc).unwrap(), [0x55; 4]);
        assert_eq!(
            memory.memory.read_array::<100>(0x200c).unwrap(),
            [0x55; 100]
        );
    }
    #[test]
    fn waitid_error_keeps_its_errno_after_faultable_zero_fields_and_preserves_padding() {
        let family = Arc::new(Children::default());
        let namespace = PidNamespace::default();
        let vfs = trames_vfs::Vfs::default();
        let mut memory = crate::user_access::faults::Faults::new(0x2000);
        memory.memory.write(0x1ff0, &[0x55; 128]).unwrap();
        let mut call = WaitCall::prepare(
            1,
            95,
            [99, 0, 0x1ff0, 4, 0, 0],
            &vfs.fd_flags_snapshot(),
            &namespace,
        );
        assert_eq!(call.check(&family, &namespace, 1, &mut memory), None);
        memory.wait.finish();
        assert_eq!(
            call.check(&family, &namespace, 1, &mut memory),
            Some(Err(Errno(22)))
        );
        for offset in [0, 4, 8, 16, 20, 24] {
            assert_eq!(
                memory.memory.read_array::<4>(0x1ff0 + offset).unwrap(),
                [0; 4]
            );
        }
        assert_eq!(memory.memory.read_array::<4>(0x1ffc).unwrap(), [0x55; 4]);
        assert_eq!(
            memory.memory.read_array::<100>(0x200c).unwrap(),
            [0x55; 100]
        );
    }
    #[test]
    fn observer_pidfd_publication_follows_exit_and_reaping_outside_guards() {
        use trames_vfs::DirectPoll;
        for thread in [false, true] {
            let parent = Arc::new(Children::default());
            let tracer = Arc::new(Children::default());
            let original = child(&parent, 42, 7);
            original.0.lock().unwrap().record.thread_source = thread;
            let observed = original
                .observe(&crate::signal::IoTask::default(), &tracer)
                .unwrap();
            let pid = original.pidfd(42);
            let (notice, _, _) = original
                .finish_quiet(Some(7 << 8), Some((false, 1)), None)
                .unwrap();
            assert_eq!(pid.poll(1).0, 0);
            notice.notify();
            assert_eq!(pid.poll(1).0, 1);
            assert!(!observed.reaped());
            let ns = PidNamespace::default();
            let mut mem = memory();
            let by_fd = Wait::parse(1, 95, [3, 9, 0x1000, 4, 0, 0], |_| {
                Ok((pid.pid(), pid.wait_key(), false))
            })
            .unwrap();
            assert_eq!(tracer.wait(by_fd, &ns, 1, &mut mem), Ok(Some(0)));
            assert_eq!(pid.poll(1).0, if thread { 0x11 } else { 1 });
            if !thread {
                assert_eq!(parent.wait(by_fd, &ns, 1, &mut mem), Ok(Some(0)));
            }
            assert_eq!(pid.poll(1).0, 0x11);
        }
    }

    #[test]
    fn observer_exit_handoff_survives_nowait_adoption_and_tracer_departure() {
        let namespace = PidNamespace::default();
        let mut mem = memory();
        for auto_reap in [false, true] {
            for detach in [false, true] {
                let parent = Arc::new(Children::default());
                let adopter = Arc::new(Children::default());
                let debugger = Arc::new(Children::default());
                let original = child(&parent, 42, 1);
                let observer = original
                    .observe(&crate::signal::IoTask::default(), &debugger)
                    .unwrap();
                original
                    .finish_quiet(Some(17 << 8), Some((false, 1)), None)
                    .unwrap()
                    .0
                    .notify();
                assert_eq!(
                    debugger.wait(waitid(4 | 0x01000000), &namespace, 1, &mut mem),
                    Ok(Some(0))
                );
                assert_eq!(parent.wait(wait4(1), &namespace, 1, &mut mem), Ok(Some(0)));
                original.attach(Some(&adopter), 42, 1, 1234);
                assert!(original
                    .finish_quiet(None, Some((auto_reap, 1)), None)
                    .is_none());
                if detach {
                    observer.detach_trace().notify();
                } else {
                    assert_eq!(
                        debugger.wait(wait4(0), &namespace, 1, &mut mem),
                        Ok(Some(42))
                    );
                }
                assert_eq!(original.reaped(), auto_reap);
                if !auto_reap {
                    assert_eq!(
                        adopter.wait(wait4(0), &namespace, 1, &mut mem),
                        Ok(Some(42))
                    );
                    assert_eq!(
                        mem.read_array::<4>(0x1000).unwrap(),
                        (17i32 << 8).to_le_bytes()
                    );
                }
                assert_eq!(
                    adopter.wait(wait4(1), &namespace, 1, &mut mem),
                    Err(Errno(10))
                );
                assert_eq!(
                    debugger.wait(wait4(1), &namespace, 1, &mut mem),
                    Err(Errno(10))
                );
            }
        }
    }
    #[test]
    fn validation_no_children_and_nohang_outputs_preserve_the_abi() {
        let family = Arc::new(Children::default());
        let mut memory = memory();
        let ns = PidNamespace::default();
        for request in [
            wait4(4),
            waitid(0),
            Wait {
                args: [3, 0, 0, 4, 0, 0],
                ..waitid(4)
            },
        ] {
            assert_eq!(
                Wait::prepare(1, request.number, request.args).unwrap_err(),
                Errno(22)
            );
        }
        assert_eq!(family.wait(wait4(1), &ns, 1, &mut memory), Err(Errno(10)));
        let _child = child(&family, 42, 7);
        memory.write_array(0x1000, [0xff; 128]).unwrap();
        assert_eq!(family.wait(waitid(5), &ns, 1, &mut memory), Ok(Some(0)));
        // waitid uses six put_user fields; padding and the unused union remain
        // untouched (Linux v6.12 kernel/exit.c, SYSCALL_DEFINE5(waitid)).
        let mut expected = [0xff; 128];
        for offset in [0, 4, 8, 16, 20, 24] {
            expected[offset..offset + 4].fill(0);
        }
        assert_eq!(memory.read_array::<128>(0x1000).unwrap(), expected);
        assert_eq!(family.wait(wait4(0), &ns, 1, &mut memory), Ok(None));
    }
    #[test]
    fn targeted_wait_skips_locked_siblings() {
        use core::time::Duration;
        use std::{sync::mpsc, thread};
        let family = Arc::new(Children::default());
        let sibling = child(&family, 41, 1);
        let target = child(&family, 42, 1);
        let (sent, received) = mpsc::channel();
        let locked = sibling.0.lock().unwrap();
        let worker = thread::spawn(move || {
            let ns = PidNamespace::default();
            let by_pid = Wait::prepare(1, 95, [1, 42, 0x1000, 4, 0, 0]).unwrap();
            let mut by_wait4 = wait4(0);
            by_wait4.args[0] = 42;
            let pid = target.pidfd(42);
            let by_fd = Wait::parse(1, 95, [3, 9, 0x1000, 4, 0, 0], |_| {
                Ok((pid.pid(), pid.wait_key(), false))
            })
            .unwrap();
            let mut mem = memory();
            for wait in [by_pid, by_wait4, by_fd] {
                assert!(!family.ready(wait, &ns, 1));
                assert_eq!(family.wait(wait, &ns, 1, &mut mem), Ok(None));
            }
            target.exited(0);
            assert!(family.ready(by_fd, &ns, 1));
            assert_eq!(family.wait(by_fd, &ns, 1, &mut mem), Ok(Some(0)));
            assert_eq!(family.wait(by_wait4, &ns, 1, &mut mem), Err(Errno(10)));
            sent.send(()).unwrap();
        });
        let result = received.recv_timeout(Duration::from_secs(2));
        drop(locked);
        worker.join().unwrap();
        result.expect("targeted wait took an unrelated child's lock");
    }
    #[test]
    fn pidfd_wait_does_not_follow_a_recycled_pid() {
        let vfs = trames_vfs::Vfs::default();
        let family = Arc::new(Children::default());
        let first = child(&family, 42, 1);
        let fd = vfs
            .descriptor_factory()
            .reserve_pidfd(first.pidfd(42), 0)
            .unwrap()
            .publish()
            .unwrap();
        let ns = PidNamespace::default();
        let prepare = || {
            Wait::prepare_with_files(
                1,
                95,
                [3, u64::from(fd), 0x1000, 4, 0, 0],
                &vfs.fd_flags_snapshot(),
                &ns,
            )
            .unwrap()
        };
        let parked = prepare();
        let mut mem = memory();
        assert_eq!(family.wait(parked, &ns, 1, &mut mem), Ok(None));
        first.exited(0);
        assert_eq!(family.wait(wait4(0), &ns, 1, &mut mem), Ok(Some(42)));
        let replacement = child(&family, 42, 1);
        let fresh = replacement.pidfd(42);
        assert!(family.ready(parked, &ns, 1));
        replacement.exited(0);
        for wait in [parked, prepare()] {
            assert_eq!(family.wait(wait, &ns, 1, &mut mem), Err(Errno(10)));
            assert!(!replacement.reaped());
        }
        assert!(fresh.exited());
        assert_eq!(family.wait(wait4(0), &ns, 1, &mut mem), Ok(Some(42)));
    }
    #[test]
    fn parked_pidfd_wait_keeps_original_child_after_close_and_slot_reuse() {
        use trames_vfs::{DirectPoll, Vfs};
        let mut vfs = Vfs::default();
        let family = Arc::new(Children::default());
        let first = child(&family, 42, 1);
        let second = child(&family, 43, 1);
        let handle = first.pidfd(42);
        let files = vfs.descriptor_factory();
        let fd = files
            .reserve_pidfd(handle.clone(), 0)
            .unwrap()
            .publish()
            .unwrap();
        let args = [3, u64::from(fd), 0x1000, 4, 0, 0];
        let ns = PidNamespace::default();
        let wait = Wait::prepare_with_files(1, 95, args, &vfs.fd_flags_snapshot(), &ns).unwrap();
        assert_eq!(wait.args, args); // Original registers are required for SA_RESTART.
        let mut mem = memory();
        assert_eq!(family.wait(wait, &ns, 1, &mut mem), Ok(None));
        vfs.close(fd).unwrap();
        assert_eq!(
            files
                .reserve_pidfd(second.pidfd(43), 0)
                .unwrap()
                .publish()
                .unwrap(),
            fd
        );
        second.exited(0);
        assert_eq!(family.wait(wait, &ns, 1, &mut mem), Ok(None));
        first.exited(7 << 8);
        assert_eq!(handle.poll(1).0, 1);
        assert_eq!(family.wait(wait, &ns, 1, &mut mem), Ok(Some(0)));
        assert_eq!(handle.poll(1).0, 0x11);
        assert_eq!(
            &mem.read_array::<128>(0x1000).unwrap()[16..20],
            &42u32.to_le_bytes()
        );
        assert!(!second.reaped());
    }
    #[test]
    fn stop_continue_events_are_consumed_once_per_group_transition() {
        let family = Arc::new(Children::default());
        let child = child(&family, 42, 7);
        let mut memory = memory();
        let ns = PidNamespace::default();
        child.stopped(19);
        assert_eq!(family.wait(wait4(3), &ns, 1, &mut memory), Ok(Some(42)));
        assert_eq!(
            memory.read_array::<4>(0x1000).unwrap(),
            0x137fi32.to_le_bytes()
        );
        child.stopped(19); // another member acknowledges the same group stop
        assert_eq!(family.wait(wait4(3), &ns, 1, &mut memory), Ok(Some(0)));
        child.continued();
        assert_eq!(family.wait(waitid(9), &ns, 1, &mut memory), Ok(Some(0)));
        let info = memory.read_array::<128>(0x1000).unwrap();
        assert_eq!(&info[8..12], &6i32.to_le_bytes());
        assert_eq!(&info[24..28], &18i32.to_le_bytes());
        child.continued();
        assert_eq!(family.wait(wait4(9), &ns, 1, &mut memory), Ok(Some(0)));
        child.stopped(20);
        assert_eq!(family.wait(wait4(3), &ns, 1, &mut memory), Ok(Some(42)));
    }
    #[test]
    fn nowait_retains_exit_identity_until_one_actual_consumer() {
        let family = Arc::new(Children::default());
        let child = child(&family, 42, 7);
        child.exited(23 << 8);
        let mut memory = memory();
        let ns = PidNamespace::default();
        for _ in 0..2 {
            assert_eq!(
                family.wait(waitid(4 | 0x01000000), &ns, 1, &mut memory),
                Ok(Some(0))
            );
            let info = memory.read_array::<128>(0x1000).unwrap();
            assert_eq!(&info[16..20], &42u32.to_le_bytes());
            assert_eq!(&info[20..24], &1234u32.to_le_bytes());
            assert_eq!(&info[24..28], &23i32.to_le_bytes());
            assert!(!child.reaped());
        }
        assert_eq!(family.wait(wait4(0), &ns, 1, &mut memory), Ok(Some(42)));
        assert!(child.reaped());
        child.exited(99 << 8);
        child.attach(Some(&family), 42, 7, 0);
        assert_eq!(family.wait(wait4(1), &ns, 1, &mut memory), Err(Errno(10)));
        let replacement = child_for_reuse(&family);
        replacement.exited(11);
        assert_eq!(family.wait(wait4(0), &ns, 1, &mut memory), Ok(Some(42)));
        assert_eq!(memory.read_array::<4>(0x1000).unwrap(), 11i32.to_le_bytes());
    }
    fn child_for_reuse(family: &Arc<Children>) -> Arc<Child> {
        child(family, 42, 7)
    }
    #[test]
    fn repeated_leader_reap_callbacks_run_in_order_with_bounded_stack() {
        let family = Arc::new(Children::default());
        let child = child(&family, 42, 7);
        let samples = Arc::new(Mutex::new(Vec::new()));
        for n in 0..256 {
            let samples = samples.clone();
            let original = Arc::downgrade(&child);
            child.on_reap(Box::new(move || {
                let marker = 0u8;
                let at = core::hint::black_box(&marker) as *const u8 as usize;
                assert!(original.upgrade().unwrap().reaped());
                let mut samples = samples.lock().unwrap();
                assert_eq!(samples.len(), n);
                samples.push(at);
            }));
        }
        child.exited(0);
        assert_eq!(
            family.wait(wait4(0), &PidNamespace::default(), 1, &mut memory()),
            Ok(Some(42))
        );
        let samples = samples.lock().unwrap();
        assert_eq!(samples.len(), 256);
        let span = samples.iter().max().unwrap() - samples.iter().min().unwrap();
        trames_shared::eprintln!("256 retirement callback stack marker span: {span} bytes");
        assert!(span < 4096, "callback stack grew by {span} bytes");
    }
    #[test]
    fn reap_cleanup_runs_outside_child_locks_in_both_registration_orders() {
        for before in [true, false] {
            let family = Arc::new(Children::default());
            let child = child(&family, 42, 7);
            child.exited(0);
            let (signal, received) = std::sync::mpsc::channel();
            let original = Arc::downgrade(&child);
            let mut cleanup = Some(Box::new(move || {
                assert!(original.upgrade().unwrap().reaped());
                signal.send(()).unwrap();
            }) as OnReap);
            if before {
                child.on_reap(cleanup.take().unwrap());
            }
            let mut memory = memory();
            let ns = PidNamespace::default();
            assert_eq!(
                family.wait(waitid(4 | 0x01000000), &ns, 1, &mut memory),
                Ok(Some(0))
            );
            assert!(received.try_recv().is_err());
            assert_eq!(family.wait(wait4(0), &ns, 1, &mut memory), Ok(Some(42)));
            if let Some(cleanup) = cleanup {
                child.on_reap(cleanup);
            }
            assert_eq!(received.try_recv(), Ok(()));
        }
    }

    #[test]
    fn failed_copyout_still_consumes_the_exit_like_native_linux() {
        let family = Arc::new(Children::default());
        let child = child(&family, 42, 7);
        let mut memory = memory();
        let request = Wait::prepare(1, 260, wait4(0).args).unwrap();
        memory.unmap(0x1000, PAGE_SIZE).unwrap();
        child.exited(17 << 8);
        assert_eq!(
            family.wait(request, &Default::default(), 1, &mut memory),
            Err(Errno(14))
        );
        assert!(child.reaped());
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        assert_eq!(
            family.wait(request, &Default::default(), 1, &mut memory),
            Err(Errno(10))
        );
    }
    #[test]
    fn copyout_order_and_nowait_faults_match_native_linux() {
        for number in [95, 260] {
            let family = Arc::new(Children::default());
            let child = child(&family, 42, 1);
            child.exited(7 << 8);
            let mut memory = memory();
            memory.write_array(0x1000, [0x55; 128]).unwrap();
            let request = Wait {
                caller: 1,
                pidfd_target: None,
                nonblocking_pidfd: false,
                number,
                args: if number == 260 {
                    [42, 0x1000, 0, 1, 0, 0]
                } else {
                    [1, 42, 0x1000, 4, 1, 0]
                },
            };
            assert_eq!(
                family.wait(request, &Default::default(), 1, &mut memory),
                Err(Errno(14))
            );
            assert!(child.reaped());
            assert_eq!(
                memory.read_array::<4>(0x1000).unwrap(),
                if number == 260 {
                    (7i32 << 8).to_le_bytes()
                } else {
                    [0x55; 4]
                }
            );
        }
        let family = Arc::new(Children::default());
        let child = child(&family, 42, 1);
        child.exited(0);
        let mut memory = memory();
        let bad = Wait {
            caller: 1,
            pidfd_target: None,
            nonblocking_pidfd: false,
            number: 95,
            args: [0, 0, 1, 4 | 0x01000000, 0, 0],
        };
        assert_eq!(
            family.wait(bad, &Default::default(), 1, &mut memory),
            Err(Errno(14))
        );
        assert!(!child.reaped());
        assert_eq!(
            family.wait(wait4(0), &Default::default(), 1, &mut memory),
            Ok(Some(42))
        );
    }
    #[test]
    fn scalar_wait_arguments_use_linux_int_widths_without_output_preflight() {
        let family = Arc::new(Children::default());
        let _child = child(&family, 42, 1);
        let mut memory = memory();
        for (number, args) in [
            (260, [42, 1, (1u64 << 32) | 1, 1, 0, 0]),
            (95, [2, 1u64 << 32, 0x1000, 5, 0, 0]),
            (
                95,
                [
                    (1u64 << 32) | 1,
                    (1u64 << 32) | 42,
                    0x1000,
                    (1u64 << 32) | 5,
                    1,
                    0,
                ],
            ),
        ] {
            let request = Wait::prepare(1, number, args).unwrap();
            assert_eq!(
                family.wait(request, &Default::default(), 1, &mut memory),
                Ok(Some(0))
            );
        }
    }
    #[test]
    fn concurrent_parent_threads_cannot_reap_the_same_child_twice() {
        let family = Arc::new(Children::default());
        let child = child(&family, 42, 7);
        child.exited(0);
        let barrier = std::sync::Barrier::new(16);
        let results = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..16)
                .map(|_| {
                    scope.spawn(|| {
                        let mut memory = memory();
                        barrier.wait();
                        family.wait(wait4(1), &Default::default(), 1, &mut memory)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(results.iter().filter(|r| **r == Ok(Some(42))).count(), 1);
        assert_eq!(results.iter().filter(|r| **r == Err(Errno(10))).count(), 15);
    }
    #[test]
    fn late_detach_preserves_the_replacement_with_the_same_pid() {
        let family = Arc::new(Children::default());
        let old = child(&family, 42, 7);
        old.exited(0);
        let mut memory = memory();
        let ns = PidNamespace::default();
        assert_eq!(family.wait(wait4(0), &ns, 1, &mut memory), Ok(Some(42)));
        let replacement = child(&family, 42, 7);
        old.attach(None, 42, 7, 1234);
        replacement.exited(0);
        assert_eq!(family.wait(wait4(0), &ns, 1, &mut memory), Ok(Some(42)));
    }

    #[test]
    fn same_family_rekey_frees_the_previous_pid_for_another_child() {
        let family = Arc::new(Children::default());
        let original = child(&family, 42, 7);
        original.attach(Some(&family), 43, 7, 1234);
        let replacement = child(&family, 42, 7);
        original.exited(0);
        let mut memory = memory();
        let ns = PidNamespace::default();
        assert_eq!(family.wait(wait4(1), &ns, 1, &mut memory), Ok(Some(43)));
        replacement.exited(0);
        assert_eq!(family.wait(wait4(1), &ns, 1, &mut memory), Ok(Some(42)));
    }
    #[test]
    fn reparenting_notifies_both_families_and_moves_wait_authority() {
        let old = Arc::new(Children::default());
        let new = Arc::new(Children::default());
        let child = child(&old, 42, 7);
        let target: Arc<dyn trames_vfs::IoWake> = Arc::new(Wake);
        let signal = IoSignal::new(1, Arc::downgrade(&target));
        let _subscription = old.subscribe(&signal);
        child.attach(Some(&new), 42, 7, 1234);
        assert!(signal.ready());
        child.exited(0);
        let mut memory = memory();
        assert_eq!(
            old.wait(wait4(1), &Default::default(), 1, &mut memory),
            Err(Errno(10))
        );
        assert_eq!(
            new.wait(wait4(1), &Default::default(), 1, &mut memory),
            Ok(Some(42))
        );
    }
    struct Wake;
    impl trames_vfs::IoWake for Wake {
        fn wake_io(&self, _: &Arc<IoSignal>) {}
    }
    #[test]
    fn subscription_and_exit_race_always_observes_a_result_or_notification() {
        let family = Arc::new(Children::default());
        let children: Vec<_> = (2..1026).map(|id| child(&family, id, 7)).collect();
        let barrier = std::sync::Barrier::new(2);
        let target: Arc<dyn trames_vfs::IoWake> = Arc::new(Wake);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for child in &children {
                    barrier.wait();
                    child.exited(0);
                    barrier.wait();
                    barrier.wait();
                }
            });
            let mut memory = memory();
            for id in 2..1026 {
                let signal = IoSignal::new(1, Arc::downgrade(&target));
                barrier.wait();
                let subscription = family.subscribe(&signal);
                let request = Wait {
                    args: [id, 0x1000, 0, 0, 0, 0],
                    ..wait4(0)
                };
                let result = family.wait(request, &Default::default(), 1, &mut memory);
                barrier.wait();
                assert!(result == Ok(Some(id)) || result == Ok(None) && signal.ready());
                if result == Ok(None) {
                    assert_eq!(
                        family.wait(request, &Default::default(), 1, &mut memory),
                        Ok(Some(id))
                    );
                }
                drop(subscription);
                barrier.wait();
            }
        });
    }
    #[test]
    fn worker_reaping_hides_pid_from_signals_and_limits_before_owner_drop() {
        use crate::{
            limits::{Authority, Directory, Fixed, Limits},
            signal::{IoDirectory, IoRoutes, Signals},
        };
        let family = Arc::new(Children::default());
        let child = child(&family, 42, 1);
        let source = Signals::default();
        let target = Signals::default();
        let namespace = PidNamespace::default();
        source.publish_policy(&namespace, true);
        target.publish_policy(&namespace, true);
        let directory = Arc::new(IoDirectory::default());
        directory.publish(&source.io, 1, 1, 1, 0, 0);
        directory.publish(&target.io, 42, 42, 1, 0, 0);
        target.io.exit();
        child.bind_presence(&target.presence);
        child.exited(0);
        let routes = IoRoutes {
            directory,
            ..Default::default()
        };
        let vfs = trames_vfs::Vfs::default();
        let limits = Limits::new(&vfs);
        let limit_directory = Arc::new(Directory::default());
        target.io.credentials().publish(&vfs.credentials);
        limit_directory.publish(42, &target.presence, &limits, target.io.credentials());
        let authority = Authority {
            directory: limit_directory,
            limits: Limits::new(&vfs),
            namespace: namespace.clone(),
            pid: 1,
            credentials: vfs.credentials.clone(),
            fixed: Fixed {
                address_space: 1 << 30,
                stack: 1 << 20,
                tasks: 1024,
            },
        };
        let mut memory = memory();
        assert_eq!(
            routes.send(&source.io, 129, [42, 0, 0, 0, 0, 0]),
            Some(Ok(0))
        );
        assert_eq!(
            authority.call(261, [42, 7, 0, 0x1000, 0, 0], &mut memory),
            Ok(0)
        );
        assert_eq!(
            family.wait(wait4(0), &namespace, 1, &mut memory),
            Ok(Some(42))
        );
        assert_eq!(
            routes.send(&source.io, 129, [42, 0, 0, 0, 0, 0]),
            Some(Err(Errno(3)))
        );
        assert_eq!(
            authority.call(261, [42, 7, 0, 0x1000, 0, 0], &mut memory),
            Err(Errno(3))
        );
        assert!(!target.presence.present());
        assert_eq!(
            Arc::strong_count(&target.presence),
            1,
            "owner projection is still alive"
        );
    }

    #[test]
    fn wait_selection_and_siginfo_use_the_callers_pid_namespace() {
        let mut vfs = trames_vfs::Vfs::default();
        vfs.unshare_pid().unwrap();
        vfs.activate_child_pid(100).unwrap();
        let mut nested_child = vfs.clone();
        nested_child.activate_child_pid(200).unwrap();
        let family = Arc::new(Children::default());
        let child = child(&family, 200, 100);
        child.exited(0);
        let mut memory = memory();
        let request = Wait {
            args: [2, 1, 0x1000, 4, 0, 0],
            ..waitid(4)
        };
        assert_eq!(
            family.wait(request, vfs.pid_namespace(), 100, &mut memory),
            Ok(Some(0))
        );
        assert_eq!(
            &memory.read_array::<128>(0x1000).unwrap()[16..20],
            &2u32.to_le_bytes()
        );
    }
}
