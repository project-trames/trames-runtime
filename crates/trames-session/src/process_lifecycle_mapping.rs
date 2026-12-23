// SPDX-License-Identifier: GPL-3.0-or-later
//! Mapping/lifecycle scopes share original custody and the existing CPU engine.
use super::*;

/// One custody transaction for all locally publishable changes. Errors
/// and completed calls own the final return value. A retry has no effects.
pub(crate) struct Committed {
    pub value: u64,
    pub completion: trames_memory::MappingCompletion,
    pub closed: Vec<Arc<dyn trames_memory::SyncResource>>,
}

pub(crate) fn concurrent<C: Cpu>(
    task: &tasks::Handle<C>,
    pid: u32,
    number: u32,
    args: [u64; 6],
    user: &impl trames_memory::CpuMemory,
    target: &alloc::sync::Weak<dyn trames_shared::IoWake>,
) -> Result<Option<Committed>, tasks::AdmissionWait> {
    use trames_memory::MappingProgress;
    let (result, closed) = {
        let _permit =
            tasks::admit_one(task, pid, target)?.expect("original concurrent mapping task");
        let p = &mut *task.write();
        p.linux.vfs.sync_task_namespaces();
        p.linux.vfs.set_process_context(pid);
        p.linux.vfs.set_lock_owner(p.tgid);
        let Some(result) = p.linux.mapping_from_task::<crate::profile::GuestAbi>(
            number,
            args,
            user,
            &mut p.memory,
        ) else {
            return Ok(None);
        };
        let closed = if matches!(&result, MappingProgress::Retry(_)) {
            Vec::new()
        } else {
            p.memory.memory_report();
            p.memory.take_closed_resources()
        };
        (result, closed)
    };
    Ok(Some(match result {
        MappingProgress::Retry(wait) => {
            // Subscribe after releasing the original task and mm. A drain
            // between the conflict and subscription is covered by recheck.
            let signal = trames_shared::IoSignal::new(pid, target.clone());
            let subscriptions = wait.subscribe(&signal);
            if wait.ready() {
                signal.notify();
            }
            return Err(tasks::AdmissionWait {
                signal,
                subscriptions,
            });
        }
        MappingProgress::Committed { value, completion } => Committed {
            value: value.unwrap_or_else(super::super::error),
            completion,
            closed,
        },
    }))
}

/// AIO imports have already passed seccomp and own their lookup/input.
pub(crate) fn concurrent_aio<C: Cpu>(
    task: &tasks::Handle<C>,
    pid: u32,
    mut file: trames_linux::FileCheckpoint,
    source: &trames_linux::DirectSyscalls,
    memory: &mut impl trames_memory::CpuMemory,
    target: &alloc::sync::Weak<dyn trames_shared::IoWake>,
) -> Result<trames_linux::IoAttempt, (trames_linux::FileCheckpoint, tasks::AdmissionWait)> {
    use trames_linux::IoAttempt;
    loop {
        let edit = {
            let _permit = match tasks::admit_one(task, pid, target) {
                Ok(Some(permit)) => permit,
                Ok(None) => return Ok(IoAttempt::FileCheckpoint(file)),
                Err(wait) => return Err((file, wait)),
            };
            match source.edit_aio_mapping(file, &mut task.write().memory) {
                Ok(edit) => edit,
                Err(original) => return Ok(IoAttempt::FileCheckpoint(original)),
            }
        };
        // The only second edit is rollback after the accepted output failed.
        // All waits return a real PendingIo and relinquish this worker.
        match crate::profile::user(memory, |user| edit.resume(source, user, pid, target)) {
            IoAttempt::FileCheckpoint(rollback) => file = rollback,
            result => return Ok(result),
        }
    }
}

