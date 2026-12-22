// SPDX-License-Identifier: GPL-3.0-or-later
//! Dormant task and returned CPU completion on original task/mm resources.
//! A busy object retains its request and releases the existing execution slot.
use super::*;
use crate::workers::Done;
use alloc::collections::BTreeSet;

struct Retiring<C: Cpu> {
    pid: u32,
    task: tasks::Handle<C>,
    retain_final_registers: bool,
    original: Option<Arc<trames_kernel::signal::IoTask>>,
    status: i32,
    done: Option<Done<C>>,
    close: Option<Arc<trames_linux::FileResult>>,
    retired: bool,
}

#[cfg(all(test, trames_interpreter_conformance))]
mod tests {
    use super::*;
    use crate::workers::{Control, Event};
    use trames_memory::CpuMemory;

    #[test]
    fn retirement_claims_only_the_selected_mm_or_original_subscription() {
        let mut k = super::super::super::tests::kernel();
        let mut root = super::super::super::tests::admitted_process(&k);
        for _ in 0..4 {
            k.syscall(
                1,
                &mut root,
                220,
                [17, 0, 0, 0, 0, 0],
                &mut trames_linux::CapturedOutput::default(),
            )
            .unwrap();
        }
        k.publish_task(1, &root);
        k.processes.insert(1, root);
        let lifecycle = Lifecycle::capture(&k);
        let work = |pid| {
            Box::new(Retiring {
                pid,
                task: k.processes.handle(&pid).unwrap(),
                retain_final_registers: false,
                original: None,
                status: 9,
                done: None,
                close: None,
                retired: false,
            })
        };
        let first = k.processes.read(&2).memory.coordinator_ownership().0;
        let second = k.processes.read(&3).memory.coordinator_ownership().0;
        assert_ne!(first, second);
        lifecycle.retiring.park(first, work(2));
        lifecycle.retiring.park(second, work(3));
        let defer = |pid| {
            let receipt = lifecycle
                .retiring
                .resources
                .prepare(Arc::downgrade(&lifecycle.exit_groups)
                    as alloc::sync::Weak<dyn trames_shared::IoWake>);
            let signal = trames_shared::IoSignal::new(pid, receipt.target());
            let wait = tasks::AdmissionWait {
                signal: signal.clone(),
                subscriptions: Vec::new(),
            };
            receipt.submit(signal.clone(), (work(pid), Some(wait)));
            signal
        };
        let old = defer(4);
        let current = defer(5);
        let selected = || {
            lifecycle
                .retiring
                .take()
                .into_iter()
                .map(|work| work.pid)
                .collect::<Vec<_>>()
        };
        assert!(selected().is_empty());
        current.notify();
        assert_eq!(selected(), [5]);
        lifecycle.retire_memory_domains(vec![second, second]);
        assert_eq!(selected(), [3]);
        assert!(lifecycle.retirements_pending());
        let mut rest = lifecycle.retiring.detach();
        old.notify();
        assert!(!lifecycle.retirements_pending());
        rest.sort_by_key(|w| w.pid);
        assert_eq!(rest.iter().map(|w| w.pid).collect::<Vec<_>>(), [2, 4]);
        for w in rest {
            assert!(lifecycle.tasks.contains_original(w.pid, &w.task));
        }
    }
    #[test]
    fn dormant_exit_waits_for_original_custody_without_occupying_a_slot_and_survives_cancel() {
        for hold_memory in [false, true] {
            for cancel in [false, true] {
                let mut k = super::super::super::tests::kernel();
                let mut root = super::super::super::tests::admitted_process(&k);
                k.syscall(
                    1,
                    &mut root,
                    220,
                    [0x111, 0, 0, 0, 0, 0],
                    &mut trames_linux::CapturedOutput::default(),
                )
                .unwrap();
                let group = k.processes.read(&2).signals.io.lifecycle().clone();
                let family = k.processes.read(&2).family.clone();
                k.processes.get_mut(&2).unwrap().suspend_for_test();
                let memory = root.memory.share();
                k.publish_task(1, &root);
                k.processes.insert(1, root);
                let original = k.processes.handle(&2).unwrap();
                let control = Arc::new(Control::new(10000));
                let epoch = Epoch::with_events(control.clone(), k.workers.events(), false);
                epoch.bind_lifecycle(Lifecycle::capture(&k));
                let (pid, _, view) = k.attach_cohort(&[(1, 0)]).unwrap().pop().unwrap();
                epoch.add(k.capture_worker(
                    pid,
                    view,
                    &control,
                    &mut Default::default(),
                    &mut Default::default(),
                    &mut Default::default(),
                ));
                let (held, ready) = std::sync::mpsc::channel();
                let (release, released) = std::sync::mpsc::channel();
                let holder = std::thread::spawn(move || {
                    let _body = (!hold_memory).then(|| original.write());
                    let _memory = hold_memory.then(|| memory.try_admit().unwrap());
                    held.send(()).unwrap();
                    released.recv_timeout(Duration::from_secs(5)).unwrap();
                });
                ready.recv_timeout(Duration::from_secs(2)).unwrap();
                group.request_exit(19 << 8);
                let began = Instant::now();
                let job = epoch.take(0).unwrap();
                let elapsed = began.elapsed();
                assert_eq!(family.status(), None);
                epoch.park(job, None);
                if cancel {
                    epoch.stop();
                }
                release.send(()).unwrap();
                holder.join().unwrap();
                assert!(
                    elapsed < Duration::from_secs(1),
                    "busy object kept the only executor"
                );
                if !cancel {
                    let job = epoch.take(0).unwrap();
                    assert_eq!(family.status(), Some(19 << 8));
                    epoch.park(job, None);
                }
                epoch.stop();
                assert!(epoch.collect_lifecycle(&mut k).is_none());
                assert_eq!(epoch.drain().len(), 1);
                k.process_exits(None).unwrap();
                assert_eq!(family.status(), Some(19 << 8));
                assert!(!k.processes.read(&2).signals.io.live());
                while let Some(event) = k.workers.event_timeout(Duration::ZERO).unwrap() {
                    assert!(!matches!(event, Event::VmReady | Event::Retired));
                }
            }
        }
    }

