// SPDX-License-Identifier: GPL-3.0-or-later
//! Task construction and publication on the original session resources.
//! Capturing this authority retains no Kernel, process-table view or CPU slot.
use super::*;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::profile::GuestAbi;
use trames_execution::CloneRegisters;
use trames_execution::SyscallEntry;
use trames_kernel::clone::CloneFor;

/// Borrow the original CPU: no architectural snapshot/copy on ARM's birth path.
struct ChildRegisters<'a, C>(&'a mut C);
impl<C: Cpu> CloneRegisters for ChildRegisters<'_, C> {
    type Abi = GuestAbi;
    #[inline]
    fn child_return_zero(&mut self) {
        self.0.set_syscall_result(0);
    }
    #[inline]
    fn set_child_stack(&mut self, stack: u64) {
        self.0.set_sp(stack);
    }
    #[inline]
    fn set_child_tls(&mut self, tls: u64) {
        self.0.set_tls(tls);
    }
}

/// Own the imported clone3 arguments and cgroup reference across admission.
/// No task slot, PID, address space or mount permit is retained while parked.
pub(crate) struct Prepared {
    plan: trames_kernel::clone::BirthPlan<GuestAbi>,
    destination: Option<trames_vfs::CgroupDestination>,
}

pub(super) struct Admitted {
    prepared: Prepared,
    mounts: Option<trames_vfs::MountCopy>,
}