impl<C: Cpu> Lifecycle<C> {
    pub(super) fn wait_mapping_borrowers(
        &self,
        checkpoint: &Checkpoint<C>,
        route: &CheckpointRoute<'_, C>,
    ) -> Option<tasks::AdmissionWait> {
        let mut ids = alloc::collections::BTreeSet::new();
        let mut wait: Option<tasks::AdmissionWait> = None;
        let mut pending = false;
        for job in &checkpoint.jobs {
            let task = job
                .work
                .task
                .as_ref()
                .expect("original mapping task")
                .read();
            if !ids.insert(task.memory.coordinator_ownership().0) || task.memory.tasks_idle() {
                continue;
            }
            let wait = wait.get_or_insert_with(|| tasks::AdmissionWait {
                signal: trames_shared::IoSignal::new(0, route.target()),
                subscriptions: Vec::new(),
            });
            wait.subscriptions
                .push(task.memory.subscribe_last_task(&wait.signal));
            pending |= !task.memory.tasks_idle();
        }
        pending.then_some(wait).flatten()
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn edit_mappings(
        &self,
        epoch: &Epoch<C>,
        checkpoint: &mut Checkpoint<C>,
        report: &mut Report,
        slot: usize,
        engine: &mut C::Engine,
        route: &CheckpointRoute<'_, C>,
    ) -> Option<tasks::AdmissionWait> {
        // Retain the existing bounded batching rule: this CPU can execute
        // quiesced guest instructions only when there is no unrelated job to
        // claim. It reuses this worker's engine and adds no execution slot.
        let batch = C::QUIESCED
            .filter(|_| !C::EXACT_INSTRUCTIONS && epoch.checkpoint_owns_all_jobs(checkpoint))
            .map(|enter| (enter, Instant::now() + Duration::from_micros(250)));
        for job in &mut checkpoint.jobs {
            let Some(call) = job.structural_call().and_then(|call| call.memory()) else {
                continue;
            };
            let original = job
                .work
                .task
                .as_ref()
                .expect("original mapping task")
                .clone();
            let p = &mut *original.write();
            let current = p.signals.io.clone();
            if let Some(wait) = current.kernel_stack.run(|| {
                let _file_actor = trames_vfs::FileActorScope::enter_with_sync(
                    p.signals.io.credentials().clone(),
                    job.work.pid,
                    Some(self.layouts.sync_executor()),
                );
                let batch = batch.filter(|_| !p.signals.io.is_traced());
                if p.signals.io.lifecycle().termination().is_some() {
                    job.complete_checkpoint();
                    return None;
                }
                if call.mapping() {
                    let args = args(&*job.work.cpu);
                    if let Err(layout) = p
                        .linux
                        .admit_mmap_for::<crate::profile::GuestAbi>(args, &p.memory)
                    {
                        let signal = trames_shared::IoSignal::new(job.work.pid, route.target());
                        let subscription = layout.subscribe(&signal);
                        if p.linux
                            .admit_mmap_for::<crate::profile::GuestAbi>(args, &p.memory)
                            .is_err()
                        {
                            return Some(tasks::AdmissionWait {
                                signal,
                                subscriptions: vec![subscription],
                            });
                        }
                    }
                }
                job.complete_checkpoint();
                let pid = job.work.pid;
                p.linux.vfs.sync_task_namespaces();
                p.linux.vfs.set_process_context(pid);
                p.linux.vfs.set_lock_owner(p.tgid);
                job.work.cpu.transfer_to(&mut p.cpu);
                p.state = State::Ready;
                let control = p.signals.io.lifecycle().enter(&p.signals.io, pid);
                // A metadata scope can briefly execute guest code with its root mm.
                // It participates in global barriers even while its queue domain is
                // structurally paused; retaining Views is not the execution lease.
                let execution = batch.map(|_| {
                    job.domain
                        .as_ref()
                        .expect("mapping domain")
                        .enter_scoped(slot)
                });
                let mut extra = false;
                let mut used_window = false;
                loop {
                    let call = crate::structural::Call::from_cpu(&*p.cpu)
                        .and_then(|call| call.memory())
                        .expect("accepted original memory operation");
                    let number = call.number();
                    let kind = call.index();
                    let _memory_scope = p
                        .signals
                        .io
                        .cgroup()
                        .map(trames_vfs::CgroupTask::memory_scope);
                    let operation = ExecutionTime::begin(p, slot);
                    // The selected mapping ABI has no host terminal/output effects.
                    // Use the same Linux implementation as the joined caller.
                    job.work.trace.begin(pid, number, args(&*p.cpu));
                    if matches!(
                        call,
                        crate::structural::Memory::AioSetup | crate::structural::Memory::AioDestroy
                        // Even non-pinning commands may have already imported data
                        // or installed slots before an asynchronous memory fault.
                        | crate::structural::Memory::Register { .. }
                    ) {
                        let attempt = if let Some(mut call) = job.io.take_retry() {
                            let file = call
                                .held
                                .take_file_checkpoint()
                                .expect("accepted mapping checkpoint");
                            let original_args = args(&*p.cpu);
                            self.file_boundary(epoch, job, p, file, number, original_args)
                        } else {
                            let direct = &job
                                .work
                                .syscalls
                                .as_ref()
                                .expect("original memory registration domain")
                                .direct;
                            crate::profile::start_memory(
                                direct,
                                &mut p.memory,
                                number,
                                args(&*p.cpu),
                                pid,
                                &epoch.io_target,
                            )
                            .expect("accepted original memory operation")
                        };
                        match attempt {
                            trames_linux::IoAttempt::Complete(result) => p
                                .cpu
                                .set_syscall_result(result.unwrap_or_else(super::super::error)),
                            trames_linux::IoAttempt::Blocked(mut wait) => {
                                // Only this task waits for the accepted import or
                                // detached context; peers resume to finish its I/O.
                                p.memory.memory_report();
                                let closed = p.memory.take_closed_resources();
                                if !closed.is_empty() {
                                    wait.retain_aio_mapping_close(
                                        self.layouts.close_mappings(closed, 0),
                                    );
                                }
                                job.io = crate::run_queue::Io::Armed(wait);
                                operation.syscall(job, report);
                                break;
                            }
                            _ => unreachable!("original AIO mapping authority"),
                        }
                    } else {
                        crate::profile::dispatch_task_untraced(
                            pid,
                            &mut p.linux,
                            &mut *p.cpu,
                            &mut p.memory,
                            &mut trames_linux::CapturedOutput::default(),
                        );
                    }
                    let closed = p.memory.take_closed_resources();
                    if !closed.is_empty() {
                        let direct = &job
                            .work
                            .syscalls
                            .as_ref()
                            .expect("original mapping source")
                            .direct;
                        match direct.start_mapping_close(
                            closed,
                            p.cpu.syscall_result(),
                            number,
                            args(&*p.cpu),
                            &mut p.memory,
                            pid,
                            &epoch.io_target,
                        ) {
                            trames_linux::IoAttempt::Complete(value) => {
                                p.cpu
                                    .set_syscall_result(value.unwrap_or_else(super::super::error));
                            }
                            trames_linux::IoAttempt::Blocked(wait) => {
                                job.io = crate::run_queue::Io::Armed(wait);
                            }
                            _ => unreachable!("retained VMA-close completion"),
                        }
                    }
                    p.memory.memory_report();
                    operation.syscall(job, report);
                    job.work.trace.record(p.cpu.syscall_result());
                    job.work.trace.flush();
                    job.stats.syscalls += 1;
                    report.mapping_calls[kind] += 1;
                    report.mapping_syscalls += 1;
                    report.mapping_batch[2] += u64::from(extra);
                    let Some((enter, deadline)) = batch else {
                        break;
                    };
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if job.io.active()
                        || p.stopped()
                        || p.frozen(pid)
                        || p.seccomp.mode() != 0
                        || remaining.is_zero()
                        || epoch.control.stopped()
                        || execution.as_ref().is_some_and(|guard| guard.pending())
                    {
                        break;
                    }
                    match C::execution_interrupt(engine) {
                        Ok(Some(interrupt)) => {
                            if execution
                                .as_ref()
                                .is_some_and(|guard| !guard.bind_interrupt(interrupt))
                            {
                                break;
                            }
                        }
                        Ok(None) => {}
                        Err(error) => {
                            report.backend_error = Some(error.to_string());
                            job.entry.outcome = Some(SliceOutcome::Fault(error));
                            break;
                        }
                    }
                    let user = ExecutionTime::begin(p, slot);
                    let outcome = {
                        let _guest_access =
                            trames_memory::userfault::UserAccessScope::for_memory(&p.memory);
                        enter(&mut *p.cpu, engine, &mut p.memory, remaining)
                    };
                    report.time[6] += user.finish(&mut job.stats);
                    report.mapping_batch[0] += u64::from(!used_window);
                    report.mapping_batch[1] += 1;
                    used_window = true;
                    if matches!(outcome, SliceOutcome::Syscall { .. })
                        && crate::structural::Call::from_cpu(&*p.cpu)
                            .and_then(|call| call.memory())
                            .is_some_and(|call| !call.mapping())
                    {
                        p.cpu.clear_exclusive();
                        extra = true;
                        continue;
                    }
                    if !matches!(outcome, SliceOutcome::Yield { .. }) {
                        job.entry.outcome = Some(outcome);
                    }
                    break;
                }
                p.publish_stop_hold(pid);
                p.cpu.transfer_to(&mut job.work.cpu);
                control.finish(job.stop_hold());
                if let Some(cgroup) = p.signals.io.cgroup() {
                    cgroup.acknowledge();
                }
                None
            }) {
                return Some(wait);
            }
        }
        None
    }
}
