// SPDX-License-Identifier: GPL-3.0-or-later

#[path = "tests/aio_exit_tests.rs"]
mod aio_exit_tests;
#[path = "tests/signal_delivery_tests.rs"]
mod signal_delivery_tests;
use core::sync::atomic::AtomicU64;
use trames_cpu::Cpu;
use trames_memory::parallel::View;
type Pool = crate::workers::Pool<Cpu>;
type Work = crate::workers::Work<Cpu>;

impl Pool {
    // Fail start *after* ensure and capture, keeping the actual worker
    // available for the source completion command.
    pub(crate) fn occupy_slot(&mut self, index: usize) -> impl Drop {
        struct Occupied(Starter<Cpu>, usize);
        impl Drop for Occupied {
            fn drop(&mut self) {
                let mut slot = self.0.workers[self.1].lock().unwrap();
                slot.as_mut().unwrap().control = None;
            }
        }
        self.ensure(index).unwrap();
        let mut slot = self.workers[index].lock().unwrap();
        let worker = slot.as_mut().unwrap();
        assert!(worker.control.is_none());
        worker.control = Some(Arc::new(Control::new(1000)));
        Occupied(self.starter(), index)
    }
}

#[test]
fn closed_cpu_pool_reports_source_activation_failure_and_keeps_the_job() {
    let pool = Pool::new(2);
    let control = Arc::new(Control::new(1000));
    let epoch = crate::run_queue::Epoch::with_events(control.clone(), pool.events(), true);
    epoch.bind_starter(pool.starter());
    pool.closed.store(true, Ordering::Relaxed);
    epoch.add(crate::run_queue::Job::new(
        work(7, &[0xd4000001], 0, control),
        2,
        0,
        None,
    ));
    assert!(epoch.activation_failed());
    assert!(epoch.control.stopped());
    assert_eq!(epoch.active_slots(), 0);
    let returned = epoch.drain();
    assert_eq!(returned.len(), 1);
    assert_eq!(returned[0].pid, 7);
}

use super::*;
use core::cell::Cell;
use trames_memory::{Memory, MemoryError, NativeMemory, PageBacking, Permissions, PAGE_SIZE};