pub(super) struct Child<C: Cpu> {
    pub id: u32,
    pub process: Box<Process<C>>,
    pub value: Option<u64>,
}
impl<C: Cpu> Child<C> {
    /// Original membership is published before any executor can run the child.
    /// This transfers the completed body without a Kernel/table callback.
    #[cfg(all(test, trames_interpreter_conformance))]
    pub(super) fn publish(self, directory: &tasks::Directory<C>) -> Option<u64> {
        directory.publish(self.id, self.process.into());
        self.value
    }
}
pub(super) struct Birth<C: Cpu> {
    launch_options: C::Options,
    ids: Arc<trames_kernel::task::Ids>,
    capacity: Arc<trames_kernel::task::Capacity>,
    resources: Arc<AtomicU64>,
    families: Arc<trames_kernel::family::Families>,
    pub(super) limits: Arc<trames_kernel::limits::Directory>,
    proc_source: Option<Arc<crate::proc_views::Source>>,
    pub(super) started: Instant,
    pub(super) memory_limits: super::super::MemoryLimits,
}
impl<C: Cpu> Birth<C> {
    fn reserve_task(&self, vfs: &trames_vfs::Vfs) -> Result<trames_kernel::task::Slot, Errno> {
        self.capacity.reserve().ok_or_else(|| {
            // Log only a failed admission, on the original bounded kernel log.
            // Successful clone does not acquire a log lock or sample counters.
            vfs.log(
                4,
                &format!(
                    "task admission exhausted: threads-max={}",
                    self.capacity.limit()
                ),
            );
            Errno(11)
        })
    }
    pub(super) fn capture(kernel: &Kernel<C>) -> Self {
        Self {
            launch_options: kernel.launch_options,
            ids: kernel.task_ids.clone(),
            capacity: kernel.task_capacity.clone(),
            resources: kernel.next_resource.clone(),
            families: kernel.families.clone(),
            limits: kernel.limit_directory.clone(),
            proc_source: kernel.proc_source.clone(),
            started: kernel.started,
            memory_limits: kernel.memory_limits,
        }
    }
    pub(super) fn request_read(&self, memory: &Memory) {
        if let Some(source) = &self.proc_source {
            source.request_read(memory.memory_report());
        }
    }
    pub(super) fn resource_id(&self) -> u64 {
        self.resources
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .expect("resource identity overflow")
    }
    pub(super) fn bind_task_cgroup(&self, id: u32, p: &Process<C>) {
        if !matches!(p.state, State::Zombie(_)) && p.signals.io.cgroup().is_none() {
            if let Some(task) = p.linux.vfs.cgroup_task(id) {
                task.bind_oom(&p.oom);
                p.signals.io.bind_cgroup(task);
            }
        }
    }
    /// Publish only this leader's original relationship. Birth calls the core
    /// publication inside Families::birth instead: reacquiring that graph here
    /// would deadlock its admission transaction.
    pub(super) fn publish_family(&self, id: u32, p: &Process<C>) {
        if id != p.tgid {
            return;
        }
        p.wait_event.bind_presence(&p.signals.presence);
        self.families.publish(
            &p.family,
            trames_kernel::family::Binding {
                id,
                group: p.group(),
                credentials: p.signals.io.credentials().clone(),
                namespace: p.linux.vfs.pid_namespace().clone(),
                child: p.wait_event.clone(),
                children: p.children.clone(),
                control: p.signals.io.lifecycle().clone(),
                presence: p.signals.presence.visibility(),
            },
        );
        if matches!(p.state, State::Zombie(_)) {
            if let Some(status) = p.signals.io.lifecycle().exit_status() {
                self.families.complete(&p.family, status);
            }
        }
    }
    pub(super) fn publish_task_core(&self, id: u32, p: &Process<C>) {
        self.publish_core_from(id, p, None);
    }
    fn publish_core_from(
        &self,
        id: u32,
        p: &Process<C>,
        inherit: Option<&trames_kernel::task_parent::Parentage>,
    ) {
        p.seccomp.bind(&p.signals.io, id);
        self.publish_proc(id, p);
        p.signals.io.credentials().publish_image_resources(
            &p.linux.vfs.credentials,
            &p.linux.vfs.shared_files(),
            p.linux.vfs.dumpable_state(),
            p.linux.vfs.pidfd_namespace_source(),
            p.memory.transfer_target(),
        );
        self.limits.publish(
            id,
            &p.signals.presence,
            &p.limits,
            p.signals.io.credentials(),
        );
        if matches!(p.state, State::Zombie(_)) {
            return;
        }
        p.bind_signal_routes();
        p.signals.io.bind_family(&p.family);
        p.signals
            .io
            .bind_thread_addresses(p.linux.thread_addresses());
        p.signals
            .io_directory
            .parents
            .publish_from(&p.signals.io, id, &p.parentage, inherit);
        if p.signals.io.session() == 0 {
            p.signals.io.set_session(p.session());
        }
        p.signals
            .io
            .lifecycle()
            .bind_controlling(&p.linux.vfs.controlling_state());
        p.signals
            .io_directory
            .publish_task(&p.signals.io, id, p.tgid, p.group());
        p.linux.vfs.bind_terminal_task(|| {
            let task = p
                .signals
                .io_directory
                .terminal_task(&p.signals.io, p.linux.vfs.pid_namespace());
            p.signals.io.bind_terminal_task(&task);
            task
        });
    }
    pub(super) fn publish_proc(&self, pid: u32, p: &Process<C>) {
        let Some(source) = &self.proc_source else {
            return;
        };
        let mut info = p.info(
            pid,
            self.started,
            self.memory_limits,
            0,
            trames_vfs::ProcRefresh::Metadata,
            Vec::new(),
        );
        // These are the loaded image's host metadata, never live guest bytes.
        // The actual argv memory reader is a separate resource.
        info.arguments = p.linux.arguments.clone();
        info.environment = p.linux.environment.clone();
        info.auxiliary = p.linux.auxiliary.as_ref().clone();
        p.signals.io.bind_proc_limits(&p.limits);
        p.signals.io.proc_view.bind_counters(&source.counters);
        p.signals.io.proc_view.publish_time(p.cpu_time);
        let memory = p.memory.memory_report();
        source.bind_reads(&memory);
        p.signals.io.proc_view.publish_with_memory(
            &info,
            p.linux
                .vfs
                .proc_resources()
                .with_task_name(p.linux.command_name.clone()),
            Some(memory),
        );
        source
            .created
            .fetch_max(self.ids.created(), Ordering::Relaxed);
    }
    /// Complete the original birth transaction before making a child runnable.
    /// Host launch and guest clone use identical family/PID/cgroup admission.
    /// Resource notifications run after the family relationship guard drops.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn admit_child(
        &self,
        parent: u32,
        parent_control: &trames_kernel::task_control::Group,
        id: u32,
        child: &mut Process<C>,
        threaded: bool,
        inherit_job: bool,
        host_terminal: Option<&Arc<trames_vfs::Pty>>,
        inherit_parent: Option<&Process<C>>,
        target: Option<&trames_vfs::CgroupDestination>,
    ) -> Result<(), Errno> {
        let family = child.family.clone();
        let mut cgroup_birth = None;
        let mut hung_up = false;
        let result = self.families.birth(&family, || {
            if !parent_control.permits_birth() {
                return Err(Errno(4));
            }
            self.limits
                .check_birth(&child.limits, &child.linux.vfs.credentials)?;
            if inherit_job && !threaded {
                let (group, session) = parent_control.job_ids();
                child.set_group(group);
                child.set_session(session);
                child
                    .linux
                    .vfs
                    .inherit_controlling(parent_control.controlling().as_deref());
            }
            let birth = child
                .linux
                .vfs
                .activate_child_birth_into(parent, id, child.tgid, target);
            let admitted = birth.result();
            cgroup_birth = Some(birth);
            admitted?;
            child.bind_signals();
            child.linux.vfs.set_process_context(id);
            if let Some(creator) = inherit_parent.filter(|_| !threaded) {
                child.family.set_parent(creator.family.parent());
                child.wait_event.bind_birth(
                    &child.signals.presence,
                    &child.parentage,
                    creator.wait_event.exit_signal(),
                );
            }
            self.publish_core_from(id, child, inherit_parent.map(|p| p.parentage.as_ref()));
            if let Some(pair) = host_terminal {
                // Original membership is visible before the master can signal
                // this session. Master close and attachment share the tty lock;
                // notifications happen after the family/tty transaction ends.
                let mut tty = pair.terminal.borrow_mut();
                if pair.master_alive.load(Ordering::Relaxed) {
                    tty.session = id;
                    tty.foreground = id;
                    pair.retain_job_ids(child.linux.vfs.pid_namespace(), id, id);
                } else {
                    child.linux.vfs.set_controlling_terminal(None)?;
                    hung_up = true;
                }
            }
            let binding = (!threaded).then(|| trames_kernel::family::Binding {
                id,
                group: child.group(),
                credentials: child.signals.io.credentials().clone(),
                namespace: child.linux.vfs.pid_namespace().clone(),
                child: child.wait_event.clone(),
                children: child.children.clone(),
                control: child.signals.io.lifecycle().clone(),
                presence: child.signals.presence.visibility(),
            });
            Ok((binding, ()))
        });
        if let Some(birth) = cgroup_birth {
            birth.notify();
        }
        result?;
        self.bind_task_cgroup(id, child);
        if hung_up {
            child.signals.io.lifecycle().request_exit(1);
        }
        Ok(())
    }
    /// Never re-read a clone3 buffer or resolve its cgroup fd after parking.
    /// The outer error defers this checkpoint. Only the inner error goes to Linux.
    pub(super) fn admit_entry(
        p: &mut Process<C>,
        job: &mut crate::run_queue::Job<C>,
        mut target: impl FnMut() -> alloc::sync::Weak<dyn trames_shared::IoWake>,
    ) -> Result<Result<Admitted, Errno>, tasks::AdmissionWait> {
        let prepared = match job.entry.import.take().map(|entry| *entry) {
            Some(crate::PendingEntry::Clone(plan)) => plan,
            None => match Self::import(p, job.work.cpu.captured_syscall(0)) {
                Ok(plan) => plan,
                Err(error) => return Ok(Err(error)),
            },
            _ => unreachable!("clone entry owns its import"),
        };
        let mounts = if prepared.plan.new_mounts {
            let source = match p.linux.vfs.mount_copy_source() {
                Ok(source) => source,
                Err(error) => return Ok(Err(error)),
            };
            match tasks::obtain(
                || source.try_enter(),
                |signal| vec![source.subscribe(signal)],
                &mut target,
                job.work.pid,
            ) {
                Ok(permit) => Some(permit),
                Err(wait) => {
                    job.entry.import = Some(Box::new(crate::PendingEntry::Clone(prepared)));
                    return Err(wait);
                }
            }
        } else {
            None
        };
        Ok(Ok(Admitted { prepared, mounts }))
    }

    fn import(p: &mut Process<C>, entry: SyscallEntry<GuestAbi>) -> Result<Prepared, Errno> {
        let request = CloneFor::import(entry, &mut p.memory)
            .expect("task birth entry must be clone/clone3")?;
        Self::prepare(p, request)
    }

    #[cfg(all(test, trames_interpreter_conformance))]
    pub(super) fn clone_entry(
        &self,
        pid: u32,
        p: &mut Process<C>,
        number: u32,
        a: [u64; 6],
    ) -> Result<Child<C>, Errno> {
        let plan = Self::import(p, SyscallEntry::new(number as u64, a, 0, 0))?;
        self.clone_test(pid, p, plan)
    }

    #[cfg(all(test, trames_interpreter_conformance))]
    pub(super) fn clone_task(
        &self,
        pid: u32,
        p: &mut Process<C>,
        a: [u64; 6],
    ) -> Result<Child<C>, Errno> {
        let request = CloneFor::legacy(trames_kernel::clone::CloneArguments {
            flags: a[0],
            stack: a[1],
            parent_tid: a[2],
            tls: a[3],
            child_tid: a[4],
        })
        .map_err(Errno)?;
        let plan = Self::prepare(p, request)?;
        self.clone_test(pid, p, plan)
    }

    #[cfg(all(test, trames_interpreter_conformance))]
    fn clone_test(
        &self,
        pid: u32,
        p: &mut Process<C>,
        prepared: Prepared,
    ) -> Result<Child<C>, Errno> {
        let mounts = if prepared.plan.new_mounts {
            Some(
                p.linux
                    .vfs
                    .mount_copy_source()?
                    .try_enter()
                    .expect("uncontended test namespace"),
            )
        } else {
            None
        };
        self.birth(pid, p, Admitted { prepared, mounts })
    }

    fn prepare(p: &Process<C>, request: CloneFor<GuestAbi>) -> Result<Prepared, Errno> {
        let vfs = &p.linux.vfs;
        let destination = request
            .cgroup
            .map(|fd| vfs.clone_cgroup_destination(fd))
            .transpose()?;
        let plan = request
            .admit(
                || vfs.pid_namespace().id() == vfs.pid_children_namespace().id(),
                || vfs.visible_pid(p.tgid) == 1,
                || {
                    vfs.credentials
                        .has_local_cap(trames_vfs::capabilities::SYS_ADMIN)
                },
            )
            .map_err(Errno)?;
        Ok(Prepared { plan, destination })
    }

    pub(super) fn birth(
        &self,
        pid: u32,
        p: &mut Process<C>,
        admitted: Admitted,
    ) -> Result<Child<C>, Errno> {
        let Admitted {
            prepared: Prepared { plan, destination },
            mounts,
        } = admitted;
        let target = destination.as_ref();
        let threaded = plan.threaded;
        let shared_vm = plan.share_vm;
        let slot = self.reserve_task(&p.linux.vfs)?;
        let id = self.ids.allocate().ok_or(Errno(11))?;
        let memory = if shared_vm {
            p.memory.share()
        } else {
            p.memory.try_fork_for(id).map_err(|error| match error {
                trames_memory::MemoryError::Pending(_) => Errno(11),
                trames_memory::MemoryError::BackingIo(errno) => Errno(errno),
                _ => Errno(12),
            })?
        };
        if !shared_vm {
            if let Some(clock) = &p.linux.vdso_clock {
                clock.invalidate_random();
            }
        }
        let mut child = p.fork_state(
            memory,
            plan.share_files,
            plan.share_fs,
            plan.share_sighand,
            Arc::new(slot.into_presence()),
        )?;
        if plan.share_sem_undo {
            child.linux.vfs.share_sem_undo_from(&p.linux.vfs);
        }
        if plan.clear_sighand {
            // Reset before any PID, signal policy or family publication.
            child.signals.actions = child.signals.actions.exec();
        }
        if plan.new_user {
            child.linux.vfs.unshare_user()?;
        }
        if plan.new_pid {
            child.linux.vfs.unshare_pid()?;
        }
        if plan.new_uts {
            child.linux.vfs.unshare_uts()?;
        }
        if plan.new_mounts {
            mounts
                .expect("admitted mount namespace copy")
                .apply(&mut child.linux.vfs)?;
        }
        if plan.new_net {
            child.linux.vfs.unshare_net()?;
        }
        if plan.new_ipc {
            child.linux.vfs.unshare_ipc()?;
        }
        if plan.new_cgroup {
            child.linux.vfs.unshare_cgroup_at(target)?;
        }
        // PID namespace init inherits its parent's PGID/SID/tty, as
        // Linux copy_process does. Ancestor-only IDs appear as zero
        // inside the new namespace; init can then establish setsid().
        let resource = self.resource_id();
        if shared_vm {
            child.membarrier_registered = p.membarrier_registered.clone();
            if !plan.vfork {
                child.signals.alt_stack = AltStack::default();
            }
        } else {
            child.signals.io.rseq.inherit(&p.signals.io.rseq);
            child.vm_id = resource;
            child.linux.vfs.unshare_dumpable();
        }
        child.tgid = if threaded { p.tgid } else { id };
        child
            .signals
            .io
            .proc_view
            .inherit_perf(&p.signals.io.proc_view, threaded);
        if threaded {
            child.children = p.children.clone();
            child.wait_event = p.wait_event.clone();
            child.oom = Arc::new(p.oom.thread());
            child.share_process_context(p);
            child.family = p.family.clone();
            child.limits = p.limits.clone();
            child.limits.bind(&mut child.linux.vfs);
        }
        child.linux.fork_tid(plan.clear_tid);
        let inherit_parent = plan.inherit_parent;
        if !inherit_parent {
            child.family.set_parent(p.tgid);
            child.parentage.set_parent_thread(pid);
        }
        plan.start.apply(&mut ChildRegisters(&mut *child.cpu));
        // CLONE_THREAD shares the process wait event. Its reap target must
        // remain the leader; a departing worker owns only its thread presence.
        if !inherit_parent {
            child.wait_event.bind_birth(
                &child.signals.presence,
                &child.parentage,
                trames_kernel::children::ExitSignal::new(
                    plan.exit_signal,
                    p.family.exec_generation(),
                ),
            );
        }
        child.memory.admit_task().map_err(|_| Errno(12))?;
        // Source callers already admitted this resource without blocking their
        // executor. Joined/bootstrap callers use the same short transaction.
        // Fork Files first: only CLONE_FILES children share the returned descriptor.
        let pidfd = if let Some(pidfd_address) = plan.pidfd {
            // A thread shares the leader's process wait event. Its pidfd
            // instead follows the TID through exit, tracing and exec.
            let (target, flags) = if threaded {
                (
                    child.signals.io.birth_thread_pidfd(id),
                    trames_vfs::PIDFD_THREAD,
                )
            } else {
                (child.wait_event.pidfd(id), 0)
            };
            let slot = p
                .linux
                .vfs
                .descriptor_factory()
                .reserve_pidfd(target.clone(), flags)?;
            p.memory
                .write(pidfd_address, &slot.number().to_le_bytes())
                .map_err(|_| Errno(14))?;
            Some((slot, target))
        } else {
            None
        };
        let policy_group = p.seccomp.birth_group();
        let _policy = policy_group.write_owned().into_admission();
        // Publish credentials only: a new PID namespace is activated inside
        // admit_child; binding signal translations before that would retain
        // the parent's namespace in the child's immutable inbox authority.
        child
            .signals
            .io
            .scheduling
            .publish_credentials(&child.linux.vfs.credentials);
        child.seccomp.inherit(
            &p.seccomp,
            threaded,
            &child.signals.io,
            id,
            &child.linux.vfs.credentials.caps.no_new_privs,
            &p.linux.vfs.credentials.caps.no_new_privs,
        );
        self.admit_child(
            pid,
            p.signals.io.lifecycle(),
            id,
            &mut child,
            threaded,
            true,
            None,
            inherit_parent.then_some(&*p),
            target,
        )?;
        p.signals.io.proc_view.perf_fork(
            child.tgid,
            id,
            p.tgid,
            pid,
            p.last_cpu as u32,
            self.started.elapsed().as_nanos().min(u64::MAX as u128) as u64,
        );
        if let Some((slot, target)) = pidfd {
            target.bind_namespace(child.linux.vfs.pid_namespace());
            slot.publish()?;
        }
        // Linux stores these user TIDs after task birth and ignores
        // copyout faults. CHILD_CLEARTID only records its address.
        let parent_tid = p.linux.vfs.visible_pid(id);
        let child_tid = child.linux.vfs.visible_pid(id);
        if let Some(address) = plan.parent_tid {
            let _ = p.memory.write(address, &parent_tid.to_le_bytes());
        }
        if let Some(address) = plan.child_tid {
            let _ = child.memory.write(address, &child_tid.to_le_bytes());
        }
        let value = if plan.vfork {
            let release = Arc::new(trames_kernel::vfork::Release::for_vfork(
                id,
                child.linux.vfs.pid_namespace(),
            ));
            child.vfork = Some(release.clone());
            p.state = State::Waiting(crate::run_queue::WaitState::Completion(
                crate::run_queue::CompletionWait::new(release),
            ));
            p.cpu.set_syscall_result(parent_tid as u64);
            None
        } else {
            Some(parent_tid as u64)
        };
        // Linux classifies births by the exit signal, with VFORK taking
        // precedence. CLONE_UNTRACED suppresses automatic tracing.
        if plan.trace {
            p.signals
                .io
                .trace_birth(&child.signals.io, plan.vfork, plan.exit_signal, || {
                    let mut state = p.cpu.architectural_state();
                    trames_execution::ArchitecturalState::set_syscall_result(
                        &mut state,
                        u64::from(parent_tid),
                    );
                    state
                });
        }
        Ok(Child {
            id,
            process: child,
            value,
        })
    }
}

