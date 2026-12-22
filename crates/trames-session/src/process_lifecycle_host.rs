// SPDX-License-Identifier: GPL-3.0-or-later
//! Host image construction/admission on original resources and existing workers.
use super::super::host::{Launch, Phase};
use super::*;
impl<C: Cpu> Lifecycle<C> {
    pub(crate) fn host_error(&self, error: RuntimeError) {
        self.reports.fail(error);
    }
    pub(crate) fn host_ready(&self) -> bool {
        self.host_driver.get().is_some_and(|driver| driver.ready())
    }
    pub(crate) fn host_deadline(&self) -> Option<Instant> {
        self.host_driver.get().and_then(|driver| driver.deadline())
    }
    pub(crate) fn timed_resources(&self) -> bool {
        self.host_driver.get().is_some_and(|d| d.timed())
            || self.layout_driver.get().is_some_and(|d| d.timed())
    }
    pub(crate) fn sample_resources(&self) {
        if let Some(driver) = self.host_driver.get() {
            driver.sample();
        }
        if let Some(driver) = self.layout_driver.get() {
            driver.sample();
        }
    }
    pub(crate) fn host_pending(&self) -> bool {
        self.host_launches.pending()
    }
    pub(crate) fn submit_host(&self, request: trames_linux::HostSpawn) {
        self.host_launches.submit(request);
    }
    pub(crate) fn pump_host(&self, epoch: &Epoch<C>, slot: usize) -> Result<(), RuntimeError> {
        let Some(mut ready) = self.host_launches.take(self.host_driver.get()) else {
            return Ok(());
        };
        while let Some((mut work, registration)) = ready.next() {
            drop(registration);
            let receipt = core::cell::OnceCell::new();
            let result = self.host_step(&mut work, epoch, slot, || {
                receipt
                    .get_or_init(|| self.host_launches.prepare())
                    .target()
            });
            match result {
                Ok(None) => self.host_launches.completed(),
                Ok(Some(wait)) => self.host_launches.defer(
                    work,
                    wait,
                    receipt.into_inner().expect("original launch subscription"),
                ),
                Err(error) => {
                    self.host_launches.requeue(work);
                    for (work, registration) in ready {
                        drop(registration);
                        self.host_launches.requeue(work);
                    }
                    return Err(error);
                }
            }
        }
        Ok(())
    }
    fn host_step(
        &self,
        work: &mut Launch<C>,
        epoch: &Epoch<C>,
        slot: usize,
        mut target: impl FnMut() -> alloc::sync::Weak<dyn trames_shared::IoWake>,
    ) -> Result<Option<tasks::AdmissionWait>, RuntimeError> {
        loop {
            if work.process.cancelled() && !matches!(work.phase, Phase::Published(..)) {
                work.process.fail(125);
                return Ok(None);
            }
            match core::mem::replace(&mut work.phase, Phase::Taken) {
                Phase::Request(request) => {
                    let Some(root) = self.tasks.handle(&1) else {
                        work.process.fail(3);
                        return Ok(None);
                    };
                    let _custody = match tasks::admit_one_with(&root, 1, &mut target) {
                        Ok(Some(permit)) => permit,
                        Ok(None) => {
                            work.process.fail(3);
                            return Ok(None);
                        }
                        Err(wait) => {
                            work.phase = Phase::Request(request);
                            return Ok(Some(wait));
                        }
                    };
                    let prepared = {
                        let root = root.read();
                        self.birth.prepare_host(&root, *request)
                    };
                    let (child, request) = match prepared {
                        Ok(value) => value,
                        Err(error) => {
                            work.process.fail(error.0);
                            return Ok(None);
                        }
                    };
                    drop(_custody);
                    let result = Arc::new(exec::Pending::new());
                    self.images.submit_image(request, result.clone());
                    work.phase = Phase::Image(child, exec::Preparation::Disk(result));
                }
                Phase::Image(child, result) => {
                    result.resume(self.images.as_ref());
                    if !result.ready() {
                        let signal = trames_shared::IoSignal::new(0, target());
                        let subscriptions = result.subscribe(&signal);
                        if !result.ready() {
                            work.phase = Phase::Image(child, result);
                            return Ok(Some(tasks::AdmissionWait {
                                signal,
                                subscriptions,
                            }));
                        }
                    }
                    let image = match result.take().map_err(exec::ImageError::launch_errno) {
                        Ok(image) => image,
                        Err(error) => {
                            work.process.fail(error.0);
                            return Ok(None);
                        }
                    };
                    let child = match self.birth.finish_host(child, image) {
                        Ok(child) => child,
                        Err(error) => {
                            work.process.fail(error.0);
                            return Ok(None);
                        }
                    };
                    let id = child.id;
                    let task: tasks::Handle<C> = child.process.into();
                    // Publish original family/task authority before exposing the
                    // external PID. Cancellation then either wins publication,
                    // or addresses an already discoverable original group.
                    let _admission = task.try_admit().expect("unpublished host child");
                    let admission = epoch.reserve_host(id);
                    self.tasks.publish(id, task.clone());
                    if !work.process.publish(id) {
                        task.request_exit(1);
                        return Ok(None);
                    }
                    work.phase = Phase::Published(id, task, admission);
                }
                Phase::Published(id, task, admission) => {
                    if !self.tasks.contains_original(id, &task) {
                        return Ok(None);
                    }
                    if work.process.cancelled() {
                        task.request_exit(1);
                        return Ok(None);
                    }
                    let _custody = match tasks::admit_one_with(&task, id, &mut target) {
                        Ok(Some(permit)) => permit,
                        Ok(None) => return Ok(None),
                        Err(wait) => {
                            work.phase = Phase::Published(id, task, admission);
                            return Ok(Some(wait));
                        }
                    };
                    if !task.read().signals.io.live() {
                        return Ok(None);
                    }
                    if epoch.contains(id) {
                        return Ok(None);
                    }
                    let mut registry = self.registry.worker();
                    let mut error = None;
                    let mut views = dispatch::attach_tasks(
                        &self.tasks,
                        &mut registry,
                        &[(id, slot)],
                        false,
                        &mut error,
                    );
                    if let Some(error) = error {
                        work.phase = Phase::Published(id, task, admission);
                        return Err(RuntimeError::Backend(error));
                    }
                    if views.is_none() {
                        let signal = trames_shared::IoSignal::new(0, target());
                        let subscriptions = layouts::wait_access(&task.read().memory, &signal);
                        if signal.ready() {
                            // A provider/borrow may have become available while
                            // subscribing. Retry once, never spin on an actually
                            // excluded legacy backing. Its original Ready task
                            // retains the existing solo/admission route.
                            views = dispatch::attach_tasks(
                                &self.tasks,
                                &mut registry,
                                &[(id, slot)],
                                false,
                                &mut error,
                            );
                            if let Some(error) = error {
                                work.phase = Phase::Published(id, task, admission);
                                return Err(RuntimeError::Backend(error));
                            }
                            if views.is_none() {
                                return Ok(None);
                            }
                        } else {
                            work.phase = Phase::Published(id, task, admission);
                            return Ok(Some(tasks::AdmissionWait {
                                signal,
                                subscriptions,
                            }));
                        }
                    }
                    let mut views = views.expect("ready source host child");
                    let raw = task.read().cpu.shared_raw_memory();
                    self.admit_software_group(
                        &mut views,
                        &mut registry,
                        core::iter::once((id, raw)),
                    );
                    let (_, _, view) = views.pop().expect("host child memory");
                    let job = self.dispatch.job(
                        (id, task),
                        view,
                        &epoch.control,
                        &mut Default::default(),
                        &mut Default::default(),
                        &mut Default::default(),
                    );
                    epoch.admit_live(job);
                    self.reports
                        .record(|r| r.memory.merge(registry.statistics()));
                    return Ok(None);
                }
                Phase::Taken => unreachable!("original host operation retained"),
            }
        }
    }
}

