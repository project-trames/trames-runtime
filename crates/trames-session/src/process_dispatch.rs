// SPDX-License-Identifier: GPL-3.0-or-later
//! Capture original task/resource custody for initial and newly created jobs.
use super::*;
impl<C: Cpu> Kernel<C> {
    pub(super) fn capture_worker(
        &mut self,
        id: u32,
        view: impl Into<Option<Box<C::Access>>>,
        control: &Arc<crate::workers::Control>,
        file_epoch: &mut trames_vfs::FileEpoch,
        uring_epoch: &mut trames_linux::UringEpoch,
        network_epoch: &mut trames_vfs::NetworkEpoch,
    ) -> Box<crate::run_queue::Job<C>> {
        Dispatch::capture(self).job(
            (
                id,
                self.processes
                    .directory()
                    .handle(&id)
                    .expect("dispatch task"),
            ),
            view,
            control,
            file_epoch,
            uring_epoch,
            network_epoch,
        )
    }
}

impl<C: Cpu> Process<C> {
    /// Release the old notification target once. The armed wait owns its
    /// imported ABI, deadline and descriptors. Also consume any task-local
    /// leases so the dormant task cannot delay last close.
    pub(super) fn take_io_call(&mut self, number: u32, args: [u64; 6]) -> crate::run_queue::IoCall {
        let held = core::mem::take(&mut self.held_io);
        let mut call = if let Some(wait) = self.byte_wait.take() {
            // The bound operation is authoritative. Joined fixtures may
            // retain an associated checkpoint until the next dispatch.
            let mut call = crate::run_queue::IoCall::from(wait);
            call.held.file_checkpoint = held.file_checkpoint;
            call
        } else {
            crate::run_queue::IoCall {
                number,
                args,
                held,
                ..Default::default()
            }
        };
        let deadline = if matches!(number, 63..=66 | 202 | 203 | 242) {
            self.socket_deadline.take()
        } else {
            self.poll_deadline.take()
        };
        call.deadline = call.deadline.or(deadline);
        self.file_entry = None;
        call.flock = call.flock.or_else(|| {
            if self
                .flock_wait
                .as_ref()
                .is_some_and(|(r, _)| r.retains_file())
            {
                self.flock_wait.take().map(|(request, _)| request)
            } else {
                // Owner-only controls keep their joined descriptor lease.
                self.flock_wait.as_ref().map(|(request, _)| request.clone())
            }
        });
        call
    }
    /// A vfork parent already owns a job. Hand its release to that job
    /// immediately, using the same transfer as initial dispatch.
    pub(super) fn bind_parent_wait(&mut self, job: &mut crate::run_queue::Job<C>) {
        if !matches!(self.state, State::Completion(_)) {
            return;
        }
        let Some(crate::run_queue::WaitState::Completion(wait)) =
            self.take_worker_wait(job.work.pid)
        else {
            unreachable!("parent completion")
        };
        if let Some(snapshot) = &job.work.syscalls {
            wait.bind(
                &snapshot.io_signals,
                snapshot.io_wake.as_ref().expect("bound parent"),
            );
        }
        job.waiting = Some(crate::run_queue::WaitState::Completion(wait));
    }