#[cfg(all(test, trames_interpreter_conformance))]
mod tests {
    use super::*;
    use trames_vfs::ProcSource;

    #[test]
    fn clone3_import_failures_do_not_reserve_or_publish_children() {
        let kernel = super::super::tests::kernel();
        let mut parent = super::super::tests::admitted_process(&kernel);
        let birth = Birth::capture(&kernel);
        let created = birth.ids.created();
        for (address, length, error) in [
            (0x1000, 0, 22),
            (0x1000, 63, 22),
            (0, 88, 14),
            (0x1000, 4097, 7),
        ] {
            assert!(
                matches!(birth.clone_entry(1, &mut parent, 435, [address, length, 0, 0, 0, 0]), Err(Errno(e)) if e == error)
            );
        }
        parent.memory.write(0x1000, &[0; 96]).unwrap();
        parent.memory.write(0x1058, &[1]).unwrap();
        assert!(matches!(
            birth.clone_entry(1, &mut parent, 435, [0x1000, 96, 0, 0, 0, 0]),
            Err(Errno(7))
        ));
        parent.memory.write(0x1058, &[0]).unwrap();
        parent
            .memory
            .write_array(0x1000, (1u64 << 63).to_le_bytes())
            .unwrap();
        assert!(matches!(
            birth.clone_entry(1, &mut parent, 435, [0x1000, 88, 0, 0, 0, 0]),
            Err(Errno(22))
        ));
        assert_eq!(birth.ids.created(), created);
    }