#[cfg(all(test, trames_interpreter_conformance))]
mod tests {
    use super::*;
    use crate::workers::{Control, Event};
    use trames_cpu::Cpu;
    use trames_memory::Permissions;

    struct Output(Option<trames_linux::HostSpawn>);
    impl GuestOutput for Output {
        fn source_console(&mut self) -> Arc<dyn trames_vfs::ConsoleIo> {
            Arc::new(trames_vfs::CapturedConsole::default())
        }
        fn write(&mut self, _: OutputFd, bytes: &[u8]) -> trames_shared::io::Result<usize> {
            Ok(bytes.len())
        }

        fn poll_host(
            &mut self,
            _: &trames_vfs::Vfs,
        ) -> trames_shared::io::Result<trames_linux::HostState> {
            Ok(trames_linux::HostState::Running)
        }

        fn host_spawn(&mut self) -> Option<trames_linux::HostSpawn> {
            self.0.take()
        }
    }
    struct Held(std::sync::mpsc::Sender<(exec::Request, Arc<exec::Pending<Cpu>>)>);
    impl exec::Executor<Cpu> for Held {
        fn submit_image(&self, request: exec::Request, result: Arc<exec::Pending<Cpu>>) {
            self.0.send((request, result)).unwrap();
        }
    }
    fn image(busy: bool) -> Vec<u8> {
        let mut image = vec![0u8; 140];
        image[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        for (at, value) in [(16, 2u16), (18, 183), (52, 64), (54, 56), (56, 1)] {
            image[at..at + 2].copy_from_slice(&value.to_le_bytes());
        }
        for (at, value) in [(20, 1u32), (64, 1), (68, 5)] {
            image[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        for (at, value) in [
            (24, 0x400080u64),
            (32, 64),
            (80, 0x400000),
            (96, 140),
            (104, 140),
            (112, 4096),
        ] {
            image[at..at + 8].copy_from_slice(&value.to_le_bytes());
        }
        let words = if busy {
            [0xd2801588u32, 0xd4000001, 0x17fffffe]
        } else {
            [0xd2800540, 0xd2800ba8, 0xd4000001]
        };
        for (i, word) in words.into_iter().enumerate() {
            image[128 + i * 4..132 + i * 4].copy_from_slice(&word.to_le_bytes());
        }
        image
    }
    fn setup(busy: bool) -> (Kernel<Cpu>, Output, Arc<trames_linux::HostProcess>) {
        let mut k = super::super::super::tests::kernel();
        let mut root = super::super::super::tests::admitted_process(&k);
        for (i, word) in [0xd2801588u32, 0xd4000001, 0x17fffffe]
            .into_iter()
            .enumerate()
        {
            root.memory
                .write_array(0x4000 + i as u64 * 4, word.to_le_bytes())
                .unwrap();
        }
        root.memory
            .protect(0x4000, trames_memory::PAGE_SIZE, Permissions::RX)
            .unwrap();
        root.linux
            .vfs
            .import_executable(b"/program", image(busy))
            .unwrap();
        let process = Arc::new(trames_linux::HostProcess::default());
        let output = Output(Some(trames_linux::HostSpawn {
            argv: vec![b"program".to_vec()],
            environment: vec![b"PATH=/".to_vec()],
            vfs: root.linux.vfs.clone(),
            process: process.clone(),
        }));
        k.publish_task(1, &root);
        k.processes.insert(1, root);
        (k, output, process)
    }
    #[test]
    fn a_reused_launch_signal_cannot_select_from_a_replacement_or_revive_an_old_wait() {
        struct Target;
        impl trames_shared::IoWake for Target {
            fn wake_io(&self, _: &Arc<trames_shared::IoSignal>) {}
        }
        let target: Arc<dyn trames_shared::IoWake> = Arc::new(Target);
        let (k, mut output, process) = setup(false);
        let launches = &k.host_launches;
        let signal = trames_shared::IoSignal::new(0, Arc::downgrade(&target));
        let old = launches.bind(signal.clone());
        launches.submit(output.0.take().unwrap());
        let current = launches.bind(signal);
        assert!(launches.take(Some(&old)).is_none());
        drop(old);
        assert!(current.ready());
        let (work, _) = launches.take(Some(&current)).unwrap().next().unwrap();
        let receipt = launches.prepare();
        let stale = trames_shared::IoSignal::new(0, receipt.target());
        launches.defer(
            work,
            tasks::AdmissionWait {
                signal: stale.clone(),
                subscriptions: Vec::new(),
            },
            receipt,
        );
        assert!(!current.ready());
        stale.notify();
        let (work, registration) = launches.take(Some(&current)).unwrap().next().unwrap();
        drop(registration);
        let receipt = launches.prepare();
        let active = trames_shared::IoSignal::new(0, receipt.target());
        launches.defer(
            work,
            tasks::AdmissionWait {
                signal: active,
                subscriptions: Vec::new(),
            },
            receipt,
        );
        stale.reset();
        stale.notify();
        assert!(!current.ready());
        assert!(launches.pending());
        assert!(launches.take(Some(&current)).unwrap().next().is_none());
        process.cancel();
        assert!(current.ready());
        let mut ready = launches.take(Some(&current)).unwrap();
        let (work, _) = ready.next().unwrap();
        assert!(Arc::ptr_eq(&work.process, &process));
        assert!(ready.next().is_none());
        work.process.fail(125);
        launches.completed();
        assert!(!launches.pending());
    }

    #[test]
    fn host_launch_uses_configured_execution_without_borrowing_the_running_parent() {
        use trames_engine::Cpu as _;
        let (mut k, mut output, _process) = setup(false);
        k.launch_options = trames_engine::ExecutionOptions {
            statistics: true,
            interpreter_data_tlb: false,
            interpreter_cooperative: false,
            interpreter_cached_extensions: false,
            interpreter_fusion: false,
            native_stub_fusion: false,
        };
        let mut parent = k.processes.get_mut(&1).unwrap();
        parent.cpu.set_x(19, 0x1234);
        let mut busy = parent.cpu.take();
        let birth = birth::Birth::capture(&k);
        let (child, request) = birth
            .prepare_host(&parent, output.0.take().unwrap())
            .unwrap();
        assert!(child.process.cpu.local().is_none());
        drop(parent);
        let child = birth
            .finish_host(child, request.load().ok().unwrap())
            .unwrap();
        assert_eq!(child.process.cpu.execution_options(), k.launch_options);
        assert!(!child.process.cpu.shared_raw_memory());
        assert_eq!(child.process.cpu.x(19), 0);
        assert_eq!(busy.x(19), 0x1234);
        assert_ne!(busy.execution_options(), k.launch_options);
        let mut fork = child.process.fork();
        assert_eq!(fork.cpu.execution_options(), k.launch_options);
        fork.cpu.set_x(19, 0x5678);
        let exec = |p: &mut Process<Cpu>, file: &[u8]| {
            Kernel::exec_strings(
                p,
                AT_FDCWD,
                file.to_vec(),
                vec![file.to_vec()],
                vec![],
                0,
                32 << 20,
                k.started,
            )
        };
        assert_eq!(exec(&mut fork, b"/absent"), Err(Errno(2)));
        assert_eq!(fork.cpu.x(19), 0x5678);
        assert_eq!(fork.cpu.execution_options(), k.launch_options);
        exec(&mut fork, b"/program").unwrap();
        assert_eq!(fork.cpu.x(19), 0);
        assert_eq!(fork.cpu.execution_options(), k.launch_options);
        assert_eq!(child.process.cpu.x(19), 0);
        busy.transfer_to(&mut k.processes.get_mut(&1).unwrap().cpu);
    }
    #[test]
    fn host_launch_preserves_inherited_cpu_mask() {
        let (k, mut output, _) = setup(false);
        let root = k.processes.get(&1).unwrap();
        root.signals.io.scheduling.set_affinity(0b101);
        let (child, _) = birth::Birth::capture(&k)
            .prepare_host(&root, output.0.take().unwrap())
            .unwrap();
        assert_eq!(child.process.signals.io.effective_affinity(), 0b101);
    }
    #[test]
    fn embedding_poll_never_holds_original_task_custody() {
        struct Probe {
            task: tasks::Handle<Cpu>,
            polls: usize,
        }
        impl GuestOutput for Probe {
            fn source_console(&mut self) -> Arc<dyn trames_vfs::ConsoleIo> {
                Arc::new(trames_vfs::CapturedConsole::default())
            }
            fn write(&mut self, _: OutputFd, bytes: &[u8]) -> trames_shared::io::Result<usize> {
                Ok(bytes.len())
            }
            fn poll_host(&mut self, _: &trames_vfs::Vfs) -> trames_shared::io::Result<HostState> {
                assert!(
                    self.task.try_admit().is_some(),
                    "host callbacks must not exclude guest mmap admission"
                );
                self.polls += 1;
                Ok(HostState::Running)
            }
        }
        let (mut k, _, _) = setup(false);
        let mut probe = Probe {
            task: k.processes.handle(&1).unwrap(),
            polls: 0,
        };
        k.host_poll(&mut probe).unwrap();
        k.cohort_control(&[], &mut probe).unwrap();
        assert_eq!(probe.polls, 2);
    }
    #[test]
    fn cold_host_launch_runs_on_sources_when_no_guest_cpu_is_ready() {
        struct Host {
            output: Output,
            process: Arc<trames_linux::HostProcess>,
            deadline: Instant,
        }
        impl GuestOutput for Host {
            fn source_console(&mut self) -> Arc<dyn trames_vfs::ConsoleIo> {
                self.output.source_console()
            }
            fn write(&mut self, fd: OutputFd, bytes: &[u8]) -> trames_shared::io::Result<usize> {
                self.output.write(fd, bytes)
            }
            fn host_spawn(&mut self) -> Option<trames_linux::HostSpawn> {
                self.output.host_spawn()
            }
            fn host_interest(
                &mut self,
                wait: &mut trames_linux::HostWait,
            ) -> trames_shared::io::Result<()> {
                wait.until(trames_shared::time::Instant::now() + Duration::from_millis(1));
                Ok(())
            }
            fn poll_host(&mut self, _: &trames_vfs::Vfs) -> trames_shared::io::Result<HostState> {
                assert!(
                    Instant::now() < self.deadline,
                    "cold source host launch did not complete"
                );
                Ok(HostState::from_cancelled(
                    self.process.status() != trames_linux::HOST_RUNNING,
                ))
            }
        }
        for cpus in [1, 4, 12] {
            let (mut k, output, process) = setup(false);
            k.cpu_count = cpus;
            k.per_cpu.resize(cpus, Duration::ZERO);
            k.processes.get_mut(&1).unwrap().state =
                State::Waiting(crate::run_queue::WaitState::Sleep {
                    deadline: Instant::now() + Duration::from_secs(30),
                    remaining: 0,
                });
            let mut host = Host {
                output,
                process: process.clone(),
                deadline: Instant::now() + Duration::from_secs(5),
            };
            assert!(matches!(
                k.drive(&mut host, u64::MAX),
                Err(RuntimeError::Cancelled)
            ));
            assert_eq!(process.status(), 42 << 8);
            assert_eq!(k.parallel_rounds, 1);
            assert!(k.worker_slices > 0);
            assert!(k.cohort_return_syscalls.is_empty());
            assert_eq!(k.service_requests, 0);
        }
    }
    fn start(k: &mut Kernel<Cpu>, lifecycle: Lifecycle<Cpu>) -> Arc<Epoch<Cpu>> {
        let epoch = Epoch::with_events(
            Arc::new(Control::new(u64::MAX / 2)),
            k.workers.events(),
            true,
        );
        epoch.bind_lifecycle(lifecycle);
        for (id, _, view) in k.attach_cohort(&[(1, 0)]).unwrap() {
            epoch.add(k.capture_worker(
                id,
                view,
                &epoch.control,
                &mut Default::default(),
                &mut Default::default(),
                &mut Default::default(),
            ));
        }
        k.workers.launch(0, epoch.clone()).unwrap();
        epoch
    }
    fn until(mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready() {
            assert!(
                Instant::now() < deadline,
                "source host lifecycle did not progress"
            );
            std::thread::yield_now();
        }
    }
    fn stop(k: &mut Kernel<Cpu>, epoch: &Epoch<Cpu>) {
        epoch.stop();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut stopped = 0;
        while stopped < epoch.active_slots().count_ones() {
            match k
                .workers
                .event_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap()
            {
                Some(Event::EpochStopped(_)) => stopped += 1,
                Some(Event::Retired) => {}
                event => panic!(
                    "unexpected owner handoff: {}",
                    match event {
                        Some(Event::VmReady) => "VmReady",
                        Some(Event::Idle) => "Idle",
                        _ => "other/timeout",
                    }
                ),
            }
        }
        assert!(epoch.collect_lifecycle(k).is_none());
        for done in epoch.drain() {
            k.adopt_worker_return(done, false);
        }
        assert_eq!(k.vm_checkpoint_groups, 0);
    }
    #[test]
    fn live_host_launch_and_completion_share_the_only_busy_executor_without_owner_handoff() {
        let (mut k, mut output, process) = setup(false);
        let lifecycle = Lifecycle::capture(&k);
        let epoch = start(&mut k, lifecycle);
        assert!(!k
            .cohort_live_control(&epoch, &[(1, 0)], &mut output)
            .unwrap());
        until(|| process.status() != trames_linux::HOST_RUNNING);
        assert_eq!(process.pid(), 2);
        assert_eq!(process.status(), 42 << 8);
        until(|| !k.host_launches.pending());
        assert!(!k
            .cohort_live_control(&epoch, &[(1, 0)], &mut output)
            .unwrap());
        stop(&mut k, &epoch);
    }
    #[test]
    fn accepted_host_image_releases_original_custody_and_survives_epoch_replacement_or_disconnect()
    {
        for cancel in [false, true] {
            let (mut k, mut output, process) = setup(false);
            let (send, receive) = std::sync::mpsc::channel();
            let mut lifecycle = Lifecycle::capture(&k);
            lifecycle.images = Arc::new(Held(send));
            let epoch = start(&mut k, lifecycle);
            assert!(!k
                .cohort_live_control(&epoch, &[(1, 0)], &mut output)
                .unwrap());
            let (request, result) = receive.recv_timeout(Duration::from_secs(5)).unwrap();
            let root = k.processes.handle(&1).unwrap();
            assert!(
                root.try_admit().is_some(),
                "disk image wait retained parent task"
            );
            assert!(
                root.read().memory.try_admit().is_some(),
                "disk image wait retained parent mm"
            );
            if cancel {
                process.cancel();
            }
            stop(&mut k, &epoch);
            let lifecycle = Lifecycle::capture(&k);
            let replacement = start(&mut k, lifecycle);
            // Keep the old driver alive: its eventual Drop must not unbind the replacement.
            drop(epoch);
            result.complete(request.load());
            until(|| process.status() != trames_linux::HOST_RUNNING);
            assert_eq!(process.status(), if cancel { -125 } else { 42 << 8 });
            assert_eq!(process.pid(), if cancel { 0 } else { 2 });
            until(|| !k.host_launches.pending());
            assert!(!k
                .cohort_live_control(&replacement, &[(1, 0)], &mut output)
                .unwrap());
            stop(&mut k, &replacement);
            if cancel {
                assert_eq!(
                    k.processes.len(),
                    1,
                    "late completion created a cancelled child"
                );
            }
        }
    }
    #[test]
    fn source_created_host_group_retirement_never_becomes_a_foreign_ready_owner_task() {
        let (mut k, mut output, process) = setup(true);
        let lifecycle = Lifecycle::capture(&k);
        let epoch = start(&mut k, lifecycle);
        assert!(!k
            .cohort_live_control(&epoch, &[(1, 0)], &mut output)
            .unwrap());
        until(|| process.pid() != 0 && epoch.contains(process.pid()));
        let child = k.processes.handle(&process.pid()).unwrap();
        let held = loop {
            if let Some(held) = child.try_admit() {
                break held;
            }
            std::thread::yield_now();
        };
        let original = child.read().signals.io.clone();
        assert!(!k
            .cohort_live_control(&epoch, &[(1, 0)], &mut output)
            .unwrap());
        process.signal(15);
        until(|| !original.live() && !epoch.contains(process.pid()));
        assert!(matches!(child.read().state, State::Ready));
        assert!(!k.cohort_live_control(&epoch, &[(1, 0)], &mut output).unwrap(),
            "already terminal original actor must not re-enter owner fallback during cold retirement");
        drop(held);
        until(|| process.status() != trames_linux::HOST_RUNNING);
        assert_eq!(process.status(), 15);
        stop(&mut k, &epoch);
    }
}