    /// Move the continuation with the CPU under original task custody. While
    /// dispatched the epoch owns admission and publishes /proc wait status.
    /// Ready is the empty return slot, just as for a running CPU. Owner events
    /// and resource-specific retries retain their own state on the task.
    fn take_worker_wait(&mut self, id: u32) -> Option<crate::run_queue::WaitState> {
        use crate::run_queue::{ChildWait, CompletionWait, SignalWait, WaitState};
        if matches!(self.state, State::Ready) {
            return None;
        }
        Some(match core::mem::replace(&mut self.state, State::Ready) {
            State::Futex { wait, deadline } => WaitState::Futex { wait, deadline },
            State::ClockSleep(wait) => WaitState::ClockSleep(wait),
            State::Sleep(deadline, remaining) => WaitState::Sleep {
                deadline,
                remaining,
            },
            State::Signal(wait) => WaitState::Signal(wait),
            State::Sigwait {
                mask,
                info,
                deadline,
            } => WaitState::Signal(SignalWait::new(trames_kernel::signal::SignalWait::Timed {
                mask,
                info,
                deadline,
            })),
            State::Suspend(old) => {
                self.signals.wait_mask = Some(old);
                self.signals.begin_io();
                WaitState::Signal(SignalWait::new(
                    trames_kernel::signal::SignalWait::Suspend {
                        mask: self.signals.mask,
                    },
                ))
            }
            State::Child(wait) => WaitState::Child(wait),
            State::Delivery(wait) => WaitState::Delivery(wait),
            State::PidfdWait(request) => WaitState::Child(ChildWait::new(request)),
            State::Blocked(number @ (95 | 260), args) => WaitState::Child(ChildWait::new(
                trames_kernel::children::Wait::prepare(id, number, args)
                    .expect("previously accepted child wait"),
            )),
            State::Barrier(wait) => WaitState::Barrier(wait),
            State::Page(wait) => WaitState::page(wait),
            State::Policy(wait) => WaitState::Policy(wait),
            State::Namespace(wait) => WaitState::Namespace(wait),
            State::Completion(release) => WaitState::Completion(CompletionWait::new(release)),
            state => {
                self.state = state;
                if matches!(self.state, State::Blocked(..))
                    || self.worker_io_candidate(id)
                    || self.worker_gpu_candidate()
                {
                    return None;
                }
                WaitState::OwnerEvent
            }
        })
    }
}