    #[test]
    fn mount_contention_parks_before_birth_and_preserves_clone3_input() {
        use crate::workers::{Control, Work};
        use trames_shared::{IoSignal, IoWake};
        struct Wake;
        impl IoWake for Wake {
            fn wake_io(&self, _: &Arc<IoSignal>) {}
        }
        let wake: Arc<dyn IoWake> = Arc::new(Wake);
        let kernel = super::super::tests::kernel();
        let mut parent = super::super::tests::admitted_process(&kernel);
        kernel.publish_task(1, &parent);
        let birth = Birth::capture(&kernel);
        let created = birth.ids.created();
        let source = parent.linux.vfs.mount_copy_source().unwrap();
        let busy = source.try_enter().unwrap();
        parent.memory.write(0x1000, &[0; 88]).unwrap();
        parent
            .memory
            .write_array(0x1000, trames_vfs::CLONE_NEWNS.to_le_bytes())
            .unwrap();
        let mut cpu = trames_cpu::Cpu::new(0x4000, 0x9000);
        cpu.set_x(8, 435);
        cpu.set_x(0, 0x1000);
        cpu.set_x(1, 88);
        let mut job = crate::run_queue::Job::new(
            Work {
                task: None,
                pid: 1,
                cpu: cpu.into(),
                memory: None,
                control: Arc::new(Control::new(10000)),
                syscalls: None,
                trace: Default::default(),
                gpu: None,
                audio: None,
            },
            1,
            0,
            None,
        );
        let wait = Birth::admit_entry(&mut parent, &mut job, || Arc::downgrade(&wake))
            .err()
            .expect("busy namespace");
        assert!(!wait.ready());
        assert_eq!(birth.ids.created(), created);
        // A peer may overwrite the original userspace argument during the wait.
        parent
            .memory
            .write_array(0x1000, u64::MAX.to_le_bytes())
            .unwrap();
        drop(busy);
        assert!(wait.ready());
        let admitted = Birth::admit_entry(&mut parent, &mut job, || panic!("already released"))
            .ok()
            .unwrap()
            .unwrap();
        assert!(job.entry.import.is_none());
        assert!(source.try_enter().is_none());
        let child = birth.birth(1, &mut parent, admitted).unwrap();
        assert_eq!(birth.ids.created(), created + 1);
        let _parent_write = source.try_enter().unwrap();
        assert!(child
            .process
            .linux
            .vfs
            .mount_copy_source()
            .unwrap()
            .try_enter()
            .is_some());
    }