    #[test]
    fn dormant_shared_mm_exit_finishes_on_source_with_a_foreign_job_and_external_borrower() {
        for external in [false, true] {
            let mut k = super::super::super::tests::kernel();
            let mut root = super::super::super::tests::admitted_process(&k);
            let mut io = trames_linux::CapturedOutput::default();
            k.syscall(1, &mut root, 220, [0x111, 0, 0, 0, 0, 0], &mut io)
                .unwrap();
            let mut child = k.processes.remove(&2).unwrap();
            child.cpu.set_x(8, 96);
            child.cpu.set_x(0, 0x1300);
            k.syscall(2, &mut child, 96, [0x1300, 0, 0, 0, 0, 0], &mut io)
                .unwrap();
            child
                .memory
                .write_array(0x1300, 2u32.to_le_bytes())
                .unwrap();
            child.suspend_for_test();
            let group = child.signals.io.lifecycle().clone();
            let family = child.family.clone();
            let original = child.signals.io.clone();
            k.processes.insert(2, child);
            k.syscall(1, &mut root, 220, [17, 0, 0, 0, 0, 0], &mut io)
                .unwrap();
            k.publish_task(1, &root);
            k.processes.insert(1, root);
            assert_eq!(
                k.processes.read(&1).memory.coordinator_ownership().0,
                k.processes.read(&2).memory.coordinator_ownership().0
            );
            assert_eq!(original.thread_addresses().unwrap().clear_tid(), 0x1300);
            let borrower = external.then(|| {
                k.processes
                    .get_mut(&1)
                    .unwrap()
                    .memory
                    .parallel_view(&mut k.parallel_memory)
                    .unwrap()
            });
            let control = Arc::new(Control::new(10000));
            let epoch = Epoch::with_events(control.clone(), k.workers.events(), false);
            epoch.bind_lifecycle(Lifecycle::capture(&k));
            for (id, _, view) in k.attach_cohort(&[(1, 0), (3, 0)]).unwrap() {
                epoch.add(k.capture_worker(
                    id,
                    view,
                    &control,
                    &mut Default::default(),
                    &mut Default::default(),
                    &mut Default::default(),
                ));
            }
            group.request_exit(23 << 8);
            let job = epoch.take(0).unwrap();
            assert!(!original.live());
            assert_eq!(family.status(), Some(23 << 8));
            assert_eq!(original.thread_addresses().unwrap().clear_tid(), 0);
            if let Some(borrower) = &borrower {
                assert_eq!(borrower.read_array::<4>(0x1300).unwrap(), [0; 4]);
            }
            epoch.park(job, None);
            epoch.stop();
            assert_eq!(epoch.drain().len(), 2);
            k.processes
                .get_mut(&1)
                .unwrap()
                .memory
                .publish_retiring()
                .unwrap();
            assert_eq!(
                k.processes.read(&1).memory.read_array::<4>(0x1300).unwrap(),
                [0; 4]
            );
            assert!(epoch.collect_lifecycle(&mut k).is_none());
            while let Some(event) = k.workers.event_timeout(Duration::ZERO).unwrap() {
                assert!(!matches!(event, Event::VmReady | Event::Retired));
            }
            assert_eq!(k.vm_checkpoint_groups, 1);
        }
    }
    #[test]
    fn last_cpu_removal_retries_a_cold_exit_after_its_memory_pause_was_accepted() {
        let mut k = super::super::super::tests::kernel();
        let mut root = super::super::super::tests::admitted_process(&k);
        let mut io = trames_linux::CapturedOutput::default();
        k.syscall(1, &mut root, 220, [17, 0, 0, 0, 0, 0], &mut io)
            .unwrap();
        let mut leader = k.processes.remove(&2).unwrap();
        k.syscall(2, &mut leader, 220, [0x10b00, 0, 0, 0, 0, 0], &mut io)
            .unwrap();
        let group = leader.signals.io.lifecycle().clone();
        let original = leader.signals.io.clone();
        let family = leader.family.clone();
        let memory = leader.memory.coordinator_ownership().0;
        k.processes.insert(2, leader);
        {
            let mut cold = k.processes.get_mut(&3).unwrap();
            cold.suspend_for_test();
            cold.linux.trace = true;
        }
        k.publish_task(1, &root);
        k.processes.insert(1, root);
        let epoch = Epoch::with_events(Arc::new(Control::new(10000)), k.workers.events(), true);
        epoch.bind_lifecycle(Lifecycle::capture(&k));
        for (id, _, view) in k.attach_cohort(&[(1, 0), (2, 0)]).unwrap() {
            epoch.add(k.capture_worker(
                id,
                view,
                &epoch.control,
                &mut Default::default(),
                &mut Default::default(),
                &mut Default::default(),
            ));
        }
        let root = epoch.take(0).unwrap();
        let leader = epoch.take(0).unwrap();
        assert_eq!((root.work.pid, leader.work.pid), (1, 2));
        epoch.park(root, None);
        group.request_exit(27 << 8);
        let root = epoch.take(0).unwrap();
        assert_eq!(root.work.pid, 1);
        assert!(
            epoch.contains_memory(memory),
            "accepted pause still has a running CPU"
        );
        let thread = k.processes.read(&3).signals.io.clone();
        assert!(thread.live());
        assert!(original.try_exit(2, 27 << 8).is_some());
        let mut done = leader.finish(None, 0);
        done.thread_exit = Some(27 << 8);
        epoch.finish(done);
        epoch.park(root, None);
        let root = epoch.take(0).unwrap();
        assert!(!epoch.contains_memory(memory));
        assert!(
            !thread.live() && k.processes.handle(&3).is_none(),
            "removed domain must wake and retire its original thread"
        );
        assert_eq!(family.status(), Some(27 << 8));
        epoch.park(root, None);
        epoch.stop();
        assert_eq!(epoch.drain().len(), 1);
        assert!(epoch.collect_lifecycle(&mut k).is_none());
    }
}
enum Wait {
    Resource(tasks::AdmissionWait),
    Memory(u64),
}
use trames_shared::{
    collections::CatalogMap,
    queue::Completions,
    state::{Catalog, Slot},
};
type Saved<C> = Arc<Slot<Option<Box<Retiring<C>>>>>;
type Resume<C> = (Box<Retiring<C>>, Option<tasks::AdmissionWait>);

