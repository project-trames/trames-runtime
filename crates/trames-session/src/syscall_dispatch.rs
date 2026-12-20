// SPDX-License-Identifier: GPL-3.0-or-later
//! One accepted syscall dispatcher over the caller's actual CPU and memory.
//! Both warm View execution and cold original-mm custody use this same body.
use crate::profile::{Cpu, SliceOutcome};
use crate::run_queue::{Epoch, Job, WaitState};
use crate::PendingEntry;
use alloc::sync::Arc;
use core::time::Duration;
use trames_memory::CpuMemory;
use trames_shared::prelude::*;
use trames_shared::time::Instant;

pub(crate) struct Step {
    pub outcome: Option<SliceOutcome>,
    pub thread_exit: Option<crate::worker_syscalls::Exit>,
    pub parked: Option<WaitState>,
    pub io: Option<trames_linux::PendingIo>,
    pub maintenance: bool,
    pub yielded: bool,
    pub scoped: bool,
    pub syscalls: u64,
    pub time: Duration,
}

#[inline(always)]
pub(crate) fn execute<C: Cpu>(
    job: &mut Job<C>,
    memory: &mut impl CpuMemory,
    epoch: Option<&Epoch<C>>,
    index: usize,
    result: SliceOutcome,
) -> Step {
    use trames_memory::UserAbi;
    memory.refresh_mappings();
    crate::profile::GuestAbi::with_user(memory, |memory| {
        execute_user(job, memory, epoch, index, result, None)
    })
}
/// Only the worker holds a live deferred register bank. Original-mm custody
/// and standalone tests continue through execute(), whose input is complete.
#[inline(always)]
pub(crate) fn execute_deferred<C: Cpu>(
    job: &mut Job<C>,
    memory: &mut impl CpuMemory,
    epoch: Option<&Epoch<C>>,
    index: usize,
    result: SliceOutcome,
    engine: &mut C::Engine,
) -> Step {
    use trames_memory::UserAbi;
    memory.refresh_mappings();
    crate::profile::GuestAbi::with_user(memory, |memory| {
        execute_user(job, memory, epoch, index, result, Some(engine))
    })
}
fn execution_state<C: Cpu>(
    cpu: &mut C,
    engine: &mut Option<&mut C::Engine>,
) -> trames_kernel::GuestState {
    match engine.as_deref_mut() {
        Some(engine) => crate::profile::execution_state(cpu, engine),
        None => cpu.architectural_state(),
    }
}
fn execute_user<C: Cpu>(
    job: &mut Job<C>,
    memory: &mut impl CpuMemory,
    epoch: Option<&Epoch<C>>,
    index: usize,
    result: SliceOutcome,
    mut engine: Option<&mut C::Engine>,
) -> Step {
    let mut restart_wait = job.entry.restart.take();
    let work = &mut job.work;
    let domain = job.domain.as_ref();
    let mut thread_exit = None;
    let mut parked = None;
    let mut parked_io = None;
    let mut maintenance = false;
    let mut yielded = false;
    let mut vm_checkpoint = false;
    let mut syscalls = 0;
    let mut syscall_time = Duration::ZERO;
    let mut io_entry = None;
    let outcome = 'entry: {
        work.trace.begin_cpu(work.pid, &work.cpu);
        work.cpu.clear_exclusive();

        if let Some(snapshot) = &mut work.syscalls {
            let number = work.cpu.syscall_number() as u32;
            let args = work.cpu.syscall_arguments();
            let began = snapshot.profile.then(Instant::now);
            // Consume the token even on a terminal denial. If a tracer changed
            // the call (or the owner changed), its old partial input is invalid.
            let restored = snapshot.seccomp.dispatch_entry(
                number,
                work.cpu.program_counter(),
                args,
                job.entry.decision.as_ref(),
            );
            if job.entry.decision.take().is_some() && !restored {
                job.entry.import = None;
                restart_wait = None;
            }
            if let Some(began) = began {
                syscall_time += began.elapsed();
            }
            if let Some(entry) = snapshot.seccomp.denied_entry() {
                if let Some(value) = entry.completed() {
                    work.trace.finish(&mut work.cpu, value);
                    syscalls += 1;
                    break 'entry None;
                }
                if epoch.is_none() || snapshot.exit_files.is_none() {
                    job.entry.decision = Some(entry);
                    break 'entry Some(result);
                }
                if let Some(signal) = entry.thread_exit_signal() {
                    if snapshot
                        .io_signals
                        .trace_exit_stop(signal, || execution_state(&mut work.cpu, &mut engine))
                    {
                        job.entry.decision = Some(entry);
                        job.entry.outcome = Some(result);
                        maintenance = true;
                        break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                    }
                    if let Some(exit) = snapshot.exit_thread(work.pid, signal, &mut *memory) {
                        thread_exit = Some(exit);
                        syscalls += 1;
                    } else {
                        job.entry.decision = Some(entry);
                    }
                    break 'entry Some(result);
                }
                syscalls += 1;
                if let Some(info) = entry.trap_info().filter(|_| {
                    snapshot.io_signals.mask() & (1 << 30) == 0
                        && snapshot.actions.get(31).handler > 1
                }) {
                    snapshot.io_signals.inbox.discard(31);
                    if snapshot.io_signals.inbox.enqueue(31, info).is_ok() {
                        work.trace.trapped();
                        break 'entry None;
                    }
                }
                snapshot.io_signals.lifecycle().request_exit(31);
                break 'entry None;
            }
            io_entry =
                trames_kernel::usage::IoEntry::capture(crate::profile::number(&work.cpu), || {
                    crate::profile::argument(&work.cpu, 3)
                });
        }
        if let Some(wait) = restart_wait {
            // A real Linux restart entry passed the same seccomp dispatcher.
            // Resume the accepted absolute deadline; never repeat guest import.
            parked = Some(wait);
            break 'entry Some(SliceOutcome::Yield { instructions: 0 });
        }
        if matches!(job.entry.import.as_deref(), Some(PendingEntry::Sleep(_)))
            || matches!(crate::profile::number(&work.cpu), 101 | 115)
        {
            if let (Some(snapshot), Some(_)) = (work.syscalls.as_ref(), epoch) {
                use trames_kernel::{clock::sleep::Sleep, user_access::Failure};
                let began = snapshot.profile.then(Instant::now);
                let call = match job.entry.import.take().map(|entry| *entry) {
                    Some(PendingEntry::Sleep(call)) => Ok(call),
                    None => Sleep::new(
                        crate::profile::number(&work.cpu),
                        crate::profile::arguments(&work.cpu),
                    ),
                    _ => unreachable!("one retained call per entry"),
                };
                let waiting = match call {
                    Err(errno) => Err(trames_vfs::Errno(errno)),
                    Ok(mut call) => match call.progress(|at, out| {
                        memory.read(at, out).map_err(|e| match e {
                            trames_memory::MemoryError::Pending(fault) => Failure::Page(fault),
                            _ => Failure::Error(14),
                        })
                    }) {
                        Ok(request) => crate::worker_syscalls::sleep_start(
                            request,
                            snapshot.started,
                            snapshot.direct.monotonic(),
                            snapshot.direct.boot_clock(),
                            &snapshot.io_signals,
                            snapshot.io_wake.as_ref(),
                        ),
                        Err(Failure::Error(errno)) => Err(trames_vfs::Errno(errno)),
                        Err(Failure::Page(fault)) => {
                            if let Some(began) = began {
                                syscall_time += began.elapsed();
                            }
                            job.entry.import = Some(Box::new(PendingEntry::Sleep(call)));
                            job.entry.outcome = Some(result);
                            parked =
                                Some(WaitState::page(crate::run_queue::PageWait::new(fault.wait)));
                            break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                        }
                    },
                };
                if let Some(began) = began {
                    syscall_time += began.elapsed();
                }
                syscalls += 1;
                match waiting {
                    Ok(wait) => {
                        job.sleep_stop_generation =
                            snapshot.io_signals.lifecycle().stop_generation();
                        parked = Some(wait);
                        break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                    }
                    Err(error) => {
                        work.trace
                            .finish(&mut work.cpu, 0u64.wrapping_sub(error.0 as u64));
                        break 'entry None;
                    }
                }
            }
        }
        #[cfg(feature = "guest-amd64")]
        if matches!(
            job.entry.import.as_deref(),
            Some(PendingEntry::ArchPrctl(_))
        ) || crate::profile::number(&work.cpu) == trames_linux::SessionCall::ARCH_PRCTL
        {
            let mut call = job.entry.import.take().map_or_else(
                || {
                    trames_kernel::x86_64::ArchPrctl::new(work.cpu.captured_syscall(0))
                        .expect("native context entry")
                },
                |call| match *call {
                    PendingEntry::ArchPrctl(call) => call,
                    _ => unreachable!("original entry"),
                },
            );
            let mut state = execution_state(&mut work.cpu, &mut engine);
            let completion = call.check(&mut state, memory);
            work.cpu.restore_architectural_state(&state);
            if let Some(value) = completion {
                work.trace.finish(
                    &mut work.cpu,
                    value.unwrap_or_else(|e| 0u64.wrapping_sub(u64::from(e.0))),
                );
                syscalls += 1;
                break 'entry None;
            }
            let fault = call.fault().expect("original arch_prctl page wait");
            job.entry.import = Some(Box::new(PendingEntry::ArchPrctl(call)));
            job.entry.outcome = Some(result);
            parked = Some(WaitState::page(crate::run_queue::PageWait::new(fault.wait)));
            break 'entry Some(SliceOutcome::Yield { instructions: 0 });
        }
        if matches!(job.entry.import.as_deref(), Some(PendingEntry::Futex(_)))
            || trames_kernel::futex::entry::handles(crate::profile::number(&work.cpu))
        {
            if let (Some(snapshot), Some(epoch)) = (work.syscalls.as_ref(), epoch) {
                // The normal resident entry stays on the stack. Only a real
                // backing fault allocates a retained call, never a coordinator.
                let mut call = job.entry.import.take().map_or_else(
                    || {
                        crate::futex_entry::Call::new(
                            crate::profile::number(&work.cpu),
                            crate::profile::arguments(&work.cpu),
                        )
                    },
                    |call| match *call {
                        PendingEntry::Futex(call) => call,
                        _ => unreachable!("original entry"),
                    },
                );
                match call.run(
                    &snapshot.futex.table,
                    &mut *memory,
                    (snapshot.futex.vm, work.pid, snapshot.task_ids.tid),
                    snapshot.started,
                    snapshot.direct.monotonic(),
                    || Some(epoch.futex_target()),
                ) {
                    Ok(crate::futex_entry::Ready::Wait(wait)) => {
                        syscalls += 1;
                        parked = Some(wait);
                        break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                    }
                    Ok(crate::futex_entry::Ready::Queue(effect)) => {
                        snapshot.futex.record(&effect, call.requeues());
                        work.trace.finish(&mut work.cpu, call.result(&effect));
                        syscalls += 1;
                        break 'entry None;
                    }
                    Err(crate::futex_entry::Error::Errno(error)) => {
                        work.trace
                            .finish(&mut work.cpu, 0u64.wrapping_sub(error.0 as u64));
                        syscalls += 1;
                        break 'entry None;
                    }
                    Err(crate::futex_entry::Error::Page(fault)) => {
                        job.entry.import = Some(Box::new(PendingEntry::Futex(call)));
                        job.entry.outcome = Some(result);
                        parked = Some(WaitState::page(crate::run_queue::PageWait::new(fault.wait)));
                        break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                    }
                }
            }
        }
        if crate::profile::number(&work.cpu) == 283 {
            if let (Some(snapshot), Some(epoch), Some(domain)) =
                (work.syscalls.as_ref(), epoch.as_ref(), domain.as_ref())
            {
                if let Some(registered) = &snapshot.membarrier_registered {
                    let began = snapshot.profile.then(Instant::now);
                    let result = crate::barrier::prepare(
                        registered,
                        crate::profile::argument(&work.cpu, 0),
                        crate::profile::argument(&work.cpu, 1),
                    );
                    syscalls += 1;
                    match result {
                        Ok(crate::barrier::Action::Complete(value)) => {
                            work.trace.finish(&mut work.cpu, value)
                        }
                        Err(error) => work
                            .trace
                            .finish(&mut work.cpu, 0u64.wrapping_sub(error.0 as u64)),
                        Ok(crate::barrier::Action::Fence(scope)) => {
                            let request = epoch.memory_barrier(domain.id, scope, index);
                            if let Some(value) = request.finish() {
                                work.trace.finish(&mut work.cpu, value);
                            } else {
                                let wait = crate::barrier::Wait::new(request);
                                if let Some(signal) = &snapshot.io_wake {
                                    wait.bind(signal);
                                }
                                parked = Some(crate::run_queue::WaitState::Barrier(wait));
                                if let Some(began) = began {
                                    syscall_time += began.elapsed();
                                }
                                break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                            }
                        }
                    }
                    if let Some(began) = began {
                        syscall_time += began.elapsed();
                    }
                    break 'entry None;
                }
            }
        }
        if work
            .syscalls
            .as_ref()
            .is_some_and(|s| s.namespaces.is_some())
            && crate::process::seccomp::local_entry(
                crate::profile::number(&work.cpu),
                core::array::from_fn(|i| crate::profile::argument(&work.cpu, i)),
            )
        {
            let number = crate::profile::number(&work.cpu);
            let args = core::array::from_fn(|i| crate::profile::argument(&work.cpu, i));
            let snapshot = work.syscalls.as_ref().unwrap();
            let entry = snapshot.seccomp.entry_cpu(&work.cpu);
            if !entry.allowed() {
                if let Some(value) = entry.completed() {
                    work.trace.finish(&mut work.cpu, value);
                    syscalls += 1;
                    break 'entry None;
                }
                job.entry.decision = Some(entry);
                break 'entry Some(result);
            }
            let began = snapshot.profile.then(Instant::now);
            let attempt = work.policy_call(number, args, memory);
            if let Some(began) = began {
                syscall_time += began.elapsed();
            }
            syscalls += 1;
            match attempt {
                crate::process::seccomp::Attempt::Complete(value) => work.trace.finish(
                    &mut work.cpu,
                    value.unwrap_or_else(|e| 0u64.wrapping_sub(e.0 as u64)),
                ),
                crate::process::seccomp::Attempt::Waiting(pending) => {
                    let wait = crate::run_queue::PolicyWait::new(*pending);
                    if let Some(wake) = work.syscalls.as_ref().and_then(|s| s.io_wake.as_ref()) {
                        wait.bind(wake);
                    }
                    parked = Some(crate::run_queue::WaitState::Policy(wait));
                    break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                }
            }
            break 'entry None;
        }
        if (matches!(crate::profile::number(&work.cpu), 97 | 268)
            || crate::profile::number(&work.cpu) == 436
                && crate::profile::argument(&work.cpu, 2) as u32 & 2 != 0)
            && work
                .syscalls
                .as_ref()
                .is_some_and(|s| s.namespaces.is_some())
        {
            let number = crate::profile::number(&work.cpu);
            let args = core::array::from_fn(|i| crate::profile::argument(&work.cpu, i));
            let snapshot = work.syscalls.as_ref().unwrap();
            let began = snapshot.profile.then(Instant::now);
            let entry = snapshot.seccomp.entry_cpu(&work.cpu);
            if !entry.allowed() {
                job.entry.decision = Some(entry);
                break 'entry Some(result);
            }
            let attempt = work.namespace_work(number, args).run();
            if let Some(began) = began {
                syscall_time += began.elapsed();
            }
            syscalls += 1;
            match attempt {
                trames_vfs::TaskNamespaceAttempt::Complete(state, result) => {
                    work.finish_namespaces(state, result);
                    break 'entry None;
                }
                trames_vfs::TaskNamespaceAttempt::Waiting(pending) => {
                    let wait = crate::run_queue::NamespaceWait::new(pending);
                    if let Some(signal) = work.syscalls.as_ref().and_then(|s| s.io_wake.as_ref()) {
                        wait.bind(signal);
                    }
                    parked = Some(crate::run_queue::WaitState::Namespace(wait));
                    break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                }
            }
        }
        if !matches!(crate::profile::number(&work.cpu), 174..=177)
            && work
                .syscalls
                .as_ref()
                .is_some_and(|s| s.namespaces.is_some())
            && (matches!(crate::profile::number(&work.cpu), 444..=446)
                || trames_linux::credential_entry(
                    crate::profile::number(&work.cpu),
                    core::array::from_fn(|i| crate::profile::argument(&work.cpu, i)),
                ))
        {
            let number = crate::profile::number(&work.cpu);
            let args = core::array::from_fn(|i| crate::profile::argument(&work.cpu, i));
            let snapshot = work.syscalls.as_ref().unwrap();
            let began = snapshot.profile.then(Instant::now);
            let entry = snapshot.seccomp.entry_cpu(&work.cpu);
            if !entry.allowed() {
                job.entry.decision = Some(entry);
                break 'entry Some(result);
            }
            work.credential_call(number, args, memory);
            if let Some(began) = began {
                syscall_time += began.elapsed();
            }
            syscalls += 1;
            break 'entry None;
        }
        if let Some(snapshot) = work
            .syscalls
            .as_ref()
            .filter(|s| crate::profile::number(&work.cpu) == 139 && s.admit(&work.cpu))
        {
            if let Some(engine) = engine.as_deref_mut() {
                if let Err(error) = work.cpu.materialize_execution_state(engine) {
                    break 'entry Some(SliceOutcome::Fault(error));
                }
            }
            match snapshot.return_io_signal(&mut work.cpu, memory) {
                Ok(None) => work.trace.record(work.cpu.syscall_result()),
                Ok(Some(fault)) => {
                    parked = Some(crate::run_queue::WaitState::page(
                        crate::run_queue::PageWait::new(fault.wait),
                    ));
                    syscalls += 1;
                    break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                }
                Err(_) => {
                    snapshot.bad_sigreturn(&mut work.cpu, memory);
                    work.trace.record(work.cpu.syscall_result());
                }
            }
            syscalls += 1;
            break 'entry None;
        }
        if let Some(snapshot) = work.syscalls.as_ref().filter(|snapshot| {
            (snapshot.seccomp.mode() != 0
                || snapshot.direct.supports_binder(
                    crate::profile::number(&work.cpu),
                    core::array::from_fn(|i| crate::profile::argument(&work.cpu, i)),
                ))
                && (trames_linux::DirectSyscalls::file_entry(
                    crate::profile::number(&work.cpu),
                    core::array::from_fn(|i| crate::profile::argument(&work.cpu, i)),
                ) || snapshot
                    .direct
                    .supports_creation(crate::profile::number(&work.cpu))
                    || snapshot
                        .direct
                        .supports_socket_control(crate::profile::number(&work.cpu))
                    || snapshot.direct.supports_local_message(
                        crate::profile::number(&work.cpu),
                        crate::profile::argument(&work.cpu, 0) as u32,
                    )
                    || snapshot
                        .direct
                        .supports_path_query(crate::profile::number(&work.cpu))
                    || snapshot
                        .direct
                        .supports_epoll_control(crate::profile::number(&work.cpu))
                    || snapshot.direct.supports_ioctl(
                        crate::profile::number(&work.cpu),
                        core::array::from_fn(|i| crate::profile::argument(&work.cpu, i)),
                    )
                    || matches!(
                        crate::profile::number(&work.cpu),
                        23 | 24 | 32 | 57 | 101 | 115 | 436
                    )
                    || crate::profile::number(&work.cpu) == 25
                        && matches!(crate::profile::argument(&work.cpu, 1), 0 | 7 | 38 | 1030))
        }) {
            let began = snapshot.profile.then(Instant::now);
            let number = crate::profile::number(&work.cpu);
            let args = core::array::from_fn(|i| crate::profile::argument(&work.cpu, i));
            let entry = snapshot.seccomp.entry_cpu(&work.cpu);
            if entry.allowed() {
                if let Some(epoch) = &epoch {
                    if snapshot.direct.supports_call(number, args)
                        || snapshot.direct.supports_ioctl(number, args)
                    {
                        let attempt = snapshot
                            .direct
                            .start(number, args, &mut *memory, work.pid, &epoch.io_target, None)
                            .unwrap_or(trames_linux::IoAttempt::Checkpoint);
                        if let Some(began) = began {
                            syscall_time += began.elapsed();
                        }
                        match attempt {
                            trames_linux::IoAttempt::HostError(error) => {
                                epoch.fail_host_io(error);
                                maintenance = true;
                                break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                            }
                            trames_linux::IoAttempt::Complete(result) => {
                                if trames_linux::event_wait(number) {
                                    snapshot.finish_event_mask(result);
                                }
                                work.trace.finish(
                                    &mut work.cpu,
                                    result.unwrap_or_else(|e| 0u64.wrapping_sub(e.0 as u64)),
                                );
                                syscalls += 1;
                                break 'entry None;
                            }
                            trames_linux::IoAttempt::Blocked(pending) => {
                                if let Some(wait) = &pending.retained_poll {
                                    snapshot.begin_wait_mask(wait);
                                }
                                parked_io = Some(pending);
                                break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                            }
                            trames_linux::IoAttempt::FileCheckpoint(file) => {
                                let call = crate::run_queue::IoCall::from_file_checkpoint(
                                    file, number, args,
                                );
                                for (i, value) in call.args.iter().enumerate() {
                                    crate::profile::restore_argument(&mut work.cpu, i, *value);
                                }
                                crate::profile::restore_number(&mut work.cpu, call.number as u64);
                                job.io = crate::run_queue::Io::Retry(call);
                                break 'entry Some(result);
                            }
                            trames_linux::IoAttempt::ByteCheckpoint(file) => {
                                let call = crate::run_queue::IoCall::from_byte(file, number, args);
                                for (i, value) in call.args.iter().enumerate() {
                                    crate::profile::restore_argument(&mut work.cpu, i, *value);
                                }
                                crate::profile::restore_number(&mut work.cpu, call.number as u64);
                                job.io = crate::run_queue::Io::Retry(call);
                                break 'entry Some(result);
                            }
                            trames_linux::IoAttempt::SocketCheckpoint(socket) => {
                                for (i, value) in socket.args.iter().enumerate() {
                                    crate::profile::restore_argument(&mut work.cpu, i, *value);
                                }
                                crate::profile::restore_number(&mut work.cpu, socket.number as u64);
                                job.io = crate::run_queue::Io::Retry(
                                    crate::run_queue::IoCall::from_socket(socket),
                                );
                                break 'entry Some(result);
                            }
                            trames_linux::IoAttempt::WaitCheckpoint(wait) => {
                                let call = crate::run_queue::IoCall::from_wait(wait);
                                for (i, value) in call.args.iter().enumerate() {
                                    crate::profile::restore_argument(&mut work.cpu, i, *value);
                                }
                                crate::profile::restore_number(&mut work.cpu, call.number as u64);
                                job.io = crate::run_queue::Io::Retry(call);
                                break 'entry Some(SliceOutcome::Syscall { instructions: 0 });
                            }
                            trames_linux::IoAttempt::Checkpoint => {
                                job.entry.decision = Some(entry);
                                break 'entry Some(result);
                            }
                        }
                    }
                    if let Some(attempt) = snapshot.direct.start_file_call(
                        number,
                        args,
                        &mut *memory,
                        work.pid,
                        &epoch.io_target,
                    ) {
                        if let Some(began) = began {
                            syscall_time += began.elapsed();
                        }
                        match attempt {
                            trames_linux::IoAttempt::HostError(error) => {
                                epoch.fail_host_io(error);
                                maintenance = true;
                                break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                            }
                            trames_linux::IoAttempt::Complete(value) => {
                                work.trace.finish(
                                    &mut work.cpu,
                                    value.unwrap_or_else(|e| 0u64.wrapping_sub(e.0 as u64)),
                                );
                                syscalls += 1;
                                break 'entry None;
                            }
                            trames_linux::IoAttempt::Blocked(pending) => {
                                if let Some(wait) = &pending.retained_poll {
                                    snapshot.begin_wait_mask(wait);
                                }
                                parked_io = Some(pending);
                                break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                            }
                            trames_linux::IoAttempt::FileCheckpoint(file) => {
                                job.io = crate::run_queue::Io::Retry(
                                    crate::run_queue::IoCall::from_file_checkpoint(
                                        file, number, args,
                                    ),
                                );
                                job.entry.decision = Some(entry);
                                break 'entry Some(result);
                            }
                            _ => unreachable!("typed file entry"),
                        }
                    }
                }
                if let Some(value) = snapshot.direct.invoke_epoll_control(number, args, &*memory) {
                    if let Some(began) = began {
                        syscall_time += began.elapsed();
                    }
                    work.trace.finish(
                        &mut work.cpu,
                        value.unwrap_or_else(|e| 0u64.wrapping_sub(e.0 as u64)),
                    );
                    syscalls += 1;
                    break 'entry None;
                }
                if let Some(epoch) = &epoch {
                    if let Some(attempt) = snapshot.direct.start_socket_control(
                        number,
                        args,
                        &mut *memory,
                        work.pid,
                        &epoch.io_target,
                    ) {
                        if let Some(began) = began {
                            syscall_time += began.elapsed();
                        }
                        match attempt {
                            trames_linux::IoAttempt::HostError(error) => {
                                epoch.fail_host_io(error);
                                maintenance = true;
                                break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                            }
                            trames_linux::IoAttempt::Complete(value) => {
                                work.trace.finish(
                                    &mut work.cpu,
                                    value.unwrap_or_else(|e| 0u64.wrapping_sub(e.0 as u64)),
                                );
                                syscalls += 1;
                                break 'entry None;
                            }
                            trames_linux::IoAttempt::Blocked(pending) => {
                                if let Some(wait) = &pending.retained_poll {
                                    snapshot.begin_wait_mask(wait);
                                }
                                parked_io = Some(pending);
                                break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                            }
                            trames_linux::IoAttempt::FileCheckpoint(file) => {
                                let call = crate::run_queue::IoCall::from_file_checkpoint(
                                    file, number, args,
                                );
                                for (i, value) in call.args.iter().enumerate() {
                                    crate::profile::restore_argument(&mut work.cpu, i, *value);
                                }
                                crate::profile::restore_number(&mut work.cpu, call.number as u64);
                                job.io = crate::run_queue::Io::Retry(call);
                                break 'entry Some(result);
                            }
                            trames_linux::IoAttempt::ByteCheckpoint(file) => {
                                let call = crate::run_queue::IoCall::from_byte(file, number, args);
                                for (i, value) in call.args.iter().enumerate() {
                                    crate::profile::restore_argument(&mut work.cpu, i, *value);
                                }
                                crate::profile::restore_number(&mut work.cpu, call.number as u64);
                                job.io = crate::run_queue::Io::Retry(call);
                                break 'entry Some(result);
                            }
                            trames_linux::IoAttempt::SocketCheckpoint(socket) => {
                                for (i, value) in socket.args.iter().enumerate() {
                                    crate::profile::restore_argument(&mut work.cpu, i, *value);
                                }
                                crate::profile::restore_number(&mut work.cpu, socket.number as u64);
                                job.io = crate::run_queue::Io::Retry(
                                    crate::run_queue::IoCall::from_socket(socket),
                                );
                                break 'entry Some(result);
                            }
                            trames_linux::IoAttempt::WaitCheckpoint(wait) => {
                                let call = crate::run_queue::IoCall::from_wait(wait);
                                for (i, value) in call.args.iter().enumerate() {
                                    crate::profile::restore_argument(&mut work.cpu, i, *value);
                                }
                                crate::profile::restore_number(&mut work.cpu, call.number as u64);
                                job.io = crate::run_queue::Io::Retry(call);
                                break 'entry Some(SliceOutcome::Syscall { instructions: 0 });
                            }
                            trames_linux::IoAttempt::Checkpoint => {
                                job.entry.decision = Some(entry);
                                break 'entry Some(result);
                            }
                        }
                    }
                }
                if snapshot
                    .direct
                    .supports_local_message(number, args[0] as u32)
                {
                    if let Some(epoch) = &epoch {
                        if let Some(attempt) = snapshot.direct.start(
                            number,
                            args,
                            &mut *memory,
                            work.pid,
                            &epoch.io_target,
                            None,
                        ) {
                            if let Some(began) = began {
                                syscall_time += began.elapsed();
                            }
                            match attempt {
                                trames_linux::IoAttempt::HostError(error) => {
                                    epoch.fail_host_io(error);
                                    maintenance = true;
                                    break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                                }
                                trames_linux::IoAttempt::Complete(value) => {
                                    work.trace.finish(
                                        &mut work.cpu,
                                        value.unwrap_or_else(|e| 0u64.wrapping_sub(e.0 as u64)),
                                    );
                                    syscalls += 1;
                                    break 'entry None;
                                }
                                trames_linux::IoAttempt::Blocked(pending) => {
                                    if let Some(wait) = &pending.retained_poll {
                                        snapshot.begin_wait_mask(wait);
                                    }
                                    parked_io = Some(pending);
                                    break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                                }
                                trames_linux::IoAttempt::FileCheckpoint(file) => {
                                    let call = crate::run_queue::IoCall::from_file_checkpoint(
                                        file, number, args,
                                    );
                                    for (i, value) in call.args.iter().enumerate() {
                                        crate::profile::restore_argument(&mut work.cpu, i, *value);
                                    }
                                    crate::profile::restore_number(
                                        &mut work.cpu,
                                        call.number as u64,
                                    );
                                    job.io = crate::run_queue::Io::Retry(call);
                                    break 'entry Some(result);
                                }
                                trames_linux::IoAttempt::ByteCheckpoint(file) => {
                                    let call =
                                        crate::run_queue::IoCall::from_byte(file, number, args);
                                    for (i, value) in call.args.iter().enumerate() {
                                        crate::profile::restore_argument(&mut work.cpu, i, *value);
                                    }
                                    crate::profile::restore_number(
                                        &mut work.cpu,
                                        call.number as u64,
                                    );
                                    job.io = crate::run_queue::Io::Retry(call);
                                    break 'entry Some(result);
                                }
                                trames_linux::IoAttempt::WaitCheckpoint(wait) => {
                                    let call = crate::run_queue::IoCall::from_wait(wait);
                                    for (i, value) in call.args.iter().enumerate() {
                                        crate::profile::restore_argument(&mut work.cpu, i, *value);
                                    }
                                    crate::profile::restore_number(
                                        &mut work.cpu,
                                        call.number as u64,
                                    );
                                    job.io = crate::run_queue::Io::Retry(call);
                                    break 'entry Some(SliceOutcome::Syscall { instructions: 0 });
                                }
                                trames_linux::IoAttempt::Checkpoint => {
                                    job.entry.decision = Some(entry);
                                    break 'entry Some(result);
                                }
                                trames_linux::IoAttempt::SocketCheckpoint(_) => {
                                    unreachable!("Unix message start")
                                }
                            }
                        }
                    }
                    job.entry.decision = Some(entry);
                    break 'entry Some(result);
                }
                if let Some(value) =
                    snapshot
                        .direct
                        .invoke_socket_control(number, args, &mut *memory)
                {
                    if let Some(began) = began {
                        syscall_time += began.elapsed();
                    }
                    work.trace.finish(
                        &mut work.cpu,
                        value.unwrap_or_else(|e| 0u64.wrapping_sub(e.0 as u64)),
                    );
                    syscalls += 1;
                    break 'entry None;
                }
                if let Some(value) =
                    snapshot
                        .direct
                        .invoke_creation_for(number, args, &mut *memory, work.pid)
                {
                    if let Some(began) = began {
                        syscall_time += began.elapsed();
                    }
                    work.trace.finish(
                        &mut work.cpu,
                        value.unwrap_or_else(|e| 0u64.wrapping_sub(e.0 as u64)),
                    );
                    syscalls += 1;
                    break 'entry None;
                }
                if snapshot.direct.supports_path_query(number) {
                    let value = snapshot
                        .direct
                        .invoke_file(number, args, &mut *memory)
                        .or_else(|| snapshot.direct.invoke_path(number, args, &mut *memory));
                    if let Some(value) = value {
                        if let Some(began) = began {
                            syscall_time += began.elapsed();
                        }
                        work.trace.finish(
                            &mut work.cpu,
                            value.unwrap_or_else(|e| 0u64.wrapping_sub(e.0 as u64)),
                        );
                        syscalls += 1;
                        break 'entry None;
                    }
                    job.entry.decision = Some(entry);
                    break 'entry Some(result);
                }

                if matches!(number, 101 | 115) {
                    // Standalone execution has no slot to park on.
                    debug_assert!(epoch.is_none());
                    job.entry.decision = Some(entry);
                    break 'entry Some(result);
                }
                if let Some(value) = snapshot.direct.invoke_membership(number, args) {
                    if let Some(began) = began {
                        syscall_time += began.elapsed();
                    }
                    work.trace.finish(
                        &mut work.cpu,
                        value.unwrap_or_else(|e| 0u64.wrapping_sub(e.0 as u64)),
                    );
                    syscalls += 1;
                    break 'entry None;
                }
            }
            // Deferred entries and denials retain
            // their normal joined effects. The entry
            // token binds this exact ABI and policy.
            job.entry.decision = Some(entry);
            break 'entry Some(result);
        }
        if let Some(snapshot) = work.syscalls.as_ref().filter(|_| {
            crate::profile::number(&work.cpu) == 237
                || trames_linux::memory_query_entry(
                    crate::profile::number(&work.cpu),
                    core::array::from_fn(|i| crate::profile::argument(&work.cpu, i)),
                )
        }) {
            let number = crate::profile::number(&work.cpu);
            let args = core::array::from_fn(|i| crate::profile::argument(&work.cpu, i));
            let entry = snapshot.seccomp.entry_cpu(&work.cpu);
            if !entry.allowed() {
                job.entry.decision = Some(entry);
                break 'entry Some(result);
            }
            let began = snapshot.profile.then(Instant::now);
            let attempt = snapshot.memory_policy.query(&mut *memory, number, args);
            if let Some(began) = began {
                syscall_time += began.elapsed();
            }
            if let Some(value) = attempt {
                work.trace.finish(
                    &mut work.cpu,
                    value.unwrap_or_else(|e| 0u64.wrapping_sub(e.0 as u64)),
                );
                syscalls += 1;
                break 'entry None;
            }
            job.entry.decision = Some(entry);
        }
        // Decide before custody: pure policy errors need
        // neither mm quiescence nor an owner callback.
        // Carry an allowed/deferred decision exactly once.
        if epoch.as_ref().is_some_and(|epoch| epoch.local_vm)
            && work.syscalls.as_ref().is_some_and(|snapshot| {
                snapshot.seccomp.mode() != 0
                    || matches!(crate::profile::number(&work.cpu), 0 | 1 | 427)
            })
            && crate::structural::Call::from_cpu(&work.cpu).is_some_and(|call| call.preflight())
            && !(crate::profile::number(&work.cpu) == 214
                && crate::profile::argument(&work.cpu, 0) == 0)
        {
            let snapshot = work.syscalls.as_ref().expect("custody task");
            if snapshot.seccomp.mode() != 0 {
                let entry = snapshot.seccomp.entry_cpu(&work.cpu);
                if let Some(value) = entry.completed() {
                    work.trace.finish(&mut work.cpu, value);
                    syscalls += 1;
                    break 'entry None;
                }
                job.entry.decision = Some(entry);
            }
            vm_checkpoint = true;
            break 'entry Some(result);
        }
        if let Some(snapshot) = &work.syscalls {
            if matches!(crate::profile::number(&work.cpu), 132..=137 | 293)
                || epoch.is_some() && matches!(crate::profile::number(&work.cpu), 95 | 260)
                || snapshot.signal_send(&work.cpu)
                || snapshot.thread_call(&work.cpu)
                || snapshot.limit_call(crate::profile::number(&work.cpu))
                || snapshot.timers.is_some()
                    && trames_kernel::timers::timer_call(crate::profile::number(&work.cpu))
            {
                let mut entry = snapshot.task_entry(&work.cpu);
                if let Some(decision) = entry.as_ref() {
                    if !decision.allowed() {
                        if let Some(value) = decision.completed() {
                            work.trace.finish(&mut work.cpu, value);
                            syscalls += 1;
                            break 'entry None;
                        }
                        job.entry.decision = entry.take();
                        break 'entry Some(result);
                    }
                }
                if crate::profile::number(&work.cpu) == 142 {
                    let began = snapshot.profile.then(Instant::now);
                    let attempt = snapshot.shutdown_guest(
                        core::array::from_fn(|i| crate::profile::argument(&work.cpu, i)),
                        epoch.is_some(),
                    );
                    if let Some(began) = began {
                        syscall_time += began.elapsed();
                    }
                    match attempt {
                        Some(Err(error)) => {
                            work.trace
                                .finish(&mut work.cpu, 0u64.wrapping_sub(error.0 as u64));
                            syscalls += 1;
                            break 'entry None;
                        }
                        Some(Ok(())) => {
                            syscalls += 1;
                            break 'entry None;
                        }
                        None => {
                            job.entry.decision = entry;
                            break 'entry Some(result);
                        }
                    }
                }
                if matches!(crate::profile::number(&work.cpu), 93 | 94) {
                    let status = (crate::profile::argument(&work.cpu, 0) as u8 as i32) << 8;
                    if snapshot
                        .io_signals
                        .trace_exit_stop(status, || execution_state(&mut work.cpu, &mut engine))
                    {
                        job.entry.decision = entry;
                        job.entry.outcome = Some(result);
                        maintenance = true;
                        break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                    }
                    if crate::profile::number(&work.cpu) == 94 {
                        snapshot.io_signals.lifecycle().request_exit(status);
                    }
                    if let Some(exit) = epoch
                        .as_ref()
                        .and_then(|_| snapshot.exit_thread(work.pid, status, &mut *memory))
                    {
                        thread_exit = Some(exit);
                        syscalls += 1;
                    } else {
                        job.entry.decision = entry;
                    }
                    break 'entry Some(result);
                }
                let began = snapshot.profile.then(Instant::now);
                let number = crate::profile::number(&work.cpu);
                if matches!(number, 95 | 260) {
                    let request = trames_kernel::children::WaitCall::prepare(
                        work.pid,
                        number,
                        core::array::from_fn(|i| crate::profile::argument(&work.cpu, i)),
                        &snapshot.fd_flags,
                        &snapshot.io_routes.namespace,
                    );
                    match crate::run_queue::ChildWait::start(
                        request,
                        &snapshot.children,
                        &snapshot.io_signals,
                        &snapshot.io_routes.namespace,
                        snapshot.io_signals.group(),
                        &mut *memory,
                        || snapshot.io_wake.clone().expect("child wait wake"),
                    ) {
                        core::ops::ControlFlow::Continue(value) => {
                            work.trace.finish(
                                &mut work.cpu,
                                value.unwrap_or_else(|e| 0u64.wrapping_sub(e.0 as u64)),
                            );
                            syscalls += 1;
                            break 'entry None;
                        }
                        core::ops::ControlFlow::Break(wait) => {
                            parked = Some(crate::run_queue::WaitState::Child(wait));
                        }
                    }
                    if let Some(began) = began {
                        syscall_time += began.elapsed();
                    }
                    syscalls += 1;
                    break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                }
                if number == 167 && crate::profile::argument(&work.cpu, 0) as u32 == 0x4155_5856 {
                    let args: [u64; 6] =
                        core::array::from_fn(|i| crate::profile::argument(&work.cpu, i));
                    if args[3] != 0 || args[4] != 0 {
                        work.trace.finish(&mut work.cpu, 0u64.wrapping_sub(22));
                    } else {
                        let mut call = trames_linux::TaskCopyCall::auxiliary(
                            args[1],
                            args[2],
                            &snapshot.auxiliary,
                        );
                        if let Some(value) = call.check(&mut *memory) {
                            work.trace.finish(
                                &mut work.cpu,
                                value.unwrap_or_else(|e| 0u64.wrapping_sub(e.0 as u64)),
                            );
                        } else {
                            let wait = crate::run_queue::SignalWait::task_copy(call);
                            if let Some(signal) = &snapshot.io_wake {
                                wait.bind(&snapshot.io_signals, signal);
                            }
                            parked = Some(crate::run_queue::WaitState::Signal(wait));
                            syscalls += 1;
                            break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                        }
                    }
                    syscalls += 1;
                    break 'entry None;
                }
                if memory.async_faults_possible()
                    && !(number == 219 && crate::profile::argument(&work.cpu, 0) as u32 == 32)
                    && (matches!(number, 217..=219)
                        || number == 167
                            && matches!(
                                crate::profile::argument(&work.cpu, 0) as u32,
                                2 | 15 | 16 | 37 | 40
                            ))
                {
                    let args = core::array::from_fn(|i| crate::profile::argument(&work.cpu, i));
                    let mut call = if matches!(number, 217..=219) {
                        let (registry, credentials) = snapshot
                            .namespaces
                            .as_ref()
                            .expect("original key capability")
                            .key_resources();
                        trames_linux::TaskCopyCall::key_syscall(
                            number,
                            snapshot.session_keys.clone(),
                            registry,
                            credentials,
                            args,
                        )
                    } else {
                        match args[0] as u32 {
                            2 => trames_linux::TaskCopyCall::scalar(
                                args[1],
                                snapshot
                                    .io_signals
                                    .parentage()
                                    .expect("original parent")
                                    .death_signal(),
                            ),
                            40 => trames_linux::TaskCopyCall::pointer(
                                args[1],
                                snapshot
                                    .io_signals
                                    .thread_addresses()
                                    .expect("original thread addresses")
                                    .clear_tid(),
                            ),
                            37 => trames_linux::TaskCopyCall::scalar(
                                args[1],
                                u32::from(
                                    snapshot
                                        .io_signals
                                        .family()
                                        .expect("original family")
                                        .subreaper(),
                                ),
                            ),
                            _ => trames_linux::TaskCopyCall::name(snapshot.name.clone(), args),
                        }
                    };
                    if let Some(value) = call.check(&mut *memory) {
                        work.trace.finish(
                            &mut work.cpu,
                            value.unwrap_or_else(|e| 0u64.wrapping_sub(e.0 as u64)),
                        );
                        if let Some(began) = began {
                            syscall_time += began.elapsed();
                        }
                        syscalls += 1;
                        break 'entry None;
                    }
                    let wait = crate::run_queue::SignalWait::task_copy(call);
                    if let Some(signal) = &snapshot.io_wake {
                        wait.bind(&snapshot.io_signals, signal);
                    }
                    parked = Some(crate::run_queue::WaitState::Signal(wait));
                    if let Some(began) = began {
                        syscall_time += began.elapsed();
                    }
                    syscalls += 1;
                    break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                }
                if memory.async_faults_possible()
                    && trames_kernel::signal::FdControlCall::entry(
                        number,
                        core::array::from_fn(|i| crate::profile::argument(&work.cpu, i)),
                    )
                {
                    snapshot.direct.record_fd_control();
                    let mut call = trames_kernel::signal::FdControlCall::new(
                        &snapshot.io_signals,
                        snapshot.io_routes.clone(),
                        &snapshot.fd_flags,
                        number,
                        core::array::from_fn(|i| crate::profile::argument(&work.cpu, i)),
                    );
                    if let Some(value) = call.check(&mut *memory) {
                        work.trace.finish(
                            &mut work.cpu,
                            value.unwrap_or_else(|e| 0u64.wrapping_sub(e.0 as u64)),
                        );
                        if let Some(began) = began {
                            syscall_time += began.elapsed();
                        }
                        syscalls += 1;
                        break 'entry None;
                    }
                    let wait = crate::run_queue::SignalWait::fd_control(call);
                    if let Some(signal) = &snapshot.io_wake {
                        wait.bind(&snapshot.io_signals, signal);
                    }
                    parked = Some(crate::run_queue::WaitState::Signal(wait));
                    if let Some(began) = began {
                        syscall_time += began.elapsed();
                    }
                    syscalls += 1;
                    break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                }
                if matches!(number, 138 | 240 | 424) && memory.async_faults_possible() {
                    let mut call = trames_kernel::signal::SendCall::new(
                        snapshot.io_signals.clone(),
                        snapshot.io_routes.clone(),
                        snapshot.fd_flags.clone(),
                        number,
                        core::array::from_fn(|i| crate::profile::argument(&work.cpu, i)),
                    );
                    if let Some(value) = call.check(&mut *memory) {
                        work.trace.finish(
                            &mut work.cpu,
                            value.unwrap_or_else(|e| 0u64.wrapping_sub(e.0 as u64)),
                        );
                        if let Some(began) = began {
                            syscall_time += began.elapsed();
                        }
                        syscalls += 1;
                        break 'entry None;
                    }
                    let wait = crate::run_queue::SignalWait::send(call);
                    if let Some(signal) = &snapshot.io_wake {
                        wait.bind(&snapshot.io_signals, signal);
                    }
                    parked = Some(crate::run_queue::WaitState::Signal(wait));
                    if let Some(began) = began {
                        syscall_time += began.elapsed();
                    }
                    syscalls += 1;
                    break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                }
                if number == 241
                    && memory.async_faults_possible()
                    && snapshot.direct.descriptor_factory().is_some()
                {
                    let mut call = trames_kernel::perf::OpenCall::new(
                        snapshot.io_signals.clone(),
                        snapshot.io_routes.clone(),
                        snapshot.fd_flags.clone(),
                        snapshot.direct.descriptor_factory().unwrap().clone(),
                        core::array::from_fn(|i| crate::profile::argument(&work.cpu, i)),
                        snapshot.cpus,
                    );
                    if let Some(value) = call.check(&mut *memory) {
                        work.trace.finish(
                            &mut work.cpu,
                            value.unwrap_or_else(|e| 0u64.wrapping_sub(e.0 as u64)),
                        );
                        if let Some(began) = began {
                            syscall_time += began.elapsed();
                        }
                        syscalls += 1;
                        break 'entry None;
                    }
                    let wait = crate::run_queue::SignalWait::perf(call);
                    if let Some(signal) = &snapshot.io_wake {
                        wait.bind(&snapshot.io_signals, signal);
                    }
                    parked = Some(crate::run_queue::WaitState::Signal(wait));
                    if let Some(began) = began {
                        syscall_time += began.elapsed();
                    }
                    syscalls += 1;
                    break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                }
                if trames_kernel::scheduling::call(number) && memory.async_faults_possible() {
                    let mut call = trames_kernel::signal::SchedulingCall::new(
                        snapshot.io_signals.clone(),
                        snapshot.io_routes.clone(),
                        snapshot.cpus,
                        number,
                        core::array::from_fn(|i| crate::profile::argument(&work.cpu, i)),
                    );
                    if let Some(value) = call.check(&mut *memory) {
                        work.trace.finish(
                            &mut work.cpu,
                            value.unwrap_or_else(|e| 0u64.wrapping_sub(e.0 as u64)),
                        );
                        if let Some(began) = began {
                            syscall_time += began.elapsed();
                        }
                        syscalls += 1;
                        break 'entry None;
                    }
                    let wait = crate::run_queue::SignalWait::scheduling(call);
                    if let Some(signal) = &snapshot.io_wake {
                        wait.bind(&snapshot.io_signals, signal);
                    }
                    parked = Some(crate::run_queue::WaitState::Signal(wait));
                    if let Some(began) = began {
                        syscall_time += began.elapsed();
                    }
                    syscalls += 1;
                    break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                }
                if trames_kernel::query::entry(number) {
                    let args = core::array::from_fn(|i| crate::profile::argument(&work.cpu, i));
                    if !memory.async_faults_possible() {
                        let value = snapshot
                            .invoke(&work.cpu, &mut *memory)
                            .expect("original query authority");
                        work.trace.finish(&mut work.cpu, value);
                        if let Some(began) = began {
                            syscall_time += began.elapsed();
                        }
                        syscalls += 1;
                        break 'entry None;
                    }
                    let call = trames_kernel::query::Call::new(
                        number,
                        args,
                        snapshot.started,
                        &snapshot.io_signals,
                        &snapshot.children,
                        &snapshot.io_routes,
                    );
                    let mut call = match call {
                        Ok(call) => call,
                        Err(error) => {
                            work.trace
                                .finish(&mut work.cpu, 0u64.wrapping_sub(error.0 as u64));
                            if let Some(began) = began {
                                syscall_time += began.elapsed();
                            }
                            syscalls += 1;
                            break 'entry None;
                        }
                    };
                    if let Some(value) = call.check(&mut *memory) {
                        work.trace.finish(
                            &mut work.cpu,
                            value.unwrap_or_else(|e| 0u64.wrapping_sub(e.0 as u64)),
                        );
                        if let Some(began) = began {
                            syscall_time += began.elapsed();
                        }
                        syscalls += 1;
                        break 'entry None;
                    }
                    let wait = crate::run_queue::SignalWait::query(call);
                    if let Some(signal) = &snapshot.io_wake {
                        wait.bind(&snapshot.io_signals, signal);
                    }
                    parked = Some(crate::run_queue::WaitState::Signal(wait));
                    if let Some(began) = began {
                        syscall_time += began.elapsed();
                    }
                    syscalls += 1;
                    break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                }
                if let Some(timers) = snapshot
                    .timers
                    .as_ref()
                    .filter(|_| trames_kernel::timers::timer_call(number))
                {
                    let args = core::array::from_fn(|i| crate::profile::argument(&work.cpu, i));
                    if !memory.async_faults_possible() {
                        let value = timers.call(
                            number,
                            args,
                            &mut *memory,
                            snapshot.started,
                            &snapshot.io_signals,
                            &snapshot.io_routes.directory,
                            &snapshot.io_routes.namespace,
                        );
                        work.trace.finish(
                            &mut work.cpu,
                            value.unwrap_or_else(|e| 0u64.wrapping_sub(e.0 as u64)),
                        );
                        if let Some(began) = began {
                            syscall_time += began.elapsed();
                        }
                        syscalls += 1;
                        break 'entry None;
                    }
                    let mut call = trames_kernel::timers::Call::new(
                        timers.clone(),
                        number,
                        args,
                        snapshot.started,
                        snapshot.io_signals.clone(),
                        snapshot.io_routes.directory.clone(),
                        snapshot.io_routes.namespace.clone(),
                    );
                    if let Some(value) = call.check(&mut *memory) {
                        work.trace.finish(
                            &mut work.cpu,
                            value.unwrap_or_else(|e| 0u64.wrapping_sub(e.0 as u64)),
                        );
                        if let Some(began) = began {
                            syscall_time += began.elapsed();
                        }
                        syscalls += 1;
                        break 'entry None;
                    }
                    let wait = crate::run_queue::SignalWait::timer(call);
                    if let Some(signal) = &snapshot.io_wake {
                        wait.bind(&snapshot.io_signals, signal);
                    }
                    parked = Some(crate::run_queue::WaitState::Signal(wait));
                    if let Some(began) = began {
                        syscall_time += began.elapsed();
                    }
                    syscalls += 1;
                    break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                }
                if snapshot.limit_call(number) {
                    if !memory.async_faults_possible() {
                        let value = snapshot.limits.as_ref().unwrap().call(
                            number,
                            core::array::from_fn(|i| crate::profile::argument(&work.cpu, i)),
                            &mut *memory,
                        );
                        work.trace.finish(
                            &mut work.cpu,
                            value.unwrap_or_else(|e| 0u64.wrapping_sub(e.0 as u64)),
                        );
                        if let Some(began) = began {
                            syscall_time += began.elapsed();
                        }
                        syscalls += 1;
                        break 'entry None;
                    }
                    let mut call = trames_kernel::limits::Call::new(
                        snapshot.limits.as_ref().unwrap().clone(),
                        number,
                        core::array::from_fn(|i| crate::profile::argument(&work.cpu, i)),
                    );
                    if let Some(value) = call.check(&mut *memory) {
                        work.trace.finish(
                            &mut work.cpu,
                            value.unwrap_or_else(|e| 0u64.wrapping_sub(e.0 as u64)),
                        );
                        if let Some(began) = began {
                            syscall_time += began.elapsed();
                        }
                        syscalls += 1;
                        break 'entry None;
                    }
                    let wait = crate::run_queue::SignalWait::limit(call);
                    if let Some(signal) = &snapshot.io_wake {
                        wait.bind(&snapshot.io_signals, signal);
                    }
                    parked = Some(crate::run_queue::WaitState::Signal(wait));
                    if let Some(began) = began {
                        syscall_time += began.elapsed();
                    }
                    syscalls += 1;
                    break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                }
                if matches!(number, 132 | 134..=136 | 293) {
                    let mut request = crate::profile::ControlCall::new(
                        number,
                        core::array::from_fn(|i| crate::profile::argument(&work.cpu, i)),
                        work.cpu.sp(),
                        snapshot.actions.shared(),
                        snapshot.io_routes.directory.clone(),
                    );
                    if let Some(value) = request.check(&snapshot.io_signals, &mut *memory) {
                        work.trace.finish(
                            &mut work.cpu,
                            value.unwrap_or_else(|e| 0u64.wrapping_sub(e.0 as u64)),
                        );
                        if let Some(began) = began {
                            syscall_time += began.elapsed();
                        }
                        syscalls += 1;
                        break 'entry None;
                    }
                    let wait = crate::run_queue::SignalWait::control(request);
                    if let Some(signal) = &snapshot.io_wake {
                        wait.bind(&snapshot.io_signals, signal);
                    }
                    parked = Some(crate::run_queue::WaitState::Signal(wait));
                    if let Some(began) = began {
                        syscall_time += began.elapsed();
                    }
                    syscalls += 1;
                    break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                }
                if matches!(number, 133 | 137) {
                    let mut request = trames_kernel::signal::WaitCall::new(
                        number,
                        core::array::from_fn(|i| crate::profile::argument(&work.cpu, i)),
                    );
                    if let Some(value) = request.check(
                        &snapshot.io_signals,
                        &mut *memory,
                        &snapshot.io_routes.namespace,
                    ) {
                        work.trace.finish(
                            &mut work.cpu,
                            value.unwrap_or_else(|e| 0u64.wrapping_sub(e.0 as u64)),
                        );
                        syscalls += 1;
                        break 'entry None;
                    }
                    parked = Some(snapshot.begin_signal_wait(request));
                    if let Some(began) = began {
                        syscall_time += began.elapsed();
                    }
                    syscalls += 1;
                    break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                }
                if number == 122 {
                    let reply = snapshot.io_routes.scheduling_request(
                        &snapshot.io_signals,
                        snapshot.cpus,
                        number,
                        core::array::from_fn(|i| crate::profile::argument(&work.cpu, i)),
                        &mut *memory,
                    );
                    if let Some(began) = began {
                        syscall_time += began.elapsed();
                    }
                    syscalls += 1;
                    match reply {
                        Err(e) => {
                            work.trace
                                .finish(&mut work.cpu, 0u64.wrapping_sub(e.0 as u64));
                            break 'entry None;
                        }
                        Ok((value, wait)) => {
                            work.trace.finish(&mut work.cpu, value);
                            if let (Some(_), Some(wait)) = (&epoch, wait.filter(|w| !w.finished()))
                            {
                                let waiting = crate::run_queue::CompletionWait::new(wait);
                                if let Some(signal) = &snapshot.io_wake {
                                    waiting.bind(&snapshot.io_signals, signal);
                                }
                                parked = Some(crate::run_queue::WaitState::Completion(waiting));
                                break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                            }
                            break 'entry None;
                        }
                    }
                }
                let value = if number == 167 {
                    let args = core::array::from_fn(|i| crate::profile::argument(&work.cpu, i));
                    crate::process::prctl::call(
                        &mut work.cpu,
                        &snapshot.name,
                        snapshot.io_signals.parentage().map(|p| &**p),
                        snapshot.io_signals.family().map(|p| &**p),
                        (&snapshot.io_signals, &snapshot.io_routes.namespace),
                        args,
                        &mut *memory,
                    )
                    .expect("original prctl capability")
                    .unwrap_or_else(|e| 0u64.wrapping_sub(e.0 as u64))
                } else {
                    snapshot
                        .invoke(&work.cpu, &mut *memory)
                        .expect("shared task control")
                };
                if let Some(began) = began {
                    syscall_time += began.elapsed();
                }
                work.trace.finish(&mut work.cpu, value);
                syscalls += 1;
                break 'entry None;
            }
            if let Some(entry) = snapshot.event_entry(&work.cpu) {
                if !entry.allowed() {
                    job.entry.decision = Some(entry);
                    break 'entry Some(result);
                }
                if let Some(epoch) = &epoch {
                    let number = crate::profile::number(&work.cpu);
                    let args = core::array::from_fn(|i| crate::profile::argument(&work.cpu, i));
                    let began = snapshot.profile.then(Instant::now);
                    if let Some(attempt) = snapshot.direct.start(
                        number,
                        args,
                        &mut *memory,
                        work.pid,
                        &epoch.io_target,
                        None,
                    ) {
                        if let Some(began) = began {
                            syscall_time += began.elapsed();
                        }
                        match attempt {
                            trames_linux::IoAttempt::HostError(error) => {
                                epoch.fail_host_io(error);
                                maintenance = true;
                                break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                            }
                            trames_linux::IoAttempt::Complete(value) => {
                                snapshot.finish_event_mask(value);
                                work.trace.finish(
                                    &mut work.cpu,
                                    value.unwrap_or_else(|e| 0u64.wrapping_sub(e.0 as u64)),
                                );
                                syscalls += 1;
                                break 'entry None;
                            }
                            trames_linux::IoAttempt::Blocked(pending) => {
                                if let Some(wait) = &pending.retained_poll {
                                    snapshot.begin_wait_mask(wait);
                                }
                                parked_io = Some(pending);
                                break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                            }
                            trames_linux::IoAttempt::WaitCheckpoint(wait) => {
                                job.io = crate::run_queue::Io::Retry(
                                    crate::run_queue::IoCall::from_wait(wait),
                                );
                                break 'entry Some(result);
                            }
                            trames_linux::IoAttempt::FileCheckpoint(file) => {
                                job.io = crate::run_queue::Io::Retry(
                                    crate::run_queue::IoCall::from_file_checkpoint(
                                        file, number, args,
                                    ),
                                );
                                break 'entry Some(result);
                            }
                            trames_linux::IoAttempt::Checkpoint => {
                                job.entry.decision = Some(entry);
                                break 'entry Some(result);
                            }
                            _ => unreachable!("typed event wait"),
                        }
                    }
                }
                job.entry.decision = Some(entry);
                break 'entry Some(result);
            }
        }
        if let Some(snapshot) = work
            .syscalls
            .as_ref()
            .filter(|snapshot| snapshot.admit(&work.cpu))
        {
            let began = snapshot.profile.then(Instant::now);
            if let Some(epoch) = &epoch {
                if crate::profile::number(&work.cpu) == 124 {
                    work.trace.finish(&mut work.cpu, 0);
                    syscalls += 1;
                    if !epoch.has_ready_for(index)
                        && !work.control.stopped()
                        && domain.is_none_or(|domain| !domain.interrupted())
                        && !snapshot.io_signals.trace_single_step()
                    {
                        // Keep this assignment and its timer. The next worker
                        // iteration still checks signals and memory policy before
                        // reentering the CPU; no queue lock or task move is needed.
                        // No runnable peer on this slot. Hosted may still
                        // donate the remainder of its host thread quantum.
                        #[cfg(not(target_os = "none"))]
                        std::thread::yield_now();
                        break 'entry None;
                    }
                    yielded = true;
                    break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                }
            }
            if let Some(epoch) = &epoch {
                let number = crate::profile::number(&work.cpu);
                let args = core::array::from_fn(|i| crate::profile::argument(&work.cpu, i));

                if let Some(attempt) = snapshot.direct.start_socket_control(
                    number,
                    args,
                    &mut *memory,
                    work.pid,
                    &epoch.io_target,
                ) {
                    if let Some(began) = began {
                        syscall_time += began.elapsed();
                    }
                    match attempt {
                        trames_linux::IoAttempt::HostError(error) => {
                            epoch.fail_host_io(error);
                            maintenance = true;
                            break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                        }
                        trames_linux::IoAttempt::Complete(value) => {
                            work.trace.finish(
                                &mut work.cpu,
                                value.unwrap_or_else(|e| 0u64.wrapping_sub(e.0 as u64)),
                            );
                            syscalls += 1;
                            break 'entry None;
                        }
                        trames_linux::IoAttempt::Blocked(pending) => {
                            if let Some(wait) = &pending.retained_poll {
                                snapshot.begin_wait_mask(wait);
                            }
                            parked_io = Some(pending);
                            break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                        }
                        trames_linux::IoAttempt::FileCheckpoint(file) => {
                            let call =
                                crate::run_queue::IoCall::from_file_checkpoint(file, number, args);
                            for (i, value) in call.args.iter().enumerate() {
                                crate::profile::restore_argument(&mut work.cpu, i, *value);
                            }
                            crate::profile::restore_number(&mut work.cpu, call.number as u64);
                            job.io = crate::run_queue::Io::Retry(call);
                            break 'entry Some(result);
                        }
                        trames_linux::IoAttempt::ByteCheckpoint(file) => {
                            let call = crate::run_queue::IoCall::from_byte(file, number, args);
                            for (i, value) in call.args.iter().enumerate() {
                                crate::profile::restore_argument(&mut work.cpu, i, *value);
                            }
                            crate::profile::restore_number(&mut work.cpu, call.number as u64);
                            job.io = crate::run_queue::Io::Retry(call);
                            break 'entry Some(result);
                        }
                        trames_linux::IoAttempt::SocketCheckpoint(socket) => {
                            for (i, value) in socket.args.iter().enumerate() {
                                crate::profile::restore_argument(&mut work.cpu, i, *value);
                            }
                            crate::profile::restore_number(&mut work.cpu, socket.number as u64);
                            job.io = crate::run_queue::Io::Retry(
                                crate::run_queue::IoCall::from_socket(socket),
                            );
                            break 'entry Some(result);
                        }
                        trames_linux::IoAttempt::WaitCheckpoint(wait) => {
                            let call = crate::run_queue::IoCall::from_wait(wait);
                            for (i, value) in call.args.iter().enumerate() {
                                crate::profile::restore_argument(&mut work.cpu, i, *value);
                            }
                            crate::profile::restore_number(&mut work.cpu, call.number as u64);
                            job.io = crate::run_queue::Io::Retry(call);
                            break 'entry Some(SliceOutcome::Syscall { instructions: 0 });
                        }
                        trames_linux::IoAttempt::Checkpoint => break 'entry Some(result),
                    }
                }
                if snapshot.direct.supports_call(number, args) {
                    let attempt = snapshot
                        .direct
                        .start(number, args, &mut *memory, work.pid, &epoch.io_target, None)
                        .expect("retained I/O");
                    if let Some(began) = began {
                        syscall_time += began.elapsed();
                    }
                    match attempt {
                        trames_linux::IoAttempt::HostError(error) => {
                            epoch.fail_host_io(error);
                            maintenance = true;
                            break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                        }
                        trames_linux::IoAttempt::Complete(result) => {
                            work.trace.finish(
                                &mut work.cpu,
                                result.unwrap_or_else(|e| 0u64.wrapping_sub(e.0 as u64)),
                            );
                            syscalls += 1;
                            break 'entry None;
                        }
                        trames_linux::IoAttempt::Blocked(pending) => {
                            if let Some(wait) = &pending.retained_poll {
                                snapshot.begin_wait_mask(wait);
                            }
                            parked_io = Some(pending);
                            break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                        }
                        trames_linux::IoAttempt::FileCheckpoint(file) => {
                            let call =
                                crate::run_queue::IoCall::from_file_checkpoint(file, number, args);
                            for (i, value) in call.args.iter().enumerate() {
                                crate::profile::restore_argument(&mut work.cpu, i, *value);
                            }
                            crate::profile::restore_number(&mut work.cpu, call.number as u64);
                            job.io = crate::run_queue::Io::Retry(call);
                            break 'entry Some(result);
                        }
                        trames_linux::IoAttempt::ByteCheckpoint(file) => {
                            let call = crate::run_queue::IoCall::from_byte(file, number, args);
                            for (i, value) in call.args.iter().enumerate() {
                                crate::profile::restore_argument(&mut work.cpu, i, *value);
                            }
                            crate::profile::restore_number(&mut work.cpu, call.number as u64);
                            job.io = crate::run_queue::Io::Retry(call);
                            break 'entry Some(result);
                        }
                        trames_linux::IoAttempt::SocketCheckpoint(socket) => {
                            for (i, value) in socket.args.iter().enumerate() {
                                crate::profile::restore_argument(&mut work.cpu, i, *value);
                            }
                            crate::profile::restore_number(&mut work.cpu, socket.number as u64);
                            job.io = crate::run_queue::Io::Retry(
                                crate::run_queue::IoCall::from_socket(socket),
                            );
                            break 'entry Some(result);
                        }
                        trames_linux::IoAttempt::WaitCheckpoint(wait) => {
                            let call = crate::run_queue::IoCall::from_wait(wait);
                            for (i, value) in call.args.iter().enumerate() {
                                crate::profile::restore_argument(&mut work.cpu, i, *value);
                            }
                            crate::profile::restore_number(&mut work.cpu, call.number as u64);
                            job.io = crate::run_queue::Io::Retry(call);
                            break 'entry Some(SliceOutcome::Syscall { instructions: 0 });
                        }
                        trames_linux::IoAttempt::Checkpoint => break 'entry Some(result),
                    }
                }
                if let Some(attempt) = snapshot
                    .direct
                    .start_file_call(number, args, &mut *memory, work.pid, &epoch.io_target)
                    .or_else(|| {
                        snapshot.start_process_vm(
                            number,
                            args,
                            &mut *memory,
                            work.pid,
                            &epoch.io_target,
                        )
                    })
                {
                    if let Some(began) = began {
                        syscall_time += began.elapsed();
                    }
                    match attempt {
                        trames_linux::IoAttempt::HostError(error) => {
                            epoch.fail_host_io(error);
                            maintenance = true;
                            break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                        }
                        trames_linux::IoAttempt::Complete(value) => {
                            work.trace.finish(
                                &mut work.cpu,
                                value.unwrap_or_else(|e| 0u64.wrapping_sub(e.0 as u64)),
                            );
                            syscalls += 1;
                            break 'entry None;
                        }
                        trames_linux::IoAttempt::Blocked(pending) => {
                            if let Some(wait) = &pending.retained_poll {
                                snapshot.begin_wait_mask(wait);
                            }
                            parked_io = Some(pending);
                            break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                        }
                        trames_linux::IoAttempt::FileCheckpoint(file) => {
                            job.io = crate::run_queue::Io::Retry(
                                crate::run_queue::IoCall::from_file_checkpoint(file, number, args),
                            );
                            break 'entry Some(result);
                        }
                        _ => unreachable!("typed file entry"),
                    }
                }
            }
            if let Some(value) = snapshot.invoke(&work.cpu, &mut *memory) {
                if let Some(began) = began {
                    syscall_time += began.elapsed();
                }
                work.trace.finish(&mut work.cpu, value);
                syscalls += 1;
                break 'entry None;
            }
            if let Some(epoch) = epoch.as_ref() {
                let number = crate::profile::number(&work.cpu);
                let args = core::array::from_fn(|i| crate::profile::argument(&work.cpu, i));
                if let Some(attempt) = snapshot.direct.start_metadata_copy(
                    number,
                    args,
                    &mut *memory,
                    work.pid,
                    &epoch.io_target,
                ) {
                    if let Some(began) = began {
                        syscall_time += began.elapsed();
                    }
                    match attempt {
                        trames_linux::IoAttempt::Complete(value) => {
                            work.trace.finish(
                                &mut work.cpu,
                                value.unwrap_or_else(|e| 0u64.wrapping_sub(e.0 as u64)),
                            );
                            syscalls += 1;
                            break 'entry None;
                        }
                        trames_linux::IoAttempt::Blocked(wait) => {
                            parked_io = Some(wait);
                            break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                        }
                        trames_linux::IoAttempt::FileCheckpoint(file) => {
                            job.io = crate::run_queue::Io::Retry(
                                crate::run_queue::IoCall::from_file_checkpoint(file, number, args),
                            );
                            break 'entry Some(result);
                        }
                        trames_linux::IoAttempt::HostError(error) => {
                            epoch.fail_host_io(error);
                            maintenance = true;
                            break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                        }
                        _ => unreachable!("metadata copies own no structural mutation"),
                    }
                }
            }
            // Both concurrent edits and additive updates can mutate the
            // original mm before returning to this worker. Release the
            // installer's read permit before attempting either operation.
            if epoch.as_ref().is_some_and(|epoch| epoch.local_vm)
                && snapshot.seccomp.mode() == 0
                && matches!(crate::profile::number(&work.cpu), 215 | 222 | 226 | 233)
            {
                if let Some(engine) = engine {
                    C::detach_user_mappings(engine);
                }
            }
            if epoch.as_ref().is_some_and(|epoch| epoch.local_vm)
                && snapshot.seccomp.mode() == 0
                && matches!(crate::profile::number(&work.cpu), 215 | 226 | 233)
            {
                let number = crate::profile::number(&work.cpu);
                let args = core::array::from_fn(|i| crate::profile::argument(&work.cpu, i));
                if number != 233 || args[2] as u32 == 4 {
                    let task = work.task.as_ref().expect("original local mapping task");
                    let began = Instant::now();
                    match crate::process::lifecycle::mapping::concurrent(
                        task,
                        work.pid,
                        number,
                        args,
                        &epoch.as_ref().unwrap().io_target,
                    ) {
                        Ok(None) => {}
                        Ok(Some(value)) => {
                            // The mutation already committed. End this issuer's
                            // scope before waiting for older mapping users.
                            let completion = memory.request_mapping_completion();
                            let elapsed = began.elapsed();
                            job.stats.live_mapping_edits += 1;
                            job.stats.live_mapping_time += elapsed;
                            if snapshot.profile {
                                syscall_time += elapsed;
                            }
                            syscalls += 1;
                            if let Some(wait) = completion {
                                parked = Some(crate::run_queue::WaitState::page(
                                    crate::run_queue::PageWait::with_result(wait, Some(value)),
                                ));
                                break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                            }
                            work.trace.finish(&mut work.cpu, value);
                            break 'entry None;
                        }
                        Err(wait) => {
                            job.entry.outcome = Some(result);
                            parked = Some(crate::run_queue::WaitState::Custody(Arc::new(wait)));
                            break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                        }
                    }
                }
            }
            if epoch.as_ref().is_some_and(|epoch| epoch.local_vm)
                && snapshot.seccomp.mode() == 0
                && matches!(crate::profile::number(&work.cpu), 222 | 226)
            {
                let number = crate::profile::number(&work.cpu);
                let args = core::array::from_fn(|i| crate::profile::argument(&work.cpu, i));
                let additive = if number == 222 {
                    trames_linux::Linux::mmap_is_additive(args)
                } else {
                    trames_linux::Linux::mprotect_is_additive(args)
                };
                if additive {
                    if let Some(task) = &work.task {
                        let began = Instant::now();
                        let attempt = if number == 222 {
                            crate::process::lifecycle::mapping::additive(
                                task,
                                work.pid,
                                args,
                                &epoch.as_ref().unwrap().io_target,
                            )
                        } else {
                            crate::process::lifecycle::mapping::additive_protect(
                                task,
                                work.pid,
                                args,
                                &epoch.as_ref().unwrap().io_target,
                            )
                        };
                        match attempt {
                            Ok(None) => {}
                            Ok(Some(value)) => {
                                let elapsed = began.elapsed();
                                if number == 222 {
                                    job.stats.additive_mmaps += 1;
                                }
                                job.stats.live_mapping_time += elapsed;
                                if snapshot.profile {
                                    syscall_time += elapsed;
                                }
                                work.trace.finish(&mut work.cpu, value);
                                syscalls += 1;
                                break 'entry None;
                            }
                            Err(wait) => {
                                job.entry.outcome = Some(result);
                                parked = Some(crate::run_queue::WaitState::Custody(Arc::new(wait)));
                                break 'entry Some(SliceOutcome::Yield { instructions: 0 });
                            }
                        }
                    }
                    if work.task.is_none() {
                        unreachable!("local VM execution requires original task custody");
                    }
                }
            }
            if epoch.as_ref().is_some_and(|epoch| epoch.local_vm)
                && crate::structural::Call::from_cpu(&work.cpu).is_some()
            {
                if snapshot.seccomp.mode() != 0 {
                    job.entry.decision = Some(snapshot.seccomp.entry_cpu(&work.cpu));
                }
                vm_checkpoint = true;
                break 'entry Some(result);
            }
            // A retained resource deferred before effects
            // for scheduling/SIGPIPE. Do not send the
            // same failed operation through RPC first.
            if snapshot.direct.supports(
                crate::profile::number(&work.cpu),
                crate::profile::argument(&work.cpu, 0) as u32,
            ) {
                break 'entry Some(result);
            }
        }
        Some(result)
    };
    // Even an unfiltered call can span a TSYNC publication during a
    // page/custody wait. Seal before releasing the live register bank.
    if job.entry.outcome.is_some() && job.entry.decision.is_none() {
        if let Some(snapshot) = &work.syscalls {
            job.entry.decision = Some(snapshot.seccomp.entry_cpu(&work.cpu));
        }
    }
    // Only a terminal, admitted syscall returns here with a result. A retained
    // call owns its accounting until completion, including across CPU custody.
    if outcome.is_none() && syscalls != 0 {
        if let Some(entry) = io_entry {
            entry.complete_return(
                &work.syscalls.as_ref().unwrap().io_signals.io,
                work.cpu.syscall_result(),
            );
        }
    }
    Step {
        outcome,
        thread_exit,
        parked,
        io: parked_io,
        maintenance,
        yielded,
        scoped: vm_checkpoint,
        syscalls,
        time: syscall_time,
    }
}