    #[test]
    fn clone3_namespace_checks_precede_task_capacity_and_pid_allocation() {
        let kernel = super::super::tests::kernel();
        let mut parent = super::super::tests::admitted_process(&kernel);
        let mut birth = Birth::capture(&kernel);
        birth.capacity = Arc::new(trames_kernel::task::Capacity::new(1));
        let occupied = birth.capacity.reserve().unwrap();
        let created = birth.ids.created();
        parent.memory.write(0x1000, &[0; 88]).unwrap();
        let admin = 1u64 << trames_vfs::capabilities::SYS_ADMIN;
        let ipc = trames_vfs::CLONE_NEWIPC;
        for (caps, flags, error) in [
            (0, ipc | 0x40000, 1),
            (admin, ipc | 0x40000, 22),
            (0, ipc, 1),
            (admin, ipc, 11),
            (0, 0, 11),
        ] {
            parent.linux.vfs.credentials.caps.effective = caps;
            parent
                .memory
                .write_array(0x1000, flags.to_le_bytes())
                .unwrap();
            assert!(
                matches!(birth.clone_entry(1,&mut parent,435,[0x1000,88,0,0,0,0]),Err(Errno(e)) if e == error)
            );
        }
        assert_eq!(birth.ids.created(), created);
        drop(occupied);
        assert!(birth.capacity.reserve().is_some());
    }