// Resource callbacks move only the original continuation. Memory barriers
// instead belong to a domain and are taken by the executor owning that mm.
// The catalog holds handles only, so preparing another version cannot copy
// a Done, retire subscriptions or run the exit continuation twice.
pub(super) struct Retirements<C: Cpu> {
    resources: Completions<Resume<C>>,
    memory: Catalog<CatalogMap<u64, Vec<Saved<C>>>>,
}
impl<C: Cpu> Default for Retirements<C> {
    fn default() -> Self {
        Self {
            resources: Default::default(),
            memory: Default::default(),
        }
    }
}
impl<C: Cpu> Retirements<C> {
    fn park(&self, id: u64, work: Box<Retiring<C>>) {
        let item = Arc::new(Slot::new(Some(work)));
        self.memory.edit(|by_mm| {
            if let Some(queue) = by_mm.get_mut(&id) {
                queue.push(item.clone());
            } else {
                by_mm.insert(id, vec![item.clone()]);
            }
        });
    }
    fn claim(&self, id: u64) -> impl Iterator<Item = Box<Retiring<C>>> {
        self.memory
            .edit(|by_mm| by_mm.remove(&id))
            .into_iter()
            .flatten()
            .map(|slot| slot.take().expect("original memory retirement"))
    }
    fn take(&self) -> Vec<Box<Retiring<C>>> {
        self.resources.take().map(|(work, _)| work).collect()
    }
    fn detach(&self) -> Vec<Box<Retiring<C>>> {
        let mut work: Vec<_> = self.resources.detach().map(|(work, _)| work).collect();
        let retired = self.memory.edit(core::mem::take);
        for items in retired.values() {
            work.extend(
                items
                    .iter()
                    .map(|item| item.take().expect("final memory retirement")),
            );
        }
        work
    }
}
impl<C: Cpu> Lifecycle<C> {
    pub(crate) fn retire_memory_domains(&self, ids: Vec<u64>) {
        let mut ready = false;
        for id in ids {
            for work in self.retiring.claim(id) {
                self.retiring.resources.push((work, None));
                ready = true;
            }
        }
        // Last CPU left after pause was accepted. No checkpoint will follow.
        if ready {
            self.notify_retirement();
        }
    }
    pub(crate) fn retirements_pending(&self) -> bool {
        self.retiring.resources.pending() || self.retiring.memory.inspect(|m| !m.is_empty())
    }
    pub(crate) fn retirement_ready(&self) -> bool {
        self.exit_wake.get().is_some_and(|wake| wake.signal.ready())
    }
    pub(crate) fn notify_retirement(&self) {
        self.exit_groups.notify();
    }
    fn terminal_tasks<'a>(&'a self, epoch: &'a Epoch<C>) -> impl Iterator<Item = Retiring<C>> + 'a {
        self.exit_groups.take().into_iter().flat_map(move |group| {
            let status = group.termination();
            status.into_iter().flat_map(move |status| {
                group
                    .members()
                    .into_iter()
                    .filter_map(move |(pid, original)| {
                        if epoch.contains(pid) {
                            return None;
                        }
                        Some(Retiring {
                            retain_final_registers: false,
                            pid,
                            task: self.tasks.handle(&pid)?,
                            original: Some(original),
                            status,
                            done: None,
                            close: None,
                            retired: false,
                        })
                    })
            })
        })
    }
    /// Only an actual resource subscription creates a receipt. A successful
    /// recheck can abandon an earlier signal; the receipt binds the final one.
    fn progress_exit(
        &self,
        epoch: &Epoch<C>,
        mut work: Box<Retiring<C>>,
        owned: &BTreeSet<u64>,
    ) -> Result<Option<u64>, RuntimeError> {
        let mut receipt = None;
        let result = self.retire_task(epoch, &mut work, owned, || {
            receipt
                .get_or_insert_with(|| {
                    self.retiring
                        .resources
                        .prepare(Arc::downgrade(&self.exit_groups)
                            as alloc::sync::Weak<dyn trames_shared::IoWake>)
                })
                .target()
        });
        match result {
            Ok(Some(Wait::Resource(wait))) => {
                receipt
                    .expect("subscribed exit")
                    .submit(wait.signal.clone(), (work, Some(wait)));
            }
            Ok(Some(Wait::Memory(id))) => {
                self.retiring.park(id, work);
                return Ok(Some(id));
            }
            Ok(None) => {}
            Err(error) => {
                self.retiring.resources.push((work, None));
                return Err(error);
            }
        }
        Ok(None)
    }
    pub(crate) fn retire_ready(&self, epoch: &Epoch<C>) {
        self.exit_wake.get().expect("bound exits").signal.reset();
        let mut work = self.retiring.take();
        for cold in self.terminal_tasks(epoch) {
            if !work
                .iter()
                .any(|old| old.pid == cold.pid && old.task.same(&cold.task))
            {
                work.push(Box::new(cold));
            }
        }
        work.extend(
            epoch
                .take_source_retired()
                .into_iter()
                .map(Retiring::returned),
        );
        let mut pauses = BTreeSet::new();
        for work in work {
            match self.progress_exit(epoch, work, &BTreeSet::new()) {
                Ok(Some(id)) => {
                    pauses.insert(id);
                }
                Ok(None) => {}
                Err(error) => {
                    self.reports.fail(error);
                    epoch.fail();
                }
            }
        }
        for id in pauses {
            if !epoch.pause_memory(id) {
                self.retire_memory_domains(vec![id]);
            }
        }
    }
    /// While this executor owns the mm, custody belongs to the checkpoint.
    /// Wake that checkpoint directly, never a second retirement service.
    pub(super) fn retire_checkpoint(
        &self,
        epoch: &Epoch<C>,
        ids: &BTreeSet<u64>,
        route: &CheckpointRoute<'_, C>,
    ) -> Option<tasks::AdmissionWait> {
        for &id in ids {
            let mut batch = self.retiring.claim(id);
            while let Some(mut work) = batch.next() {
                match self.retire_task(epoch, &mut work, ids, || route.target()) {
                    Ok(Some(Wait::Resource(wait))) => {
                        self.retiring.park(id, work);
                        for remaining in batch {
                            self.retiring.park(id, remaining);
                        }
                        return Some(wait);
                    }
                    Ok(Some(Wait::Memory(next))) => {
                        self.retiring.park(next, work);
                        if !epoch.pause_memory(next) {
                            self.retire_memory_domains(vec![next]);
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        self.retiring.park(id, work);
                        self.reports.fail(error);
                        epoch.fail();
                    }
                }
            }
        }
        None
    }
    fn retire_task(
        &self,
        epoch: &Epoch<C>,
        work: &mut Retiring<C>,
        owned: &BTreeSet<u64>,
        mut target: impl FnMut() -> alloc::sync::Weak<dyn trames_shared::IoWake>,
    ) -> Result<Option<Wait>, RuntimeError> {
        let _custody = match tasks::admit_one_with(&work.task, work.pid, &mut target) {
            Ok(Some(permit)) => permit,
            Ok(None) => return Ok(None),
            Err(wait) => {
                return Ok(Some(Wait::Resource(wait)));
            }
        };
        if !self.tasks.contains_original(work.pid, &work.task) {
            // A nonleader exec already consumed this exact body's resources.
            if let Some(done) = &mut work.done {
                self.reports
                    .record(|r| r.workers.merge(core::mem::take(&mut done.stats)));
            }
            return Ok(None);
        }
        let mut custody = work.task.write();
        let p = &mut *custody;
        if !work.retired
            && work
                .original
                .as_ref()
                .is_some_and(|original| !Arc::ptr_eq(original, &p.signals.io) || !original.live())
        {
            return Ok(None);
        }
        let leader = (work.pid != p.tgid)
            .then(|| self.tasks.handle(&p.tgid))
            .flatten();
        let _leader = if let Some(leader) = &leader {
            Some(if let Some(permit) = leader.try_admit() {
                permit
            } else {
                let signal = trames_shared::IoSignal::new(p.tgid, target());
                let subscription = leader.subscribe(&signal);
                let Some(permit) = leader.try_admit() else {
                    return Ok(Some(Wait::Resource(tasks::AdmissionWait {
                        signal,
                        subscriptions: vec![subscription],
                    })));
                };
                permit
            })
        } else {
            None
        };
        let current = p.signals.io.clone();
        current.kernel_stack.run(|| {
            let p = &mut *custody;
            if !work.retired {
                if let Some(done) = &mut work.done {
                    if let Some(wait) = done.waiting.take() {
                        wait.retire();
                    }
                    if let Some(call) = done.io.retry().and_then(|io| io.held.binder.as_ref()) {
                        call.cancel();
                    }
                    Kernel::<C>::log_worker_diagnostics(p, done);
                    p.linux.vfs.sync_task_namespaces();
                    done.cpu.transfer_to(&mut p.cpu);
                    p.trace = core::mem::take(&mut done.trace);
                    p.signals.finish_io();
                    p.last_cpu = done.stats.worker;
                    p.cpu_time += done.stats.elapsed;
                    for group in core::mem::take(&mut done.exit_groups) {
                        self.exit_groups.watch(&group);
                    }
                } else {
                    if epoch.contains(work.pid) {
                        return Ok(None);
                    }
                    let id = p.memory.coordinator_ownership().0;
                    if !owned.contains(&id) && epoch.contains_memory(id) {
                        if !p.aio_must_finish_on_exit() {
                            Kernel::<C>::cancel_native_task(p);
                        }
                        p.state = State::Zombie(work.status);
                        return Ok(Some(Wait::Memory(id)));
                    }
                    let mut registry = self.registry.worker();
                    let mut view = C::Access::acquire(&mut p.memory, &mut registry)?;
                    if view.is_none() {
                        let signal = trames_shared::IoSignal::new(work.pid, target());
                        let subscriptions = layouts::wait_access(&p.memory, &signal);
                        return Ok(Some(Wait::Resource(tasks::AdmissionWait {
                            signal,
                            subscriptions,
                        })));
                    }
                    let view = view.as_mut().unwrap();
                    C::bind_access(view);
                    if let Some(call) = p
                        .held_io
                        .aio
                        .as_ref()
                        .or_else(|| p.byte_wait.as_ref()?.aio.as_ref())
                        .filter(|call| call.must_finish_on_exit())
                        .cloned()
                    {
                        let source =
                            trames_linux::DirectSyscalls::new(p.linux.vfs.direct_descriptors())
                                .with_task_aio(&p.linux)
                                .with_file_executor(self.layouts.file_executor())
                                .with_file_layouts(self.layouts.clone())
                                .with_paths(p.linux.vfs.path_queries())
                                .with_task_signal(p.signals.io.clone());
                        let _actor = trames_vfs::FileActorScope::enter_with_sync(
                            p.signals.io.credentials().clone(),
                            work.pid,
                            source.sync_executor(),
                        );
                        let (number, args) = call.entry();
                        match source.drain_aio_exit(call, view, work.pid, &target()) {
                            trames_linux::IoAttempt::Complete(result) => {
                                p.signals.io.io.complete(number, args[3], result);
                                p.held_io.aio = None;
                                p.byte_wait = None;
                            }
                            trames_linux::IoAttempt::Blocked(wait) => {
                                let signal = wait.signal.clone();
                                p.held_io.aio = None;
                                p.byte_wait = Some(wait);
                                return Ok(Some(Wait::Resource(tasks::AdmissionWait {
                                    signal,
                                    subscriptions: Vec::new(),
                                })));
                            }
                            trames_linux::IoAttempt::HostError(error) => {
                                return Err(RuntimeError::Backend(error.to_string()))
                            }
                            _ => unreachable!("accepted AIO exit owns no structural import"),
                        }
                    }
                    if let State::Waiting(crate::run_queue::WaitState::Futex { wait, .. }) =
                        &p.state
                    {
                        wait.cancel();
                    }
                    let task = p.signals.io.clone();
                    if let Some(call) = p
                        .held_io
                        .binder
                        .as_ref()
                        .or_else(|| p.byte_wait.as_ref()?.binder.as_ref())
                    {
                        call.cancel();
                    }
                    let Some(last) = task.try_exit(work.pid, work.status) else {
                        return Ok(None);
                    };
                    p.linux.vfs.sync_task_namespaces();
                    p.linux.vfs.set_lock_owner(p.tgid);
                    p.linux.vfs.binder_exit(work.pid, last);
                    if last {
                        p.linux.vfs.release_process_locks();
                        self.timers.clear_process(p.tgid, false);
                    }
                    Kernel::<C>::cancel_native_task(p);
                    p.linux.cancel_uring(&mut p.memory, work.pid);
                    let files = p.linux.vfs.file_table_owner();
                    let context = p.linux.vfs.context_owner();
                    let futex = crate::futex::Authority::new(self.futexes.clone(), p.vm_id);
                    p.linux.vfs.retire_sem_undo(p.tgid);
                    let exit = crate::worker_syscalls::ExitResources {
                        session_keys: &p.linux.session_keys,
                        task: &task,
                        files: &files,
                        context: context.as_ref(),
                        parents: &p.signals.io_directory.parents,
                        uid: p.linux.vfs.credentials.uid,
                        futex: &futex,
                        native: Some(&p.space),
                    }
                    .retire(work.status, last, view);
                    for group in exit.groups {
                        self.exit_groups.watch(&group);
                    }
                    // Drop access before the final publication of this mm.
                }
                p.linux.vfs.set_lock_owner(p.tgid);
                p.linux.vfs.collect_retired_descriptors();
                Kernel::<C>::clear_exit_resources(p);
                if let Some(done) = &mut work.done {
                    done.io = crate::run_queue::Io::Idle;
                }
                work.retired = true;
            }
            // Resume the original exit before releasing mm. A completed store
            // can still owe a key lookup or notification after clear_tid is zero.
            if p.signals.io.futex_exit.with(|progress| progress.is_some()) {
                let id = p.memory.coordinator_ownership().0;
                if !owned.contains(&id) && epoch.contains_memory(id) {
                    return Ok(Some(Wait::Memory(id)));
                }
                let mut registry = self.registry.worker();
                let Some(mut view) = C::Access::acquire(&mut p.memory, &mut registry)? else {
                    let signal = trames_shared::IoSignal::new(work.pid, target());
                    let subscriptions = layouts::wait_access(&p.memory, &signal);
                    return Ok(Some(Wait::Resource(tasks::AdmissionWait {
                        signal,
                        subscriptions,
                    })));
                };
                C::bind_access(&mut view);
                let futex = crate::futex::Authority::new(self.futexes.clone(), p.vm_id);
                let wait = crate::profile::user(&mut view, |memory| {
                    crate::worker_syscalls::exit_futexes(&p.signals.io, &futex, memory)
                });
                if let Some(wait) = wait {
                    drop(view);
                    let signal = trames_shared::IoSignal::new(work.pid, target());
                    let subscriptions = p.memory.subscribe_joined_fault(&wait, &signal)?;
                    return Ok(Some(Wait::Resource(tasks::AdmissionWait {
                        signal,
                        subscriptions,
                    })));
                }
            }
            if p.memory.mapping_cleanup_pending() {
                let id = p.memory.coordinator_ownership().0;
                if !owned.contains(&id) && epoch.contains_memory(id) {
                    return Ok(Some(Wait::Memory(id)));
                }
                let signal = trames_shared::IoSignal::new(work.pid, target());
                let subscription = p.memory.subscribe_last_task(&signal);
                if !p.memory.reap_mapping_cleanup()? {
                    return Ok(Some(Wait::Resource(tasks::AdmissionWait {
                        signal,
                        subscriptions: vec![subscription],
                    })));
                }
            }
            let last_mm = p.memory.coordinator_ownership().1 == 1;
            // exit_files precedes exit_mmap. In particular a dying daemon must
            // release /dev/fuse before waiting for its own mapped inode writeback.
            // Final family publication still follows the original writeback wait.
            if work.close.is_none() {
                let mut resources = p.memory.take_closed_resources();
                if last_mm {
                    resources.extend(p.memory.close_resources());
                }
                if !resources.is_empty() {
                    work.close = Some(self.layouts.close_mappings(resources, 0));
                }
            }
            if let Some(close) = &work.close {
                if !close.ready() {
                    let signal = trames_shared::IoSignal::new(work.pid, target());
                    let subscription = close.subscribe(&signal);
                    if !close.ready() {
                        return Ok(Some(Wait::Resource(tasks::AdmissionWait {
                            signal,
                            subscriptions: vec![subscription],
                        })));
                    }
                }
            }
            // Sibling threads keep observing the same mm. Sample native residency
            // only when this mm or this thread group is actually going away.
            if last_mm || !p.signals.io.lifecycle().has_live_members() {
                p.signals
                    .io
                    .lifecycle()
                    .retain_image_peak(p.memory.peak_resident_bytes());
            }
            if last_mm {
                p.memory.retire_memory_report();
            }
            let borrowed = last_mm && !p.memory.tasks_idle();
            if borrowed {
                if work.pid != 1 {
                    self.memory.retire(p.memory.take_address_space())?;
                } else {
                    p.memory.publish_retiring()?;
                }
            } else if p.memory.tasks_idle() {
                p.memory.publish_joined()?;
            }
            if work.pid != 1 {
                p.linux.vfs.retire_task_namespace();
                if !borrowed {
                    drop(p.memory.take_address_space());
                }
            }
            p.state = State::Zombie(work.status);
            let completed = p.signals.io.finish_exit(work.pid);
            Kernel::<C>::release_vfork(p);
            p.auto_reap = work.pid != p.tgid;
            if work.pid == p.tgid {
                p.signals.io.inbox.clear();
            }
            if let Some(status) = completed {
                self.exit_groups.retire(p.signals.io.lifecycle());
                let reaped = p
                    .family
                    .registry()
                    .is_some_and(|registry| registry.complete(&p.family, status));
                if let Some(leader) = &leader {
                    let leader = &mut *leader.write();
                    leader.state = State::Zombie(status);
                    leader.auto_reap = reaped;
                } else {
                    p.state = State::Zombie(status);
                    p.auto_reap = reaped;
                }
                if p.tgid == 1 {
                    // PID 1 group completion ends this session, just as the
                    // outside-epoch driver does. No owner retirement RPC is needed.
                    epoch.complete();
                }
            }
            if work.pid != 1 && !work.retain_final_registers {
                if work.pid == p.tgid {
                    self.tasks
                        .retire_on_wait(work.pid, &work.task, p, &self.birth.limits);
                } else {
                    self.birth
                        .limits
                        .retire(work.pid, &p.signals.presence.visibility());
                    p.signals.io_directory.retire(&p.signals.io);
                    self.tasks.retire(work.pid, &work.task);
                }
            }
            self.tasks.restore(work.pid, work.pid, &custody);
            if let Some(done) = &mut work.done {
                self.reports
                    .record(|r| r.workers.merge(core::mem::take(&mut done.stats)));
            }
            Ok(None)
        })
    }
    pub(super) fn finish_retirements(&self, epoch: &Epoch<C>) -> Result<(), RuntimeError> {
        // Final drain runs only on the embedding after all execution slots
        // have returned. Scheduled retirements keep their normal subscriptions.
        let mut wait =
            trames_shared::EmbeddingWait::new().map_err(|e| RuntimeError::HostIo(Arc::new(e)))?;
        let _subscription = self.exit_groups.subscribe(wait.signal());
        // The epoch is closed. No new members can appear. Share the existing
        // handle snapshot and create a cold retirement only when consuming it.
        // Index pending returns by their original task, never by reused PID alone.
        let entries = self.tasks.entries();
        let owned = entries
            .iter()
            .map(|(_, task)| task.read().memory.coordinator_ownership().0)
            .collect();
        let mut work = self.retiring.detach();
        let returned: BTreeSet<_> = work
            .iter()
            .filter(|work| self.tasks.contains_original(work.pid, &work.task))
            .map(|work| work.pid)
            .collect();
        let mut survivors = entries.iter().filter_map(|(pid, task)| {
            if *pid == 1 || returned.contains(pid) {
                return None;
            }
            let original = task.read().signals.io.clone();
            original.live().then(|| Retiring {
                // Preserve the CPU snapshot returned to the embedding.
                retain_final_registers: true,
                pid: *pid,
                task: task.clone(),
                original: Some(original),
                status: 9,
                done: None,
                close: None,
                retired: false,
            })
        });
        loop {
            wait.begin();
            for work in work
                .into_iter()
                .chain(survivors.by_ref().map(Box::new))
                .chain(self.terminal_tasks(epoch).map(Box::new))
            {
                // All execution slots have returned. Only foreign custody
                // can delay progress. Do not retry other sleeping exits.
                if let Some(id) = self.progress_exit(epoch, work, &owned)? {
                    self.retire_memory_domains(vec![id]);
                }
            }
            if !self.retirements_pending() {
                return Ok(());
            }
            if !self.retiring.resources.runnable() {
                wait.wait().map_err(|e| RuntimeError::HostIo(Arc::new(e)))?;
            }
            work = self.retiring.take();
        }
    }
    pub(super) fn retain_final_exit(&self, done: Done<C>) {
        self.retiring
            .resources
            .push((Retiring::returned(done), None));
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    pub(super) fn collect_retirements(&self, kernel: &mut Kernel<C>) {
        for work in self.retiring.detach() {
            if let Some(done) = work.done {
                if let Err(error) = kernel.accept_source_return(done) {
                    self.reports.fail(error);
                }
            } else if let Some(original) = work.original {
                kernel.queue_exit_group(original.lifecycle().clone());
            }
        }
    }
}

impl<C: Cpu> Retiring<C> {
    fn returned(done: Done<C>) -> Box<Self> {
        Box::new(Self {
            retain_final_registers: false,
            pid: done.pid,
            task: done.task.as_ref().expect("original returned task").clone(),
            original: None,
            status: done.thread_exit.expect("source exit"),
            done: Some(done),
            close: None,
            retired: false,
        })
    }
}