#[test]
fn source_handler_translates_retained_sender_after_its_task_is_gone() {
    let mut init = trames_vfs::Vfs::default();
    init.unshare_pid().unwrap();
    init.activate_child_pid(100).unwrap();
    let mut sender = init.clone();
    sender.activate_child_pid(200).unwrap();
    let signals = trames_kernel::signal::Signals::default()
        .prepare_task()
        .unwrap();
    signals.bind_policy(init.pid_namespace());
    signals
        .io
        .inbox
        .enqueue(
            35,
            trames_kernel::signal::Info {
                sender: 200,
                ..Default::default()
            },
        )
        .unwrap();
    drop(sender);
    let queued = signals.io.take(35, false).unwrap();
    let mut snapshot = syscall_snapshot();
    snapshot.io_signals = signals.io.clone();
    snapshot.io_routes.namespace = init.pid_namespace().clone();
    let mut memory = Memory::default();
    memory
        .map(0x10000, 16 * PAGE_SIZE, Permissions::RW)
        .unwrap();
    let mut cpu = Cpu::new(0x30000, 0x20000);
    snapshot
        .enter_io_signal(
            &mut cpu,
            &mut memory,
            35,
            *queued,
            trames_kernel::signal::Action {
                handler: 0x30000,
                flags: 4,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        u32::from_le_bytes(memory.read_array(cpu.x(1) + 16).unwrap()),
        2
    );
    drop(queued);
    assert_eq!(init.visible_pid(200), 0);
}
#[test]
fn cohort_blocked_recvmsg_checkpoint_restores_original_arguments() {
    let mut vfs = trames_vfs::Vfs::default();
    let [receiver, sender] = vfs.socketpair(1, 1, 0).unwrap();
    let passed = vfs.eventfd(0, 0).unwrap();
    let socket = vfs.local_socket(sender).unwrap().unwrap();
    socket
        .send_rights(b"x", 0, vfs.send_rights(&[passed]).unwrap())
        .unwrap();
    let mut memory = Memory::default();
    memory.map(0x1000, 2 * PAGE_SIZE, Permissions::RW).unwrap();
    memory
        .write_array(0x1000, 0xd4000001u32.to_le_bytes())
        .unwrap();
    memory.write_array(0x2010, 0x2100u64.to_le_bytes()).unwrap();
    memory.write_array(0x2018, 1u64.to_le_bytes()).unwrap();
    memory.write_array(0x2020, 0x2300u64.to_le_bytes()).unwrap();
    memory.write_array(0x2028, 24u64.to_le_bytes()).unwrap();
    memory.write_array(0x2100, 0x2200u64.to_le_bytes()).unwrap();
    memory.write_array(0x2108, 8u64.to_le_bytes()).unwrap();
    let mut view = memory.parallel_view(&mut Default::default()).unwrap();
    // SAFETY: this test owns the root and its only execution View. Root
    // byte access resumes after the worker has stopped and been drained.
    assert!(unsafe { View::try_private_epoch(&mut [&mut view]) });
    let control = Arc::new(Control::new(1000));
    let epoch = crate::run_queue::Epoch::unpreempted(control.clone());
    let args = [receiver as u64, 0x2000, 0, 0x4455, 0x6677, 0x8899];
    let mut cpu = Cpu::new(0x1004, 0);
    cpu.set_x(8, 212);
    for (i, value) in args.into_iter().enumerate() {
        cpu.set_x(i, value);
    }
    // The owner already attempted this blocking call. x0 holds EAGAIN,
    // while the pending call, not the CPU return register, owns its args.
    cpu.set_x(0, 0u64.wrapping_sub(11));
    let mut snapshot = syscall_snapshot();
    snapshot.direct = trames_linux::DirectSyscalls::new(vfs.direct_descriptors());
    let mut job = crate::run_queue::Job::new(
        Work {
            task: None,
            audio: None,
            gpu: None,
            pid: 7,
            cpu: cpu.into(),
            memory: Some(Box::new(view)),
            control: control.clone(),
            trace: Default::default(),
            syscalls: Some(snapshot),
        },
        1,
        0,
        None,
    );
    job.io = crate::run_queue::Io::detached(crate::run_queue::IoCall {
        number: 212,
        args,
        ..Default::default()
    });
    epoch.add(job);
    let mut pool = Pool::new(1);
    pool.ensure(0).unwrap();
    pool.launch(0, epoch.clone()).unwrap();
    assert!(matches!(
        pool.event_timeout(Duration::from_secs(5)).unwrap(),
        Some(Event::EpochStopped(0))
    ));
    let done = epoch.drain().pop().unwrap();
    assert!(matches!(
        done.entry.outcome,
        Some(SliceOutcome::Syscall { instructions: 0 })
    ));
    assert_eq!(core::array::from_fn::<_, 6, _>(|i| done.cpu.x(i)), args);
    assert_eq!((done.cpu.x(8), done.cpu.pc), (212, 0x1004));
    assert_eq!(done.stats.instructions, 0);
    memory.publish_joined().unwrap();
    let received = vfs
        .local_socket(receiver)
        .unwrap()
        .unwrap()
        .recv(8, 0)
        .unwrap();
    assert_eq!(received.data, b"x");
    let (fds, truncated) = vfs.receive_rights(received.rights, 1, false);
    assert!(!truncated);
    assert_eq!(fds.len(), 1);
}

struct LivePage {
    bytes: Mutex<[u8; PAGE_SIZE as usize]>,
    version: AtomicU64,
    unstable: AtomicBool,
}
impl PageBacking for LivePage {
    fn parallel_key(&self) -> Option<(u64, u64)> {
        Some((self as *const Self as usize as u64, 0))
    }
    fn check(&self, _: u64) -> Result<(), MemoryError> {
        Ok(())
    }
    fn read(&self, offset: usize, out: &mut [u8]) -> Result<(), MemoryError> {
        out.copy_from_slice(&self.bytes.lock().unwrap()[offset..offset + out.len()]);
        if self.unstable.load(Ordering::Relaxed) {
            self.version.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }
    fn write(&self, offset: usize, input: &[u8]) -> Result<(), MemoryError> {
        self.bytes.lock().unwrap()[offset..offset + input.len()].copy_from_slice(input);
        self.version.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
    fn native_resident(&self) -> bool {
        true
    }
    fn sync(&self) -> Result<(), MemoryError> {
        Ok(())
    }
    fn version(&self) -> u64 {
        self.version.load(Ordering::Relaxed)
    }
    fn writable(&self) -> bool {
        true
    }
    fn next_page(&self, _: u64) -> Result<Arc<dyn PageBacking>, MemoryError> {
        Err(MemoryError::InvalidRange)
    }
}

fn work(pid: u32, code: &[u32], count: u64, control: Arc<Control>) -> Work {
    let mut memory = Memory::default();
    memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    for (i, word) in code.iter().enumerate() {
        memory
            .write(0x1000 + i as u64 * 4, &word.to_le_bytes())
            .unwrap();
    }
    memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
    let mut cpu = Cpu::new(0x1000, 0);
    cpu.set_x(0, count);
    cpu.set_native_calls(true);
    Work {
        task: None,
        audio: None,
        gpu: None,
        pid,
        cpu: cpu.into(),
        memory: Some(Box::new(
            memory.parallel_view(&mut Default::default()).unwrap(),
        )),
        control,
        trace: Default::default(),
        syscalls: None,
    }
}

fn syscall_snapshot() -> crate::worker_syscalls::Snapshot {
    crate::worker_syscalls::Snapshot {
        diagnostics: None,
        name: Default::default(),
        auxiliary: Default::default(),
        session_keys: Default::default(),
        personality: Default::default(),
        memory_policy: Default::default(),
        membarrier_registered: None,
        vfork_release: None,
        native_space: None,
        namespaces: None,
        exit_files: None,
        exit_context: None,
        children: Default::default(),
        limits: None,
        timers: None,

        restore_on_return: Default::default(),
        io_signals: trames_kernel::signal::Signals::default()
            .prepare_task()
            .unwrap()
            .io,
        io_routes: Default::default(),
        io_wake: None,
        futex: Default::default(),
        seccomp: Default::default(),
        task_ids: trames_kernel::identity::TaskIds { tgid: 21, tid: 22 },
        started: Instant::now(),
        cpus: 4,
        profile: true,

        fd_flags: Default::default(),
        umask: Default::default(),
        actions: Default::default(),
        program_break: Default::default(),
        uts: None,
        direct: Default::default(),
    }
}

fn direct_read_work(vfs: &trames_vfs::Vfs, fd: u32) -> (Work, Memory) {
    let mut memory = Memory::default();
    memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    memory.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
    memory
        .write_array(0x1000, 0xd4000001u32.to_le_bytes())
        .unwrap();
    memory
        .write_array(0x1004, 0x14000000u32.to_le_bytes())
        .unwrap();
    memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
    let mut snapshot = syscall_snapshot();
    snapshot.direct = trames_linux::DirectSyscalls::new(vfs.direct_descriptors());
    let mut cpu = Cpu::new(0x1000, 0);
    cpu.set_x(8, 63);
    cpu.set_x(0, fd as u64);
    cpu.set_x(1, 0x2000);
    cpu.set_x(2, 8);
    (
        Work {
            task: None,
            audio: None,
            gpu: None,
            pid: 1,
            cpu: cpu.into(),
            memory: Some(Box::new(
                memory.parallel_view(&mut Default::default()).unwrap(),
            )),
            control: Arc::new(Control::new(100)),
            trace: Default::default(),
            syscalls: Some(snapshot),
        },
        memory,
    )
}
#[test]
fn child_waits_and_signal_restarts_share_one_slot_without_owner_requests() {
    for (number, caught, restart, adopted) in [
        (260, false, false, false),
        (95, false, false, true),
        (260, true, false, false),
        (260, true, true, false),
        (95, true, true, false),
    ] {
        let mut memory = Memory::default();
        for (address, length) in [
            (0x1000, PAGE_SIZE),
            (0x2000, PAGE_SIZE),
            (0x8000, 3 * PAGE_SIZE),
        ] {
            memory.map(address, length, Permissions::RW).unwrap();
        }
        for (pc, words) in [
            (
                0x1000,
                vec![0xd4000001u32, 0xaa0003f3, 0xd2800ba8, 0xd4000001],
            ),
            (0x1100, vec![0xf90002a0u32, 0xd2801168, 0xd4000001]),
        ] {
            for (i, word) in words.into_iter().enumerate() {
                memory
                    .write_array(pc + i as u64 * 4, word.to_le_bytes())
                    .unwrap();
            }
        }
        memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        let signals = trames_kernel::signal::Signals::default()
            .prepare_task()
            .unwrap();
        signals.actions.set(
            10,
            trames_kernel::signal::Action {
                handler: 0x1100,
                flags: if restart { 0x10000000 } else { 0 },
                ..Default::default()
            },
        );
        signals.begin_io();
        let mut snapshot = syscall_snapshot();
        snapshot.io_signals = signals.io.clone();
        snapshot.actions = signals.actions.shared();
        let child = Arc::new(trames_kernel::children::Child::default());
        child.attach(Some(&snapshot.children), 42, 1, 1234);
        let args = if number == 260 {
            [u32::MAX as u64, 0x2100, 0, 0x2200, 0, 0]
        } else {
            [0, 0, 0x2100, 4, 0x2200, 0]
        };
        let request = trames_kernel::children::Wait::prepare(1, number, args).unwrap();
        let mut cpu = Cpu::new(if adopted { 0x1004 } else { 0x1000 }, 0xb000);
        cpu.set_x(8, number as u64);
        cpu.set_x(21, 0x2000);
        for (i, value) in args.into_iter().enumerate() {
            cpu.set_x(i, value);
        }
        let control = Arc::new(Control::new(u64::MAX));
        let epoch = crate::run_queue::Epoch::new(control.clone());
        epoch.add(crate::run_queue::Job::new(
            Work {
                task: None,
                pid: 1,
                cpu: cpu.into(),
                memory: Some(Box::new(
                    memory.parallel_view(&mut Default::default()).unwrap(),
                )),
                control: control.clone(),
                trace: Default::default(),
                syscalls: Some(snapshot),
                gpu: None,
                audio: None,
            },
            1,
            0,
            adopted.then(|| {
                crate::run_queue::WaitState::Child(crate::run_queue::ChildWait::new(request))
            }),
        ));
        epoch.add(crate::run_queue::Job::new(
            work(2, &[0x14000000], 0, control),
            1,
            0,
            None,
        ));
        let mut pool = Pool::new(1);
        pool.ensure(0).unwrap();
        pool.launch(0, epoch.clone()).unwrap();
        epoch.wait_child_parked(1);
        let baseline = epoch.progress.load(Ordering::Relaxed);
        let until = Instant::now() + Duration::from_secs(2);
        while epoch.progress.load(Ordering::Relaxed) == baseline {
            assert!(Instant::now() < until, "peer did not use the released slot");
            std::thread::yield_now();
        }
        assert!(!epoch.control.stopped());
        if caught {
            signals
                .io
                .inbox
                .enqueue(10, trames_kernel::signal::Info::default())
                .unwrap();
            if restart {
                epoch.wait_child_parked(1);
            }
        }
        if !caught || restart {
            child.exited(23 << 8);
        }
        let event = pool.event_timeout(Duration::from_secs(5)).unwrap();
        if !matches!(event, Some(Event::EpochStopped(0))) {
            epoch.stop();
            panic!("child wait completion missing: number={number} caught={caught} restart={restart} adopted={adopted} event={}", match event {None=>"none",Some(Event::Done(_))=>"done",Some(Event::Idle)=>"idle",Some(Event::VmReady)=>"vm",Some(Event::Retired)=>"retired",Some(Event::EpochStopped(_))=>"other worker"});
        }
        let done = epoch.drain();
        let caller = done.iter().find(|d| d.pid == 1).unwrap();
        assert_eq!(
            caller.cpu.x(19),
            if caught && !restart {
                0u64.wrapping_sub(4)
            } else if number == 260 {
                42
            } else {
                0
            }
        );
        assert_eq!(caller.stats.serviced_syscalls, 0);
        assert_eq!(child.reaped(), !caught || restart);
        assert!(
            done.iter().find(|d| d.pid == 2).unwrap().stats.instructions > 0,
            "peer uses the released slot"
        );
        memory.publish_joined().unwrap();
        assert_eq!(
            memory.read_u64(0x2000).unwrap(),
            if caught { 10 } else { 0 }
        );
    }
}

#[test]
fn caught_io_signal_and_sigreturn_complete_on_the_source_worker() {
    let mut memory = Memory::default();
    memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    memory.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
    memory.map(0x8000, 2 * PAGE_SIZE, Permissions::RW).unwrap();
    for (address, words) in [
        (0x1000, vec![0xaa0003f3u32, 0xd2800ba8, 0xd4000001]),
        (0x1100, vec![0xf90002a0u32, 0xd2801168, 0xd4000001]),
    ] {
        for (i, word) in words.into_iter().enumerate() {
            memory
                .write_array(address + i as u64 * 4, word.to_le_bytes())
                .unwrap();
        }
    }
    memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
    let mut cpu = Cpu::new(0x1000, 0xa000);
    cpu.set_x(0, 77);
    cpu.set_x(21, 0x2000);
    let snapshot = syscall_snapshot();
    snapshot.actions.set(
        29,
        trames_kernel::signal::Action {
            handler: 0x1100,
            ..Default::default()
        },
    );
    snapshot
        .io_signals
        .inbox
        .enqueue(29, trames_kernel::signal::Info::default())
        .unwrap();
    let signal_task = snapshot.io_signals.clone();
    let mut pool = Pool::new(1);
    pool.ensure(0).unwrap();
    let control = Arc::new(Control::new(100));
    let epoch = crate::run_queue::Epoch::new(control.clone());
    let work = Work {
        task: None,
        pid: 1,
        cpu: cpu.into(),
        memory: Some(Box::new(
            memory.parallel_view(&mut Default::default()).unwrap(),
        )),
        control,
        trace: Default::default(),
        syscalls: Some(snapshot),
        gpu: None,
        audio: None,
    };
    epoch.add(crate::run_queue::Job::new(work, 1, 0, None));
    pool.launch(0, epoch.clone()).unwrap();
    assert!(matches!(
        pool.event_timeout(Duration::from_secs(5)).unwrap(),
        Some(Event::EpochStopped(0))
    ));
    let done = epoch.drain().pop().unwrap();
    assert_eq!(done.cpu.x(19), 77);
    assert_eq!(done.stats.syscalls, 1, "sigreturn must retire on worker");
    assert_eq!(done.stats.serviced_syscalls, 0);
    assert_eq!(signal_task.context.lock().unwrap().frames, 0);
    memory.publish_joined().unwrap();
    assert_eq!(u64::from_le_bytes(memory.read_array(0x2000).unwrap()), 29);
}

#[test]
fn source_thread_exit_releases_resources_and_notifies_children_without_stopping_peers() {
    for slots in [1, 4] {
        for (owner_control, legacy_wait) in [(false, false), (true, false), (false, true)] {
            let control = Arc::new(Control::new(100000));
            let (send, receive) = std::sync::mpsc::channel();
            let epoch = crate::run_queue::Epoch::with_events(control.clone(), send, true);
            let mut caller = work(30, &[0xd2800ba8, 0xd4000001], 23, control.clone());
            let mut snapshot = syscall_snapshot();
            let signals = trames_kernel::signal::Signals::default()
                .prepare_task()
                .unwrap();
            let mut credentials = trames_vfs::Credentials::default();
            credentials.caps.effective &= !(1 << trames_vfs::capabilities::KILL);
            signals.io.credentials().publish(&credentials);
            signals.bind_policy(&trames_vfs::PidNamespace::default());
            let visible = signals.presence.visibility();
            snapshot.io_signals = signals.io.clone();
            let survivor = Arc::new(trames_kernel::signal::IoTask::default());
            snapshot.io_signals.share_process(&survivor);
            let directory = &snapshot.io_routes.directory;
            directory.publish_task(&survivor, 10, 10, 10);
            directory.publish_task(&snapshot.io_signals, 30, 10, 10);
            directory.parents.publish(&survivor, 10, &Arc::default());
            directory
                .parents
                .publish(&snapshot.io_signals, 30, &Arc::default());
            let child = Arc::new(trames_kernel::signal::IoTask::default());
            let parentage = Arc::new(trames_kernel::task_parent::Parentage::default());
            parentage.set_parent_thread(30);
            parentage.set_death_signal(35);
            directory.parents.publish(&child, 40, &parentage);
            let address = if legacy_wait { 0x1000 } else { 0x9000 };
            let legacy = legacy_wait.then(|| {
                snapshot
                    .futex
                    .table
                    .wait((2, 0, address), 99, u32::MAX, || Ok::<(), ()>(()))
                    .unwrap()
            });
            let second_legacy = legacy_wait.then(|| {
                snapshot
                    .futex
                    .table
                    .wait((2, 0, address), 100, u32::MAX, || Ok::<(), ()>(()))
                    .unwrap()
            });
            let addresses = Arc::new(trames_execution::ThreadAddresses::new(address));
            snapshot.io_signals.bind_thread_addresses(&addresses);
            let original = snapshot.io_signals.clone();
            let mut vfs = trames_vfs::Vfs::default();
            let fs_peer = vfs.clone_with_resources(false, true);
            assert!(fs_peer.context_shared());
            let [reader, writer] = vfs.pipe(trames_vfs::O_NONBLOCK).unwrap();
            let accepted = vfs
                .shared_files()
                .lookup(reader)
                .unwrap()
                .unwrap()
                .direct_byte()
                .unwrap();
            if owner_control {
                vfs.epoll_create(0).unwrap();
            }
            let space = crate::space::Native::default();
            let native_peer = space.share(false);
            let context = trames_vulkan::Context::new(Default::default());
            let native = context.downgrade();
            space.with(|resources| resources.gpu = Some(context));
            snapshot.native_space = Some(space.clone());
            snapshot.exit_files = Some(vfs.file_table_owner());
            snapshot.exit_context = vfs.context_owner();
            caller.syscalls = Some(snapshot);
            epoch.add(crate::run_queue::Job::new(
                caller,
                (1 << slots) - 1,
                0,
                None,
            ));
            let mut pool = Pool::new(slots);
            for slot in 0..slots {
                pool.ensure(slot).unwrap();
                pool.launch(slot, epoch.clone()).unwrap();
            }
            assert!(matches!(
                receive.recv_timeout(Duration::from_secs(5)),
                Ok(Event::Retired)
            ));
            let mut results = epoch.take_retired();
            assert_eq!(results.len(), 1);
            assert_eq!(
                (results[0].pid, results[0].thread_exit),
                (30, Some(23 << 8))
            );
            let returned = results.pop();
            assert!(epoch.take_retired().is_empty());
            assert!(matches!(
                receive.recv_timeout(Duration::from_secs(5)),
                Ok(Event::Idle)
            ));
            assert!(!control.stopped(), "individual exit stopped its live peer");
            epoch.stop();
            for _ in 0..slots {
                assert!(matches!(
                    pool.event_timeout(Duration::from_secs(5)).unwrap(),
                    Some(Event::EpochStopped(_))
                ));
            }
            let mut rest = epoch.drain();
            let completed = returned.or_else(|| rest.pop()).unwrap();
            assert!(rest.is_empty(), "accepted CPU was returned twice");
            assert!(
                !fs_peer.context_shared(),
                "source exit retires fs membership before collection"
            );
            vfs.collect_retired_descriptors();
            original.finish_exit(30);
            assert_eq!(completed.thread_exit, Some(23 << 8));
            assert_eq!(completed.stats.serviced_syscalls, 0);
            assert!(
                native.upgrade().is_some(),
                "the real mm peer still owns its devices"
            );
            native_peer.retire();
            assert!(
                native.upgrade().is_none(),
                "source exit, not a later owner projection, retires its mm reference"
            );
            {
                assert!(!original.live());
                assert!(
                    !visible.present(),
                    "dead thread remains in shared PID directories"
                );
                assert_eq!(addresses.clear_tid(), 0);
                assert_eq!(accepted.read(1).unwrap(), b"");
                assert_eq!(vfs.flags(writer), Err(trames_vfs::Errno(9)));
                assert_eq!(parentage.parent_thread(), 10);
                assert_eq!(child.process().take(35).unwrap().sender, 10);
                if let Some(wait) = &legacy {
                    assert!(wait.woken());
                }
                if let Some(wait) = &second_legacy {
                    assert!(!wait.woken(), "clear_tid must wake only one waiter");
                }
            }
        }
    }
}

#[test]
fn thread_exit_address_registration_uses_original_task_state_without_owner_requests() {
    for slots in [1, 4] {
        let linux = trames_linux::Linux::new(0);
        let addresses = linux.thread_addresses().clone();
        let control = Arc::new(Control::new(100000));
        let epoch = crate::run_queue::Epoch::new(control.clone());
        let mut caller = work(
            1,
            &[
                0xd2800c08, 0xd4000001, 0xaa0003f3, 0xd2800000, 0xd2800ba8, 0xd4000001,
            ],
            0x9000,
            control,
        );
        let snapshot = syscall_snapshot();
        snapshot.io_signals.bind_thread_addresses(&addresses);
        caller.syscalls = Some(snapshot);
        epoch.add(crate::run_queue::Job::new(
            caller,
            (1 << slots) - 1,
            0,
            None,
        ));
        let mut pool = Pool::new(slots);
        for slot in 0..slots {
            pool.ensure(slot).unwrap();
            pool.launch(slot, epoch.clone()).unwrap();
        }
        // This short task can stop the epoch before a later launch. Only
        // slots actually admitted to the epoch emit a stop acknowledgement.
        let mut awaiting = epoch.active_slots();
        assert_ne!(awaiting, 0);
        while awaiting != 0 {
            let Some(Event::EpochStopped(slot)) =
                pool.event_timeout(Duration::from_secs(5)).unwrap()
            else {
                epoch.stop();
                panic!("thread registration did not finish locally, waiting for {awaiting:?}");
            };
            assert!(awaiting.contains(slot), "unexpected stop acknowledgement");
            awaiting.remove(slot);
        }
        let result = epoch.drain().pop().unwrap();
        assert_eq!(result.cpu.x(8), 93);
        assert_eq!(result.cpu.x(19), 22);
        assert_eq!(result.stats.syscalls, 1);
        assert_eq!(result.stats.serviced_syscalls, 0);
        assert_eq!(addresses.clear_tid(), 0x9000);
        assert_eq!(linux.clear_tid_address(), 0x9000);
    }
}

#[test]
fn cgroup_freeze_thaw_and_completed_events_use_existing_executor_slots() {
    use trames_kernel::signal::{IoDirectory, Signals};
    for slots in [1, 4] {
        let mut v = trames_vfs::Vfs::default();
        v.set_runtime_info(1, Default::default());
        v.mkdir_at(-100, b"/sys/fs/cgroup/x", 0o755).unwrap();
        v.cgroup_fork(1, 2, 2);
        let procs = v
            .open_at(-100, b"/sys/fs/cgroup/x/cgroup.procs", 1, 0)
            .unwrap();
        v.write(procs, b"2").unwrap();
        let freeze = v
            .open_at(-100, b"/sys/fs/cgroup/x/cgroup.freeze", 1, 0)
            .unwrap();
        let events = v
            .open_at(-100, b"/sys/fs/cgroup/x/cgroup.events", 0, 0)
            .unwrap();
        let directory = IoDirectory::default();
        let parent = Signals::default().prepare_task().unwrap();
        let child = Signals::default().prepare_task().unwrap();
        for (task, pid) in [(&parent, 1), (&child, 2)] {
            task.bind_policy(&Default::default());
            task.begin_io();
            directory.publish_task(&task.io, pid, pid, pid);
            task.io.bind_cgroup(v.cgroup_task(pid).unwrap());
        }
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.write(0x2100, b"10").unwrap();
        memory
            .write_array(0x2118, 1_000_000u64.to_le_bytes())
            .unwrap();
        let mov = |r: u32, n: u32| 0xd2800000 | (n << 5) | r;
        let mut words = vec![mov(20, 0x2000), mov(21, 0x2200)];
        let call = |words: &mut Vec<u32>, number: u32, args: &[u32]| {
            for (i, arg) in args.iter().enumerate() {
                words.push(mov(i as u32, *arg));
            }
            words.extend([mov(8, number), 0xd4000001]);
        };
        call(&mut words, 64, &[freeze, 0x2100, 1]);
        let frozen = words.len();
        call(&mut words, 67, &[events, 0x2200, 64, 0]);
        words.extend([0x39404eadu32, 0x7100c5bf]); // ldrb w13,[x21,#19]; cmp w13,#'1'
        let branch = words.len();
        words.push(0x54000001 | ((((frozen as i32 - branch as i32) as u32) & 0x7ffff) << 5));
        words.push(0xf9400293); // save frozen target counter in x19
        call(&mut words, 101, &[0x2110, 0]);
        words.extend([0xf940028a, 0xeb13015f]); // current target counter == x19
        let failure_branch = words.len();
        words.push(0);
        call(&mut words, 64, &[freeze, 0x2101, 1]);
        let resumed = words.len();
        words.extend([0xf940028a, 0xeb13015f]);
        let branch = words.len();
        words.push(0x54000000 | ((((resumed as i32 - branch as i32) as u32) & 0x7ffff) << 5));
        call(&mut words, 93, &[0]);
        let failure = words.len();
        call(&mut words, 93, &[99]);
        words[failure_branch] = 0x54000001 | (((failure - failure_branch) as u32) << 5);
        for (i, word) in words.into_iter().enumerate() {
            memory
                .write_array(0x1000 + i as u64 * 4, word.to_le_bytes())
                .unwrap();
        }
        for (i, word) in [0xf940028au32, 0x9100054a, 0xf900028a, 0x17fffffd]
            .into_iter()
            .enumerate()
        {
            memory
                .write_array(0x1800 + i as u64 * 4, word.to_le_bytes())
                .unwrap();
        }
        memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        let control = Arc::new(Control::new(20_000_000));
        let epoch = crate::run_queue::Epoch::new(control.clone());
        for (task, pid, pc) in [(&child, 2, 0x1800), (&parent, 1, 0x1000)] {
            let mut snapshot = syscall_snapshot();
            snapshot.io_signals = task.io.clone();
            snapshot.actions = task.actions.shared();
            if pid == 1 {
                snapshot.direct = trames_linux::DirectSyscalls::new(v.direct_descriptors());
            }
            let mut cpu = Cpu::new(pc, 0);
            cpu.set_x(20, 0x2000);
            epoch.add(crate::run_queue::Job::new(
                Work {
                    task: None,
                    pid,
                    cpu: cpu.into(),
                    memory: Some(Box::new(
                        memory.parallel_view(&mut Default::default()).unwrap(),
                    )),
                    control: control.clone(),
                    trace: Default::default(),
                    syscalls: Some(snapshot),
                    gpu: None,
                    audio: None,
                },
                (1 << slots) - 1,
                0,
                None,
            ));
        }
        let mut pool = Pool::new(slots);
        for slot in 0..slots {
            pool.ensure(slot).unwrap();
            pool.launch(slot, epoch.clone()).unwrap();
        }
        for _ in 0..slots {
            let event = pool.event_timeout(Duration::from_secs(5)).unwrap();
            if !matches!(event, Some(Event::EpochStopped(_))) {
                epoch.stop();
                panic!("cgroup control requested an owner or lost its wake");
            }
        }
        let results = epoch.drain();
        let parent = results.iter().find(|d| d.pid == 1).unwrap();
        assert_eq!(
            (parent.cpu.x(8), parent.cpu.x(0)),
            (93, 0),
            "target executed after completed freeze, or thaw failed"
        );
        assert!(results.iter().all(|d| d.stats.serviced_syscalls == 0));
        assert!(!child.io.cgroup().unwrap().frozen());
        drop(results);
        memory.publish_joined().unwrap();
        assert!(memory.read_u64(0x2000).unwrap() > 0);
    }
}

#[test]
fn thread_group_stop_wait_continue_runs_on_one_slot_without_owner_requests() {
    // A same-session non-init parent keeps the child group from becoming orphaned.
    const SHELL_PID: u32 = 41;
    for slots in [1, 4] {
        use trames_kernel::{
            children::{Child, Children},
            signal::{IoDirectory, Signals},
        };
        let directory = Arc::new(IoDirectory::default());
        let parent = Signals {
            io_directory: directory.clone(),
            ..Default::default()
        }
        .prepare_task()
        .unwrap();
        let child = Signals {
            io_directory: directory.clone(),
            ..Default::default()
        }
        .prepare_task()
        .unwrap();
        let sibling = Signals {
            actions: child.actions.shared(),
            io_directory: directory.clone(),
            ..Default::default()
        }
        .prepare_task()
        .unwrap();
        sibling.io.share_process(&child.io);
        for (task, pid, tgid) in [
            (&parent, SHELL_PID, SHELL_PID),
            (&child, 42, 42),
            (&sibling, 43, 42),
        ] {
            task.bind_policy(&Default::default());
            task.begin_io();
            task.io.set_session(SHELL_PID);
            directory.publish_task(&task.io, pid, tgid, tgid);
        }
        let children = Arc::new(Children::default());
        let event = Arc::new(Child::default());
        event.attach(Some(&children), 42, 42, 0);
        child
            .io
            .lifecycle()
            .bind(&event, Some(parent.io.lifecycle()), 42, 0);
        assert!(!directory.orphaned(&child.io));
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
        let mov = |r: u32, v: u32| 0xd2800000 | (v << 5) | r;
        let mut code = Vec::new();
        for round in 0..4 {
            code.extend([
                mov(0, 42),
                mov(1, 43),
                mov(2, if round == 0 { 19 } else { 20 }),
                mov(8, 131),
                0xd4000001,
            ]);
            for (flags, status) in [(2, 0x2000 + 8 * round), (8, 0x2004 + 8 * round)] {
                code.extend([
                    mov(0, 42),
                    mov(1, status),
                    mov(2, flags),
                    mov(3, 0),
                    mov(8, 260),
                    0xd4000001,
                ]);
                if flags == 2 {
                    code.extend([mov(0, 42), mov(1, 18), mov(8, 129), 0xd4000001]);
                }
            }
        }
        code.extend([mov(8, 93), 0xd4000001]);
        for (i, word) in code.into_iter().enumerate() {
            memory
                .write_array(0x1000 + i as u64 * 4, word.to_le_bytes())
                .unwrap();
        }
        for (i, word) in [0x91000673u32, 0x17ffffff].into_iter().enumerate() {
            memory
                .write_array(0x1800 + i as u64 * 4, word.to_le_bytes())
                .unwrap();
        }
        memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        let control = Arc::new(Control::new(20_000_000));
        let epoch = crate::run_queue::Epoch::new(control.clone());
        // Both group members must return their own CPU before the parent's
        // WUNTRACED completes. No spare host slot is reserved for the sender.
        for (task, pid, pc) in [
            (&child, 42, 0x1800),
            (&sibling, 43, 0x1800),
            (&parent, SHELL_PID, 0x1000),
        ] {
            let mut snapshot = syscall_snapshot();
            snapshot.io_signals = task.io.clone();
            snapshot.actions = task.actions.shared();
            snapshot.children = children.clone();
            snapshot.io_routes = trames_kernel::signal::IoRoutes {
                directory: directory.clone(),
                ..Default::default()
            };
            epoch.add(crate::run_queue::Job::new(
                Work {
                    task: None,
                    pid,
                    cpu: Cpu::new(pc, 0).into(),
                    memory: Some(Box::new(
                        memory.parallel_view(&mut Default::default()).unwrap(),
                    )),
                    control: control.clone(),
                    trace: Default::default(),
                    syscalls: Some(snapshot),
                    gpu: None,
                    audio: None,
                },
                (1 << slots) - 1,
                0,
                None,
            ));
        }
        let mut pool = Pool::new(slots);
        for slot in 0..slots {
            pool.ensure(slot).unwrap();
            pool.launch(slot, epoch.clone()).unwrap();
        }
        let observed = pool.event_timeout(Duration::from_secs(5)).unwrap();
        if !matches!(observed, Some(Event::EpochStopped(_))) {
            epoch.stop();
            panic!("STOP/CONT requested an owner boundary or failed to wake the sole slot");
        }
        for _ in 1..slots {
            assert!(matches!(
                pool.event_timeout(Duration::from_secs(5)).unwrap(),
                Some(Event::EpochStopped(_))
            ));
        }
        let results = epoch.drain();
        assert!(results.iter().all(|d| d.stats.serviced_syscalls == 0));
        let sender = results.iter().find(|d| d.pid == SHELL_PID).unwrap();
        assert_eq!(
            sender.stats.syscalls,
            16,
            "slots={slots} pending={:x}/{:x} mask={:x}/{:x} stopped={} next={:?}",
            child.io.pending_bits(),
            sibling.io.pending_bits(),
            child.io.mask(),
            sibling.io.mask(),
            child.io.lifecycle().stopped(),
            sibling.io.next(u64::MAX)
        );
        assert_eq!((sender.cpu.x(0), sender.cpu.x(8)), (42, 93));
        assert!(!child.io.lifecycle().stopped());
        drop(results);
        memory.publish_joined().unwrap();
        assert_eq!(
            u32::from_le_bytes(memory.read_array(0x2000).unwrap()),
            (19 << 8) | 0x7f
        );
        assert_eq!(
            u32::from_le_bytes(memory.read_array(0x2008).unwrap()),
            (20 << 8) | 0x7f
        );
        assert_eq!(
            u32::from_le_bytes(memory.read_array(0x2004).unwrap()),
            0xffff
        );
    }
}

#[test]
fn guest_signal_send_wakes_all_signal_wait_apis_on_the_only_worker_slot() {
    for number in [137, 63, 65, 22, 73, 133] {
        let directory = Arc::new(trames_kernel::signal::IoDirectory::default());
        let receiver = trames_kernel::signal::Signals {
            mask: 1 << 9,
            io_directory: directory.clone(),
            ..Default::default()
        }
        .prepare_task()
        .unwrap();
        receiver.actions.set_handler(10, 0x1200);
        receiver.begin_io();
        receiver.bind_policy(&Default::default());
        let sender = trames_kernel::signal::Signals {
            io_directory: directory.clone(),
            ..Default::default()
        }
        .prepare_task()
        .unwrap();
        sender.bind_policy(&Default::default());
        directory.publish_task(&receiver.io, 1, 1, 1);
        directory.publish_task(&sender.io, 2, 2, 1);
        let mut v = trames_vfs::Vfs::default();
        v.bind_signal_reader(receiver.reader(&Default::default()));
        let fd = v.signalfd(-1, 1 << 9, 0).unwrap();
        let ep = v.epoll_create(0).unwrap();
        v.epoll_ctl(ep, 1, fd, 1, 77).unwrap();
        let mut memory = Memory::default();
        for (a, n) in [
            (0x1000, PAGE_SIZE),
            (0x2000, PAGE_SIZE),
            (0x8000, 3 * PAGE_SIZE),
        ] {
            memory.map(a, n, Permissions::RW).unwrap();
        }
        let mov = |r: u32, v: u32| 0xd2800000 | (v << 5) | r;
        for (address, code) in [
            (0x1000, vec![0xd4000001, 0xaa0003f3, mov(8, 93), 0xd4000001]),
            // Explicit sched_yield after sending: a cached 100k-instruction
            // spin can finish before the 250us preemption interval. This
            // fixture tests signal wakeups, independent of host speed.
            (
                0x1100,
                vec![0xd4000001, mov(8, 124), 0xd4000001, 0x17ffffff],
            ),
            (0x1200, vec![0xf90002a0, mov(8, 139), 0xd4000001]),
        ] {
            for (i, word) in code.into_iter().enumerate() {
                memory
                    .write_array(address + i as u64 * 4, word.to_le_bytes())
                    .unwrap();
            }
        }
        memory
            .write_array(0x2000, (1u64 << 9).to_le_bytes())
            .unwrap();
        if number == 65 {
            memory.write_array(0x2200, 0x2100u64.to_le_bytes()).unwrap();
            memory.write_array(0x2208, 128u64.to_le_bytes()).unwrap();
        } else if number == 73 {
            memory.write_array(0x2200, fd.to_le_bytes()).unwrap();
            memory.write_array(0x2204, 1u32.to_le_bytes()).unwrap();
        }
        memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        let args = match number {
            137 => [0x2000, 0x2100, 0, 8, 0, 0],
            63 => [fd as u64, 0x2100, 128, 0, 0, 0],
            65 => [fd as u64, 0x2200, 1, 0, 0, 0],
            22 => [ep as u64, 0x2300, 1, u64::MAX, 0, 8],
            73 => [0x2200, 1, 0, 0, 0, 0],
            _ => [0x2010, 8, 0, 0, 0, 0],
        };
        let control = Arc::new(Control::new(100000));
        let epoch = crate::run_queue::Epoch::new(control.clone());
        for (pid, pc, signals, args, number) in [
            (1, 0x1000, &receiver, args, number),
            (2, 0x1100, &sender, [1, 1, 10, 0, 0, 0], 131),
        ] {
            let mut cpu = Cpu::new(pc, 0xb000);
            cpu.set_x(8, number as u64);
            cpu.set_x(21, 0x2400);
            for (i, a) in args.into_iter().enumerate() {
                cpu.set_x(i, a);
            }
            let mut snapshot = syscall_snapshot();
            snapshot.io_signals = signals.io.clone();
            snapshot.actions = signals.actions.shared();
            snapshot.io_routes = trames_kernel::signal::IoRoutes {
                directory: directory.clone(),
                ..Default::default()
            };
            if pid == 1 {
                snapshot.direct = trames_linux::DirectSyscalls::new(v.direct_descriptors())
                    .with_membership(v.shared_files());
            }
            epoch.add(crate::run_queue::Job::new(
                Work {
                    task: None,
                    pid,
                    cpu: cpu.into(),
                    memory: Some(Box::new(
                        memory.parallel_view(&mut Default::default()).unwrap(),
                    )),
                    control: control.clone(),
                    trace: Default::default(),
                    syscalls: Some(snapshot),
                    gpu: None,
                    audio: None,
                },
                1,
                0,
                None,
            ));
        }
        let mut pool = Pool::new(1);
        pool.ensure(0).unwrap();
        pool.launch(0, epoch.clone()).unwrap();
        assert!(
            matches!(
                pool.event_timeout(Duration::from_secs(5)).unwrap(),
                Some(Event::EpochStopped(0))
            ),
            "wait {number}"
        );
        let results = epoch.drain();
        let done = results.iter().find(|d| d.pid == 1).unwrap();
        let expected = match number {
            137 => 10,
            63 | 65 => 128,
            133 => 0u64.wrapping_sub(4),
            _ => 1,
        };
        assert_eq!(done.cpu.x(19), expected, "wait {number}");
        assert_eq!(done.stats.syscalls, if number == 133 { 2 } else { 1 });
        assert!(results.iter().all(|d| d.stats.serviced_syscalls == 0));
        assert_eq!(receiver.io.mask(), 1 << 9);
        drop(results);
        memory.publish_joined().unwrap();
        if number == 133 {
            assert_eq!(memory.read_u64(0x2400).unwrap(), 10);
        }
    }
}

#[test]
fn posix_timer_api_expiry_and_signal_return_use_the_only_worker_slot() {
    let mut memory = Memory::default();
    for (a, n) in [
        (0x1000, PAGE_SIZE),
        (0x2000, PAGE_SIZE),
        (0x8000, 3 * PAGE_SIZE),
    ] {
        memory.map(a, n, Permissions::RW).unwrap();
    }
    let mov = |r: u32, v: u32| 0xd2800000 | (v << 5) | r;
    let svc = 0xd4000001;
    let code = [
        mov(0, 1),
        mov(1, 0x2200),
        mov(2, 0x2300),
        mov(8, 107),
        svc,
        0xaa0003f3,
        0xb9400300,
        mov(1, 0),
        mov(2, 0x2100),
        mov(3, 0),
        mov(8, 110),
        svc,
        0xaa0003f4,
        mov(0, 0),
        mov(1, 0),
        mov(2, 0x2400),
        mov(3, 0),
        mov(8, 73),
        svc,
        0xaa0003f6,
        0xb9400300,
        mov(8, 111),
        svc,
        0xaa0003f7,
        mov(8, 93),
        svc,
    ];
    for (a, code) in [
        (0x1000, code.to_vec()),
        (0x1100, vec![0xf90002a0, mov(8, 139), svc]),
    ] {
        for (i, word) in code.into_iter().enumerate() {
            memory
                .write_array(a + i as u64 * 4, word.to_le_bytes())
                .unwrap();
        }
    }
    for (a, v) in [
        (0x2118, 10_000_000u64),
        (0x2200, 42),
        (0x2208, 10),
        (0x2400, 3600),
    ] {
        memory.write_array(a, v.to_le_bytes()).unwrap();
    }
    memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
    let timers = Arc::new(trames_kernel::timers::Timers::default());
    let mut snapshot = syscall_snapshot();
    snapshot.timers = Some(timers.clone());
    snapshot
        .io_routes
        .directory
        .publish_task(&snapshot.io_signals, 1, 1, 1);
    snapshot.actions.set(
        10,
        trames_kernel::signal::Action {
            handler: 0x1100,
            flags: 0x10000000,
            ..Default::default()
        },
    );
    let task = snapshot.io_signals.clone();
    let mut cpu = Cpu::new(0x1000, 0xb000);
    cpu.set_x(21, 0x2000);
    cpu.set_x(24, 0x2300);
    let control = Arc::new(Control::new(1000));
    let epoch = crate::run_queue::Epoch::new(control.clone());
    epoch.bind_timers(timers.clone());
    epoch.add(crate::run_queue::Job::new(
        Work {
            task: None,
            pid: 1,
            cpu: cpu.into(),
            memory: Some(Box::new(
                memory.parallel_view(&mut Default::default()).unwrap(),
            )),
            control,
            trace: Default::default(),
            syscalls: Some(snapshot),
            gpu: None,
            audio: None,
        },
        1,
        0,
        None,
    ));
    let mut pool = Pool::new(1);
    pool.ensure(0).unwrap();
    pool.launch(0, epoch.clone()).unwrap();
    assert!(matches!(
        pool.event_timeout(Duration::from_secs(5)).unwrap(),
        Some(Event::EpochStopped(0))
    ));
    let done = epoch.drain().pop().unwrap();
    assert_eq!(
        (
            done.cpu.x(19),
            done.cpu.x(20),
            done.cpu.x(22),
            done.cpu.x(23)
        ),
        (0, 0, 0u64.wrapping_sub(4), 0)
    );
    assert_eq!(done.stats.serviced_syscalls, 0);
    assert_eq!(done.stats.syscalls, 5);
    assert!(timers.next_deadline().is_none());
    assert_eq!(task.context.lock().unwrap().frames, 0);
    memory.publish_joined().unwrap();
    assert_eq!(memory.read_u64(0x2000).unwrap(), 10);
}
#[test]
fn masked_event_wait_signal_and_sigreturn_need_no_owner_service() {
    for number in [22, 72, 73, 441] {
        let mut v = trames_vfs::Vfs::default();
        let epoll = v.epoll_create(0).unwrap();
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.map(0x8000, 3 * PAGE_SIZE, Permissions::RW).unwrap();
        for (address, words) in [
            (
                0x1000,
                vec![0xd4000001u32, 0xaa0003f3, 0xd2800ba8, 0xd4000001],
            ),
            (0x1100, vec![0xf90002a0u32, 0xd2801168, 0xd4000001]),
        ] {
            for (i, word) in words.into_iter().enumerate() {
                memory
                    .write_array(address + i as u64 * 4, word.to_le_bytes())
                    .unwrap();
            }
        }
        memory.write_array(0x2100, 3600u64.to_le_bytes()).unwrap();
        memory.write_array(0x2200, 0x2210u64.to_le_bytes()).unwrap();
        memory.write_array(0x2208, 8u64.to_le_bytes()).unwrap();
        memory
            .write_array(0x2210, (1u64 << 11).to_le_bytes())
            .unwrap();
        memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        let mut snapshot = syscall_snapshot();
        snapshot.direct = trames_linux::DirectSyscalls::new(v.direct_descriptors())
            .with_task_signal(snapshot.io_signals.clone());
        snapshot.io_signals.context.lock().unwrap().mask = 1 << 9;
        snapshot.io_signals.publish_mask(1 << 9);
        snapshot.actions.set(
            10,
            trames_kernel::signal::Action {
                handler: 0x1100,
                flags: 0x10000000,
                ..Default::default()
            },
        );
        snapshot
            .io_signals
            .inbox
            .enqueue(10, Default::default())
            .unwrap();
        let task = snapshot.io_signals.clone();
        let mut cpu = Cpu::new(0x1000, 0xb000);
        cpu.set_x(8, number as u64);
        cpu.set_x(21, 0x2000);
        let args = match number {
            72 => [0, 0, 0, 0, 0x2100, 0x2200],
            73 => [0, 0, 0x2100, 0x2210, 8, 0],
            22 => [epoll as u64, 0x2300, 1, 3600000, 0x2210, 8],
            _ => [epoll as u64, 0x2300, 1, 0x2100, 0x2210, 8],
        };
        for (i, a) in args.iter().enumerate() {
            cpu.set_x(i, *a);
        }
        let control = Arc::new(Control::new(100));
        let epoch = crate::run_queue::Epoch::new(control.clone());
        epoch.add(crate::run_queue::Job::new(
            Work {
                task: None,
                pid: 1,
                cpu: cpu.into(),
                memory: Some(Box::new(
                    memory.parallel_view(&mut Default::default()).unwrap(),
                )),
                control,
                trace: Default::default(),
                syscalls: Some(snapshot),
                gpu: None,
                audio: None,
            },
            1,
            0,
            None,
        ));
        let mut pool = Pool::new(1);
        pool.ensure(0).unwrap();
        pool.launch(0, epoch.clone()).unwrap();
        assert!(
            matches!(
                pool.event_timeout(Duration::from_secs(5)).unwrap(),
                Some(Event::EpochStopped(0))
            ),
            "wait {number} did not retire"
        );
        let done = epoch.drain().pop().unwrap();
        assert_eq!(done.cpu.x(19), 0u64.wrapping_sub(4));
        assert_eq!(done.stats.syscalls, 2, "interrupted wait plus sigreturn");
        assert_eq!(done.stats.serviced_syscalls, 0);
        let state = *task.context.lock().unwrap();
        assert_eq!(state.mask, 1 << 9);
        assert_eq!(state.wait_mask, None);
        assert_eq!(state.frames, 0);
        memory.publish_joined().unwrap();
        assert_eq!(memory.read_u64(0x2000).unwrap(), 10);
    }
}
#[test]
fn host_console_releases_only_slot_and_retains_original_output_across_stop_and_fd_reuse() {
    struct Disk(Mutex<Option<(trames_vfs::FileWork, Arc<trames_linux::FileResult>)>>);
    impl trames_linux::FileExecutor for Disk {
        fn submit_file(&self, work: trames_vfs::FileWork, result: Arc<trames_linux::FileResult>) {
            *self.0.lock().unwrap() = Some((work, result));
        }
    }
    for cancel in [false, true] {
        let disk = Arc::new(Disk(Mutex::new(None)));
        let bytes = trames_vfs::CapturedBytes::default();
        let written = bytes.clone();
        let console = Arc::new(
            trames_vfs::ConsoleCallbacks::new(
                |_| Ok(Vec::new()),
                move |_, data| {
                    written.append(data);
                    Ok(data.len().min(1))
                },
                |_, events| (events, [0; 2]),
            )
            .host(),
        );
        let mut v = trames_vfs::Vfs::default();
        v.bind_console(console);
        let (mut source, mut memory) = direct_read_work(&v, 1);
        source.cpu.set_x(8, 64);
        source.cpu.set_x(2, 1);
        drop(source.memory.take());
        memory.write(0x2000, b"x").unwrap();
        source.memory = Some(Box::new(
            memory.parallel_view(&mut Default::default()).unwrap(),
        ));
        source.syscalls.as_mut().unwrap().direct =
            trames_linux::DirectSyscalls::new(v.direct_descriptors())
                .with_membership(v.shared_files())
                .with_paths(v.path_queries())
                .with_file_executor(disk.clone());
        let control = source.control.clone();
        let epoch = crate::run_queue::Epoch::new(control.clone());
        epoch.add(crate::run_queue::Job::new(source, 1, 0, None));
        epoch.add(crate::run_queue::Job::new(
            work(2, &[0xd4000001], 0, control),
            1,
            0,
            None,
        ));
        let mut pool = Pool::new(1);
        pool.ensure(0).unwrap();
        pool.launch(0, epoch.clone()).unwrap();
        assert!(matches!(
            pool.event_timeout(Duration::from_secs(5)).unwrap(),
            Some(Event::EpochStopped(0))
        ));
        let mut done = epoch.drain();
        let source = done.remove(done.iter().position(|d| d.pid == 1).unwrap());
        assert_eq!(
            done[0].stats.instructions, 1,
            "the only CPU executes its peer while native bytes are queued"
        );
        assert_eq!(
            source.stats.syscalls,
            0,
            "x0={} outcome={:?} queued={} bytes={:?}",
            source.cpu.x(0),
            source.entry.outcome,
            disk.0.lock().unwrap().is_some(),
            bytes
        );
        assert_eq!(source.stats.serviced_syscalls, 0);
        assert!(
            bytes.is_empty(),
            "native write must not execute on the CPU worker"
        );
        memory.publish_joined().unwrap();
        let pending = source
            .io
            .into_retry()
            .unwrap()
            .held
            .take_file()
            .expect("retain original file completion");
        v.close(1).unwrap();
        assert_eq!(v.eventfd(99, 0).unwrap(), 1);
        let (work, result) = disk
            .0
            .lock()
            .unwrap()
            .take()
            .expect("existing file executor must receive native console bytes");
        if cancel {
            drop(pending);
            result.complete(work.run());
        } else {
            result.complete(work.run());
            // A single result application after stop consumes no replacement FD.
            let reply = trames_linux::DirectSyscalls::default().start_retained_file(
                pending,
                64,
                [1, 0x2000, 1, 0, 0, 0],
                &mut memory,
                1,
                &epoch.io_target,
            );
            assert!(matches!(reply, trames_linux::IoAttempt::Complete(Ok(1))));
        }
        assert_eq!(bytes.snapshot(), b"x");
        assert_eq!(v.read(1, 8).unwrap(), 99u64.to_le_bytes());
    }
}
#[test]
fn aio_releases_the_only_slot_and_retains_its_batch_across_cohort_handoff() {
    struct Disk(Mutex<Option<(trames_vfs::FileWork, Arc<trames_linux::FileResult>)>>);
    impl trames_linux::FileExecutor for Disk {
        fn submit_file(&self, work: trames_vfs::FileWork, result: Arc<trames_linux::FileResult>) {
            *self.0.lock().unwrap() = Some((work, result));
        }
    }
    let disk = Arc::new(Disk(Mutex::new(None)));
    let mut v = trames_vfs::Vfs::default();
    v.import_file(b"/data", b"payload".to_vec()).unwrap();
    let fd = v.open_at(trames_vfs::AT_FDCWD, b"/data", 0, 0).unwrap();
    let aio = trames_linux::Aio::default();
    let mut memory = Memory::default();
    memory.map(0x1000, 3 * PAGE_SIZE, Permissions::RW).unwrap();
    for (i, word) in [0xaa0003f3u32, 0xd2800ba8, 0xd4000001]
        .into_iter()
        .enumerate()
    {
        memory
            .write_array(0x1000 + i as u64 * 4, word.to_le_bytes())
            .unwrap();
    }
    memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
    let direct = || {
        trames_linux::DirectSyscalls::new(v.direct_descriptors())
            .with_paths(v.path_queries())
            .with_aio(aio.clone(), v.native_events())
            .with_file_executor(disk.clone())
    };
    let control = Arc::new(Control::new(1000));
    let epoch = crate::run_queue::Epoch::new(control.clone());
    assert!(matches!(
        direct().start(
            0,
            [8, 0x2000, 0, 0, 0, 0],
            &mut memory,
            1,
            &epoch.io_target,
            None
        ),
        Some(trames_linux::IoAttempt::Complete(Ok(0)))
    ));
    let context = u64::from_le_bytes(memory.read_array(0x2000).unwrap());
    let mut cb = [0; 64];
    cb[20..24].copy_from_slice(&fd.to_le_bytes());
    cb[24..32].copy_from_slice(&0x3000u64.to_le_bytes());
    cb[32..40].copy_from_slice(&7u64.to_le_bytes());
    memory.write_array(0x2100, cb).unwrap();
    memory.write_array(0x2200, 0x2100u64.to_le_bytes()).unwrap();
    let pending = match direct()
        .start(
            2,
            [context, 1, 0x2200, 0, 0, 0],
            &mut memory,
            1,
            &epoch.io_target,
            None,
        )
        .unwrap()
    {
        trames_linux::IoAttempt::Blocked(p) => p,
        _ => panic!("disk work must park"),
    };
    let mut snapshot = syscall_snapshot();
    snapshot.direct = direct();
    let source = Work {
        task: None,
        pid: 1,
        cpu: Cpu::new(0x1000, 0).into(),
        memory: Some(Box::new(
            memory.parallel_view(&mut Default::default()).unwrap(),
        )),
        control: control.clone(),
        trace: Default::default(),
        syscalls: Some(snapshot),
        gpu: None,
        audio: None,
    };
    let mut source = crate::run_queue::Job::new(source, 1, 0, None);
    source.io = crate::run_queue::Io::Armed(pending);
    epoch.add(source);
    epoch.add(crate::run_queue::Job::new(
        work(2, &[0xd4000001], 0, control),
        1,
        0,
        None,
    ));
    let mut pool = Pool::new(1);
    pool.ensure(0).unwrap();
    pool.launch(0, epoch.clone()).unwrap();
    assert!(matches!(
        pool.event_timeout(Duration::from_secs(5)).unwrap(),
        Some(Event::EpochStopped(0))
    ));
    let mut results = epoch.drain();
    let source = results.remove(results.iter().position(|d| d.pid == 1).unwrap());
    assert_eq!(
        results[0].stats.instructions, 1,
        "peer must use the only slot while disk is pending"
    );
    assert!(source.io.retry().unwrap().held.aio().is_some());
    assert_eq!(source.stats.serviced_syscalls, 0);
    memory.publish_joined().unwrap();
    let (work, result) = disk.0.lock().unwrap().take().unwrap();
    result.complete(work.run());
    let control = Arc::new(Control::new(1000));
    let epoch = crate::run_queue::Epoch::new(control.clone());
    let mut snapshot = syscall_snapshot();
    snapshot.direct = direct();
    let work = Work {
        task: None,
        pid: 1,
        cpu: source.cpu,
        memory: Some(Box::new(
            memory.parallel_view(&mut Default::default()).unwrap(),
        )),
        control,
        trace: Default::default(),
        syscalls: Some(snapshot),
        gpu: None,
        audio: None,
    };
    let mut job = crate::run_queue::Job::new(work, 1, 0, None);
    job.io = crate::run_queue::Io::detached(source.io.into_retry().unwrap());
    epoch.add(job);
    pool.launch(0, epoch.clone()).unwrap();
    assert!(matches!(
        pool.event_timeout(Duration::from_secs(5)).unwrap(),
        Some(Event::EpochStopped(0))
    ));
    let done = epoch.drain().pop().unwrap();
    assert_eq!(done.cpu.x(19), 1);
    assert_eq!(done.stats.syscalls, 1);
    assert_eq!(done.stats.serviced_syscalls, 0);
    memory.publish_joined().unwrap();
    assert_eq!(memory.read_array::<7>(0x3000).unwrap(), *b"payload");
}

#[test]
fn futex2_page_wait_releases_the_only_slot_and_retains_input_through_source_return() {
    faulting_wait(449);
}

#[test]
fn legacy_futex_page_wait_releases_the_only_slot_before_registration() {
    faulting_wait(98);
}

#[test]
fn sleep_page_wait_keeps_the_original_seconds_across_source_return() {
    faulting_wait(101);
    faulting_wait(115);
}

fn faulting_wait(number: u64) {
    struct Backing {
        wait: Arc<trames_memory::PageWait>,
        page: Arc<trames_memory::SharedPage>,
    }
    impl trames_memory::PageSource for Backing {
        fn load(&self) -> Result<Arc<trames_memory::SharedPage>, MemoryError> {
            if self.wait.ready() {
                Ok(self.page.clone())
            } else {
                Err(self.wait.fault(0))
            }
        }
    }
    struct Page(Arc<Backing>);
    impl PageBacking for Page {
        fn check(&self, _: u64) -> Result<(), MemoryError> {
            Ok(())
        }
        fn cpu_borrow_safe(&self) -> bool {
            true
        }
        fn native_resident(&self) -> bool {
            self.0.wait.ready()
        }
        fn page_source(&self) -> Option<Arc<dyn trames_memory::PageSource>> {
            Some(self.0.clone())
        }
        fn parallel_key(&self) -> Option<(u64, u64)> {
            Some((1234, 0))
        }
        fn read(&self, offset: usize, bytes: &mut [u8]) -> Result<(), MemoryError> {
            use trames_memory::PageSource;
            self.0.load()?.copy_read(offset, bytes);
            Ok(())
        }
        fn write(&self, offset: usize, bytes: &[u8]) -> Result<(), MemoryError> {
            use trames_memory::PageSource;
            self.0.load()?.copy_write(offset, bytes);
            Ok(())
        }
        fn sync(&self) -> Result<(), MemoryError> {
            Ok(())
        }
        fn version(&self) -> u64 {
            0
        }
        fn writable(&self) -> bool {
            true
        }
        fn next_page(&self, _: u64) -> Result<Arc<dyn PageBacking>, MemoryError> {
            Err(MemoryError::InvalidRange)
        }
    }
    let page = Arc::new(Backing {
        wait: Arc::default(),
        page: Arc::new(trames_memory::SharedPage::new([0; PAGE_SIZE as usize])),
    });
    let mut memory = Memory::default();
    memory.map(0x1000, PAGE_SIZE * 2, Permissions::RW).unwrap();
    memory
        .map_backed(
            0x3000,
            vec![Arc::new(Page(page.clone()))],
            true,
            Permissions::RW,
            false,
        )
        .unwrap();
    for (i, op) in [0xaa0003f3u32, 0xd2800ba8, 0xd4000001]
        .into_iter()
        .enumerate()
    {
        memory
            .write_array(0x1000 + i as u64 * 4, op.to_le_bytes())
            .unwrap();
    }
    memory.write_array(0x2008, 0x3000u64.to_le_bytes()).unwrap();
    memory.write_array(0x2010, 130u32.to_le_bytes()).unwrap();
    let mut snapshot = syscall_snapshot();
    snapshot.futex.vm = 7;
    let table = snapshot.futex.table.clone();
    let mut policy = snapshot.seccomp.clone();
    let control = Arc::new(Control::new(1000));
    let epoch = crate::run_queue::Epoch::new(control.clone());
    let mut cpu = Cpu::new(0x1000, 0);
    cpu.set_x(8, number);
    match number {
        449 => {
            cpu.set_x(0, 0x2000);
            cpu.set_x(1, 1);
        }
        98 => {
            cpu.set_x(0, 0x3000);
            cpu.set_x(1, 128);
        }
        101 => cpu.set_x(0, 0x2ff8),
        115 => {
            cpu.set_x(0, 1);
            cpu.set_x(1, 1);
            cpu.set_x(2, 0x2ff8);
        }
        _ => unreachable!(),
    }
    let source = Work {
        task: None,
        pid: 1,
        cpu: cpu.into(),
        memory: Some(Box::new(
            memory.parallel_view(&mut Default::default()).unwrap(),
        )),
        control: control.clone(),
        trace: Default::default(),
        syscalls: Some(snapshot),
        gpu: None,
        audio: None,
    };
    let mut source = crate::run_queue::Job::new(source, 1, 0, None);
    source.entry.outcome = Some(SliceOutcome::Syscall { instructions: 0 });
    epoch.add(source);
    epoch.add(crate::run_queue::Job::new(
        work(2, &[0xd4000001], 0, control),
        1,
        0,
        None,
    ));
    let mut pool = Pool::new(1);
    pool.ensure(0).unwrap();
    pool.launch(0, epoch.clone()).unwrap();
    assert!(matches!(
        pool.event_timeout(Duration::from_secs(5)).unwrap(),
        Some(Event::EpochStopped(0))
    ));
    let mut results = epoch.drain();
    let source = results.remove(results.iter().position(|d| d.pid == 1).unwrap());
    assert_eq!(
        results[0].stats.instructions, 1,
        "peer must use the sole slot during the page wait"
    );
    assert!(source.entry.import.is_some());
    assert!(source.entry.decision.is_some());
    assert_eq!(source.stats.syscalls, 0);
    assert_eq!(table.wake((0, 7, 0x3000), 1, 1), 0);
    memory.publish_joined().unwrap();
    // Re-reading the accepted prefix would redirect the vector or
    // turn the zero-duration sleep into an invalid negative timespec.
    // A policy published while the import is parked applies only to the
    // next syscall. It cannot revoke this accepted architectural entry.
    use trames_kernel::seccomp::{Filter, Instruction};
    policy.push(Arc::new(
        Filter::validate(vec![
            Instruction {
                code: 0x20,
                yes: 0,
                no: 0,
                value: 0,
            },
            Instruction {
                code: 0x15,
                yes: 0,
                no: 1,
                value: number as u32,
            },
            Instruction {
                code: 6,
                yes: 0,
                no: 0,
                value: 0x5000d,
            },
            Instruction {
                code: 6,
                yes: 0,
                no: 0,
                value: 0x7fff0000,
            },
        ])
        .unwrap(),
    ));
    memory.write_array(0x2008, 0x2000u64.to_le_bytes()).unwrap();
    memory.write_array(0x2ff8, u64::MAX.to_le_bytes()).unwrap();
    page.wait.finish();
    let control = Arc::new(Control::new(1000));
    let epoch = crate::run_queue::Epoch::new(control.clone());
    let mut snapshot = syscall_snapshot();
    snapshot.futex.vm = 7;
    snapshot.futex.table = table.clone();
    snapshot.seccomp = policy;
    let source_work = Work {
        task: None,
        pid: 1,
        cpu: source.cpu,
        memory: Some(Box::new(
            memory.parallel_view(&mut Default::default()).unwrap(),
        )),
        control: control.clone(),
        trace: source.trace,
        syscalls: Some(snapshot),
        gpu: None,
        audio: None,
    };
    let mut job = crate::run_queue::Job::new(source_work, 1, 0, None);
    job.entry = source.entry;
    epoch.add(job);
    if matches!(number, 449 | 98) {
        let mov = |r: u32, v: u32| 0xd2800000 | (v << 5) | r;
        let mut peer = work(
            2,
            &[
                mov(0, 0x3000),
                mov(1, 1),
                mov(2, 1),
                mov(3, 130),
                mov(8, 454),
                0xd4000001,
                mov(8, 93),
                0xd4000001,
            ],
            0,
            control,
        );
        let mut snapshot = syscall_snapshot();
        snapshot.futex.vm = 7;
        snapshot.futex.table = table;
        peer.syscalls = Some(snapshot);
        epoch.add(crate::run_queue::Job::new(peer, 1, 0, None));
    }
    pool.launch(0, epoch.clone()).unwrap();
    assert!(matches!(
        pool.event_timeout(Duration::from_secs(5)).unwrap(),
        Some(Event::EpochStopped(0))
    ));
    let results = epoch.drain();
    let source = results.iter().find(|d| d.pid == 1).unwrap();
    assert_eq!(source.cpu.x(19), 0);
    assert_eq!(source.stats.syscalls, 1);
    assert!(source.entry.import.is_none());
    memory.publish_joined().unwrap();
}

#[test]
fn accepted_syscall_completes_without_another_userspace_credit() {
    let control = Arc::new(Control::new(1));
    assert_eq!(control.claim(), Some(1));
    let epoch = crate::run_queue::Epoch::new(control.clone());
    let mut item = work(1, &[0xd4000001], 7, control);
    item.cpu.set_x(8, 172);
    item.syscalls = Some(syscall_snapshot());
    let mut task = crate::run_queue::Job::new(item, 1, 0, None);
    task.entry.outcome = Some(SliceOutcome::Syscall { instructions: 1 });
    epoch.add(task);
    let mut pool = Pool::new(1);
    pool.ensure(0).unwrap();
    pool.launch(0, epoch.clone()).unwrap();
    assert!(matches!(
        pool.event_timeout(Duration::from_secs(5)).unwrap(),
        Some(Event::EpochStopped(0))
    ));
    let done = epoch.drain().pop().unwrap();
    assert_eq!((done.cpu.x(0), done.cpu.pc), (21, 0x1000));
    assert_eq!(
        (
            done.stats.syscalls,
            done.stats.instructions,
            done.stats.chunks
        ),
        (1, 0, 0)
    );
    assert!(done.entry.decision.is_none());
}

#[test]
fn restart_sleep_keeps_the_deadline_across_maintenance_and_close() {
    use crate::run_queue::{Epoch, Job, WaitState};
    let control = Arc::new(Control::new(1));
    let epoch = Epoch::new(control.clone());
    let mut item = work(1, &[0xd4000001], 0, control.clone());
    item.cpu.set_x(8, 101);
    item.syscalls = Some(syscall_snapshot());
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut task = Job::new(
        item,
        1,
        0,
        Some(WaitState::Sleep {
            deadline,
            remaining: 0x2140,
        }),
    );
    task.sleep_stop_generation = task.sleep_stop_generation.wrapping_sub(1);
    assert!(task.restart_sleep_after_stop());
    assert_eq!(task.work.cpu.x(8), 128);
    task.request_checkpoint(SliceOutcome::Yield { instructions: 0 });
    assert_eq!(task.checkpoint_syscall(), None);
    epoch.add(task);
    epoch.stop();
    let done = epoch.drain().pop().unwrap();
    assert!(matches!(
        done.entry.outcome,
        Some(SliceOutcome::Syscall { instructions: 0 })
    ));
    assert!(done.waiting.is_none());
    let mut item = work(1, &[0xd4000001], 0, control);
    item.cpu = done.cpu;
    item.syscalls = Some(syscall_snapshot());
    let mut task = Job::new(item, 1, 0, None);
    task.entry = done.entry;
    let outcome = task.entry.outcome.take().unwrap();
    crate::syscall_dispatch::execute(&mut task, &mut Memory::default(), None, 0, outcome);
    assert!(
        matches!(task.waiting, Some(WaitState::Sleep { deadline: d, remaining: 0x2140 }) if d == deadline)
    );
    assert!(task.entry.restart.is_none() && task.entry.decision.is_none());
    // A second stop can overlap the restart itself. An elapsed sleep must
    // retire on entry even if the stop generation has advanced again.
    task.waiting = Some(WaitState::Sleep {
        deadline: Instant::now(),
        remaining: 0x2140,
    });
    task.sleep_stop_generation = task.sleep_stop_generation.wrapping_sub(1);
    assert!(task.restart_sleep_after_stop());
    task.sleep_stop_generation = task.sleep_stop_generation.wrapping_sub(1);
    let outcome = task.entry.outcome.take().unwrap();
    crate::syscall_dispatch::execute(&mut task, &mut Memory::default(), None, 0, outcome);
    assert!(task.waiting.is_none() && task.entry.restart.is_none());
    assert!(!task.restart_sleep_after_stop());
    assert_eq!(task.work.cpu.x(0), 0);
}

#[test]
fn accepted_syscall_and_fault_are_dispatched_without_executing_past_them() {
    let mut pool = Pool::new(1);
    pool.ensure(0).unwrap();
    let control = Arc::new(Control::new(100));
    let epoch = crate::run_queue::Epoch::new(control.clone());
    // The previous engine already accepted getpid; the PC is at mov x19,x0.
    let mut task = work(1, &[0xaa0003f3, 0xd2800ba8, 0xd4000001], 7, control);
    task.cpu.set_x(8, 172);
    task.syscalls = Some(syscall_snapshot());
    let mut task = crate::run_queue::Job::new(task, 1, 0, None);
    task.entry.outcome = Some(SliceOutcome::Syscall { instructions: 0 });
    epoch.add(task);
    pool.launch(0, epoch.clone()).unwrap();
    assert!(matches!(
        pool.event_timeout(Duration::from_secs(5)).unwrap(),
        Some(Event::EpochStopped(0))
    ));
    let done = epoch.drain().pop().unwrap();
    assert_eq!(
        (
            done.cpu.x(19),
            done.stats.syscalls,
            done.stats.instructions,
            done.stats.chunks
        ),
        (21, 1, 3, 1)
    );
    assert!(matches!(
        done.entry.outcome,
        Some(SliceOutcome::Syscall { .. })
    ));

    let control = Arc::new(Control::new(100));
    let epoch = crate::run_queue::Epoch::new(control.clone());
    let mut task = crate::run_queue::Job::new(work(1, &[0xd4000001], 0, control), 1, 0, None);
    task.entry.outcome = Some(SliceOutcome::Fault(trames_engine::CpuFault::Host(
        "accepted fault".into(),
    )));
    epoch.add(task);
    pool.launch(0, epoch.clone()).unwrap();
    assert!(matches!(
        pool.event_timeout(Duration::from_secs(5)).unwrap(),
        Some(Event::EpochStopped(0))
    ));
    let done = epoch.drain().pop().unwrap();
    assert_eq!(
        (done.cpu.pc, done.stats.instructions, done.stats.chunks),
        (0x1000, 0, 0)
    );
    assert!(
        matches!(done.entry.outcome, Some(SliceOutcome::Fault(trames_engine::CpuFault::Host(ref error))) if error == "accepted fault")
    );
}

#[test]
fn accepted_native_exit_enters_its_body_once_on_the_worker() {
    let mut pool = Pool::new(1);
    pool.ensure(0).unwrap();
    let control = Arc::new(Control::new(100));
    let epoch = crate::run_queue::Epoch::new(control.clone());
    let (mut task, mut memory) = native_work(3, [0x2000, 0x6b, 128], Permissions::RW, control);
    task.cpu.pc = 0x100c;
    task.cpu.set_x(16, trames_accel::native::PROFILE);
    task.cpu.set_x(17, 3);
    let mut task = crate::run_queue::Job::new(task, 1, 0, None);
    task.entry.outcome = Some(SliceOutcome::NativeCall {
        instructions: 0,
        pc: 0x100c,
        module: trames_accel::native::PROFILE,
        function: 3,
    });
    epoch.add(task);
    pool.launch(0, epoch.clone()).unwrap();
    assert!(matches!(
        pool.event_timeout(Duration::from_secs(5)).unwrap(),
        Some(Event::EpochStopped(0))
    ));
    let done = epoch.drain().pop().unwrap();
    assert_eq!(
        (
            done.stats.native.calls,
            done.stats.native.worker_calls,
            done.stats.instructions,
            done.stats.chunks
        ),
        (1, 1, 3, 1)
    );
    assert_eq!(done.cpu.pc, 0x1018);
    memory.publish_joined().unwrap();
    assert_eq!(memory.read_array::<128>(0x2000).unwrap(), [0x6b; 128]);
}
#[test]
fn shared_futex_alias_requeue_and_wake_release_one_slot_with_exact_svc_retirement() {
    let mut parent = Memory::default();
    parent.map(0x1000, 2 * PAGE_SIZE, Permissions::RW).unwrap();
    parent
        .map_shared_anonymous(0x3000, PAGE_SIZE, Permissions::RW, false)
        .unwrap();
    for (base, words) in [
        (0x1000, &[0xd4000001u32, 0xd2800ba8, 0xd4000001][..]),
        (
            0x2000,
            &[
                0xd4000001u32,
                0xaa0003f3,
                0xaa0403e0,
                0xd2800141,
                0xd2800022,
                0xd2800045,
                0xd4000001,
                0xaa0003f4,
                0xd2800f88,
                0xd4000001,
                0x14000000,
            ][..],
        ),
    ] {
        for (i, word) in words.iter().enumerate() {
            parent
                .write_array(base + i as u64 * 4, word.to_le_bytes())
                .unwrap();
        }
    }
    parent
        .protect(0x1000, 2 * PAGE_SIZE, Permissions::RX)
        .unwrap();
    let mut child = parent.clone();
    child
        .remap(0x3000, PAGE_SIZE, 0x5000, PAGE_SIZE, false)
        .unwrap();
    let mut registry = Default::default();
    let views = [
        parent.parallel_view(&mut registry).unwrap(),
        child.parallel_view(&mut registry).unwrap(),
    ];
    let table = crate::futex::Futexes::default();
    let control = Arc::new(Control::new(1000));
    let epoch = crate::run_queue::Epoch::unpreempted(control.clone());
    for (i, view) in views.into_iter().enumerate() {
        let mut cpu = Cpu::new(if i == 0 { 0x1000 } else { 0x2000 }, 0);
        let args = if i == 0 {
            [0x3000, 9, 0, 0, 0, 2]
        } else {
            [0x5000, 4, 0, 1, 0x5004, 0]
        };
        cpu.set_x(8, 98);
        for (r, value) in args.into_iter().enumerate() {
            cpu.set_x(r, value);
        }
        let mut snapshot = syscall_snapshot();
        snapshot.futex = crate::futex::Authority::new(table.clone(), i as u64 + 10);
        epoch.add(crate::run_queue::Job::new(
            Work {
                task: None,
                audio: None,
                gpu: None,
                pid: i as u32 + 1,
                cpu: cpu.into(),
                memory: Some(Box::new(view)),
                control: control.clone(),
                trace: Default::default(),
                syscalls: Some(snapshot),
            },
            1,
            0,
            None,
        ));
    }
    let mut pool = Pool::new(1);
    pool.ensure(0).unwrap();
    pool.launch(0, epoch.clone()).unwrap();
    assert!(matches!(
        pool.event_timeout(Duration::from_secs(5)).unwrap(),
        Some(Event::EpochStopped(0))
    ));
    let mut results = epoch.drain();
    results.sort_by_key(|r| r.pid);
    assert_eq!(results.len(), 2);
    assert_eq!((results[0].stats.waits, results[0].stats.resumes), (1, 1));
    assert_eq!(
        (results[1].cpu.x(19), results[1].cpu.x(20)),
        (1, 1),
        "wake pc={:#x} x0={} x8={} outcome={:?}",
        results[1].cpu.pc,
        results[1].cpu.x(0),
        results[1].cpu.x(8),
        results[1].entry.outcome
    );
    assert_eq!(
        (
            results[1].stats.futex_requeues,
            results[1].stats.futex_wakes
        ),
        (1, 1),
        "wake pc={:#x} x0={} x8={} outcome={:?}",
        results[1].cpu.pc,
        results[1].cpu.x(0),
        results[1].cpu.x(8),
        results[1].entry.outcome
    );
    assert_eq!(
        results.iter().map(|r| r.stats.instructions).sum::<u64>(),
        13
    );
    assert_eq!(control.budget.available(), 987);
    assert!(results
        .iter()
        .all(|r| r.stats.serviced_syscalls == 0 && r.waiting.is_none()));
}

#[test]
fn uncontended_sched_yield_keeps_one_assignment_per_execution_slot() {
    for slots in [1, 20] {
        let control = Arc::new(Control::new(u64::MAX));
        let epoch = crate::run_queue::Epoch::unpreempted(control.clone());
        let mut pool = Pool::new(slots);
        for slot in 0..slots {
            let pid = slot as u32 + 1;
            let mut caller = work(
                pid,
                &[
                    0xd2800f88, // mov x8,#124
                    0xd4000001, // yield: svc #0
                    0xf1000673, // subs x19,x19,#1
                    0x54ffffc1, // b.ne yield
                    0xd2800ba8, // mov x8,#93
                    0xd2800000, // mov x0,#0
                    0xd4000001, // exit(0)
                ],
                0,
                control.clone(),
            );
            caller.cpu.set_x(19, 256);
            let mut snapshot = syscall_snapshot();
            let signals = trames_kernel::signal::Signals::default()
                .prepare_task()
                .unwrap();
            signals.io.scheduling.set_affinity(1 << slot);
            let mut credentials = trames_vfs::Credentials::default();
            credentials.caps.effective &= !(1 << trames_vfs::capabilities::KILL);
            signals.io.credentials().publish(&credentials);
            signals.bind_policy(&trames_vfs::PidNamespace::default());
            snapshot.io_signals = signals.io.clone();
            snapshot
                .io_routes
                .directory
                .publish_task(&snapshot.io_signals, pid, pid, pid);
            let vfs = trames_vfs::Vfs::default();
            snapshot.exit_files = Some(vfs.file_table_owner());
            caller.syscalls = Some(snapshot);
            epoch.add(crate::run_queue::Job::new(caller, 1 << slot, slot, None));
            pool.ensure(slot).unwrap();
        }
        for slot in 0..slots {
            pool.launch(slot, epoch.clone()).unwrap();
        }
        for _ in 0..slots {
            assert!(matches!(
                pool.event_timeout(Duration::from_secs(5)).unwrap(),
                Some(Event::EpochStopped(_))
            ));
        }
        let results = epoch.drain();
        assert_eq!(results.len(), slots);
        for done in results {
            assert_eq!(done.thread_exit, Some(0), "slots={slots} pid={} worker={} pc={:#x} x19={} calls={} assignments={} outcome={:?}", done.pid, done.stats.worker, done.cpu.pc, done.cpu.x(19), done.stats.syscalls, done.stats.assignments, done.entry.outcome);
            assert_eq!(done.stats.syscalls, 257);
            assert_eq!(done.stats.assignments, 1, "pid {} left its slot", done.pid);
            assert_eq!(done.stats.yields, 0, "no eligible guest competitor");
            assert_eq!(done.stats.worker, done.pid as usize - 1);
        }
    }
}

#[test]
fn cohort_wait_wake_and_yield_release_one_host_slot_without_a_checkpoint() {
    let mut memory = Memory::default();
    memory.map(0x1000, 3 * PAGE_SIZE, Permissions::RW).unwrap();
    for (base, words) in [
        (0x1000, &[0xd4000001u32, 0xd2800ba8, 0xd4000001][..]),
        (
            0x2000,
            &[
                0xd280054a, 0xb900000a, 0xd4000001, 0xaa0003f3, 0xd2800f88, 0xd4000001, 0x14000000,
            ][..],
        ),
    ] {
        for (i, word) in words.iter().enumerate() {
            memory
                .write_array(base + i as u64 * 4, word.to_le_bytes())
                .unwrap();
        }
    }
    memory
        .protect(0x1000, 2 * PAGE_SIZE, Permissions::RX)
        .unwrap();
    let mut first = memory.parallel_view(&mut Default::default()).unwrap();
    let mut second = first.clone();
    // SAFETY: the test owns every Memory root and both Views. It accesses
    // no coordinator bytes until the cohort has stopped and dropped Views.
    assert!(unsafe { View::try_private_epoch(&mut [&mut first, &mut second]) });
    let table = crate::futex::Futexes::default();
    let control = Arc::new(Control::new(1000));
    let epoch = crate::run_queue::Epoch::unpreempted(control.clone());
    for (pid, pc, op, value, view) in [(1, 0x1000, 128, 0, first), (2, 0x2000, 129, 1, second)] {
        let mut cpu = Cpu::new(pc, 0);
        for (reg, value) in [(8, 98), (0, 0x3000), (1, op), (2, value)] {
            cpu.set_x(reg, value);
        }
        let mut snapshot = syscall_snapshot();
        snapshot.futex = crate::futex::Authority::new(table.clone(), 1);
        epoch.add(crate::run_queue::Job::new(
            Work {
                task: None,
                audio: None,
                gpu: None,
                pid,
                cpu: cpu.into(),
                memory: Some(Box::new(view)),
                control: control.clone(),
                trace: Default::default(),
                syscalls: Some(snapshot),
            },
            1,
            0,
            None,
        ));
    }
    let mut pool = Pool::new(1);
    pool.ensure(0).unwrap();
    pool.launch(0, epoch.clone()).unwrap();
    assert!(matches!(
        pool.event_timeout(Duration::from_secs(5)).unwrap(),
        Some(Event::EpochStopped(0))
    ));
    let mut results = epoch.drain();
    results.sort_by_key(|d| d.pid);
    assert_eq!(results.len(), 2);
    assert_eq!(
        (
            results[0].stats.waits,
            results[0].stats.resumes,
            results[1].stats.yields
        ),
        (1, 1, 1)
    );
    assert_eq!(results[0].cpu.x(0), 0);
    assert_eq!(
        results[1].cpu.x(19),
        1,
        "wake pc={:#x} x0={} x8={} outcome={:?}",
        results[1].cpu.pc,
        results[1].cpu.x(0),
        results[1].cpu.x(8),
        results[1].entry.outcome
    );
    assert_eq!(results.iter().map(|r| r.stats.instructions).sum::<u64>(), 9);
    assert_eq!(control.budget.available(), 991);
    assert_eq!(results.iter().map(|r| r.stats.assignments).sum::<u64>(), 3);
    assert!(results
        .iter()
        .all(|r| r.stats.serviced_syscalls == 0 && r.waiting.is_none()));
    memory.publish_joined().unwrap();
    assert_eq!(u32::from_le_bytes(memory.read_array(0x3000).unwrap()), 42);
}

#[test]
fn byte_resource_and_epoll_handoff_release_one_slot_and_retire_each_svc_once() {
    // Pipe, eventfd, pipe epoll, Unix read/write, Unix epoll, Unix send/recv.
    for mode in 0..6 {
        let mut vfs = trames_vfs::Vfs::default();
        let (read, write, syscall, count) = if mode == 1 {
            let event = vfs.eventfd(0, 0).unwrap();
            (event, event, 63, 8)
        } else {
            let [read, write] = if mode >= 3 {
                vfs.socketpair(1, 1, 0).unwrap()
            } else {
                vfs.pipe(0).unwrap()
            };
            if matches!(mode, 2 | 4) {
                let ep = vfs.epoll_create(0).unwrap();
                vfs.epoll_ctl(ep, 1, read, 0xc0000001, 42).unwrap();
                (ep, write, 22, 1)
            } else {
                (read, write, if mode == 5 { 207 } else { 63 }, 1)
            }
        };
        let mut memory = Memory::default();
        memory.map(0x1000, 3 * PAGE_SIZE, Permissions::RW).unwrap();
        for (base, words) in [
            (0x1000, &[0xd4000001u32, 0xd2800ba8, 0xd4000001][..]),
            (
                0x2000,
                &[0xd4000001, 0xaa0003f3, 0xd2800f88, 0xd4000001, 0x14000000][..],
            ),
        ] {
            for (i, word) in words.iter().enumerate() {
                memory
                    .write_array(base + i as u64 * 4, word.to_le_bytes())
                    .unwrap();
            }
        }
        memory.write_array(0x3100, 1u64.to_le_bytes()).unwrap();
        memory
            .protect(0x1000, 2 * PAGE_SIZE, Permissions::RX)
            .unwrap();
        let mut first = memory.parallel_view(&mut Default::default()).unwrap();
        let mut second = first.clone();
        // SAFETY: test owns every root/View; no owner byte access until drain.
        assert!(unsafe { View::try_private_epoch(&mut [&mut first, &mut second]) });
        let control = Arc::new(Control::new(100));
        let epoch = crate::run_queue::Epoch::unpreempted(control.clone());
        for (pid, pc, fd, number, address, view) in [
            (1, 0x1000, read, syscall, 0x3200, first),
            (
                2,
                0x2000,
                write,
                if mode == 5 { 206 } else { 64 },
                0x3100,
                second,
            ),
        ] {
            let mut cpu = Cpu::new(pc, 0);
            for (reg, value) in [
                (8, number),
                (0, fd as u64),
                (1, address),
                (2, count),
                (
                    3,
                    if matches!(number, 206 | 207) {
                        0
                    } else {
                        u64::MAX
                    },
                ),
            ] {
                cpu.set_x(reg, value);
            }
            let mut snapshot = syscall_snapshot();
            snapshot.direct = trames_linux::DirectSyscalls::new(vfs.direct_descriptors());
            epoch.add(crate::run_queue::Job::new(
                Work {
                    task: None,
                    audio: None,
                    gpu: None,
                    pid,
                    cpu: cpu.into(),
                    memory: Some(Box::new(view)),
                    control: control.clone(),
                    trace: Default::default(),
                    syscalls: Some(snapshot),
                },
                1,
                0,
                None,
            ));
        }
        let mut pool = Pool::new(1);
        pool.ensure(0).unwrap();
        pool.launch(0, epoch.clone()).unwrap();
        assert!(matches!(
            pool.event_timeout(Duration::from_secs(5)).unwrap(),
            Some(Event::EpochStopped(0))
        ));
        let mut results = epoch.drain();
        results.sort_by_key(|d| d.pid);
        assert_eq!(
            (
                results[0].stats.io_waits,
                results[0].stats.resumes,
                results[1].stats.yields
            ),
            (1, 1, 1),
            "mode={mode} read pc={:#x} x0={} x8={} outcome={:?}; write x0={} x8={} outcome={:?}",
            results[0].cpu.pc,
            results[0].cpu.x(0),
            results[0].cpu.x(8),
            results[0].entry.outcome,
            results[1].cpu.x(0),
            results[1].cpu.x(8),
            results[1].entry.outcome
        );
        assert_eq!(results[0].cpu.x(0), if mode == 1 { 8 } else { 1 });
        assert_eq!(results[1].cpu.x(19), if mode == 1 { 8 } else { 1 });
        assert_eq!(results.iter().map(|r| r.stats.instructions).sum::<u64>(), 7);
        assert_eq!(control.budget.available(), 93);
        assert_eq!(
            results.iter().map(|r| r.stats.direct_syscalls).sum::<u64>(),
            2
        );
        assert!(results
            .iter()
            .all(|r| r.stats.serviced_syscalls == 0 && !r.io.active()));
        memory.publish_joined().unwrap();
        if matches!(mode, 2 | 4) {
            assert_eq!(u64::from_le_bytes(memory.read_array(0x3208).unwrap()), 42);
        } else {
            assert_eq!(u64::from_le_bytes(memory.read_array(0x3200).unwrap()), 1);
        }
    }
}

#[test]
fn epoll_timeout_reuses_pending_call_without_retiring_a_second_svc() {
    let mut vfs = trames_vfs::Vfs::default();
    let ep = vfs.epoll_create(0).unwrap();
    let (mut task, _memory) = direct_read_work(&vfs, ep);
    task.cpu.set_x(8, 22);
    task.cpu.set_x(2, 1);
    // Expire only after the worker has actually parked. A 1 ms timeout
    // can finish in start() under QEMU or sanitizer instrumentation.
    task.cpu.set_x(3, 3_600_000);
    let control = task.control.clone();
    let epoch = crate::run_queue::Epoch::new(control.clone());
    // End at a cold syscall after the timeout, instead of a compute loop.
    let mut code = Memory::default();
    code.map(0x1000, 2 * PAGE_SIZE, Permissions::RW).unwrap();
    for (i, word) in [0xd4000001u32, 0xd2800ba8, 0xd4000001].iter().enumerate() {
        code.write_array(0x1000 + i as u64 * 4, word.to_le_bytes())
            .unwrap();
    }
    code.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
    task.memory = Some(Box::new(
        code.parallel_view(&mut Default::default()).unwrap(),
    ));
    epoch.add(crate::run_queue::Job::new(task, 1, 0, None));
    let mut pool = Pool::new(1);
    pool.ensure(0).unwrap();
    pool.launch(0, epoch.clone()).unwrap();
    epoch.expire_parked_io(1);
    assert!(matches!(
        pool.event_timeout(Duration::from_secs(5)).unwrap(),
        Some(Event::EpochStopped(0))
    ));
    let result = epoch.drain().pop().unwrap();
    assert_eq!(result.cpu.x(0), 0);
    assert_eq!(
        (
            result.stats.instructions,
            result.stats.io_waits,
            result.stats.resumes,
            result.stats.direct_syscalls
        ),
        (3, 1, 1, 1),
        "pc={:#x} x0={} x8={} outcome={:?}",
        result.cpu.pc,
        result.cpu.x(0),
        result.cpu.x(8),
        result.entry.outcome
    );
    assert_eq!(control.budget.available(), 97);
}

#[test]
fn log_readers_park_and_resume_on_one_slot_without_services_or_svc_replay() {
    for stream in [false, true] {
        let mut vfs = trames_vfs::Vfs::default();
        vfs.set_runtime_info(1, trames_vfs::RuntimeInfo::default());
        let fd = vfs.open_at(-100, b"/dev/kmsg", 2, 0).unwrap();
        let mut memory = Memory::default();
        memory.map(0x1000, 3 * PAGE_SIZE, Permissions::RW).unwrap();
        for (base, words) in [
            (0x1000, &[0xd4000001u32, 0xd2800728, 0xd4000001][..]), // read; close checkpoint
            (
                0x2000,
                &[0xd4000001u32, 0xd2800f88, 0xd4000001, 0x14000000][..],
            ), // write; yield
        ] {
            for (i, word) in words.iter().enumerate() {
                memory
                    .write_array(base + i as u64 * 4, word.to_le_bytes())
                    .unwrap();
            }
        }
        memory.write(0x3000, b"wake").unwrap();
        memory
            .protect(0x1000, 2 * PAGE_SIZE, Permissions::RX)
            .unwrap();
        let mut first = memory.parallel_view(&mut Default::default()).unwrap();
        let mut second = first.clone();
        // SAFETY: root memory is not accessed until both owned Views stop.
        assert!(unsafe { View::try_private_epoch(&mut [&mut first, &mut second]) });
        let control = Arc::new(Control::new(1000));
        // Exact retirement is checked at the close checkpoint, not at a
        // host-load-dependent scheduling quantum.
        let epoch = crate::run_queue::Epoch::unpreempted(control.clone());
        for (pid, pc, number, arg0, address, count, view) in [
            (
                1,
                0x1000,
                if stream { 116 } else { 63 },
                if stream { 2 } else { fd as u64 },
                0x3100,
                1024,
                first,
            ),
            (2, 0x2000, 64, fd as u64, 0x3000, 4, second),
        ] {
            let mut cpu = Cpu::new(pc, 0);
            for (r, value) in [(8, number), (0, arg0), (1, address), (2, count)] {
                cpu.set_x(r, value);
            }
            let mut snapshot = syscall_snapshot();
            snapshot.direct = trames_linux::DirectSyscalls::new(vfs.direct_descriptors())
                .with_kernel_log(vfs.kernel_log_capability());
            epoch.add(crate::run_queue::Job::new(
                Work {
                    task: None,
                    audio: None,
                    gpu: None,
                    pid,
                    cpu: cpu.into(),
                    memory: Some(Box::new(view)),
                    control: control.clone(),
                    trace: Default::default(),
                    syscalls: Some(snapshot),
                },
                1,
                0,
                None,
            ));
        }
        let mut pool = Pool::new(1);
        pool.ensure(0).unwrap();
        pool.launch(0, epoch.clone()).unwrap();
        assert!(matches!(
            pool.event_timeout(Duration::from_secs(5)).unwrap(),
            Some(Event::EpochStopped(0))
        ));
        let mut done = epoch.drain();
        done.sort_by_key(|d| d.pid);
        assert_eq!((done[0].stats.io_waits, done[0].stats.resumes), (1, 1));
        assert!(done[0].cpu.x(0) > 4 && done[0].cpu.x(0) < 1024);
        assert_eq!(done.iter().map(|d| d.stats.instructions).sum::<u64>(), 6);
        assert_eq!(control.budget.available(), 994);
        assert_eq!(done.iter().map(|d| d.stats.direct_syscalls).sum::<u64>(), 2);
        assert!(done
            .iter()
            .all(|d| d.stats.serviced_syscalls == 0 && !d.io.active()));
        memory.publish_joined().unwrap();
        let mut bytes = vec![0; done[0].cpu.x(0) as usize];
        memory.read(0x3100, &mut bytes).unwrap();
        assert!(bytes.windows(4).any(|w| w == b"wake"));
    }
}

#[test]
fn blocking_flock_releases_one_host_slot_and_retires_each_svc_once() {
    let mut vfs = trames_vfs::Vfs::default();
    let a = vfs.open_at(-100, b"/lock", 0x42, 0o600).unwrap();
    let b = vfs.open_at(-100, b"/lock", 2, 0).unwrap();
    vfs.flock(b, 6).unwrap();
    let mut files = trames_vfs::FileEpoch::default();
    let capabilities = files.capture(&vfs, true);
    let mut memory = Memory::default();
    memory.map(0x1000, 2 * PAGE_SIZE, Permissions::RW).unwrap();
    for (base, words) in [
        (0x1000, &[0xd4000001u32, 0xd2800728, 0xd4000001][..]), // flock; close checkpoint
        (
            0x2000,
            &[0xd4000001u32, 0xd2800f88, 0xd4000001, 0x14000000][..],
        ), // unlock; yield
    ] {
        for (i, word) in words.iter().enumerate() {
            memory
                .write_array(base + i as u64 * 4, word.to_le_bytes())
                .unwrap();
        }
    }
    memory
        .protect(0x1000, 2 * PAGE_SIZE, Permissions::RX)
        .unwrap();
    let mut first = memory.parallel_view(&mut Default::default()).unwrap();
    let mut second = first.clone();
    // SAFETY: all root byte access waits until the owned Views are drained.
    assert!(unsafe { View::try_private_epoch(&mut [&mut first, &mut second]) });
    let control = Arc::new(Control::new(1000));
    // This asserts exact retirement at the explicit close checkpoint,
    // independently of host-load time-slice preemption.
    let epoch = crate::run_queue::Epoch::unpreempted(control.clone());
    for (pid, pc, fd, op, view) in [(1, 0x1000, a, 2, first), (2, 0x2000, b, 8, second)] {
        let mut cpu = Cpu::new(pc, 0);
        cpu.set_x(8, 32);
        cpu.set_x(0, fd as u64);
        cpu.set_x(1, op);
        let mut snapshot = syscall_snapshot();
        snapshot.direct = trames_linux::DirectSyscalls::new(vfs.direct_descriptors())
            .with_files(capabilities.clone());
        epoch.add(crate::run_queue::Job::new(
            Work {
                task: None,
                audio: None,
                gpu: None,
                pid,
                cpu: cpu.into(),
                memory: Some(Box::new(view)),
                control: control.clone(),
                trace: Default::default(),
                syscalls: Some(snapshot),
            },
            1,
            0,
            None,
        ));
    }
    let mut pool = Pool::new(1);
    pool.ensure(0).unwrap();
    pool.launch(0, epoch.clone()).unwrap();
    assert!(matches!(
        pool.event_timeout(Duration::from_secs(5)).unwrap(),
        Some(Event::EpochStopped(0))
    ));
    let mut done = epoch.drain();
    done.sort_by_key(|d| d.pid);
    assert_eq!((done[0].stats.io_waits, done[0].stats.resumes), (1, 1));
    assert_eq!(done[0].cpu.x(0), 0);
    assert_eq!(done.iter().map(|d| d.stats.fd_syscalls).sum::<u64>(), 2);
    assert_eq!(done.iter().map(|d| d.stats.instructions).sum::<u64>(), 6);
    assert_eq!(control.budget.available(), 994);
    assert!(done
        .iter()
        .all(|d| d.stats.serviced_syscalls == 0 && !d.io.active()));
    assert_eq!(vfs.flock(b, 6), Err(trames_vfs::Errno(11)));
    files.finish();
}

#[test]
fn nanosleep_resumes_with_success_while_a_peer_uses_the_same_host_slot() {
    let mut memory = Memory::default();
    memory.map(0x1000, 3 * PAGE_SIZE, Permissions::RW).unwrap();
    for (base, words) in [
        (
            0x1000,
            &[0xd4000001u32, 0xaa0003f3, 0xd2800ba8, 0xd4000001][..],
        ),
        (0x2000, &[0x91000694u32, 0x17ffffff][..]),
    ] {
        for (i, word) in words.iter().enumerate() {
            memory
                .write_array(base + i as u64 * 4, word.to_le_bytes())
                .unwrap();
        }
    }
    memory
        .write_array(0x3008, 2_000_000u64.to_le_bytes())
        .unwrap();
    memory.write_array(0x3020, [0xa5; 16]).unwrap();
    memory
        .protect(0x1000, 2 * PAGE_SIZE, Permissions::RX)
        .unwrap();
    let first = memory.parallel_view(&mut Default::default()).unwrap();
    let second = first.clone();
    let control = Arc::new(Control::new(100_000_000));
    let epoch = crate::run_queue::Epoch::new(control.clone());
    for (pid, pc, view) in [(1, 0x1000, first), (2, 0x2000, second)] {
        let mut cpu = Cpu::new(pc, 0);
        cpu.set_x(8, 101);
        cpu.set_x(0, 0x3000);
        cpu.set_x(1, 0x3020);
        epoch.add(crate::run_queue::Job::new(
            Work {
                task: None,
                audio: None,
                gpu: None,
                pid,
                cpu: cpu.into(),
                memory: Some(Box::new(view)),
                control: control.clone(),
                trace: Default::default(),
                syscalls: Some(syscall_snapshot()),
            },
            1,
            0,
            None,
        ));
    }
    epoch.assign(&[(1, 0)]);
    let mut pool = Pool::new(1);
    pool.ensure(0).unwrap();
    let began = Instant::now();
    pool.launch(0, epoch.clone()).unwrap();
    assert!(matches!(
        pool.event_timeout(Duration::from_secs(5)).unwrap(),
        Some(Event::EpochStopped(0))
    ));
    let done = epoch.drain();
    let sleeper = done.iter().find(|d| d.pid == 1).unwrap();
    assert_eq!(sleeper.cpu.x(19), 0);
    assert_eq!(sleeper.cpu.x(8), 93);
    assert_eq!((sleeper.stats.waits, sleeper.stats.resumes), (1, 1));
    assert!(began.elapsed() >= Duration::from_millis(2));
    assert!(done.iter().find(|d| d.pid == 2).unwrap().cpu.x(20) > 0);
    assert!(done.iter().all(|d| d.stats.serviced_syscalls == 0));
    memory.publish_joined().unwrap();
    assert_eq!(memory.read_array::<16>(0x3020).unwrap(), [0xa5; 16]);
}

#[test]
fn timer_read_epoll_and_ppoll_rearm_and_wake_on_one_host_slot_without_services() {
    for mode in 0..3 {
        let mut vfs = trames_vfs::Vfs::default();
        let timer = vfs.timerfd(1, 0).unwrap();
        let ep = vfs.epoll_create(0).unwrap();
        vfs.epoll_ctl(ep, 1, timer, 0x80000001, 42).unwrap();
        vfs.timerfd_set(
            timer,
            Duration::ZERO,
            Some(Instant::now() + Duration::from_secs(3600)),
        )
        .unwrap();
        let mut memory = Memory::default();
        memory.map(0x1000, 3 * PAGE_SIZE, Permissions::RW).unwrap();
        for (base, words) in [
            (0x1000, &[0xd4000001u32, 0xd2800ba8, 0xd4000001][..]),
            (
                0x2000,
                &[
                    0xd4000001u32,
                    0xaa0003f3,
                    0xd2800f88,
                    0xd4000001,
                    0x14000000,
                ][..],
            ),
        ] {
            for (i, word) in words.iter().enumerate() {
                memory
                    .write_array(base + i as u64 * 4, word.to_le_bytes())
                    .unwrap();
            }
        }
        memory
            .write_array(0x3118, 100_000u64.to_le_bytes())
            .unwrap();
        memory.write_array(0x3200, timer.to_le_bytes()).unwrap();
        memory.write_array(0x3204, 1u32.to_le_bytes()).unwrap();
        memory
            .protect(0x1000, 2 * PAGE_SIZE, Permissions::RX)
            .unwrap();
        let mut first = memory.parallel_view(&mut Default::default()).unwrap();
        let mut second = first.clone();
        // SAFETY: this test owns the root and both Views. Owner byte access
        // resumes only after every job is drained and its View released.
        assert!(unsafe { View::try_private_epoch(&mut [&mut first, &mut second]) });
        // B . may fast-forward an idle loop. Keep enough instruction
        // credit that the budget cannot masquerade as a timer wakeup.
        let control = Arc::new(Control::new(1_000_000_000));
        let epoch = crate::run_queue::Epoch::new(control.clone());
        let first_args = match mode {
            0 => [timer as u64, 0x3300, 8, 0, 0, 0],
            1 => [ep as u64, 0x3300, 1, u64::MAX, 0, 0],
            _ => [0x3200, 1, 0, 0, 0, 0],
        };
        for (pid, pc, number, args, view) in [
            (
                1,
                0x1000,
                if mode == 0 {
                    63
                } else if mode == 1 {
                    22
                } else {
                    73
                },
                first_args,
                first,
            ),
            (2, 0x2000, 86, [timer as u64, 0, 0x3100, 0, 0, 0], second),
        ] {
            let mut cpu = Cpu::new(pc, 0);
            cpu.set_x(8, number);
            for (i, value) in args.into_iter().enumerate() {
                cpu.set_x(i, value);
            }
            let mut snapshot = syscall_snapshot();
            snapshot.direct = trames_linux::DirectSyscalls::new(vfs.direct_descriptors());
            epoch.add(crate::run_queue::Job::new(
                Work {
                    task: None,
                    audio: None,
                    gpu: None,
                    pid,
                    cpu: cpu.into(),
                    memory: Some(Box::new(view)),
                    control: control.clone(),
                    trace: Default::default(),
                    syscalls: Some(snapshot),
                },
                1,
                0,
                None,
            ));
        }
        let mut pool = Pool::new(1);
        pool.ensure(0).unwrap();
        pool.launch(0, epoch.clone()).unwrap();
        assert!(matches!(
            pool.event_timeout(Duration::from_secs(5)).unwrap(),
            Some(Event::EpochStopped(0))
        ));
        let mut done = epoch.drain();
        done.sort_by_key(|d| d.pid);
        memory.publish_joined().unwrap();
        assert_eq!(done[0].cpu.x(0), if mode == 0 { 8 } else { 1 },
                "mode={mode} first pc={:x} outcome={:?} peer pc={:x} outcome={:?} x0={} x8={} x19={} instructions={} remaining={} input={} timer={:?} io_waits={} resumes={}",
                done[0].cpu.pc,done[0].entry.outcome,done[1].cpu.pc,done[1].entry.outcome,done[1].cpu.x(0),done[1].cpu.x(8),done[1].cpu.x(19),
                done.iter().map(|d|d.stats.instructions).sum::<u64>(),control.budget.available(),memory.read_u64(0x3118).unwrap(),vfs.timerfd_get(timer),done[0].stats.io_waits,done[0].stats.resumes);
        assert_eq!(done[1].cpu.x(19), 0);
        assert!(done[0].stats.io_waits >= 1 && done[0].stats.resumes >= 1);
        assert!(done.iter().all(|d| d.stats.serviced_syscalls == 0));
        assert_eq!(
            done.iter().map(|d| d.stats.timer_syscalls).sum::<u64>(),
            if mode == 0 { 2 } else { 1 }
        );
        assert_eq!(
            done.iter().map(|d| d.stats.poll_syscalls).sum::<u64>(),
            // Both epoll_wait and ppoll now use the common retained poll
            // completion path; neither is counted as a byte read.
            u64::from(mode != 0)
        );
        match mode {
            0 => assert_eq!(memory.read_u64(0x3300).unwrap(), 1),
            1 => assert_eq!(memory.read_u64(0x3308).unwrap(), 42),
            _ => assert_eq!(memory.read_array::<2>(0x3206).unwrap(), 1u16.to_le_bytes()),
        }
    }
}

#[test]
fn native_notification_source_can_appear_after_park_and_fd_close_without_owner_service() {
    let mut vfs = trames_vfs::Vfs::default();
    let events = vfs.native_events();
    let fd = vfs.eventfd(0, 0).unwrap();
    let (work, mut memory) = direct_read_work(&vfs, fd);
    let control = work.control.clone();
    let mut pool = Pool::new(1);
    let epoch = crate::run_queue::Epoch::with_events(control.clone(), pool.events(), true);
    epoch.add(crate::run_queue::Job::new(work, 1, 0, None));
    epoch.assign(&[(1, 0)]);
    pool.ensure(0).unwrap();
    pool.launch(0, epoch.clone()).unwrap();
    epoch.await_io_park(1);
    let event = std::thread::spawn(move || events.event(fd).unwrap())
        .join()
        .unwrap();
    vfs.close(fd).unwrap();
    assert_eq!(vfs.eventfd(93, 0).unwrap(), fd);
    event.notify();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match pool
            .event_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap()
        {
            Some(Event::Idle) => {}
            Some(Event::EpochStopped(0)) => break,
            _ => panic!("native notification did not complete the parked read"),
        }
    }
    let done = epoch.drain().pop().unwrap();
    memory.publish_joined().unwrap();
    assert_eq!(
        done.stats.syscalls,
        1,
        "outcome={:?} io={} x0={} data={:?} waits={}",
        done.entry.outcome,
        done.io.active(),
        done.cpu.x(0),
        memory.read_u64(0x2000),
        done.stats.waits
    );
    assert_eq!(memory.read_u64(0x2000).unwrap(), 1);
    assert_eq!(vfs.read(fd, 8).unwrap(), 93u64.to_le_bytes());
}
#[test]
fn native_audio_open_and_video_surface_creation_use_live_notification_fds_on_workers() {
    let vfs = trames_vfs::Vfs::default();
    let events = vfs.native_events();
    let factory = vfs.descriptor_factory();
    let fd = std::thread::spawn(move || factory.eventfd(0, 0).unwrap())
        .join()
        .unwrap();
    for audio in [false, true] {
        let profile = if audio {
            trames_audio::PROFILE
        } else {
            trames_video::PROFILE
        };
        let operation = if audio {
            trames_audio::OPEN
        } else {
            trames_video::CREATE_SURFACE
        };
        for candidate in [fd, u32::MAX] {
            let control = Arc::new(Control::new(100));
            let (mut work, mut memory) = native_work(
                1,
                [operation, 0x2000, 128],
                Permissions::RW,
                control.clone(),
            );
            drop(work.memory.take());
            memory.protect(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
            memory
                .write_array(
                    0x1000,
                    (0xd2800010u32 | ((profile as u32 & 0xffff) << 5)).to_le_bytes(),
                )
                .unwrap();
            memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
            let mut record = [0u8; 128];
            record[..8].copy_from_slice(&(candidate as u64).to_le_bytes());
            if !audio {
                record[8..16].copy_from_slice(&64u64.to_le_bytes());
                record[16..24].copy_from_slice(&64u64.to_le_bytes());
            }
            memory.write(0x2000, &record).unwrap();
            work.memory = Some(Box::new(
                memory.parallel_view(&mut Default::default()).unwrap(),
            ));
            let video = trames_video::Context::default();
            if audio {
                <Cpu as trames_engine::Cpu>::set_audio_calls(&mut *work.cpu, true);
                work.audio = Some(crate::devices::Audio {
                    context: trames_audio::Context::new(0),
                    events: events.clone(),
                });
            } else {
                <Cpu as trames_engine::Cpu>::set_video_calls(&mut *work.cpu, true);
                let mut authority: crate::gpu::Authority =
                    trames_vulkan::Context::new(trames_vulkan::Backend::new()).into();
                authority.video = video.clone();
                authority.events = Some(events.clone());
                work.gpu = Some(authority);
            }
            let epoch = crate::run_queue::Epoch::new(control);
            epoch.add(crate::run_queue::Job::new(work, 1, 0, None));
            epoch.assign(&[(1, 0)]);
            let mut pool = Pool::new(1);
            pool.ensure(0).unwrap();
            pool.launch(0, epoch.clone()).unwrap();
            assert!(matches!(
                pool.event_timeout(Duration::from_secs(2)).unwrap(),
                Some(Event::EpochStopped(0))
            ));
            let done = epoch.drain().pop().unwrap();
            let expected = if candidate == u32::MAX {
                -22i64
            } else if audio {
                -13
            } else {
                1
            };
            assert_eq!(done.cpu.x(0), expected as u64);
            assert_eq!(done.stats.instructions, 6);
            assert_eq!(done.stats.native.checkpoint_retries, 0);
            memory.publish_joined().unwrap();
            if !audio && candidate == fd {
                assert!(vfs.has_native_event_sources());
                memory.write_array(0x2000, 1u64.to_le_bytes()).unwrap();
                assert_eq!(video.invoke(&mut memory, 4, 0x2000, 128, None).unwrap(), 0);
                assert!(!vfs.has_native_event_sources());
            }
        }
    }
}
#[test]
fn actual_unbound_futex_wake_commits_without_stopping_the_producer() {
    let table = crate::futex::Futexes::default();
    let wait = table
        .wait((0, 7, 0x2000), 2, 1, || Ok::<_, ()>(()))
        .unwrap();
    let mut vfs = trames_vfs::Vfs::default();
    let [fd, _] = vfs.pipe(0).unwrap();
    let (mut job, mut memory) = direct_read_work(&vfs, fd);
    job.cpu.set_x(8, 98);
    job.cpu.set_x(0, 0x2000);
    job.cpu.set_x(1, 129);
    job.cpu.set_x(2, 1);
    job.syscalls.as_mut().unwrap().futex = crate::futex::Authority::new(table.clone(), 7);
    let mut pool = Pool::with_profiling(1, false);
    pool.ensure(0).unwrap();
    pool.dispatch(0, job).unwrap();
    let Some(Event::Done(done)) = pool.event_timeout(Duration::from_secs(5)).unwrap() else {
        panic!("futex wake requested coordinator RPC");
    };
    assert_eq!(done.stats.syscalls, 1);
    assert_eq!(done.stats.futex_wakes, 1);
    assert_eq!(done.stats.futex_woken, 1);
    assert_eq!(done.stats.serviced_syscalls, 0);
    assert_eq!(done.cpu.x(0), 1);
    assert_eq!(done.cpu.pc, 0x1004);
    assert_eq!(done.stats.instructions, 100);
    assert!(matches!(
        done.entry.outcome,
        Some(SliceOutcome::Yield { .. })
    ));
    assert!(wait.woken());
    let mut ready = Vec::new();
    table.take_ready(&mut ready);
    assert_eq!(ready.len(), 1);
    assert!(Arc::ptr_eq(&ready[0], &wait.ticket));
    assert_eq!(table.wake((0, 7, 0x2000), 1, 1), 0);
    memory.publish_joined().unwrap();
}
#[test]
fn shared_pipe_read_finishes_without_any_coordinator_request() {
    let mut vfs = trames_vfs::Vfs::default();
    let [read, write] = vfs.pipe(0).unwrap();
    vfs.write(write, b"abcdefgh").unwrap();
    let (job, mut memory) = direct_read_work(&vfs, read);
    let mut pool = Pool::with_profiling(1, false);
    pool.ensure(0).unwrap();
    pool.dispatch(0, job).unwrap();
    let Some(Event::Done(done)) = pool.event_timeout(Duration::from_secs(5)).unwrap() else {
        panic!("local I/O requested coordinator service");
    };
    assert_eq!(done.stats.direct_syscalls, 1);
    assert_eq!(done.stats.syscalls, 1);
    assert_eq!(done.stats.serviced_syscalls, 0);
    assert_eq!(done.cpu.x(0), 8);
    assert_eq!(done.stats.instructions, 100);
    memory.publish_joined().unwrap();
    assert_eq!(memory.read_array::<8>(0x2000).unwrap(), *b"abcdefgh");
}
#[test]
fn blocking_local_io_returns_to_scheduler_without_a_failed_rpc() {
    let mut vfs = trames_vfs::Vfs::default();
    let [read, _write] = vfs.pipe(0).unwrap();
    let (job, mut memory) = direct_read_work(&vfs, read);
    let mut pool = Pool::with_profiling(1, false);
    pool.ensure(0).unwrap();
    pool.dispatch(0, job).unwrap();
    let Some(Event::Done(done)) = pool.event_timeout(Duration::from_secs(5)).unwrap() else {
        panic!("blocking I/O made an unnecessary service roundtrip");
    };
    assert_eq!(done.stats.direct_syscalls, 0);
    assert_eq!(done.stats.serviced_syscalls, 0);
    assert_eq!(done.stats.instructions, 1);
    assert!(matches!(
        done.entry.outcome,
        Some(SliceOutcome::Syscall { .. })
    ));
    memory.publish_joined().unwrap();
    assert_eq!(memory.read_array::<8>(0x2000).unwrap(), [0; 8]);
}

fn native_loop_work(calls: u64, enabled: bool) -> (Work, Memory) {
    let (mut job, mut memory) = native_work(
        3,
        [0x2000, 0, 8],
        Permissions::RW,
        Arc::new(Control::new(calls * 6)),
    );
    // RET goes to B entry; all six instructions retire each loop.
    drop(job.memory.take());
    memory.publish_joined().unwrap();
    memory.protect(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    memory.write(0x1014, &0x17fffffbu32.to_le_bytes()).unwrap();
    memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
    job.memory = Some(Box::new(
        memory.parallel_view(&mut Default::default()).unwrap(),
    ));
    job.cpu.set_native_stub_fusion(enabled);
    (job, memory)
}
#[test]
fn inline_native_control_poll_keeps_finite_credit_across_many_calls() {
    for enabled in [false, true] {
        let mut pool = Pool::with_profiling(1, false);
        pool.ensure(0).unwrap();
        let (job, mut memory) = native_loop_work(65, enabled);
        pool.dispatch(0, job).unwrap();
        let done = pool.complete().unwrap();
        assert_eq!(done.stats.instructions, 65 * 6);
        assert_eq!(done.stats.native.worker_calls, 65);
        assert_eq!(done.cpu.pc, 0x1000);
        memory.publish_joined().unwrap();
    }
}
#[test]
#[ignore = "manual native slice timing; run without other builders"]
fn phase5_native_slice_costs_manual() {
    std::println!(
        "PHASE5_LAYOUT cpu={} execution_options={}",
        core::mem::size_of::<Cpu>(),
        core::mem::size_of::<<Cpu as trames_engine::Cpu>::Options>()
    );
    for cycle in 0..5 {
        for enabled in [false, true] {
            let mut pool = Pool::with_profiling(1, false);
            pool.ensure(0).unwrap();
            let calls = 100_000;
            let (job, mut memory) = native_loop_work(calls, enabled);
            let began = Instant::now();
            pool.dispatch(0, job).unwrap();
            let done = pool.complete().unwrap();
            let elapsed = began.elapsed();
            assert_eq!(done.stats.instructions, calls * 6);
            assert_eq!(done.stats.native.worker_calls, calls);
            assert_eq!(done.cpu.pc, 0x1000);
            memory.publish_joined().unwrap();
            std::println!(
                "PHASE5_NATIVE fusion={enabled} cycle={cycle} calls={calls} ns_per_call={:.3}",
                elapsed.as_nanos() as f64 / calls as f64
            );
        }
    }
}
#[test]
fn inline_native_return_preserves_all_finite_budgets() {
    for enabled in [false, true] {
        for budget in 1..=6 {
            let mut pool = Pool::with_profiling(1, false);
            pool.ensure(0).unwrap();
            let (mut job, mut bytes) = native_work(
                3,
                [0x2000, 0x72, 128],
                Permissions::RW,
                Arc::new(Control::new(budget)),
            );
            job.cpu.set_native_stub_fusion(enabled);
            pool.dispatch(0, job).unwrap();
            let done = pool.complete().unwrap();
            assert_eq!(
                done.stats.instructions, budget,
                "fusion={enabled} budget={budget}"
            );
            assert_eq!(done.cpu.pc, 0x1000 + budget * 4);
            assert_eq!(done.stats.native.worker_calls, u64::from(budget >= 4));
            bytes.publish_joined().unwrap();
            assert_eq!(
                bytes.read_array::<128>(0x2000).unwrap(),
                [if budget >= 4 { 0x72 } else { 0 }; 128]
            );
        }
    }
}
#[test]
fn production_native_calls_do_not_update_global_overlap_instrumentation() {
    let mut pool = Pool::with_profiling(1, false);
    pool.ensure(0).unwrap();
    let (job, mut bytes) = native_work(
        3,
        [0x2000, 0x72, 128],
        Permissions::RW,
        Arc::new(Control::new(100)),
    );
    pool.dispatch(0, job).unwrap();
    let done = pool.complete().unwrap();
    assert_eq!(done.stats.native.worker_calls, 1);
    assert_eq!(pool.peak_native.load(Ordering::Relaxed), 0);
    assert_eq!(pool.active_native.load(Ordering::Relaxed), 0);
    bytes.publish_joined().unwrap();
    assert_eq!(bytes.read_array::<128>(0x2000).unwrap(), [0x72; 128]);
}

#[test]
fn local_syscalls_continue_with_exact_budget_and_fall_back_before_mutations() {
    let mut pool = Pool::new(1);
    pool.ensure(0).unwrap();
    for budget in 1..=5 {
        let control = Arc::new(Control::new(budget));
        // mov x8,#178; svc #0; mov x1,x0; mov x8,#64; svc #0.
        let mut work = work(
            22,
            &[0xd2801648, 0xd4000001, 0xaa0003e1, 0xd2800808, 0xd4000001],
            0,
            control.clone(),
        );
        work.syscalls = Some(syscall_snapshot());
        work.cpu.set_x(19, 0x1234);
        work.cpu.tpidr_el0 = 0x5678;
        pool.dispatch(0, work).unwrap();
        let done = pool
            .complete_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(done.stats.instructions, budget);
        assert_eq!(control.budget.available(), 0);
        assert_eq!(done.stats.syscalls, u64::from(budget >= 2));
        assert_eq!(done.cpu.x(19), 0x1234);
        assert_eq!(done.cpu.tpidr_el0, 0x5678);
        if budget >= 2 {
            assert_eq!(done.cpu.x(0), 22);
        }
        if budget >= 3 {
            assert_eq!(done.cpu.x(1), 22);
        }
        if budget == 5 {
            assert!(matches!(
                done.entry.outcome,
                Some(SliceOutcome::Syscall { .. })
            ));
            assert_eq!(done.cpu.x(8), 64);
            assert_eq!(done.cpu.pc, 0x1014);
        }
    }
    // Filtered/trace assignments receive no snapshot and must checkpoint at
    // the original SVC, before the query returns or any following stores.
    let work = work(
        22,
        &[0xd2801648, 0xd4000001, 0xaa0003e1],
        0,
        Arc::new(Control::new(10)),
    );
    pool.dispatch(0, work).unwrap();
    let done = pool.complete().unwrap();
    assert_eq!(
        (done.stats.instructions, done.stats.syscalls, done.cpu.pc),
        (2, 0, 0x1008)
    );
    assert!(matches!(
        done.entry.outcome,
        Some(SliceOutcome::Syscall { .. })
    ));
}

#[test]
fn private_futex_wakes_without_waiters_run_to_the_instruction_budget() {
    let mut pool = Pool::new(1);
    pool.ensure(0).unwrap();
    let budget = 99;
    let mut job = work(
        22,
        &[0xd4000001, 0xd2820000, 0x17fffffe],
        0,
        Arc::new(Control::new(budget)),
    );
    job.cpu.set_x(0, 0x1000);
    job.cpu.set_x(1, 129);
    job.cpu.set_x(2, 1);
    job.cpu.set_x(8, 98);
    job.syscalls = Some(syscall_snapshot());
    pool.dispatch(0, job).unwrap();
    let done = pool
        .complete_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    assert_eq!((done.stats.instructions, done.stats.syscalls), (budget, 33));
    assert!(matches!(
        done.entry.outcome,
        Some(SliceOutcome::Yield { .. })
    ));
}
#[test]
fn repeated_queries_run_without_a_coordinator_rendezvous() {
    let mut pool = Pool::new(1);
    pool.ensure(0).unwrap();
    let budget = 65_539;
    let control = Arc::new(Control::new(budget));
    let mut work = work(22, &[0xd4000001, 0x17ffffff], 0, control.clone());
    work.cpu.set_x(8, 172);
    work.syscalls = Some(syscall_snapshot());
    pool.dispatch(0, work).unwrap();
    let done = pool
        .complete_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    assert_eq!(done.stats.instructions, budget);
    assert_eq!(done.stats.syscalls, budget.div_ceil(2));
    assert_eq!(done.cpu.x(0), 21);
    assert_eq!(control.budget.available(), 0);
    assert!(matches!(
        done.entry.outcome,
        Some(SliceOutcome::Yield { .. })
    ));
}

fn native_work(
    function: u64,
    args: [u64; 3],
    permissions: Permissions,
    control: Arc<Control>,
) -> (Work, Memory) {
    let mut memory = Memory::default();
    memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    memory.map(0x2000, PAGE_SIZE * 2, permissions).unwrap();
    let code = [
        0xd2800030u32,
        0xf2a00030,
        0xd2800011 | (function as u32) << 5,
        trames_accel::native::INSTRUCTION,
        0xd65f03c0,
        0xd4000001,
    ];
    for (i, word) in code.iter().enumerate() {
        memory
            .write(0x1000 + i as u64 * 4, &word.to_le_bytes())
            .unwrap();
    }
    memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
    let mut cpu = Cpu::new(0x1000, 0x3000);
    cpu.set_native_calls(true);
    for (i, a) in args.iter().enumerate() {
        cpu.set_x(i, *a);
    }
    cpu.set_x(30, 0x1014);
    cpu.set_x(19, 0x1234);
    cpu.tpidr_el0 = 0x5678;
    cpu.fpcr = 0x400000;
    cpu.fpsr = 17;
    let memory_view = memory.parallel_view(&mut Default::default()).unwrap();
    (
        Work {
            task: None,
            audio: None,
            gpu: None,
            pid: 1,
            cpu: cpu.into(),
            memory: Some(Box::new(memory_view)),
            control,
            trace: Default::default(),
            syscalls: None,
        },
        memory,
    )
}

#[test]
fn gpu_calls_retire_once_on_the_calling_worker_and_owner_fallback_has_no_effects() {
    for (operation, context, function) in
        [(79, true, 1), (79, false, 1), (27, true, 1), (79, true, 2)]
    {
        let control = Arc::new(Control::new(4));
        let (work, mut memory) = native_work(
            1,
            [operation, 0x2000, 128],
            Permissions::RW,
            control.clone(),
        );
        let Work {
            task: _,
            mut cpu,
            memory: old,
            ..
        } = work;
        drop(old);
        memory.protect(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        memory
            .write_array(0x1000, 0xd28000d0u32.to_le_bytes())
            .unwrap(); // movz x16, #6
        memory
            .write_array(0x1008, (0xd2800011u32 | function << 5).to_le_bytes())
            .unwrap();
        memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        memory.write_array(0x2000, 0x3000u64.to_le_bytes()).unwrap();
        memory.write(0x3000, &[0xa5; 32]).unwrap();
        cpu.set_vulkan_calls(true);
        let mut pool = Pool::new(1);
        pool.ensure(0).unwrap();
        pool.dispatch(
            0,
            Work {
                task: None,
                audio: None,
                gpu: context
                    .then(|| trames_vulkan::Context::new(trames_vulkan::Backend::new()).into()),
                pid: 1,
                cpu,
                memory: Some(Box::new(
                    memory.parallel_view(&mut Default::default()).unwrap(),
                )),
                control: control.clone(),
                trace: Default::default(),
                syscalls: None,
            },
        )
        .unwrap();
        let done = pool
            .complete_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        // Invalid transport faults before reserving/retiring the HLT.
        assert_eq!(control.budget.available(), u64::from(function == 2));
        memory.publish_joined().unwrap();
        if operation == 79 && context && function == 1 {
            assert_eq!(done.stats.instructions, 4);
            assert_eq!(done.cpu.pc, 0x1010);
            assert_eq!((done.cpu.x(0), done.cpu.x(1)), (0, 0));
            assert_eq!(done.stats.gpu.calls, 1);
            assert_eq!(
                (
                    done.stats.native.calls,
                    done.stats.native.checkpoint_retries
                ),
                (1, 0)
            );
            assert_eq!(memory.read_array::<24>(0x3000).unwrap(), [0; 24]);
            assert_eq!(memory.read_array::<8>(0x3018).unwrap(), [0xa5; 8]);
        } else {
            assert_eq!(done.stats.instructions, 3);
            assert_eq!(done.cpu.pc, 0x100c);
            assert_eq!(done.stats.gpu.calls, 0);
            assert_eq!(memory.read_array::<32>(0x3000).unwrap(), [0xa5; 32]);
            if function == 2 {
                assert!(matches!(done.entry.outcome, Some(SliceOutcome::Fault(_))));
            } else {
                assert!(matches!(
                    done.entry.outcome,
                    Some(SliceOutcome::NativeCall { .. })
                ));
            }
        }
    }
}

fn gpu_query_work(context: trames_vulkan::Context, control: Arc<Control>) -> (Work, Memory) {
    let (work, mut memory) = native_work(1, [79, 0x2000, 128], Permissions::RW, control.clone());
    let Work {
        task: _,
        mut cpu,
        memory: old,
        ..
    } = work;
    drop(old);
    memory.protect(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    memory
        .write_array(0x1000, 0xd28000d0u32.to_le_bytes())
        .unwrap();
    memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
    memory.write_array(0x2000, 0x3000u64.to_le_bytes()).unwrap();
    memory.write(0x3000, &[0xa5; 32]).unwrap();
    cpu.set_vulkan_calls(true);
    (
        Work {
            task: None,
            audio: None,
            gpu: Some(context.into()),
            pid: 1,
            cpu,
            memory: Some(Box::new(
                memory.parallel_view(&mut Default::default()).unwrap(),
            )),
            control,
            trace: Default::default(),
            syscalls: None,
        },
        memory,
    )
}
fn gpu_loop_work(calls: u64, enabled: bool) -> (Work, Memory, Arc<crate::run_queue::Epoch<Cpu>>) {
    let control = Arc::new(Control::new(calls * 9));
    let epoch = crate::run_queue::Epoch::unpreempted(control.clone());
    let (mut job, mut memory) = gpu_query_work(
        trames_vulkan::Context::new(trames_vulkan::Backend::new()),
        control,
    );
    drop(job.memory.take());
    memory.publish_joined().unwrap();
    memory.protect(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    // mov x0,#79; mov x1,#0x2000; bl stub; b loop. Stub retires five.
    for (index, word) in [0xd28009e0u32, 0xd2840001, 0x97fffff6, 0x17fffffd]
        .iter()
        .enumerate()
    {
        memory
            .write(0x1020 + index as u64 * 4, &word.to_le_bytes())
            .unwrap();
    }
    memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
    job.memory = Some(Box::new(
        memory.parallel_view(&mut Default::default()).unwrap(),
    ));
    job.cpu.pc = 0x1020;
    job.cpu.set_native_stub_fusion(enabled);
    (job, memory, epoch)
}
#[test]
fn inline_gpu_calls_keep_exact_credit_and_invoke_each_query_once() {
    for enabled in [false, true] {
        let (work, mut memory, epoch) = gpu_loop_work(65, enabled);
        epoch.add(crate::run_queue::Job::new(work, 1, 0, None));
        let mut pool = Pool::with_profiling(1, false);
        pool.ensure(0).unwrap();
        pool.launch(0, epoch.clone()).unwrap();
        assert!(matches!(
            pool.event_timeout(Duration::from_secs(5)).unwrap(),
            Some(Event::EpochStopped(0))
        ));
        let done = epoch.drain().pop().unwrap();
        assert_eq!(done.stats.instructions, 65 * 9);
        assert_eq!(done.stats.gpu.calls, 65);
        assert_eq!(done.cpu.pc, 0x1020);
        memory.publish_joined().unwrap();
    }
}
#[test]
#[ignore = "manual synchronous Vulkan metadata thunk timing, no builders"]
fn phase5_gpu_slice_costs_manual() {
    for cycle in 0..5 {
        for enabled in [false, true] {
            let calls = 100_000;
            let (work, mut memory, epoch) = gpu_loop_work(calls, enabled);
            epoch.add(crate::run_queue::Job::new(work, 1, 0, None));
            let mut pool = Pool::with_profiling(1, false);
            pool.ensure(0).unwrap();
            let began = Instant::now();
            pool.launch(0, epoch.clone()).unwrap();
            assert!(matches!(
                pool.event_timeout(Duration::from_secs(5)).unwrap(),
                Some(Event::EpochStopped(0))
            ));
            let elapsed = began.elapsed();
            let done = epoch.drain().pop().unwrap();
            assert_eq!(done.stats.instructions, calls * 9);
            assert_eq!(done.stats.gpu.calls, calls);
            assert_eq!(done.cpu.pc, 0x1020);
            memory.publish_joined().unwrap();
            std::println!(
                "PHASE5_GPU fusion={enabled} cycle={cycle} calls={calls} ns_per_call={:.3}",
                elapsed.as_nanos() as f64 / calls as f64
            );
        }
    }
}
#[test]
fn gpu_context_wait_releases_one_slot_and_unlock_wakes_an_otherwise_idle_cohort() {
    gpu_context_wait_releases_one_slot_and_unlock_wakes_an_otherwise_idle_cohort_case(true);
}
#[test]
fn inline_gpu_context_wait_releases_one_slot_and_unlock_wakes_an_otherwise_idle_cohort() {
    gpu_context_wait_releases_one_slot_and_unlock_wakes_an_otherwise_idle_cohort_case(false);
}
fn gpu_context_wait_releases_one_slot_and_unlock_wakes_an_otherwise_idle_cohort_case(
    profile: bool,
) {
    let context = trames_vulkan::Context::new(trames_vulkan::Backend::new());
    let lease = context.try_lock().unwrap();
    let control = Arc::new(Control::new(100));
    let (work, mut memory) = gpu_query_work(context.clone(), control.clone());
    let epoch = crate::run_queue::Epoch::new(control.clone());
    epoch.add(crate::run_queue::Job::new(work, 1, 0, None));
    epoch.assign(&[(1, 0)]);
    let mut pool = Pool::with_profiling(1, profile);
    pool.ensure(0).unwrap();
    pool.launch(0, epoch.clone()).unwrap();
    epoch.await_gpu_park(1);
    assert!(!control.stopped());
    assert_eq!(control.budget.available(), 97);
    drop(lease);
    assert!(matches!(
        pool.event_timeout(Duration::from_secs(2)).unwrap(),
        Some(Event::EpochStopped(0))
    ));
    let done = epoch.drain().pop().unwrap();
    assert_eq!(done.stats.instructions, 6);
    assert_eq!(done.stats.gpu.calls, 1);
    assert_eq!(done.stats.gpu.waits, 1);
    assert_eq!(done.stats.native.calls, 1);
    assert_eq!(done.stats.native.checkpoint_retries, 0);
    assert_eq!(control.budget.available(), 94);
    assert!(done.gpu_pending.is_none());
    memory.publish_joined().unwrap();
    assert_eq!(memory.read_array::<24>(0x3000).unwrap(), [0; 24]);
}
#[test]
fn live_wayland_gpu_auth_finishes_real_and_invalid_grants_without_owner_handoff() {
    for operation in [110, 111] {
        for bytes in [8, 16, 32, 40, 128] {
            live_wayland_gpu_auth_case(operation, bytes);
        }
    }
}
fn live_wayland_gpu_auth_case(operation: u64, bytes: u64) {
    let mut vfs = trames_vfs::Vfs::default();
    let _server = vfs.enable_wayland(b"/run/user/0").unwrap();
    let fd = vfs.local_create(1 | trames_vfs::O_NONBLOCK, 0).unwrap();
    let socket = vfs.local_socket(fd).unwrap().unwrap();
    let mut address = vec![1, 0];
    address.extend_from_slice(b"/run/user/0/wayland-0\0");
    vfs.local_connect(&socket, &address).unwrap();
    vfs.wayland_connection(fd).unwrap();
    let foreign = vfs.socketpair(1, 1, 0).unwrap()[0];
    let copied = vfs.memfd_create(b"copied-wsi-capability", 0).unwrap();
    vfs.write(copied, b"copied bytes").unwrap();
    let auth = vfs.wayland_auth();
    for candidate in [fd, foreign, copied] {
        let context = trames_vulkan::Context::new(trames_vulkan::Backend::new());
        let control = Arc::new(Control::new(100));
        let (mut work, mut memory) = gpu_query_work(context, control.clone());
        work.gpu.as_mut().unwrap().auth = auth.clone();
        work.cpu.set_x(0, operation);
        work.cpu.set_x(2, bytes);
        trames_memory::CpuMemory::write_array(
            work.memory.as_deref_mut().unwrap(),
            0x2008,
            (candidate as u64).to_le_bytes(),
        )
        .unwrap();
        let epoch = crate::run_queue::Epoch::new(control.clone());
        epoch.add(crate::run_queue::Job::new(work, 1, 0, None));
        epoch.assign(&[(1, 0)]);
        let mut pool = Pool::new(1);
        pool.ensure(0).unwrap();
        pool.launch(0, epoch.clone()).unwrap();
        assert!(matches!(
            pool.event_timeout(Duration::from_secs(2)).unwrap(),
            Some(Event::EpochStopped(0))
        ));
        let done = epoch.drain().pop().unwrap();
        if candidate == fd && bytes >= 16 {
            assert_eq!(done.cpu.x(0), (-8i64) as u64);
        } else {
            assert_eq!(done.cpu.x(0), (-1_000_000_000i64) as u64);
        }
        assert_eq!((done.stats.gpu.calls, done.stats.instructions), (1, 6));
        assert_eq!(done.stats.native.checkpoint_retries, 0);
        memory.publish_joined().unwrap();
        assert_eq!(memory.read_array::<32>(0x3000).unwrap(), [0xa5; 32]);
    }
}
#[test]
fn a_native_peer_runs_while_gpu_lock_is_held_and_stop_cancels_only_the_unstarted_call() {
    a_native_peer_runs_while_gpu_lock_is_held_and_stop_cancels_only_the_unstarted_call_case(true);
}
#[test]
fn inline_a_native_peer_runs_while_gpu_lock_is_held_and_stop_cancels_only_the_unstarted_call() {
    a_native_peer_runs_while_gpu_lock_is_held_and_stop_cancels_only_the_unstarted_call_case(false);
}
fn a_native_peer_runs_while_gpu_lock_is_held_and_stop_cancels_only_the_unstarted_call_case(
    profile: bool,
) {
    let context = trames_vulkan::Context::new(trames_vulkan::Backend::new());
    let lease = context.try_lock().unwrap();
    let control = Arc::new(Control::new(100));
    let (work, mut memory) = gpu_query_work(context.clone(), control.clone());
    let (mut peer, mut peer_memory) =
        native_work(3, [0x2000, 42, 128], Permissions::RW, control.clone());
    peer.pid = 2;
    let epoch = crate::run_queue::Epoch::new(control.clone());
    epoch.add(crate::run_queue::Job::new(work, 1, 0, None));
    epoch.add(crate::run_queue::Job::new(peer, 1, 0, None));
    epoch.assign(&[(1, 0)]);
    let mut pool = Pool::with_profiling(1, profile);
    pool.ensure(0).unwrap();
    pool.launch(0, epoch.clone()).unwrap();
    assert!(matches!(
        pool.event_timeout(Duration::from_secs(2)).unwrap(),
        Some(Event::EpochStopped(0))
    ));
    let done = epoch.drain();
    let gpu = done.iter().find(|d| d.pid == 1).unwrap();
    let peer = done.iter().find(|d| d.pid == 2).unwrap();
    assert_eq!(
        (
            gpu.stats.instructions,
            gpu.stats.gpu.calls,
            gpu.stats.gpu.waits
        ),
        (3, 0, 1)
    );
    assert_eq!(gpu.cpu.pc, 0x100c);
    assert!(gpu.gpu_pending.is_none());
    assert_eq!(peer.stats.native.function_calls[2], 1);
    assert_eq!(control.budget.available(), 91);
    memory.publish_joined().unwrap();
    peer_memory.publish_joined().unwrap();
    assert_eq!(memory.read_array::<32>(0x3000).unwrap(), [0xa5; 32]);
    assert_eq!(peer_memory.read_array::<128>(0x2000).unwrap(), [42; 128]);
    drop(lease);
    assert!(epoch.take(0).is_none());
}
#[test]
fn resumed_gpu_bad_arguments_signal_the_process_without_retiring_the_call() {
    let context = trames_vulkan::Context::new(trames_vulkan::Backend::new());
    let control = Arc::new(Control::new(100));
    let (mut work, _memory) = gpu_query_work(context, control.clone());
    let snapshot = syscall_snapshot();
    let signals = snapshot.io_signals.clone();
    work.syscalls = Some(snapshot);
    let pc = work.cpu.pc;
    let mut job = crate::run_queue::Job::new(work, 1, 0, None);
    // A deferred call reacquires the context after the application unmapped
    // its argument block. No GPU effects have been accepted yet.
    job.gpu_pending = Some(crate::gpu::Pending::new(crate::gpu::Call {
        pc,
        operation: 79,
        args: [79, 0x8000_0000, 128],
    }));
    let epoch = crate::run_queue::Epoch::new(control.clone());
    epoch.add(job);
    epoch.assign(&[(1, 0)]);
    let mut pool = Pool::new(1);
    pool.ensure(0).unwrap();
    pool.launch(0, epoch.clone()).unwrap();
    assert!(matches!(
        pool.event_timeout(Duration::from_secs(2)).unwrap(),
        Some(Event::EpochStopped(0))
    ));
    let done = epoch.drain().pop().unwrap();
    assert_eq!(signals.lifecycle().termination(), Some(11));
    assert!(matches!(
        done.fatal_fault,
        Some(trames_engine::CpuFault::Memory { .. })
    ));
    assert_eq!(
        done.stats.gpu.last_fault.map(|v| (v.0, v.1)),
        Some((pc, 79))
    );
    assert_eq!(
        (done.cpu.pc, done.stats.instructions, done.stats.chunks),
        (pc, 0, 0)
    );
    assert_eq!(control.budget.available(), 100);
}

#[test]
fn adopted_gpu_completion_never_replays_or_retires_its_accepted_hlt_twice() {
    adopted_gpu_completion_never_replays_or_retires_its_accepted_hlt_twice_case(true);
}
#[test]
fn inline_adopted_gpu_completion_never_replays_or_retires_its_accepted_hlt_twice() {
    adopted_gpu_completion_never_replays_or_retires_its_accepted_hlt_twice_case(false);
}
fn adopted_gpu_completion_never_replays_or_retires_its_accepted_hlt_twice_case(profile: bool) {
    let context = trames_vulkan::Context::new(trames_vulkan::Backend::new());
    let control = Arc::new(Control::new(100));
    let (mut work, _memory) = gpu_query_work(context, control.clone());
    work.cpu.pc = 0x100c;
    let mut job = crate::run_queue::Job::new(work, 1, 0, None);
    job.gpu_pending = Some(crate::gpu::Pending::adopted(crate::gpu::Compile {
        call: crate::gpu::Call {
            pc: 0x100c,
            operation: 27,
            args: [27, 0x2000, 128],
        },
        job: 1,
        began: Instant::now(),
        peer_instructions: 37,
    }));
    let epoch = crate::run_queue::Epoch::new(control.clone());
    epoch.add(job);
    epoch.assign(&[(1, 0)]);
    let mut pool = Pool::with_profiling(1, profile);
    pool.ensure(0).unwrap();
    pool.launch(0, epoch.clone()).unwrap();
    assert!(matches!(
        pool.event_timeout(Duration::from_secs(2)).unwrap(),
        Some(Event::EpochStopped(0))
    ));
    let done = epoch.drain().pop().unwrap();
    assert_eq!(done.cpu.x(0), (-4i64) as u64);
    assert_eq!(done.stats.instructions, 2); // RET + SVC; HLT retired in prior cohort.
    assert_eq!(done.stats.native.calls, 0);
    assert_eq!((done.stats.gpu.calls, done.stats.gpu.compiles), (0, 0));
    assert_eq!(done.stats.gpu.errors, 1);
    assert_eq!(done.stats.gpu.peer_instructions, 37);
    assert!(done.gpu_pending.is_none());
    assert_eq!(control.budget.available(), 98);
}

#[test]
fn deferred_native_reserves_hlt_before_effects_and_unstable_code_never_enters_body() {
    deferred_native_reserves_hlt_before_effects_and_unstable_code_never_enters_body_case(true);
}
#[test]
fn inline_deferred_native_reserves_hlt_before_effects_and_unstable_code_never_enters_body() {
    deferred_native_reserves_hlt_before_effects_and_unstable_code_never_enters_body_case(false);
}
fn deferred_native_reserves_hlt_before_effects_and_unstable_code_never_enters_body_case(
    profile: bool,
) {
    let mut pool = Pool::with_profiling(1, profile);
    pool.ensure(0).unwrap();
    let control = Arc::new(Control::new(4));
    let (work, mut memory) = native_work(3, [0x2000, 7, 128], Permissions::RW, control.clone());
    let Work {
        task: _,
        cpu,
        memory: old_view,
        ..
    } = work;
    drop(old_view);
    let live = Arc::new(LivePage {
        bytes: Mutex::new([0; PAGE_SIZE as usize]),
        version: AtomicU64::new(0),
        unstable: AtomicBool::new(false),
    });
    memory
        .map_backed(0x2000, vec![live.clone()], false, Permissions::RW, true)
        .unwrap();
    let work = Work {
        task: None,
        audio: None,
        gpu: None,
        pid: 1,
        cpu,
        memory: Some(Box::new(
            memory.parallel_view(&mut Default::default()).unwrap(),
        )),
        control: control.clone(),
        trace: Default::default(),
        syscalls: None,
    };
    pool.dispatch(0, work).unwrap();
    let done = pool.complete().unwrap();
    assert!(matches!(
        done.entry.outcome,
        Some(SliceOutcome::NativeCall { pc: 0x100c, .. })
    ));
    assert_eq!(done.stats.instructions, 3);
    assert_eq!(control.budget.available(), 0);
    assert_eq!(done.cpu.pc, 0x100c);
    assert_eq!((done.cpu.x(0), done.cpu.x(1)), (0x2000, 7));
    assert_eq!(done.stats.native.checkpoint_retries, 1);
    assert_eq!(done.stats.native.faults, 0);
    memory.publish_joined().unwrap();
    assert_eq!(memory.read_array::<128>(0x2000).unwrap(), [0; 128]);
    let mut registry = trames_accel::native::Registry::default();
    let value = registry
        .invoke(
            &mut memory,
            0x100c,
            trames_accel::native::PROFILE,
            3,
            [0x2000, 7, 128],
        )
        .unwrap();
    assert!(!value.fallback);
    assert_eq!(memory.read_array::<128>(0x2000).unwrap(), [7; 128]);
    assert_eq!(live.bytes.lock().unwrap()[..128], [0; 128]);

    let code = Arc::new(LivePage {
        bytes: Mutex::new(memory.read_array(0x1000).unwrap()),
        version: AtomicU64::new(0),
        unstable: AtomicBool::new(true),
    });
    memory
        .map_backed(0x1000, vec![code.clone()], false, Permissions::RX, true)
        .unwrap();
    let entered = Cell::new(false);
    for _ in 0..2 {
        assert!(matches!(
            registry.invoke_scoped(
                &mut memory,
                0x100c,
                trames_accel::native::PROFILE,
                3,
                [0x2000, 9, 128],
                || entered.set(true)
            ),
            Err(trames_accel::native::Error::Checkpoint)
        ));
    }
    assert!(!entered.get());
    assert_eq!(registry.metrics.faults, 0);
    assert_eq!(registry.metrics.checkpoint_retries, 2);
    assert_eq!(memory.read_array::<128>(0x2000).unwrap(), [7; 128]);
    code.unstable.store(false, Ordering::Relaxed);
    registry
        .invoke_scoped(
            &mut memory,
            0x100c,
            trames_accel::native::PROFILE,
            3,
            [0x2000, 9, 128],
            || entered.set(true),
        )
        .unwrap();
    assert!(entered.get());
    assert_eq!(memory.read_array::<128>(0x2000).unwrap(), [9; 128]);
}

#[test]
fn a_peer_completes_native_work_while_another_native_body_is_blocked_on_its_page() {
    for (peer_address, held_length) in [(0x3000, 4096), (0x2100, 128)] {
        let mut pool = Pool::new(2);
        pool.ensure(0).unwrap();
        pool.ensure(1).unwrap();
        let control = Arc::new(Control::new(POLL_INSTRUCTIONS * 4));
        let (first, mut memory) =
            native_work(3, [0x2000, 0x6b, 128], Permissions::RW, control.clone());
        let mut held_view = first.memory.clone().unwrap();
        let mut peer_cpu = first.cpu.clone();
        peer_cpu.set_x(0, peer_address);
        peer_cpu.set_x(1, 0x52);
        let peer = Work {
            task: None,
            audio: None,
            gpu: None,
            pid: 2,
            cpu: peer_cpu.into(),
            memory: first.memory.clone(),
            control: control.clone(),
            trace: Default::default(),
            syscalls: None,
        };
        let (held_tx, held_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let held = thread::spawn(move || {
            held_view
                .fill_with(0x2000, held_length, |bytes| {
                    held_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                    bytes.fill(0);
                })
                .unwrap()
        });
        held_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        pool.dispatch(0, first).unwrap();
        let began = Instant::now();
        while pool.active_native.load(Ordering::Relaxed) == 0
            && began.elapsed() < Duration::from_secs(5)
        {
            thread::yield_now();
        }
        assert_eq!(pool.active_native.load(Ordering::Relaxed), 1);
        pool.dispatch(1, peer).unwrap();
        let peer = pool
            .complete_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(peer.pid, 2);
        assert_eq!(peer.stats.instructions, 6);
        assert_eq!(peer.stats.native.worker_calls, 1);
        assert!(matches!(
            peer.entry.outcome,
            Some(SliceOutcome::Syscall { .. })
        ));
        assert_eq!(pool.peak_native.load(Ordering::Relaxed), 2);
        release_tx.send(()).unwrap();
        held.join().unwrap();
        let first = pool
            .complete_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(first.pid, 1);
        assert_eq!(first.stats.native.worker_calls, 1);
        assert_eq!(pool.active_native.load(Ordering::Relaxed), 0);
        memory.publish_joined().unwrap();
        assert_eq!(memory.read_array::<128>(0x2000).unwrap(), [0x6b; 128]);
        assert_eq!(memory.read_array::<128>(peer_address).unwrap(), [0x52; 128]);
    }
}

#[test]
fn native_returns_continue_locally_with_exact_retirement_and_guest_state() {
    let mut pool = Pool::new(1);
    pool.ensure(0).unwrap();
    for budget in 3..=6 {
        let control = Arc::new(Control::new(budget));
        let (work, mut memory) =
            native_work(3, [0x2000, 0x6b, 128], Permissions::RW, control.clone());
        pool.dispatch(0, work).unwrap();
        let done = pool
            .complete_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(done.stats.instructions, budget);
        assert_eq!(control.budget.available(), 0);
        assert_eq!(done.cpu.x(19), 0x1234);
        assert_eq!(done.cpu.sp(), 0x3000);
        assert_eq!(done.cpu.tpidr_el0, 0x5678);
        assert_eq!(done.cpu.fpcr, 0x400000);
        assert_eq!(done.cpu.fpsr, 17);
        memory.publish_joined().unwrap();
        if budget >= 4 {
            assert_eq!(done.stats.native.worker_calls, 1);
            assert_eq!(done.stats.native.calls, 1);
            assert_eq!(done.stats.native.faults, 0);
            assert_eq!(memory.read_array::<128>(0x2000).unwrap(), [0x6b; 128]);
        } else {
            assert_eq!(done.stats.native.calls, 0);
            assert_eq!(memory.read_array::<128>(0x2000).unwrap(), [0; 128]);
        }
        assert!(!matches!(
            done.entry.outcome,
            Some(SliceOutcome::NativeCall { .. })
        ));
    }
    assert_eq!(pool.active_native.load(Ordering::Relaxed), 0);
}

#[test]
fn native_oversized_and_protection_faults_refund_their_credit() {
    native_oversized_and_protection_faults_refund_their_credit_case(true);
}
#[test]
fn inline_native_oversized_and_protection_faults_refund_their_credit() {
    native_oversized_and_protection_faults_refund_their_credit_case(false);
}
fn native_oversized_and_protection_faults_refund_their_credit_case(profile: bool) {
    let mut pool = Pool::with_profiling(1, profile);
    pool.ensure(0).unwrap();
    let control = Arc::new(Control::new(4));
    let (work, mut memory) = native_work(
        3,
        [0x2000, 7, (1 << 20) + 1],
        Permissions::RW,
        control.clone(),
    );
    pool.dispatch(0, work).unwrap();
    let done = pool.complete().unwrap();
    assert_eq!(done.stats.instructions, 3);
    assert_eq!(done.cpu.pc, 0x100c);
    assert_eq!(done.cpu.x(0), 0x2000);
    assert_eq!(done.cpu.x(1), 7);
    assert_eq!(done.stats.native.fallbacks, 0);
    assert_eq!(done.stats.native.faults, 1);
    assert_eq!(control.budget.available(), 1);
    memory.publish_joined().unwrap();
    assert_eq!(memory.read_array::<128>(0x2000).unwrap(), [0; 128]);
    let control = Arc::new(Control::new(4));
    let (work, mut memory) = native_work(3, [0x2000, 7, 128], Permissions::R, control.clone());
    pool.dispatch(0, work).unwrap();
    let done = pool.complete().unwrap();
    assert_eq!(done.stats.instructions, 3);
    assert_eq!(done.cpu.pc, 0x100c);
    assert_eq!(done.cpu.x(0), 0x2000);
    assert_eq!(done.cpu.x(1), 7);
    assert_eq!(done.stats.native.faults, 1);
    assert_eq!(control.budget.available(), 1);
    assert!(matches!(
        done.entry.outcome,
        Some(SliceOutcome::Fault(trames_cpu::CpuFault::Memory {
            pc: 0x100c,
            error: trames_memory::MemoryError::Permission {
                address: 0x2000,
                access: trames_memory::Access::Write
            }
        }))
    ));
    memory.publish_joined().unwrap();
    assert_eq!(memory.read_array::<128>(0x2000).unwrap(), [0; 128]);
}

#[test]
fn retains_cpu_through_many_polls_without_a_peer_or_coordinator_message() {
    let mut pool = Pool::new(2);
    pool.ensure(0).unwrap();
    let control = Arc::new(Control::new(1_000_000));
    // subs x0,x0,#1; b.ne -4; svc #0.
    pool.dispatch(
        0,
        work(1, &[0xf1000400, 0x54ffffe1, 0xd4000001], 100_000, control),
    )
    .unwrap();
    let done = pool
        .complete_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    assert!(matches!(
        done.entry.outcome,
        Some(SliceOutcome::Syscall { .. })
    ));
    assert_eq!(done.stats.instructions, 200_001);
    assert_eq!(done.cpu.x(0), 0);
    assert!(done.stats.chunks >= 4);
    assert_eq!(pool.active.load(Ordering::Relaxed), 0);
}

#[test]
fn concurrent_workers_share_an_exact_non_divisible_budget() {
    let mut pool = Pool::new(2);
    for slot in 0..2 {
        pool.ensure(slot).unwrap();
    }
    for budget in [1, 17, POLL_INSTRUCTIONS + 3, 77_777] {
        let control = Arc::new(Control::new(budget));
        for slot in 0..2 {
            pool.dispatch(
                slot,
                work(slot as u32 + 1, &[0x14000000], 0, control.clone()),
            )
            .unwrap();
        }
        let a = pool.complete().unwrap();
        let b = pool.complete().unwrap();
        assert_eq!(a.stats.instructions + b.stats.instructions, budget);
        assert_eq!(control.budget.available(), 0);
        assert_eq!(pool.active.load(Ordering::Relaxed), 0);
    }
}

#[test]
fn rejected_native_does_not_retire_and_stops_queued_peers() {
    let mut pool = Pool::new(2);
    pool.ensure(0).unwrap();
    pool.ensure(1).unwrap();
    let control = Arc::new(Control::new(1));
    pool.dispatch(
        0,
        work(1, &[trames_accel::native::INSTRUCTION], 0, control.clone()),
    )
    .unwrap();
    let done = pool.complete().unwrap();
    assert!(matches!(
        done.entry.outcome,
        Some(SliceOutcome::Fault(trames_cpu::CpuFault::Trap {
            signal: 4,
            ..
        }))
    ));
    assert_eq!(done.stats.instructions, 0);
    assert_eq!(done.stats.native.rejected, 1);
    assert_eq!(control.budget.available(), 1);
    pool.dispatch(1, work(2, &[0x14000000], 0, control))
        .unwrap();
    let peer = pool.complete().unwrap();
    assert_eq!(peer.stats.instructions, 0);
    assert_eq!(peer.stats.chunks, 0);
    assert_eq!(pool.peak.load(Ordering::Relaxed), 1);
}

#[test]
fn fault_reports_retirement_from_all_preceding_polls() {
    let mut pool = Pool::new(1);
    pool.ensure(0).unwrap();
    pool.dispatch(
        0,
        work(
            1,
            &[0xf1000400, 0x54ffffe1, 0],
            100_000,
            Arc::new(Control::new(1_000_000)),
        ),
    )
    .unwrap();
    let done = pool.complete().unwrap();
    assert!(matches!(done.entry.outcome, Some(SliceOutcome::Fault(_))));
    assert_eq!(done.stats.instructions, 200_000);
    assert!(done.cpu.fault_retired() < POLL_INSTRUCTIONS);
}

#[test]
fn request_and_pool_teardown_stop_endless_guest_workers() {
    let mut pool = Pool::new(2);
    for slot in 0..2 {
        pool.ensure(slot).unwrap();
    }
    let control = Arc::new(Control::new(u64::MAX));
    for slot in 0..2 {
        pool.dispatch(
            slot,
            work(slot as u32 + 1, &[0x14000000], 0, control.clone()),
        )
        .unwrap();
    }
    assert!(pool
        .complete_timeout(Duration::from_millis(10))
        .unwrap()
        .is_none());
    control.close(crate::execution_control::End::Cancelled);
    let a = pool.complete().unwrap();
    let b = pool.complete().unwrap();
    assert!(a.stats.instructions + b.stats.instructions > 0);
    assert_eq!(pool.active.load(Ordering::Relaxed), 0);
    let control = Arc::new(Control::new(u64::MAX));
    pool.dispatch(0, work(1, &[0x14000000], 0, control))
        .unwrap();
    // Drop requests a stop before joining, even without a caller-held control.
    drop(pool);
}

#[test]
fn unshare_worker_distinguishes_sighand_subsets_and_pid_for_children() {
    use trames_vfs::task_credentials::namespace::transition::{SIGHAND, THREAD, VM};
    let mut caller = work(21, &[0xd4000001], 0, Arc::new(Control::new(1000)));
    let mut vfs = trames_vfs::Vfs::default();
    let mut snapshot = syscall_snapshot();
    let signals = trames_kernel::signal::Signals::default()
        .prepare_task()
        .unwrap();
    signals.bind_policy(vfs.pid_namespace());
    snapshot.io_signals = signals.io.clone();
    let directory = snapshot.io_routes.directory.clone();
    directory.publish_task(&signals.io, 21, 21, 21);
    let space = crate::space::Native::default();
    let peer = space.share(false);
    let subgroup = peer.share(true);
    let other = space.share(true);
    snapshot.native_space = Some(space.clone());
    caller.syscalls = Some(snapshot);
    let mut attempt = |flags| {
        caller.syscalls.as_mut().unwrap().namespaces = Some(vfs.task_namespaces());
        let trames_vfs::TaskNamespaceAttempt::Complete(state, result) =
            caller.namespace_work(97, [flags, 0, 0, 0, 0, 0]).run()
        else {
            panic!("unshare cannot wait here")
        };
        vfs.adopt_task_namespaces(state);
        result
    };
    assert_eq!(attempt(THREAD), Ok(0));
    assert_eq!(attempt(SIGHAND), Err(trames_vfs::Errno(22)));
    other.retire();
    assert_eq!(attempt(SIGHAND), Ok(0));
    assert_eq!(attempt(VM), Err(trames_vfs::Errno(22)));
    peer.retire();
    subgroup.retire();
    assert_eq!(attempt(VM), Ok(0));
    let thread = Arc::new(trames_kernel::signal::IoTask::default());
    thread.share_process(&signals.io);
    directory.publish_task(&thread, 22, 21, 21);
    assert_eq!(attempt(THREAD), Err(trames_vfs::Errno(22)));
    assert_eq!(attempt(trames_vfs::CLONE_NEWPID), Ok(0));
    assert_ne!(vfs.pid_namespace().id(), vfs.pid_children_namespace().id());
}

#[test]
fn page_completion_survives_preemption_before_the_worker_can_review_it() {
    use crate::run_queue::{Epoch, Job, PageWait, WaitState};

    let control = Arc::new(Control::new(100));
    let epoch = Epoch::unpreempted(control.clone());
    let mut item = work(1, &[0xd4000001], 0, control.clone());
    item.syscalls = Some(syscall_snapshot());
    let mut peer = work(2, &[0xd4000001], 0, control);
    peer.memory = item.memory.clone();
    epoch.add(Job::new(item, 3, 0, None));
    epoch.add(Job::new(peer, 3, 0, None));
    let task = epoch.take(0).unwrap();
    let peer = epoch.take(1).unwrap();
    assert_eq!(task.work.pid, 1);

    let pending = Arc::new(trames_memory::PageWait::default());
    let wait = PageWait::new(pending.clone());
    epoch.park(task, Some(WaitState::page(wait.clone())));
    pending.finish();
    let task = epoch.take(0).unwrap();
    // A sibling pauses this mm after dispatch, before the worker's first
    // wait.ready(). There will be no second completion from this provider.
    epoch.checkpoint(peer, SliceOutcome::Yield { instructions: 0 });
    epoch.park(task, None);
    let mut checkpoint = epoch.take_checkpoint().unwrap();
    assert_eq!(checkpoint.jobs.len(), 2);
    for job in &mut checkpoint.jobs {
        job.take_checkpoint();
    }
    epoch.restore_checkpoint(checkpoint, true);
    let mut task = epoch.take(0).unwrap();
    assert_eq!(task.work.pid, 1, "lost the preempted page waiter");
    assert!(
        matches!(task.waiting.take(), Some(WaitState::Page(original, _))
        if Arc::ptr_eq(&original, &wait) && original.ready())
    );
    epoch.park(task, None);
    epoch.stop();
    assert_eq!(epoch.drain().len(), 2);
}

#[test]
fn page_notification_during_deadline_sampling_survives_park_publication() {
    use crate::run_queue::{Epoch, Job, PageWait, WaitState};
    use trames_shared::{IoSignal, IoSubscription, ResourceWait};

    struct Resource(Arc<IoSignal>);
    impl ResourceWait for Resource {
        fn ready(&self) -> bool {
            false
        }
        fn subscribe(&self, signal: &Arc<IoSignal>) -> Vec<IoSubscription> {
            assert!(Arc::ptr_eq(signal, &self.0));
            Vec::new()
        }
        fn deadline(&self) -> Option<Instant> {
            self.0.notify();
            None
        }
    }

    let control = Arc::new(Control::new(100));
    let epoch = Epoch::unpreempted(control.clone());
    let mut item = work(1, &[0xd4000001], 0, control.clone());
    item.syscalls = Some(syscall_snapshot());
    epoch.add(Job::new(item, 1, 0, None));
    let task = epoch.take(0).unwrap();
    let signal = task
        .work
        .syscalls
        .as_ref()
        .unwrap()
        .io_wake
        .clone()
        .unwrap();
    let pending = trames_memory::PageWait::resource(Arc::new(Resource(signal)));
    let wait = PageWait::new(pending);
    epoch.park(task, Some(WaitState::page(wait.clone())));
    // Bound a lost-wakeup regression with an unrelated runnable peer.
    epoch.add(Job::new(work(2, &[0xd4000001], 0, control), 1, 0, None));
    let mut task = epoch.take(0).unwrap();
    assert_eq!(task.work.pid, 1);
    assert!(
        matches!(task.waiting.take(), Some(WaitState::Page(original, _)) if Arc::ptr_eq(&original, &wait))
    );
    epoch.park(task, None);
    epoch.stop();
    assert_eq!(epoch.drain().len(), 2);
}

#[test]
fn resumed_seccomp_dispatch_checks_live_registers_and_task_before_reusing_a_verdict() {
    use trames_kernel::seccomp::{Filter, Instruction};
    let deny = |errno| {
        Arc::new(
            Filter::validate(vec![Instruction {
                code: 6,
                yes: 0,
                no: 0,
                value: 0x50000u32 | errno,
            }])
            .unwrap(),
        )
    };
    for change in 0..=9 {
        let mut item = work(22, &[0xd4000001], 0, Arc::new(Control::new(100)));
        item.memory = None;
        item.cpu.set_x(8, 172);
        let mut snapshot = syscall_snapshot();
        snapshot.seccomp.push(deny(13));
        snapshot.seccomp.dispatch_entry(172, 0x1000, [0; 6], None);
        let saved = snapshot.seccomp.entry_cpu(&*item.cpu);
        // A peer publishes a policy after admission. The initial register
        // snapshot remains valid only for the unmodified, original call.
        snapshot.seccomp.clone().push(deny(7));
        match change {
            0 => (),
            1 => item.cpu.set_x(8, 173),
            2 => item.cpu.pc += 4,
            3..=8 => item.cpu.set_x(change - 3, 1 << 48),
            _ => {
                snapshot.seccomp = Default::default();
                snapshot.seccomp.push(deny(7));
            }
        }
        item.syscalls = Some(snapshot);
        let mut job = crate::run_queue::Job::new(item, 1, 0, None);
        job.entry.decision = Some(saved);
        if change != 0 {
            // Even a denial of the replacement call must discard the old input.
            job.entry.import = Some(Box::new(crate::PendingEntry::Sleep(
                trames_kernel::clock::sleep::Sleep::new(101, [0; 6]).unwrap(),
            )));
        }
        let step = crate::syscall_dispatch::execute(
            &mut job,
            &mut Memory::default(),
            None,
            0,
            SliceOutcome::Syscall { instructions: 0 },
        );
        assert_eq!(step.syscalls, 1);
        assert!(step.outcome.is_none() && job.waiting.is_none());
        assert_eq!(
            job.work.cpu.x(0) as i64,
            if change == 0 { -13 } else { -7 },
            "change={change}"
        );
        assert!(
            job.entry.decision.is_none(),
            "terminal entry, change={change}"
        );
        assert!(job.entry.import.is_none(), "stale import, change={change}");
    }
}

#[test]
fn futex_pi_fast_acquire_and_unlock_retire_in_place_without_a_sleep() {
    let control = Arc::new(Control::new(100));
    let epoch = crate::run_queue::Epoch::unpreempted(control.clone());
    let mut memory = Memory::default();
    memory.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
    let mut item = work(22, &[0xd4000001], 0, control);
    item.memory = None;
    item.syscalls = Some(syscall_snapshot());
    let mut job = crate::run_queue::Job::new(item, 1, 0, None);
    for (op, address, result, word) in [
        (134, 0x2000, 0, 22),
        (135, 0x2000, 0, 0),
        (136, 0x2000, 0, 22),
        (135, 0x2000, 0, 0),
        (130, 0x2000, -38, 0),
        (130, 0x2001, -22, 0),
    ] {
        job.work.cpu.set_x(8, 98);
        job.work.cpu.set_x(0, address);
        job.work.cpu.set_x(1, op);
        let step = crate::syscall_dispatch::execute(
            &mut job,
            &mut memory,
            Some(&epoch),
            0,
            SliceOutcome::Syscall { instructions: 0 },
        );
        assert_eq!(step.syscalls, 1);
        assert!(job.waiting.is_none() && step.outcome.is_none(), "op={op}");
        assert_eq!(job.work.cpu.x(0) as i64, result, "op={op}");
        assert_eq!(
            memory.read_array::<4>(0x2000).unwrap(),
            u32::to_le_bytes(word)
        );
    }
}

#[test]
fn resident_futex_calls_without_an_epoch_do_not_enqueue_waiters() {
    let snapshot = syscall_snapshot();
    let mut memory = Memory::default();
    memory.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
    for (nr, op) in [(98, 128), (98, 134), (98, 137), (449, 1), (455, 0)] {
        let mut cpu = Cpu::new(0x1004, 0);
        cpu.set_x(8, nr);
        cpu.set_x(0, 0x2000);
        cpu.set_x(1, op);
        assert_eq!(snapshot.invoke(&cpu, &mut memory, 0), None);
    }
    assert_eq!(
        snapshot
            .futex
            .table
            .wake((0, snapshot.futex.vm, 0x2000), 1, u32::MAX),
        0
    );
}