    #[test]
    fn clone_thread_pidfd_rolls_back_copy_fault_and_observes_only_its_tid() {
        let kernel = super::super::tests::kernel();
        let mut parent = super::super::tests::admitted_process(&kernel);
        kernel.publish_task(1, &parent);
        let birth = Birth::capture(&kernel);
        let leader = parent.wait_event.pidfd(1);
        let flags = 0x11f00u64; // THREAD | PIDFD | VM | FS | FILES | SIGHAND
        parent.memory.write(0x1000, &[0; 88]).unwrap();
        parent
            .memory
            .write_array(0x1000, flags.to_le_bytes())
            .unwrap();
        parent
            .memory
            .write_array(0x1008, 1u64.to_le_bytes())
            .unwrap();
        let args = [0x1000, 88, 0, 0, 0, 0];
        assert!(matches!(
            birth.clone_entry(1, &mut parent, 435, args),
            Err(Errno(14))
        ));
        parent
            .memory
            .write_array(0x1008, 0x1800u64.to_le_bytes())
            .unwrap();
        let child = birth.clone_entry(1, &mut parent, 435, args).unwrap();
        let fd = read_u32(&parent.memory, 0x1800).unwrap();
        assert_eq!(fd, 3);
        let (target, status) = parent
            .linux
            .vfs
            .fd_flags_snapshot()
            .pidfd_flags(fd)
            .unwrap();
        assert_eq!(status & trames_vfs::PIDFD_THREAD, trames_vfs::PIDFD_THREAD);
        assert_eq!(target.pid(), child.id);
        assert!(!target.exited());
        assert_ne!(leader.wait_key(), target.wait_key());
        let (shared, _) = child
            .process
            .linux
            .vfs
            .fd_flags_snapshot()
            .pidfd(fd)
            .unwrap();
        assert!(Arc::ptr_eq(&shared, &target));
        child.process.signals.io.exit();
        assert!(target.exited());
        assert!(!leader.exited());
    }

