// SPDX-License-Identifier: GPL-3.0-or-later
//! Image replacement uses exact original group members, not a Kernel scan.
use super::*;

impl<C: Cpu> Lifecycle<C> {
    /// Image I/O retains accepted arguments and filesystem objects on the
    /// original task. The whole checkpoint waits without task/mm permits or a
    /// CPU slot, so cancellation can still return the original CPUs unchanged.
    pub(super) fn prepare_images(
        &self,
        route: &CheckpointRoute<'_, C>,
        checkpoint: &mut Checkpoint<C>,
        report: &mut Report,
        slot: usize,
    ) -> Option<tasks::AdmissionWait> {
        let mut wait: Option<tasks::AdmissionWait> = None;
        let mut pending = false;
        for job in checkpoint
            .jobs
            .iter_mut()
            .filter(|job| job.structural_call().is_some_and(|call| call.exec()))
        {
            let original = job.work.task.as_ref().expect("original exec task").clone();
            let p = &mut *original.write();
            if p.signals.io.lifecycle().termination().is_some() {
                continue;
            }
            let task = p.signals.io.clone();
            task.kernel_stack.run(|| {
                let preparation = ExecutionTime::begin(p, slot);
                if p.exec_pending.is_none() {
                    p.linux.vfs.sync_task_namespaces();
                    p.linux.vfs.set_process_context(job.work.pid);
                    p.linux.vfs.set_lock_owner(p.tgid);
                    let number = job.structural_call().expect("accepted exec").number();
                    let request = exec::Request::capture(
                        p,
                        &mut job.entry,
                        number,
                        args(&*job.work.cpu),
                        self.birth.memory_limits.per_process,
                        self.birth.started,
                    );
                    match request {
                        Ok(request) => {
                            let result = Arc::new(exec::Pending::new());
                            p.exec_pending = Some(exec::Preparation::Disk(result.clone()));
                            if p.linux.vfs.namespace_host_work() {
                                self.images.submit_image(request, result);
                            } else {
                                // Resident images retain their original inline
                                // execution; only an actual wait parks the inputs.
                                result.complete(request.load());
                            }
                        }
                        // A resident lookup error neither queues work nor wakes an
                        // owner. Keep its accepted errno inline until source commit.
                        Err(trames_kernel::user_access::Failure::Error(errno)) => {
                            p.exec_pending = Some(exec::Preparation::Error(Errno(errno)));
                        }
                        Err(trames_kernel::user_access::Failure::Page(fault)) => {
                            job.release_checkpoint();
                            job.waiting = Some(crate::run_queue::WaitState::page(
                                crate::run_queue::PageWait::new(fault.wait),
                            ));
                        }
                    }
                }
                if let Some(result) = &p.exec_pending {
                    result.resume(self.images.as_ref());
                }
                // Disk service and the admission wait below do not own this CPU.
                preparation.syscall(job, report);
            });
            let Some(result) = p.exec_pending.as_ref().filter(|result| !result.ready()) else {
                continue;
            };
            let wait = wait.get_or_insert_with(|| tasks::AdmissionWait {
                signal: trames_shared::IoSignal::new(0, route.target()),
                subscriptions: Vec::new(),
            });
            wait.subscriptions.extend(result.subscribe(&wait.signal));
            pending |= !result.ready();
        }
        pending.then_some(wait).flatten()
    }
    pub(super) fn admit_groups(
        &self,
        checkpoint: &Checkpoint<C>,
        custody: &mut tasks::Cohort<C>,
        route: &CheckpointRoute<'_, C>,
    ) -> Result<Groups<C>, tasks::AdmissionWait> {
        let mut groups = Groups::new();
        for job in checkpoint
            .jobs
            .iter()
            .filter(|job| job.structural_call().is_some_and(|call| call.exec()))
        {
            let group = job
                .work
                .task
                .as_ref()
                .unwrap()
                .read()
                .signals
                .io
                .lifecycle()
                .clone();
            let key = Arc::as_ptr(&group) as usize;
            if groups.contains_key(&key) {
                continue;
            }
            let mut members = Vec::new();
            for (id, task) in self.tasks.group(&group) {
                if !checkpoint.jobs.iter().any(|job| job.work.pid == id)
                    && !custody.include(&task, route)?
                {
                    continue;
                }
                if self.tasks.contains_original(id, &task) {
                    members.push((id, task));
                }
            }
            groups.insert(key, members);
        }
        Ok(groups)
    }
    pub(super) fn replace_images(
        &self,
        epoch: &Epoch<C>,
        checkpoint: &mut Checkpoint<C>,
        groups: &Groups<C>,
        report: &mut Report,
        slot: usize,
    ) -> Result<Vec<(u32, usize)>, RuntimeError> {
        let mut replaced = Vec::new();
        while let Some(index) = checkpoint
            .jobs
            .iter()
            .position(|job| job.structural_call().is_some_and(|call| call.exec()))
        {
            let mut job = checkpoint.jobs.remove(index);
            let pid = job.work.pid;
            let task = job.work.task.as_ref().expect("original exec task").clone();
            let mut custody = task.write();
            let p = &mut *custody;
            if p.signals.io.lifecycle().termination().is_some() {
                job.complete_checkpoint();
                checkpoint.jobs.push(job);
                continue;
            }
            let current = p.signals.io.clone();
            current.kernel_stack.run(|| -> Result<(), RuntimeError> {
                let p = &mut *custody;
                // Capture completed slices before opening the live interval. A
                // successful exec consumes the job instead of returning a Done.
                let prior = p.cpu_time.max(p.signals.io.proc_view.elapsed());
                let execution = ExecutionTime::begin(p, slot);
                let number = job.structural_call().expect("accepted exec").number();
                let a = args(&*job.work.cpu);
                let group = p.signals.io.lifecycle().clone();
                let members = &groups[&(Arc::as_ptr(&group) as usize)];
                job.work.cpu.transfer_to(&mut p.cpu);
                p.state = State::Ready;
                p.linux.vfs.sync_task_namespaces();
                p.linux.vfs.set_process_context(pid);
                p.linux.vfs.set_lock_owner(p.tgid);
                p.signals.finish_io();
                let checked_peers = matches!(p.exec_pending, Some(exec::Preparation::PeerExit(..)));
                let control = group.enter(&p.signals.io, pid);
                let image = Kernel::prepare_exec_request(
                    p,
                    number,
                    a,
                    self.birth.memory_limits.per_process,
                    self.birth.started,
                );
                let mut image = match image {
                    Ok(Some(image)) => image,
                    Ok(None) | Err(_) => {
                        job.stats.syscalls += 1;
                        job.complete_checkpoint();
                        if let Err(error) = image {
                            p.cpu.set_syscall_result(super::super::error(error));
                            job.work.trace.record(p.cpu.syscall_result());
                        } else {
                            debug_assert!(
                                group.termination().is_some(),
                                "image I/O completed before admission"
                            );
                            report.exit_groups.push(group.clone());
                        }
                        p.signals.begin_io();
                        p.cpu.transfer_to(&mut job.work.cpu);
                        control.finish(job.stop_hold());
                        execution.syscall(&mut job, report);
                        checkpoint.jobs.push(job);
                        return Ok(());
                    }
                };
                let actual = p.tgid;
                if !checked_peers && pid != actual {
                    if let Some((_, original)) = members.iter().find(|(id, _)| *id == actual) {
                        let leader = original.read();
                        if let Some(hold) = leader.signals.io.trace_exec_peer_exit(|| {
                            checkpoint
                                .jobs
                                .iter()
                                .find(|j| j.work.pid == actual)
                                .map_or_else(
                                    || leader.cpu.architectural_state(),
                                    |j| j.work.cpu.architectural_state(),
                                )
                        }) {
                            let signal = trames_shared::IoSignal::new(pid, epoch.io_target.clone());
                            let subscription = hold.acknowledgement.listen(&signal);
                            if subscription.is_none() {
                                signal.notify();
                            }
                            p.exec_pending =
                                Some(exec::Preparation::PeerExit(Box::new(image), hold));
                            p.signals.begin_io();
                            p.cpu.transfer_to(&mut job.work.cpu);
                            job.release_checkpoint();
                            job.waiting = Some(crate::run_queue::WaitState::Custody(Arc::new(
                                tasks::AdmissionWait {
                                    signal,
                                    subscriptions: subscription.into_iter().collect(),
                                },
                            )));
                            control.finish(job.stop_hold());
                            execution.syscall(&mut job, report);
                            checkpoint.jobs.push(job);
                            return Ok(());
                        }
                    }
                }
                job.stats.syscalls += 1;
                job.complete_checkpoint();
                let old_presence = members
                    .iter()
                    .find(|(id, _)| *id == actual && *id != pid)
                    .map(|(_, task)| {
                        let leader = task.read();
                        p.started = leader.started;
                        p.signals.io.inherit_proc_pid(&leader.signals.io);
                        (leader.signals.presence.clone(), leader.signals.io.clone())
                    });
                // Source proc counters already account every execution slice, even
                // if an exited peer's Done is awaiting asynchronous collection.
                p.cpu_time = prior;
                let identity = |p: &Process<C>| {
                    let c = &p.linux.vfs.credentials;
                    [c.euid, c.egid, c.fsuid, c.fsgid]
                };
                let old_ids = identity(p);
                image.check_shared_fs(&p.linux.vfs, || {
                    members
                        .iter()
                        .filter(|(id, peer)| {
                            *id != pid && peer.read().linux.vfs.owns_context_of(&p.linux.vfs)
                        })
                        .count()
                });
                let old_memory = Kernel::install_exec(p, image, self.birth.started);
                job.work.trace.replaced();
                p.trace = core::mem::take(&mut job.work.trace);
                if identity(p) != old_ids {
                    p.parentage.set_death_signal(0);
                }
                for (peer, original) in members.iter().filter(|(id, _)| *id != pid) {
                    if let Some(index) =
                        checkpoint.jobs.iter().position(|job| job.work.pid == *peer)
                    {
                        let mut peer_job = checkpoint.jobs.remove(index);
                        epoch.forget_checkpoint_member(*peer);
                        report.workers.merge(core::mem::take(&mut peer_job.stats));
                        // Drop original background waits/Views before clearing tid.
                        if let Some(wait) = peer_job.waiting.take() {
                            wait.retire();
                        }
                        drop(peer_job);
                    }
                    if let Some(mut done) = epoch.take_replaced_return(*peer, original) {
                        if let Some(wait) = done.waiting.take() {
                            wait.retire();
                        }
                        report.exit_groups.append(&mut done.exit_groups);
                        report.workers.merge(core::mem::take(&mut done.stats));
                    }
                    let t = &mut *original.write();
                    p.cpu_time += t.cpu_time.max(t.signals.io.proc_view.elapsed());
                    if t.signals.io.live() {
                        t.linux.vfs.sync_task_namespaces();
                        t.signals.io.exit();
                        Kernel::cancel_native_task(t);
                        t.linux.cancel_uring(&mut t.memory, *peer);
                        Kernel::parent_thread_exited(t, Some((actual, p.signals.io.clone())));
                        t.linux.vfs.cgroup_exit(*peer);
                        let address = t.linux.clear_tid_address();
                        t.linux.exit_tid(&mut t.memory);
                        if address != 0 {
                            if let Ok(key) = crate::worker_syscalls::futex_key(
                                &t.memory, t.vm_id, address, false,
                            ) {
                                self.futexes.wake_exec(key);
                            }
                        }
                        t.linux.vfs.release_descriptors();
                        t.linux.vfs.retire_sem_undo(t.tgid);
                        t.linux.vfs.retire_context();
                        t.space.retire();
                        Kernel::release_vfork(t);
                    }
                    t.signals.io.kernel_stack.retire();
                    // Old peer identities end here, independently of retained
                    // custody/proc metadata. Keep the old leader visible until its
                    // replacement has been published below.
                    if *peer != actual {
                        t.signals.presence.visibility().reap();
                        t.signals.io_directory.retire(&t.signals.io);
                    }
                    t.state = State::Zombie(0);
                    Kernel::clear_exit_resources(t);
                    t.linux.vfs.retire_task_namespace();
                    self.memory.retire(t.memory.take_address_space())?;
                    self.tasks.retire(*peer, original);
                }
                self.timers.clear_process(actual, true);
                if old_memory.coordinator_ownership().1 == 1 {
                    let resources = old_memory.close_resources();
                    if !resources.is_empty() {
                        let completion = Arc::new(trames_kernel::completion::Completion::default());
                        p.state = State::Waiting(crate::run_queue::WaitState::Completion(
                            crate::run_queue::CompletionWait::new(completion.clone()),
                        ));
                        self.layouts.close_mappings_notify(
                            resources,
                            0,
                            Some(Box::new(move || completion.finish())),
                        );
                    }
                }
                Kernel::release_vfork(p);
                if pid != actual {
                    p.linux.vfs.cgroup_exec_rekey(pid, actual);
                }
                p.vm_id = self.birth.resource_id();
                p.linux.vfs.set_process_context(actual);
                // Close before publishing the completed group total. A live
                // projection ignores cold updates, including exited peers.
                p.cpu_time += execution.syscall(&mut job, report);
                self.birth.publish_task_core(actual, p);
                self.birth.publish_family(actual, p);
                self.birth.bind_task_cgroup(actual, p);
                p.publish_stop_hold(actual);
                control.finish(Some(p.stop_held()));
                let trace = p
                    .signals
                    .io
                    .is_traced()
                    .then(|| (p.signals.io.clone(), p.cpu.architectural_state()));
                self.tasks.restore(pid, actual, &custody);
                if let Some((previous, io)) = old_presence {
                    previous.visibility().reap();
                    custody.signals.io_directory.retire(&io);
                }
                self.memory.retire(old_memory)?;
                if let Some((task, state)) = trace {
                    task.trace_point(5, None, || state);
                }
                epoch.forget_checkpoint_member(pid);
                let slot = job.stats.worker;
                report.workers.merge(core::mem::take(&mut job.stats));
                replaced.push((actual, slot));
                drop(job);
                Ok(())
            })?;
        }
        Ok(replaced)
    }
}