// Captures original shared authorities, never a Kernel/task-table projection.
pub(super) struct Dispatch {
    limits: Arc<trames_kernel::limits::Directory>,
    fixed: trames_kernel::limits::Fixed,
    timers: Arc<trames_kernel::timers::Timers>,
    futexes: crate::futex::Futexes,
    files: Arc<dyn trames_linux::FileExecutor>,
    statistics: Option<Arc<dyn trames_linux::SystemStatistics>>,
    shutdown: Option<Arc<dyn Fn() + Send + Sync>>,
    layouts: Arc<trames_linux::FileLayouts>,
    gpu_budget: trames_vulkan::Budget,
    gpu_display: trames_vulkan::Display,
    started: Instant,
    cpus: usize,
    profile: bool,
    instructions: u64,
}
impl Dispatch {
    pub(super) fn capture<C: Cpu>(k: &Kernel<C>) -> Self {
        Self {
            limits: k.limit_directory.clone(),
            fixed: k.fixed_limits(),
            timers: k.timers.clone(),
            futexes: k.futexes.clone(),
            files: k.workers.file_executor(),
            shutdown: k.guest_shutdown.get().cloned(),
            statistics: k
                .proc_source
                .as_ref()
                .map(|source| source.clone() as Arc<dyn trames_linux::SystemStatistics>),
            layouts: k.file_layout_work(),
            gpu_budget: k.gpu_budget.clone(),
            gpu_display: k.gpu_display.clone(),
            started: k.started,
            cpus: k.cpu_count,
            profile: k.profile_syscalls,
            instructions: k.instructions,
        }
    }
    pub(super) fn job<C: Cpu>(
        &self,
        task: (u32, tasks::Handle<C>),
        view: impl Into<Option<Box<C::Access>>>,
        control: &Arc<crate::workers::Control>,
        file_epoch: &mut trames_vfs::FileEpoch,
        uring_epoch: &mut trames_linux::UringEpoch,
        network_epoch: &mut trames_vfs::NetworkEpoch,
    ) -> Box<crate::run_queue::Job<C>> {
        let (id, task) = task;
        let mut custody = task.write();
        let p = &mut *custody;
        p.linux.vfs.sync_task_namespaces();
        let gpu = (accelerated(p, trames_vulkan::AUXV_KEY, trames_vulkan::PROFILE)
            || accelerated(p, trames_video::AUXV_KEY, trames_video::PROFILE))
        .then(|| crate::gpu::Authority {
            context: p.gpu_context(&self.gpu_budget, &self.gpu_display),
            video: p.video_context(),
            images: Some(p.linux.vfs.image_fds()),
            auth: p.linux.vfs.wayland_auth(),
            events: Some(p.linux.vfs.native_events()),
        });
        let audio = accelerated(p, trames_audio::AUXV_KEY, trames_audio::PROFILE).then(|| {
            crate::devices::Audio {
                context: p.audio_context(),
                events: p.linux.vfs.native_events(),
            }
        });
        let limits = trames_kernel::limits::Authority {
            directory: self.limits.clone(),
            limits: p.limits.clone(),
            namespace: p.linux.vfs.pid_namespace().clone(),
            pid: id,
            credentials: p.linux.vfs.credentials.clone(),
            fixed: self.fixed,
        };
        p.signals.begin_io();
        let waiting = p.take_worker_wait(id);
        {
            let task = &mut *p;
            task.linux.vfs.set_lock_owner(task.tgid);
        }
        let namespaces = p.linux.vfs.task_namespaces();
        let c = &p.linux.vfs.credentials;
        let direct_files = file_epoch.capture(&p.linux.vfs, true);
        let retained_files =
            file_epoch.capture_uring_rings(&p.linux.vfs, true, p.linux.uring_rings());
        p.trace.enable(p.linux.trace);
        let work = crate::workers::Work::<C> {
            task: Some(task),
            gpu,
            audio,
            pid: id,
            cpu: p.cpu.take(),
            memory: view.into(),
            control: control.clone(),
            trace: core::mem::take(&mut p.trace),
            syscalls: Some(crate::worker_syscalls::Snapshot {
                diagnostics: Some(p.linux.syscall_diagnostics(id)),
                name: p.linux.command_name.clone(),
                auxiliary: p.linux.auxiliary.clone(),
                session_keys: p.linux.session_keys.clone(),
                personality: p.linux.personality.clone(),
                memory_policy: p.linux.memory_policy.clone(),
                membarrier_registered: Some(p.membarrier_registered.clone()),
                vfork_release: p.vfork.clone(),
                native_space: Some(p.space.clone()),
                namespaces: Some(namespaces),
                exit_files: Some(p.linux.vfs.file_table_owner()),
                exit_context: p.linux.vfs.context_owner(),
                children: p.children.clone(),
                limits: Some(limits),
                timers: Some(self.timers.clone()),
                saved_wait_mask: core::cell::Cell::new(p.signals.wait_mask),
                seccomp: p.seccomp.clone(),
                task_ids: trames_kernel::identity::TaskIds {
                    tgid: p.tgid,
                    tid: id,
                }
                .project(|global| p.linux.vfs.visible_pid(global)),
                parent_id: p.linux.vfs.visible_pid(p.family.parent()) as u64,
                credential_ids: [
                    c.local_id(false, c.uid) as u64,
                    c.local_id(false, c.euid) as u64,
                    c.local_id(true, c.gid) as u64,
                    c.local_id(true, c.egid) as u64,
                ],
                started: self.started,
                processor: p.last_cpu as u32,
                cpus: self.cpus,
                profile: self.profile,

                fd_flags: p.linux.vfs.fd_flags_snapshot(),
                umask: p.linux.vfs.umask_capability(),
                actions: p.signals.actions.shared(),
                io_signals: p.signals.io.clone(),
                io_wake: None,
                io_routes: trames_kernel::signal::IoRoutes {
                    directory: p.signals.io_directory.clone(),
                    namespace: p.linux.vfs.pid_namespace().clone(),
                    uid: c.uid,
                    euid: c.euid,
                },
                program_break: p.linux.program_break(),
                uts: Some(p.linux.vfs.uts_capability()),
                direct: trames_linux::DirectSyscalls::new(p.linux.vfs.direct_descriptors())
                    .with_guest_shutdown(self.shutdown.clone())
                    .with_statistics(self.statistics.clone())
                    .with_task_aio(&p.linux)
                    .with_task_signal(p.signals.io.clone())
                    .with_local_identity([
                        p.tgid,
                        p.linux.vfs.credentials.uid,
                        p.linux.vfs.credentials.gid,
                    ])
                    .with_membership(p.linux.vfs.shared_files())
                    .with_paths(p.linux.vfs.path_queries())
                    .with_resources(p.linux.vfs.descriptor_factory())
                    .with_file_executor(self.files.clone())
                    .with_file_layouts(self.layouts.clone())
                    .with_kernel_log(p.linux.vfs.kernel_log_capability())
                    .with_urings(
                        uring_epoch
                            .capture_worker(
                                &p.linux.vfs,
                                p.memory.instruction_identity().0,
                                id,
                                &direct_files,
                                &retained_files,
                            )
                            .with_actor(p.linux.uring_actor_root()),
                    )
                    .with_network(network_epoch.capture(&p.linux.vfs))
                    .with_clock(self.started)
                    .with_boot_clock(p.linux.boot_clock())
                    .with_vdso_clock(p.linux.vdso_clock.clone())
                    .with_terminal_task(p.linux.vfs.terminal_task())
                    .with_files(direct_files)
                    .with_lock_context(p.linux.vfs.record_lock_context(p.tgid))
                    .with_signal_reader(p.signals.reader(p.linux.vfs.pid_namespace())),
                futex: crate::futex::Authority::new(self.futexes.clone(), p.vm_id),
            }),
        };
        let mut job = crate::run_queue::Job::<C>::new(
            work,
            p.signals.io.scheduling.affinity(),
            p.last_cpu,
            waiting,
        );
        job.entry = core::mem::take(&mut p.entry);
        // Once admitted, only the job can complete this operation. Owner
        // events stay on the task until their own handler has consumed them.
        match p.state {
            State::Gpu {
                job: compile,
                pc,
                operation,
                began,
                retired: true,
                instructions,
                peer_instructions,
            } => {
                job.gpu_pending = Some(crate::gpu::Pending::adopted(crate::gpu::Compile {
                    call: crate::gpu::Call {
                        pc,
                        operation,
                        args: [operation, 0, 0],
                    },
                    job: compile,
                    began,
                    peer_instructions: peer_instructions
                        + self.instructions.saturating_sub(instructions),
                }));
                p.state = State::Ready;
            }
            State::Blocked(number, args) => {
                p.state = State::Ready;
                if p.byte_wait
                    .as_ref()
                    .is_some_and(trames_linux::PendingIo::process_transfer)
                {
                    job.io = crate::run_queue::Io::Armed(p.byte_wait.take().unwrap());
                } else if p.byte_wait.is_some()
                    || p.held_io.file.is_some()
                    || p.held_io.file_checkpoint.is_some()
                    || p.held_io.aio.is_some()
                    || crate::structural::Call::decode(number, args).is_none()
                {
                    // Even a structural call can be waiting *after* its edit,
                    // e.g. on close of the last mapping or detached AIO.
                    job.io = crate::run_queue::Io::Retry(p.take_io_call(number, args));
                } else if job.entry.outcome.is_none() {
                    crate::profile::restore_number(&mut *job.work.cpu, number as u64);
                    for (i, value) in args.into_iter().enumerate() {
                        crate::profile::restore_argument(&mut *job.work.cpu, i, value);
                    }
                    job.entry.outcome = Some(SliceOutcome::Syscall { instructions: 0 });
                }
            }
            _ => {}
        }
        job
    }
}