    #[test]
    fn clone3_versions_use_original_birth_tid_tls_stack_and_signal_resources() {
        for size in [64, 80, 88, 96] {
            let kernel = super::super::tests::kernel();
            let mut parent = super::super::tests::admitted_process(&kernel);
            parent.signals.actions.set_handler(10, 0x7000);
            parent.signals.actions.set_handler(12, 1);
            parent.memory.write(0x1000, &[0; 96]).unwrap();
            for (offset, value) in [
                (0, (1u64 << 32) | 0x100000 | 0x80000),
                (24, 0x1800),
                (32, 17),
                (40, 0x4000),
                (48, 0x1000),
                (56, 0x1234),
            ] {
                parent
                    .memory
                    .write_array(0x1000 + offset, value.to_le_bytes())
                    .unwrap();
            }
            let child = Birth::capture(&kernel)
                .clone_entry(1, &mut parent, 435, [0x1000, size, 0, 0, 0, 0])
                .unwrap();
            assert_eq!(child.value, Some(child.id as u64));
            assert_eq!(read_u32(&parent.memory, 0x1800).unwrap(), child.id);
            assert_eq!(child.process.cpu.sp(), 0x5000);
            assert_eq!(child.process.cpu.architectural_state().tpidr_el0, 0x1234);
            assert_eq!(child.process.signals.actions.get(10).handler, 0);
            assert_eq!(child.process.signals.actions.get(12).handler, 1);
            assert_eq!(parent.signals.actions.get(10).handler, 0x7000);
        }
    }

    #[test]
    fn parallel_builders_publish_original_children_without_a_kernel() {
        let mut kernel = super::super::tests::kernel();
        let mut root = super::super::tests::admitted_process(&kernel);
        kernel.install_proc_source(&root, None);
        kernel.publish_task(1, &root);
        let first = Birth::capture(&kernel)
            .clone_task(1, &mut root, [17, 0, 0, 0, 0, 0])
            .unwrap();
        let source = kernel.proc_source.as_ref().unwrap().clone();
        let gate = Arc::new(std::sync::Barrier::new(2));
        let mut executors = Vec::new();
        for (pid, mut parent) in [(1, root), (first.id, first.process)] {
            let birth = Birth::capture(&kernel);
            let gate = gate.clone();
            executors.push(std::thread::spawn(move || {
                gate.wait();
                let mut children = Vec::new();
                for _ in 0..16 {
                    let mut child = birth
                        .clone_task(
                            pid,
                            &mut parent,
                            [17 | 0x100000 | 0x1000000, 0, 0x1000, 0, 0x1004, 0],
                        )
                        .unwrap();
                    assert_eq!(child.value, Some(child.id as u64));
                    assert_eq!(read_u32(&parent.memory, 0x1000).unwrap(), child.id);
                    assert_eq!(read_u32(&child.process.memory, 0x1004).unwrap(), child.id);
                    assert_eq!(child.process.family.parent(), pid);
                    assert!(Arc::ptr_eq(
                        &child.process.family.registry().unwrap(),
                        &birth.families
                    ));
                    assert_eq!(child.process.linux.vfs.process_context(), child.id);
                    let info = birth
                        .proc_source
                        .as_ref()
                        .unwrap()
                        .task(child.id)
                        .unwrap()
                        .observe(trames_vfs::ProcRefresh::Metadata, None)
                        .unwrap();
                    assert_eq!((info.pid, info.parent), (child.id, pid));
                    child
                        .process
                        .memory
                        .write(0x1800, &[child.id as u8])
                        .unwrap();
                    assert_eq!(parent.memory.read_array::<1>(0x1800).unwrap(), [0]);
                    children.push(child);
                }
                (parent, children)
            }));
        }
        // These production construction/publication methods cannot rendezvous
        // with a Kernel: its executor pool and task table no longer exist.
        drop(kernel);
        let completed: Vec<_> = executors.into_iter().map(|t| t.join().unwrap()).collect();
        let ids: alloc::collections::BTreeSet<_> = completed
            .iter()
            .flat_map(|(_, children)| children.iter().map(|child| child.id))
            .collect();
        assert_eq!(ids, (3..35).collect());
        for id in ids {
            assert!(source.task(id).unwrap().present());
        }
    }

    #[test]
    fn remote_vfork_uses_original_release_and_rolls_back_after_group_exit() {
        let mut kernel = super::super::tests::kernel();
        kernel.task_capacity = Arc::new(trames_kernel::task::Capacity::new(2));
        let mut parent = super::super::tests::admitted_process(&kernel);
        kernel.publish_task(1, &parent);
        let birth = Birth::capture(&kernel);
        drop(kernel);
        std::thread::spawn(move || {
            let mut child = birth
                .clone_task(
                    1,
                    &mut parent,
                    [17 | 0x100 | 0x4000 | 0x80000, 0x8000, 0, 0x7000, 0, 0],
                )
                .unwrap();
            assert_eq!(child.value, None);
            assert_eq!(parent.cpu.x(0), child.id as u64);
            assert_eq!(child.process.cpu.sp(), 0x8000);
            assert_eq!(child.process.cpu.architectural_state().tpidr_el0, 0x7000);
            child.process.memory.write(0x1000, b"vfork").unwrap();
            assert_eq!(parent.memory.read_array::<5>(0x1000).unwrap(), *b"vfork");
            let State::Waiting(crate::run_queue::WaitState::Completion(completion)) = &parent.state
            else {
                panic!("vfork parent wait");
            };
            let release = &completion.release;
            assert!(!release.finished());
            Kernel::release_vfork(&mut child.process);
            assert!(release.finished());
            drop(child);
            parent.signals.io.lifecycle().request_exit(0);
            assert!(matches!(
                birth.clone_task(1, &mut parent, [17, 0, 0, 0, 0, 0]),
                Err(Errno(4))
            ));
            // Failed construction did not publish a child or retain its slot.
            assert!(birth.capacity.reserve().is_some());
        })
        .join()
        .unwrap();
    }
}