/// Prepare a complete quiescent cohort from original task and mapping resources.
/// The joined caller currently supplies custody; source admission must acquire
/// it without blocking a CPU slot before invoking this preparation path.
pub(super) fn attach_tasks<C: Cpu>(
    tasks: &tasks::Directory<C>,
    registry: &mut crate::profile::MemoryContext<C>,
    chosen: &[(u32, usize)],
    reuse_retained: bool,
    backend_error: &mut Option<String>,
) -> Option<TaskAttachments<C>> {
    // Decide a shared mm's policy before attaching the first task. A root
    // peer must not publish coarse RW extents for a controlled peer selected
    // later in this same cohort. Normal root-only epochs do no peer-body scan.
    let controlled: alloc::collections::BTreeSet<_> = chosen
        .iter()
        .filter_map(|(id, _)| {
            let task = tasks.handle(id)?;
            let p = task.read();
            let controlled = p
                .signals
                .io
                .cgroup()
                .is_some_and(trames_vfs::CgroupTask::memory_controlled)
                || p.memory.cgroup_controlled()
                    && tasks
                        .memory(&p.memory.memory_report(), None)
                        .any(|(_, peer)| {
                            peer.read()
                                .signals
                                .io
                                .cgroup()
                                .is_some_and(trames_vfs::CgroupTask::memory_controlled)
                        });
            controlled.then(|| p.memory.coordinator_ownership().0)
        })
        .collect();
    let mut views: TaskAttachments<C> = Vec::with_capacity(chosen.len());
    let mut published = BTreeMap::<u64, usize>::new();
    for &(id, slot) in chosen {
        let task = tasks.handle(&id).expect("selected process");
        let p = &mut *task.write();
        let (identity, _) = p.memory.coordinator_ownership();
        if !published.contains_key(&identity) {
            // Peer bodies were read before taking this task's mutable body;
            // the directory includes the current task itself.
            let controlled = controlled.contains(&identity);
            if p.memory.cgroup_controlled() != controlled {
                if !p.memory.tasks_idle() {
                    return None;
                }
                if let Err(error) = p.memory.set_cgroup_controlled(controlled) {
                    *backend_error = Some(error.to_string());
                    return None;
                }
            }
        }
        let mut view = if let Some(&index) = published.get(&identity) {
            // CLONE_VM installs the same original mm. Software engines
            // alone may also reuse an admitted translation generation.
            registry.reused();
            views[index].2.clone()
        } else if reuse_retained && !p.memory.tasks_idle() {
            // This is a task-lifecycle-only checkpoint. All private execution
            // actors returned; retained guarded borrows still use exactly
            // these parent bytes. Fork isolated its child, CLONE_VM introduced no parent mapping
            // change, and exec installed a different mm without editing this one.
            let mut view = Box::new(C::Access::retained(&p.memory)?);
            C::bind_access(&mut view);
            published.insert(identity, views.len());
            view
        } else {
            // Hardware initialization admits the actual mm once, even
            // for CLONE_VM cohorts. A layout conflict remains a wait.
            if C::Access::SOFTWARE && !p.memory.admit_parallel_layouts() {
                return None;
            }
            if let Err(error) = C::initialize_mm(&mut p.memory) {
                if matches!(error, trames_memory::MemoryError::BackingIo(11))
                    && !p.memory.parallel_layout_waits().is_empty()
                {
                    return None;
                }
                *backend_error = Some(error.to_string());
                return None;
            }
            let mut view = Box::new(C::Access::attach_prepared(&mut p.memory, registry)?);
            C::bind_access(&mut view);
            published.insert(identity, views.len());
            view
        };
        // A shared address space does not imply a shared rlimit policy.
        view.bind_stack_limits(p.linux.vfs.memory_resource_limits().stack_policy());
        views.push((id, slot, view));
    }
    Some(views)
}