pub(super) struct HostChild<C: Cpu> {
    pub id: u32,
    pub process: Box<Process<C>>,
    parent: Arc<trames_kernel::task_control::Group>,
    terminal: Option<Arc<trames_vfs::Pty>>,
    pub host: Arc<trames_linux::HostProcess>,
}
impl<C: Cpu> Birth<C> {
    pub(super) fn prepare_host(
        &self,
        root: &Process<C>,
        request: trames_linux::HostSpawn,
    ) -> Result<(HostChild<C>, exec::Request), Errno> {
        if request.process.cancelled() {
            return Err(Errno(125));
        }
        if request.argv.is_empty() {
            return Err(Errno(11));
        }
        let slot = self.reserve_task(&root.linux.vfs)?;
        let id = self.ids.allocate().ok_or(Errno(11))?;
        let parent = root.signals.io.lifecycle().clone();
        // A host spawn starts with fresh signal state and inherits only
        // the admitted CPU mask, not the parent's signal dispositions.
        let signals = Signals {
            presence: Arc::new(slot.into_presence()),
            io_directory: root.signals.io_directory.clone(),
            ..Signals::default()
        }
        .prepare_task()?;
        signals
            .io
            .scheduling
            .set_affinity(root.signals.io.scheduling.affinity());
        let mut child = root.child_state(Memory::default(), false, false, false, signals, |_| {
            crate::registers::Registers::AwaitingImage(self.launch_options)
        });
        child
            .memory
            .inherit_total_limit(&root.memory)
            .map_err(|_| Errno(12))?;
        child.linux.vfs = request.vfs;
        child.limits.bind(&mut child.linux.vfs);
        if let Some(attrs) = request.process.attributes() {
            child.limits.initialize(
                &attrs.limits,
                trames_kernel::limits::Fixed {
                    address_space: self.memory_limits.address_space_limit(),
                    stack: super::super::STACK_SIZE,
                    tasks: self.capacity.limit() as u64,
                },
            )?;
            if let Some(adj) = attrs.oom_score_adj {
                child.oom = Arc::new(trames_vfs::OomTask::with_adjustment(adj)?);
            }
        }
        child.linux.vfs.prepare_child_context(id);
        child.linux.fork_tid(0);
        child.tgid = id;
        child.set_session(id);
        child.set_group(id);
        child.linux.vfs.set_controlling_terminal(None)?;
        let terminal = child
            .linux
            .vfs
            .pty(0)?
            .filter(|end| !end.master)
            .map(|end| end.pair.clone());
        if let Some(pair) = &terminal {
            child.linux.vfs.set_controlling_terminal(Some(pair.id))?;
        }
        let image = exec::Request::host(
            &child,
            request.argv,
            request.environment,
            self.memory_limits.per_process,
            self.started,
            root.signals
                .io
                .cgroup()
                .map(trames_vfs::CgroupTask::resource_context)
                .unwrap_or_default(),
        );
        Ok((
            HostChild {
                id,
                process: child,
                parent,
                terminal,
                host: request.process,
            },
            image,
        ))
    }
    pub(super) fn finish_host(
        &self,
        mut child: HostChild<C>,
        mut image: exec::Image<C>,
    ) -> Result<HostChild<C>, Errno> {
        if child.host.cancelled() {
            return Err(Errno(125));
        }
        image
            .memory
            .inherit_total_limit(&child.process.memory)
            .map_err(|_| Errno(12))?;
        drop(Kernel::install_exec(
            &mut child.process,
            image,
            self.started,
        ));
        let p = &mut *child.process;
        p.memory.admit_task().map_err(|_| Errno(12))?;
        p.family.bind_host_status(child.host.status_cell());
        p.family.bind_host_ready(child.host.completion());
        p.vm_id = self.resource_id();
        // Keep admission, inherited resources and cgroup membership tied
        // to init. A launch with an outside waiter has no guest parent and
        // must not enter init's wait queue or deliver a second SIGCHLD.
        let signal = if child.host.attributes().is_some_and(|a| a.external_parent) {
            trames_kernel::children::ExitSignal::external()
        } else {
            p.family.set_parent(1);
            p.parentage.set_parent_thread(1);
            Default::default()
        };
        p.wait_event
            .bind_birth(&p.signals.presence, &p.parentage, signal);
        self.admit_child(
            1,
            &child.parent,
            child.id,
            p,
            false,
            false,
            child.terminal.as_ref(),
            None,
            None,
        )?;
        let directory = p.signals.io_directory.clone();
        child.host.bind_control(Arc::new(move |group, signal| {
            directory.host_signal_group(group, signal)
        }));
        if let Some(pair) = &child.terminal {
            if let Some(task) = p.linux.vfs.terminal_task() {
                pair.bind_signal_route(task);
            }
        }
        Ok(child)
    }
}
