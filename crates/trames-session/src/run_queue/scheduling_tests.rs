// SPDX-License-Identifier: GPL-3.0-or-later
//! Real queue/I/O contracts on every host. No guest instruction emulation.
use super::*;
use trames_execution::{ArchitecturalState, ExecutionArchitecture};
use trames_memory::{Memory, Permissions};
type Abi = crate::profile::GuestAbi;
type State = <Abi as ExecutionArchitecture>::State;
#[derive(Default, Clone)]
struct Fixture<const EXACT: bool, const LOCAL: bool = false>(State);
#[cfg(not(feature = "guest-amd64"))]
impl<const E: bool, const LOCAL: bool> trames_execution::Registers for Fixture<E, LOCAL> {
    fn x(&self, n: usize) -> u64 {
        self.0.x(n)
    }
    fn set_x(&mut self, n: usize, value: u64) {
        self.0.set_x(n, value);
    }
    fn pc(&self) -> u64 {
        self.0.pc
    }
}
#[cfg(feature = "guest-amd64")]
impl<const E: bool, const LOCAL: bool> trames_execution::X86_64RegisterFile for Fixture<E, LOCAL> {
    fn general_registers(&self) -> &trames_execution::X86_64Registers {
        &self.0.regs
    }
    fn general_registers_mut(&mut self) -> &mut trames_execution::X86_64Registers {
        &mut self.0.regs
    }
    fn original_syscall(&self) -> u64 {
        self.0.orig_rax
    }
    fn set_original_syscall(&mut self, n: u64) {
        self.0.orig_rax = n;
    }
}
impl<const E: bool, const LOCAL: bool> trames_engine::Cpu<Abi> for Fixture<E, LOCAL> {
    type Access = trames_memory::TaskMemory;
    type Engine = ();
    type Options = ();
    #[cfg(not(feature = "guest-amd64"))]
    const FEATURES: trames_execution::Features = trames_execution::Features {
        hwcap: 0,
        hwcap2: 0,
    };
    #[cfg(feature = "guest-amd64")]
    const FEATURES: trames_execution::X86_64Features = trames_execution::X86_64Features;
    const FEATURE_NAMES: &'static str = "scheduler contract";
    fn initialize_mm(memory: &mut trames_memory::Memory) -> Result<(), trames_memory::MemoryError> {
        memory.prepare_hardware()
    }
    const EXACT_INSTRUCTIONS: bool = E;
    const MAPPING_IPI: Option<fn(usize)> = if LOCAL { Some(record_ipi) } else { None };
    const PREEMPTION: Preemption = if LOCAL {
        Preemption::LocalTimer { kick: None }
    } else {
        Preemption::for_engine(E)
    };
    fn new(pc: u64, sp: u64) -> Self {
        Self(Abi::initial_state(pc, sp))
    }
    fn sp(&self) -> u64 {
        self.0.stack_pointer()
    }
    fn set_sp(&mut self, value: u64) {
        self.0.set_stack_pointer(value);
    }
    fn set_pc(&mut self, value: u64) {
        self.0.set_program_counter(value);
    }
    fn set_tls(&mut self, value: u64) {
        self.0.set_thread_pointer(value);
    }
    fn architectural_state(&self) -> State {
        self.0.clone()
    }
    fn restore_architectural_state(&mut self, state: &State) {
        self.0.clone_from(state);
    }
    fn set_native_calls(&mut self, _: bool) {}
    fn set_vulkan_calls(&mut self, _: bool) {}
    fn clear_exclusive(&mut self) {}
    fn fault_retired(&self) -> u64 {
        0
    }
    fn decode_stats(&self) -> DecodeStats {
        Default::default()
    }
    fn run(&mut self, _: &mut (), _: &mut Memory, _: u64) -> SliceOutcome {
        panic!("not an execution backend")
    }
    fn run_scheduled(
        &mut self,
        _: &mut (),
        _: &mut trames_memory::TaskMemory,
        instructions: Option<u64>,
        _: bool,
    ) -> SliceOutcome {
        assert_eq!(instructions.is_some(), E);
        SliceOutcome::Yield { instructions: 0 }
    }
}
fn epoch<const E: bool>(active: u64) -> Arc<Epoch<Fixture<E>>> {
    let epoch = Epoch::configured(
        Arc::new(Control::with_budget(u64::MAX, false)),
        None,
        true,
        u64::BITS as usize,
    );
    seed_slots(&epoch.active_slots, active, Ordering::Relaxed);
    epoch
}
fn job<const E: bool, const LOCAL: bool>(
    pid: u32,
    epoch: &Arc<Epoch<Fixture<E, LOCAL>>>,
    memory: &mut Memory,
) -> Box<Job<Fixture<E, LOCAL>>> {
    Job::new(
        Work {
            task: None,
            audio: None,
            gpu: None,
            pid,
            cpu: Fixture::default().into(),
            memory: Some(Box::new(memory.task_memory().unwrap())),
            control: epoch.control.clone(),
            trace: Default::default(),
            syscalls: None,
        },
        epoch.active_slots(),
        0,
        None,
    )
}
fn memory() -> Memory {
    let mut m = Memory::default();
    m.map(0x1000, 4096, Permissions::RW).unwrap();
    m
}

#[cfg(trames_interpreter_conformance)]
#[test]
fn physical_interrupt_never_claims_an_interpreter_poll() {
    fn check<const EXACT: bool>(expected: usize) {
        use trames_engine::Cpu as _;
        let epoch = epoch::<EXACT>(1);
        let mut memory = memory();
        let item = job(1, &epoch, &mut memory);
        // Counting instructions does not confer either mapping capability.
        assert!(Fixture::<EXACT>::QUIESCED.is_none());
        assert!(Fixture::<EXACT>::PARKABLE.is_none());
        let mut workers = crate::workers::Pool::new(1);
        workers.ensure(0).unwrap();
        workers.dispatch(0, item.work).unwrap();
        let done = workers
            .complete_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(done.stats.chunks, 1);
        assert_eq!(done.stats.instructions, 0);
        assert_eq!(epoch.control.claims.load(Ordering::Relaxed), expected);
        drop(done);
        drop(workers);
        assert!(memory.tasks_idle());
    }
    check::<false>(0);
    check::<true>(1);
}

/// A descheduled control owner must not stall an unrelated same-mm turn.
/// The timeout releases the guard on regressions so this fails with a
/// bounded diagnostic rather than wedging the test process.
#[cfg(trames_interpreter_conformance)]
#[test]
fn directed_wait_selection_and_late_delivery_do_not_acquire_control() {
    use std::sync::mpsc::channel;
    for active in [1, 3] {
        let e = epoch::<false>(active);
        let mut m = memory();
        let mut a = job(1, &e, &mut m);
        a.affinity = 1.into();
        let ptr = core::ptr::from_ref(a.as_ref());
        e.add(a);
        let mut a = e.take_with_engine(0, &mut ()).unwrap();
        let table = crate::futex::Futexes::default();
        let key = (0, 1, 0x1000);
        let register = || {
            table
                .wait_target(key, 1, 1, Some(e.futex_target()), || Ok::<_, ()>(()))
                .unwrap()
        };
        let wait = register();
        let delayed = table
            .kernel()
            .wake_regular(key, 1, 1, core::convert::identity)
            .unwrap();
        a.waiting = Some(WaitState::Futex {
            wait,
            deadline: None,
        });
        let under_control = |operation: &mut dyn FnMut()| {
            std::thread::scope(|scope| {
                let (held, start) = channel();
                let (done, release) = channel();
                let owner = &e;
                let thread = scope.spawn(move || {
                    let guard = owner.queues.lock();
                    held.send(()).unwrap();
                    let r = release.recv_timeout(Duration::from_secs(2));
                    drop(guard);
                    r
                });
                start.recv().unwrap();
                operation();
                let _ = done.send(());
                assert_eq!(
                    thread.join().unwrap(),
                    Ok(()),
                    "turn blocked on global control"
                );
            });
        };
        let mut owner = Some(a);
        under_control(&mut || {
            owner = e.take_turn(
                0,
                &mut (),
                &mut CpuIdle::default(),
                Some((owner.take().unwrap(), Return::Wait)),
            );
        });
        assert_eq!(owner.as_ref().unwrap().stats.resumes, 1);
        let mut b = job(65, &e, &mut m);
        b.affinity = 1.into();
        e.add(b);
        let mut c = job(129, &e, &mut m);
        c.affinity = 1.into();
        e.add(c);
        let first = register();
        owner.as_mut().unwrap().waiting = Some(WaitState::Futex {
            wait: first,
            deadline: None,
        });
        under_control(&mut || {
            owner = e.take_turn(
                0,
                &mut (),
                &mut CpuIdle::default(),
                Some((owner.take().unwrap(), Return::Wait)),
            );
        });
        assert_eq!(e.sleepers.ids(), [1]);
        assert_eq!(table.publish(delayed).woken, 1);
        assert_eq!(
            e.sleepers.ids(),
            [1],
            "old result cannot wake a later incarnation"
        );
        let other = table
            .wait_target(key, 65, 1, Some(e.futex_target()), || Ok::<_, ()>(()))
            .unwrap();
        owner.as_mut().unwrap().waiting = Some(WaitState::Futex {
            wait: other,
            deadline: None,
        });
        under_control(&mut || {
            let b = owner.take().unwrap();
            assert_eq!(b.work.pid, 65);
            let c = e
                .take_turn(0, &mut (), &mut CpuIdle::default(), Some((b, Return::Wait)))
                .unwrap();
            assert_eq!(c.work.pid, 129);
            assert_eq!(e.sleepers.ids(), [1, 65]);
            assert_eq!(e.runnable.occupied(), 0);
            assert_eq!(table.wake(key, 2, 1), 2);
            assert!(e.sleepers.ids().is_empty());
            assert_eq!(e.runnable.len(), 2);
            owner = e.take_turn(
                0,
                &mut (),
                &mut CpuIdle::default(),
                Some((c, Return::Yield)),
            );
        });
        let a = owner.unwrap();
        assert_eq!(core::ptr::from_ref(a.as_ref()), ptr);
        assert_eq!((a.stats.waits, a.stats.resumes), (2, 2));
        assert!(a.waiting.is_none());
        e.park(a, None);
        e.stop();
        let mut ids = e.drain().into_iter().map(|j| j.pid).collect::<Vec<_>>();
        ids.sort_unstable();
        assert_eq!(ids, [1, 65, 129]);
        assert!(table.kernel().is_empty());
    }
}

/// The remote CPU must be able to receive an actual blocked owner, even
/// while an unrelated control operation is stopped. Also exercise the
/// opposite ordering: shutdown after the lane has released its admission.
#[cfg(trames_interpreter_conformance)]
#[test]
fn timed_directed_delivery_and_expiry_have_one_owner() {
    use std::sync::mpsc::sync_channel;
    let e = epoch::<false>(1);
    let mut m = memory();
    e.add(job(1, &e, &mut m));
    let mut task = e.take_with_engine(0, &mut ()).unwrap();
    let task = std::thread::scope(|scope| {
        let (go, start) = sync_channel(0);
        let (send, done) = sync_channel(0);
        let epoch = &e;
        scope.spawn(move || {
            while start.recv().is_ok() {
                let mut jobs = epoch.sleepers.for_pid(1).lock();
                let delivered = jobs.remove(&1);
                epoch.sleepers.publish_local(1, &jobs);
                drop(jobs);
                send.send(delivered).unwrap();
            }
        });
        for _ in 0..2048 {
            let deadline = Instant::now();
            task.waiting = Some(WaitState::Sleep {
                deadline,
                remaining: 0,
            });
            {
                let mut jobs = e.sleepers.for_pid(1).lock();
                assert!(jobs.insert_directed(1, task).is_ok());
                e.sleepers.publish_local(1, &jobs);
            }
            assert_eq!(e.sleepers.next_deadline(), Some(deadline));
            go.send(()).unwrap();
            let expired = e
                .sleepers
                .pop_expired(&mut e.queues.lock().events, Instant::now());
            let delivered = done.recv().unwrap();
            assert_ne!(expired.is_some(), delivered.is_some());
            task = expired.or(delivered).unwrap();
            task.waiting = None;
            assert_eq!(e.sleepers.next_deadline(), None);
        }
        task
    });
    e.park(task, None);
    e.cancel();
}

#[test]
fn directed_idle_and_remote_resume_need_no_control_owner() {
    use std::sync::mpsc::channel;
    for (cancel, timed) in [(false, false), (true, false), (false, true), (true, true)] {
        let e = epoch::<false>(3);
        let mut m = memory();
        for pid in 1..=2 {
            let mut task = job(pid, &e, &mut m);
            task.affinity = (1 << (pid - 1)).into();
            e.add(task);
        }
        let mut a = e.take_with_engine(0, &mut ()).unwrap();
        let b = e.take_with_engine(1, &mut ()).unwrap();
        let identity = core::ptr::from_ref(a.as_ref());
        let domain = a.domain.clone().unwrap();
        let table = crate::futex::Futexes::default();
        let key = (0, 1, 0x1000);
        let wait = table
            .wait_target(key, 1, 1, Some(e.futex_target()), || Ok::<_, ()>(()))
            .unwrap();
        a.waiting = Some(WaitState::Futex {
            wait,
            deadline: timed.then(|| (Instant::now() + Duration::from_secs(10)).into()),
        });
        assert_eq!(e.running(), 3);
        let next = std::thread::scope(|scope| {
            let (held, start) = channel();
            let (done, release) = channel();
            let epoch = &e;
            let controller = scope.spawn(move || {
                let guard = epoch.queues.lock();
                held.send(()).unwrap();
                let result = release.recv_timeout(Duration::from_secs(3));
                drop(guard);
                if result.is_err() {
                    epoch.cancel();
                }
                result
            });
            start.recv().unwrap();
            let worker = scope.spawn(move || {
                epoch.take_turn(0, &mut (), &mut CpuIdle::default(), Some((a, Return::Wait)))
            });
            let until = Instant::now() + Duration::from_secs(2);
            while e.running() != 2 || !e.sleeping_slots.contains(0, Ordering::Acquire) {
                assert!(Instant::now() < until, "local release required control");
                std::thread::yield_now();
            }
            assert!(e.sleepers.for_pid(1).lock().contains_key(&1));
            assert_eq!(e.sleepers.next_deadline().is_some(), timed);
            assert_eq!(domain.running(), 1);
            if cancel {
                done.send(()).unwrap();
                assert_eq!(controller.join().unwrap(), Ok(()));
                e.cancel();
                assert!(worker.join().unwrap().is_none());
                return None;
            }
            assert_eq!(table.wake(key, 1, 1), 1);
            let next = worker.join().unwrap();
            let _ = done.send(());
            assert_eq!(
                controller.join().unwrap(),
                Ok(()),
                "dispatch required control"
            );
            next
        });
        assert_eq!(e.sleeping_slots.load(Ordering::Relaxed), 0);
        if cancel {
            assert!(next.is_none());
            assert_eq!(domain.running(), 1);
            assert_eq!(table.wake(key, 1, 1), 1);
        } else {
            let a = next.unwrap();
            assert_eq!(core::ptr::from_ref(a.as_ref()), identity);
            assert!(a.waiting.is_none());
            assert_eq!((a.stats.waits, a.stats.resumes), (1, 1));
            assert_eq!(e.running(), 3);
            assert_eq!(domain.running(), 2);
            assert!(e.runnable.is_empty() && e.sleepers.ids().is_empty());
            e.park(a, None);
        }
        e.park(b, None);
        e.cancel();
        assert_eq!(domain.running(), 0);
        let mut ids = e.drain().into_iter().map(|j| j.pid).collect::<Vec<_>>();
        ids.sort_unstable();
        assert_eq!(ids, [1, 2]);
        assert!(table.kernel().is_empty());
    }
}

#[cfg(trames_interpreter_conformance)]
#[test]
fn simultaneous_idle_returns_keep_one_service_owner() {
    for deadline in [false, true] {
        let e = epoch::<false>(3);
        let mut m = memory();
        for pid in 1..=2 {
            let mut task = job(pid, &e, &mut m);
            task.affinity = (1 << (pid - 1)).into();
            e.add(task);
        }
        let tasks = [
            e.take_with_engine(0, &mut ()).unwrap(),
            e.take_with_engine(1, &mut ()).unwrap(),
        ];
        let domain = tasks[0].domain.clone().unwrap();
        let table = crate::futex::Futexes::default();
        let start = std::sync::Barrier::new(3);
        std::thread::scope(|scope| {
            for (slot, mut task) in tasks.into_iter().enumerate() {
                let wait = table
                    .wait_target(
                        (0, 1, 0x1000),
                        task.work.pid,
                        1,
                        Some(e.futex_target()),
                        || Ok::<_, ()>(()),
                    )
                    .unwrap();
                task.waiting = Some(WaitState::Futex {
                    wait,
                    deadline: (deadline && slot == 1)
                        .then(|| (Instant::now() + Duration::from_millis(75)).into()),
                });
                let (epoch, gate) = (&e, &start);
                scope.spawn(move || {
                    gate.wait();
                    let next = epoch.take_turn(
                        slot,
                        &mut (),
                        &mut CpuIdle::default(),
                        Some((task, Return::Wait)),
                    );
                    if let Some(job) = next {
                        assert!(deadline && job.work.pid == 2);
                        epoch.park(job, None);
                    }
                });
            }
            start.wait();
            let until = Instant::now() + Duration::from_secs(2);
            loop {
                let ready = if deadline {
                    !e.runnable.is_empty()
                } else {
                    e.sleeping_slots.load(Ordering::Acquire) == 3 && e.running() == 0
                };
                if ready || Instant::now() >= until {
                    e.cancel();
                    assert!(ready, "last CPU did not service the epoch");
                    break;
                }
                std::thread::yield_now();
            }
        });
        assert_eq!(domain.running(), 0);
        assert_eq!(e.sleeping_slots.load(Ordering::Acquire), 0);
        assert_eq!(e.drain().len(), 2);
    }
}

#[test]
fn uncontested_yield_keeps_its_admission_but_cannot_skip_service_or_pause() {
    let e = epoch::<false>(1);
    e.add(job(1, &e, &mut memory()));
    let current = e.take_with_engine(0, &mut ()).unwrap();
    let domain = current.domain.clone().unwrap();
    let identity = core::ptr::from_ref(current.as_ref());
    let rotate = |task| {
        e.rotate(
            0,
            task,
            Return::Yield,
            &mut None,
            &mut ExitRequests::default(),
        )
    };
    let current = rotate(current).ok().expect("retain the sole runnable job");
    assert_eq!(identity, core::ptr::from_ref(current.as_ref()));
    assert_eq!(current.stats.yields, 1);
    assert_eq!(domain.running(), 1);
    assert_eq!(e.running(), 1);
    assert!(e.runnable.is_empty());

    e.next_deadline.store(0, Ordering::Relaxed);
    let current = rotate(current).err().expect("timer needs service");
    e.next_deadline.store(u64::MAX, Ordering::Relaxed);
    e.maintenance.store(true, Ordering::Relaxed);
    let current = rotate(current).err().expect("pending checkpoint");
    e.maintenance.store(false, Ordering::Relaxed);
    let mut exits = ExitRequests::default();
    e.queues
        .lock()
        .domains
        .pause([domain.id].into(), &mut exits);
    dispatch_exits(exits);
    let current = rotate(current).err().expect("paused mm");
    assert_eq!(current.stats.yields, 1);
    e.park(current, None);
    assert_eq!(domain.running(), 0);
    e.cancel();
}

#[test]
fn idle_lane_resumes_only_with_a_live_peer_and_no_pending_service() {
    let e = epoch::<false>(3);
    let mut m = memory();
    for pid in 1..=2 {
        let mut task = job(pid, &e, &mut m);
        task.affinity = (1 << (pid - 1)).into();
        e.add(task);
    }
    let resume = || e.resume_local(0, e.lanes[0].lock());
    assert!(resume().is_none(), "first CPU must coordinate idle exit");
    assert_eq!(e.runnable.len(), 2);
    let peer = e.take_with_engine(1, &mut ()).unwrap();
    e.maintenance.store(true, Ordering::Relaxed);
    assert!(resume().is_none());
    assert_eq!(e.runnable.len(), 1);
    e.maintenance.store(false, Ordering::Relaxed);
    let next = resume().expect("only local task");
    assert_eq!((next.work.pid, next.stats.worker), (1, 0));
    assert_eq!(e.running(), 3);
    assert!(e.runnable.is_empty());
    let domain = next.domain.clone().unwrap();
    assert_eq!(domain.running(), 2);
    e.park(next, None);
    e.park(peer, None);
    assert_eq!(domain.running(), 0);
    e.cancel();
}

#[test]
fn rotation_spreads_backlog_only_to_an_eligible_sleeping_peer() {
    for mobile in [false, true] {
        let e = epoch::<false>(3);
        let mut m = memory();
        for pid in 1..=2 {
            let mut item = job(pid, &e, &mut m);
            item.affinity = 1.into();
            e.add(item);
        }
        let mut current = e.take_with_engine(0, &mut ()).unwrap();
        let pid = current.work.pid;
        let domain = current.domain.clone().unwrap();
        if mobile {
            current.affinity = 3.into();
        }
        seed_slots(&e.sleeping_slots, 2, Ordering::Release);
        let next = e
            .rotate(
                0,
                current,
                Return::Yield,
                &mut None,
                &mut ExitRequests::default(),
            )
            .ok()
            .unwrap();
        assert_ne!(next.work.pid, pid);
        assert_eq!(domain.running(), 1);
        assert_eq!(e.runnable.len(), 1);
        assert_eq!(e.runnable.occupied(), if mobile { 2 } else { 1 });
        assert_eq!(
            e.sleeping_slots.load(Ordering::Acquire),
            if mobile { 0 } else { 2 }
        );
        if mobile {
            let moved = e.take_with_engine(1, &mut ()).unwrap();
            assert_eq!(moved.work.pid, pid);
            assert_eq!(domain.running(), 2);
            e.park(moved, None);
        }
        e.park(next, None);
        e.cancel();
    }
}

#[test]
fn rotate_one_mm_preserves_original_jobs_and_running_custody() {
    let e = epoch::<false>(1);
    let mut m = memory();
    let mut owners = Vec::new();
    for pid in 1..=129 {
        let task = job(pid, &e, &mut m);
        owners.push(core::ptr::from_ref(task.as_ref()));
        e.add(task);
    }
    let mut current = e.take_with_engine(0, &mut ()).unwrap();
    for turn in 0..owners.len() * 3 {
        assert_eq!(
            core::ptr::from_ref(current.as_ref()),
            owners[turn % owners.len()]
        );
        current = e
            .rotate(
                0,
                current,
                Return::Yield,
                &mut None,
                &mut ExitRequests::default(),
            )
            .ok()
            .expect("one local transfer");
    }
    {
        assert_eq!(e.running().count(), 1);
        assert_eq!(e.running(), 1);
        assert_eq!(e.runnable.len(), owners.len() - 1);
        assert_eq!(e.runnable.occupied(), 1);
        assert_eq!(
            e.runnable
                .donors(&e.runnable.occupied(), &Default::default()),
            1
        );
    }
    e.park(current, None);
    e.cancel();
}

#[test]
fn affinity_moves_the_running_owner_and_preserves_only_a_real_sibling_admission() {
    for (sibling, same_mm) in [(false, false), (true, true), (true, false)] {
        let e = epoch::<false>(3);
        let mut m = memory();
        let mut other = memory();
        for pid in 1..=if sibling { 3 } else { 2 } {
            let mut task = job(
                pid,
                &e,
                if pid == 3 && !same_mm {
                    &mut other
                } else {
                    &mut m
                },
            );
            task.affinity = (if pid == 2 { 2 } else { 1 }).into();
            e.add(task);
        }
        let mut a = e.take_with_engine(0, &mut ()).unwrap();
        let b = e.take_with_engine(1, &mut ()).unwrap();
        let original = core::ptr::from_ref(a.as_ref());
        let domain = a.domain.clone().unwrap();
        assert_eq!(domain.running(), 2);
        a.affinity = 2.into();
        let handoff = |task| {
            e.park_local(
                0,
                task,
                Return::Yield,
                &mut None,
                &mut ExitRequests::default(),
                &mut CpuIdle::default(),
            )
        };
        // Never block with two opposing source locks. The original
        // allocation and all counts must be intact if the target is busy.
        let destination = e.lanes[1].lock();
        let a = handoff(a)
            .err()
            .expect("contended lane returns the original");
        assert_eq!(original, core::ptr::from_ref(a.as_ref()));
        assert_eq!(domain.running(), 2);
        drop(destination);
        let (tx, rx) = std::sync::mpsc::channel();
        let (start, started) = std::sync::mpsc::channel();
        let owner = e.clone();
        let controller = std::thread::spawn(move || {
            let guard = owner.queues.lock();
            start.send(()).unwrap();
            let result = rx.recv_timeout(Duration::from_secs(3));
            drop(guard);
            result
        });
        started.recv().unwrap();
        let c = handoff(a).ok().expect("direct migration");
        let _ = tx.send(());
        controller
            .join()
            .unwrap()
            .expect("migration required the control owner");
        assert_eq!(c.as_ref().map(|job| job.work.pid), sibling.then_some(3));
        assert_eq!(domain.running(), 1 + usize::from(same_mm));
        assert_eq!(e.running(), if sibling { 3 } else { 2 });
        assert_eq!(e.runnable.occupied(), 2);
        let a = e
            .take_turn(
                1,
                &mut (),
                &mut CpuIdle::default(),
                Some((b, Return::Yield)),
            )
            .unwrap();
        assert_eq!(original, core::ptr::from_ref(a.as_ref()));
        assert_eq!(a.stats.worker, 1);
        assert_eq!(a.stats.yields, 1);
        if let Some(c) = c {
            let selected = c.domain.as_ref().unwrap().clone();
            assert_eq!(Arc::ptr_eq(&selected, &domain), same_mm);
            assert_eq!(selected.running(), 1 + usize::from(same_mm));
            e.park(c, None);
            assert_eq!(selected.running(), usize::from(same_mm));
        }
        e.park(a, None);
        e.cancel();
        assert_eq!(domain.running(), 0);
    }
}

#[test]
fn first_active_cpu_adopts_unreserved_cold_work_even_when_already_occupied() {
    let mut m = memory();
    let e = epoch::<false>(0);
    for (pid, home, mask) in [(1, 0, 1), (2, 3, 9), (3, 3, 9), (4, 3, 8), (5, 3, 9)] {
        let mut task = job(pid, &e, &mut m);
        task.stats.worker = home;
        task.affinity = mask.into();
        e.add(task);
    }
    e.assign(&[(5, 3)]);
    seed_slots(&e.active_slots, 1, Ordering::Relaxed);
    e.adopt(0);
    let first = e.take_with_engine(0, &mut ()).unwrap();
    assert_eq!(first.work.pid, 1);
    let second = e
        .rotate(
            0,
            first,
            Return::Yield,
            &mut None,
            &mut ExitRequests::default(),
        )
        .ok()
        .unwrap();
    assert_eq!(second.work.pid, 2);
    let third = e
        .rotate(
            0,
            second,
            Return::Yield,
            &mut None,
            &mut ExitRequests::default(),
        )
        .ok()
        .unwrap();
    assert_eq!(third.work.pid, 3);
    seed_slots(&e.active_slots, 9, Ordering::Relaxed);
    let reserved = e.take_with_engine(3, &mut ()).unwrap();
    assert_eq!(reserved.work.pid, 5);
    let pinned = e
        .rotate(
            3,
            reserved,
            Return::Yield,
            &mut None,
            &mut ExitRequests::default(),
        )
        .ok()
        .unwrap();
    assert_eq!(pinned.work.pid, 4);
    e.park(third, None);
    e.park(pinned, None);
    e.cancel();
}

#[test]
fn highest_cpu_can_steal_eligible_work_without_displacing_a_pinned_job() {
    let high = 256;
    let mut m = memory();
    let e = Epoch::<Fixture<false>>::configured(
        Arc::new(Control::with_budget(u64::MAX, false)),
        None,
        true,
        high + 1,
    );
    e.active_slots.insert(0, Ordering::Relaxed);
    let mut pinned = job(1, &e, &mut m);
    pinned.affinity = 1.into();
    e.add(pinned);
    let mut flexible = job(2, &e, &mut m);
    flexible.affinity = CpuSet::one(0).union(&CpuSet::one(high));
    e.add(flexible);
    let held = e.take_with_engine(0, &mut ()).unwrap();
    assert_eq!(held.work.pid, 1);
    e.active_slots.insert(high, Ordering::Relaxed);
    let next = e.take_with_engine(high, &mut ()).unwrap();
    assert_eq!(next.work.pid, 2);
    assert_eq!(next.stats.worker, high);
    assert_eq!(e.running(), CpuSet::one(0).union(&CpuSet::one(high)));
    e.park(held, None);
    e.park(next, None);
    e.cancel();
}

#[test]
fn local_rotation_pulls_a_queued_sibling_without_control() {
    let mut m = memory();
    let e = epoch::<false>(3);
    for pid in 1..=2 {
        let mut task = job(pid, &e, &mut m);
        task.affinity = (1 << (pid - 1)).into();
        e.add(task);
    }
    let left = e.take_with_engine(0, &mut ()).unwrap();
    let right = e.take_with_engine(1, &mut ()).unwrap();
    e.add(job(3, &e, &mut m));
    let (slot, mut current, other) = if e.runnable.local(0) {
        (1, right, left)
    } else {
        (0, left, right)
    };
    assert!(!e.runnable.local(slot));
    current.waiting = Some(WaitState::Sleep {
        deadline: Instant::now() + Duration::from_secs(10),
        remaining: 0,
    });
    let guard = e.queues.lock();
    let next = e
        .rotate(
            slot,
            current,
            Return::Wait,
            &mut None,
            &mut ExitRequests::default(),
        )
        .ok()
        .expect("eligible donor");
    drop(guard);
    assert_eq!((next.work.pid, next.stats.worker), (3, slot));
    assert_eq!(e.running(), 3);
    assert!(e.runnable.is_empty());
    e.park(next, None);
    e.park(other, None);
    e.cancel();
}

#[test]
fn local_rotation_leaves_a_paused_destination_queued() {
    let e = epoch::<true>(1);
    e.add(job(1, &e, &mut memory()));
    e.add(job(2, &e, &mut memory()));
    let rotate = |task| {
        e.rotate(
            0,
            task,
            Return::Yield,
            &mut None,
            &mut ExitRequests::default(),
        )
    };
    let first = e.take_with_engine(0, &mut ()).unwrap();
    let destination = first.domain.clone().unwrap();
    let second = rotate(first).ok().unwrap();
    let running = second.domain.clone().unwrap();
    let mut exits = ExitRequests::default();
    e.queues
        .lock()
        .domains
        .pause([destination.id].into(), &mut exits);
    dispatch_exits(exits);
    let second = rotate(second)
        .err()
        .expect("a paused mm cannot take the slot");
    assert_eq!(second.work.pid, 2);
    assert_eq!((destination.running(), running.running()), (0, 1));
    assert_eq!(e.runnable.len(), 1);
    e.park(second, None);
    e.cancel();
    assert_eq!((destination.running(), running.running()), (0, 0));
}

#[test]
fn local_mm_change_transfers_one_charge_and_indexes_timed_waits() {
    let e = epoch::<true>(1);
    e.add(job(1, &e, &mut memory()));
    e.add(job(2, &e, &mut memory()));
    let rotate = |task, action| e.rotate(0, task, action, &mut None, &mut ExitRequests::default());
    let first = e.take_with_engine(0, &mut ()).unwrap();
    let old = first.domain.clone().unwrap();
    let mut second = rotate(first, Return::Yield).ok().expect("next mm");
    let new = second.domain.clone().unwrap();
    assert_eq!(second.work.pid, 2);
    assert_eq!((old.running(), new.running()), (0, 1));

    let at = Instant::now() + Duration::from_secs(10);
    second.waiting = Some(WaitState::Sleep {
        deadline: at,
        remaining: 0,
    });
    let first = rotate(second, Return::Wait).ok().expect("local timer");
    assert_eq!(e.sleepers.next_deadline(), Some(at));
    assert_eq!(first.work.pid, 1);
    assert_eq!((old.running(), new.running()), (1, 0));
    assert_eq!(e.running(), 1);
    assert!(e.runnable.is_empty());
    e.park(first, None);
    e.cancel();
    assert_eq!((old.running(), new.running()), (0, 0));
    let mut retired = Vec::new();
    e.drain_into(|done| retired.push(done.pid));
    retired.sort_unstable();
    assert_eq!(retired, [1, 2]);
}

#[test]
fn broadcast_defers_one_placement_pass_and_rechecks_pause_and_affinity() {
    let e = epoch::<false>(3);
    let pool = crate::workers::Pool::with_profiling(4, false);
    e.bind_starter(pool.starter());
    let mut m = memory();
    let mut requests = ExitRequests::default();
    {
        let mut q = e.queues.lock();
        for pid in 1..=16 {
            let mut task = job(pid, &e, &mut m);
            task.affinity = 15.into();
            e.ready(&mut q, task, &mut requests);
            assert_eq!(requests.len(), usize::from(pid > 2));
        }
    }
    assert!(matches!(&requests[0], ExecutionRequest::Expand(_)));
    assert_eq!(e.active_slots(), 3);
    assert_eq!(e.additional_slots(3.into(), 4).collect::<Vec<_>>(), [2, 3]);
    // A policy change before dispatch may withdraw the demand entirely.
    e.inspect_ready(&e.queues.lock(), |task| task.affinity = 3.into());
    dispatch_exits(requests);
    assert_eq!(e.active_slots(), 3);
    let mut requests = ExitRequests::default();
    {
        let mut q = e.queues.lock();
        let mut task = job(17, &e, &mut m);
        task.affinity = 15.into();
        e.ready(&mut q, task, &mut requests);
    }
    assert_eq!(requests.len(), 1);
    e.pause_host(true);
    dispatch_exits(requests);
    assert_eq!(e.active_slots(), 3);
    assert!(!e.activation_failed());
    e.cancel();
}

fn coverage<const E: bool>() {
    let e = epoch::<E>(15);
    let mut m = memory();
    e.add(job(1, &e, &mut m));
    let busy = e.take_with_engine(0, &mut ()).unwrap();
    seed_slots(&e.sleeping_slots, 14, Ordering::Release);
    for pid in 2..=4 {
        e.add(job(pid, &e, &mut m));
        assert!(
            !e.has_ready_for(0),
            "an awake or sleeping free worker covers this job"
        );
    }
    e.add(job(5, &e, &mut m));
    assert!(e.has_ready_for(0));
    e.park_hardware(busy, Arc::new(trames_memory::HardwareWait::default()));
    assert!(!e.has_ready_for(0));
}
#[test]
fn idle_workers_cover_ready_jobs_one_to_one_in_exact_and_native_schedules() {
    coverage::<false>();
    coverage::<true>();
}
#[test]
fn pinned_ready_job_requires_its_busy_worker_without_waking_unrelated_sleepers() {
    let e = epoch::<false>(15);
    let mut m = memory();
    e.add(job(1, &e, &mut m));
    let _busy = e.take_with_engine(0, &mut ()).unwrap();
    seed_slots(&e.sleeping_slots, 14, Ordering::Release);
    let mut pinned = job(2, &e, &mut m);
    pinned.affinity = 1.into();
    e.add(pinned);
    assert!(e.has_ready_for(0));
    assert_eq!(e.wake_traffic[0].load(Ordering::Relaxed), 0);
}
#[test]
fn one_notified_idle_worker_covers_repeated_maintenance_without_io_relay() {
    for (host_waiting, completing) in [(false, 0), (true, 0), (false, 1), (true, 1)] {
        let e = epoch::<false>(31);
        let mut m = memory();
        e.add(job(1, &e, &mut m));
        let _busy = e.take_with_engine(0, &mut ()).unwrap();
        let events = <Epoch<Fixture<false>> as trames_vfs::IoWake>::host_events(&e)
            .unwrap()
            .unwrap();
        events.arm();
        let mut q = e.queues.lock();
        q.host_waiting = host_waiting;
        q.completing = completing;
        // Slot 1 may own host I/O; the next slot may be occupied by a
        // queue-external completion. Neither can cover this maintenance.
        seed_slots(
            &e.sleeping_slots,
            31 & !((1 << (1 + usize::from(host_waiting) + completing)) - 1),
            Ordering::Release,
        );
        e.publish_deadline(Instant::now().checked_sub(Duration::from_millis(1)));
        for _ in 0..8 {
            e.notify(&mut q);
        }
        assert_eq!(e.wake_traffic[0].load(Ordering::Relaxed), 1);
        assert_eq!(e.wake_traffic[1].load(Ordering::Relaxed), 0);
        assert_eq!(
            e.sleeping_slots.load(Ordering::Acquire).count(),
            3 - usize::from(host_waiting) - completing
        );
        events.disarm();
    }
}
#[test]
fn an_already_timely_sleeper_covers_a_later_deadline() {
    let e = epoch::<false>(7);
    let mut m = memory();
    e.add(job(1, &e, &mut m));
    let _busy = e.take_with_engine(0, &mut ()).unwrap();
    let mut q = e.queues.lock();
    let deadline = Instant::now() + Duration::from_secs(1);
    seed_slots(&e.sleeping_slots, 6, Ordering::Release);
    let ticks = e.sleepers.ticks(deadline);
    e.sleep_deadlines[1].store(ticks, Ordering::Release);
    e.rearm_earlier(ticks);
    e.rearm_earlier(ticks + 1);
    assert_eq!(e.sleeping_slots.load(Ordering::Acquire), 6);
    assert!(!e.timer_covered(&CpuSet::one(2), ticks));
    assert!(!e.timer_covered(&CpuSet::one(1), ticks - 1));
    // Slot 2 has no timeout, but slot 1 already services this timer on time.
    e.publish_deadline(Some(deadline));
    e.notify(&mut q);
    assert_eq!(e.wake_traffic[0].load(Ordering::Relaxed), 0);
    e.publish_deadline(Some(deadline - Duration::from_millis(1)));
    e.notify(&mut q);
    assert_eq!(e.wake_traffic[0].load(Ordering::Relaxed), 1);
}
#[test]
fn incomplete_checkpoint_does_not_wake_idle_workers_or_unarmed_host_io() {
    use core::net::Ipv4Addr;
    use std::net::TcpListener;
    let e = epoch::<false>(15);
    let mut m = memory();
    e.add(job(1, &e, &mut m));
    e.add(job(2, &e, &mut m));
    let first = e.take_with_engine(0, &mut ()).unwrap();
    let _peer = e.take_with_engine(1, &mut ()).unwrap();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let mut v = trames_vfs::Vfs::default();
    v.configure_network(trames_vfs::NetworkMode::Loopback)
        .unwrap();
    let fd = v.socket(2, 1, 0).unwrap();
    let socket = v.socket_fd(fd).unwrap();
    assert!(matches!(
        socket.connect(listener.local_addr().unwrap()),
        Ok(()) | Err(trames_net::NetError(115))
    ));
    let _host = listener.accept().unwrap().0;
    assert_eq!(socket.connect_complete(), Ok(true));
    let direct =
        trames_linux::DirectSyscalls::new(v.direct_descriptors()).with_network(v.direct_network());
    let mut other = memory();
    e.add(job(3, &e, &mut other));
    let mut io = e.take_with_engine(2, &mut ()).unwrap();
    let Some(trames_linux::IoAttempt::Blocked(pending)) = direct.start(
        63,
        [fd as u64, 0x1000, 1, 0, 0, 0],
        io.work.memory.as_deref_mut().unwrap(),
        3,
        &e.io_target,
        None,
    ) else {
        panic!("TCP must park without data");
    };
    assert!(pending.external_wait());
    io.io = crate::run_queue::Io::Armed(pending);
    e.park_io(io);
    assert_eq!(
        e.wake_traffic[1].load(Ordering::Relaxed),
        0,
        "external work cannot wake an unarmed host wait"
    );
    let events = <Epoch<Fixture<false>> as trames_vfs::IoWake>::host_events(&e)
        .unwrap()
        .unwrap();
    {
        let mut q = e.queues.lock();
        q.host_waiting = true;
        events.arm();
        seed_slots(&e.sleeping_slots, 8, Ordering::Release);
    }
    e.checkpoint(first, SliceOutcome::Syscall { instructions: 0 });
    assert_eq!(
        e.wake_traffic[0].load(Ordering::Relaxed),
        0,
        "a non-quiescent checkpoint has no work for an idle peer"
    );
    assert_eq!(e.wake_traffic[1].load(Ordering::Relaxed), 0);
    events.disarm();
}
#[derive(Default)]
struct Interrupt(AtomicU64);
impl trames_engine::ExecutionInterrupt for Interrupt {
    fn request_exit(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}
static IPI_SLOTS: AtomicU64 = AtomicU64::new(0);
fn record_ipi(slot: usize) {
    IPI_SLOTS.fetch_or(1 << slot, Ordering::Relaxed);
}

#[test]
fn only_external_timers_hold_interrupt_handles_and_enter_the_host_deadline_loop() {
    let software = epoch::<true>(1);
    assert!(software.preemption_slots.is_none());
    assert!(software.preemption_deadline().is_none());
    assert!(epoch::<false>(1).preemption_slots.is_some());
    for active in [1, 3] {
        let local = Epoch::<Fixture<false, true>>::configured(
            Arc::new(Control::with_budget(u64::MAX, false)),
            None,
            true,
            2,
        );
        seed_slots(&local.active_slots, active, Ordering::Relaxed);
        assert!(local.preemption_slots.is_none());
        let interrupt = Arc::new(Interrupt::default());
        let observer = Arc::downgrade(&interrupt);
        local.bind_execution(0, Instant::now(), interrupt);
        assert!(observer.upgrade().is_none());
        local.unbind_execution(0);
        let mut m = memory();
        local.add(job(1, &local, &mut m));
        let first = local.take_with_engine(0, &mut ()).unwrap();
        let mut next = job(2, &local, &mut m);
        next.affinity = 1.into();
        local.add(next);
        assert!(local.has_ready_for(0));
        // The already locked queue cannot be part of the external wait.
        let guard = local.queues.lock();
        assert!(local.preemption_deadline().is_none());
        drop(guard);
        let second = local
            .take_turn(
                0,
                &mut (),
                &mut CpuIdle::default(),
                Some((first, Return::Yield)),
            )
            .unwrap();
        assert_eq!(second.work.pid, 2);
        local.park_hardware(second, Arc::new(trames_memory::HardwareWait::default()));
    }
}

#[test]
fn resident_mapping_kick_uses_the_original_lease_and_cannot_cancel_a_successor() {
    let e = Epoch::<Fixture<false, true>>::configured(
        Arc::new(Control::with_budget(u64::MAX, false)),
        None,
        true,
        2,
    );
    seed_slots(&e.active_slots, 3, Ordering::Relaxed);
    let mut first = memory();
    let mut other = memory();
    e.add(job(1, &e, &mut first));
    e.add(job(2, &e, &mut other));
    let a = e.take_with_engine(0, &mut ()).unwrap();
    let b = e.take_with_engine(1, &mut ()).unwrap();
    let original = a.domain.as_ref().unwrap();
    let foreign = b.domain.as_ref().unwrap();
    let pending = Arc::default();
    let lease = original.enter(0, Arc::clone(&pending)).unwrap();
    let unrelated = foreign.enter(1, Arc::default()).unwrap();
    let mut exits = ExitRequests::default();
    {
        let mut q = e.queues.lock();
        assert!(q.domains.pause_mappings(original.id, &mut exits));
        assert!(lease.pending());
        assert!(!unrelated.pending());
        assert!(original.enter(2, Arc::default()).is_none());
        assert_eq!(IPI_SLOTS.load(Ordering::Relaxed), 0);
    }
    drop(lease);
    let successor = foreign.enter(0, pending).unwrap();
    dispatch_exits(exits);
    assert_eq!(IPI_SLOTS.load(Ordering::Relaxed), 1);
    assert!(!successor.pending() && !unrelated.pending());
    drop((successor, unrelated));
    e.park(b, None);
    e.park(a, None);
}

fn maintenance(native_first: bool) {
    let e = epoch::<false>(15);
    let mut m = memory();
    e.add(job(9, &e, &mut m));
    let sleeper = e.take_with_engine(0, &mut ()).unwrap();
    let deadline = Instant::now() + Duration::from_millis(10);
    e.park(
        sleeper,
        Some(WaitState::Sleep {
            deadline,
            remaining: 0,
        }),
    );
    let mut jobs = Vec::new();
    let mut interrupts = Vec::new();
    for slot in 0..4 {
        e.add(job(slot as u32 + 1, &e, &mut m));
        jobs.push(Some(e.take_with_engine(slot, &mut ()).unwrap()));
        let interrupt = Arc::new(Interrupt::default());
        e.bind_execution(slot, Instant::now(), interrupt.clone());
        interrupts.push(interrupt);
    }
    std::thread::sleep(Duration::from_millis(12));
    if native_first {
        e.preemption_deadline();
    }
    let barrier = std::sync::Barrier::new(4);
    let chosen = std::thread::scope(|s| {
        let threads: Vec<_> = (0..4)
            .map(|slot| {
                let e = &e;
                let barrier = &barrier;
                s.spawn(move || {
                    barrier.wait();
                    e.has_ready_for(slot)
                })
            })
            .collect();
        threads
            .into_iter()
            .map(|t| t.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert_eq!(chosen.iter().filter(|&&yes| yes).count(), 1);
    let owner = chosen.iter().position(|&yes| yes).unwrap();
    e.preemption_deadline();
    assert_eq!(
        interrupts
            .iter()
            .map(|i| i.0.load(Ordering::Relaxed))
            .sum::<u64>(),
        1
    );
    assert_eq!(interrupts[owner].0.load(Ordering::Relaxed), 1);
    e.unbind_execution(owner);
    e.park_hardware(
        jobs[owner].take().unwrap(),
        Arc::new(trames_memory::HardwareWait::default()),
    );
    let expired = e.take_with_engine(owner, &mut ()).unwrap();
    assert_eq!(expired.work.pid, 9);
    assert_eq!(e.maintenance_slot.owner(), None);
    for slot in 0..4 {
        assert!(!e.has_ready_for(slot));
    }
}

#[test]
fn due_timer_elects_one_worker_and_native_preemption_uses_that_same_owner() {
    maintenance(false);
}
#[test]
fn native_timer_still_services_due_work_without_any_cooperative_poll() {
    maintenance(true);
}

#[test]
fn physical_mapping_and_control_cancels_run_after_queue_and_preemption_unlock() {
    struct Unlocked {
        epoch: Weak<Epoch<Fixture<false>>>,
        calls: AtomicU64,
    }
    impl trames_engine::ExecutionInterrupt for Unlocked {
        fn request_exit(&self) {
            let epoch = self.epoch.upgrade().unwrap();
            assert!(
                epoch.queues.try_lock().is_some(),
                "native cancel holds no queue mutex"
            );
            assert!(
                epoch
                    .preemption_slots
                    .as_ref()
                    .unwrap()
                    .try_lock()
                    .is_some(),
                "native cancel holds no slot mutex"
            );
            self.calls.fetch_add(1, Ordering::Relaxed);
        }
        fn request_memory_exit(&self) {
            self.request_exit();
        }
    }
    let epoch = epoch::<false>(3);
    let mut memory = memory();
    epoch.add(job(1, &epoch, &mut memory));
    epoch.add(job(2, &epoch, &mut memory));
    let caller = epoch.take_with_engine(0, &mut ()).unwrap();
    let peer = epoch.take_with_engine(1, &mut ()).unwrap();
    let interrupt = Arc::new(Unlocked {
        epoch: Arc::downgrade(&epoch),
        calls: AtomicU64::new(0),
    });
    let domain = peer.domain.as_ref().unwrap();
    let lease = domain
        .enter(1, Arc::new(core::sync::atomic::AtomicBool::new(false)))
        .unwrap();
    assert!(lease.bind_interrupt(interrupt.clone()));
    // One actual mapping request publishes paused/pending before dispatching.
    let mut exits = ExitRequests::default();
    {
        let mut q = epoch.queues.lock();
        assert!(q.domains.pause_mappings(domain.id, &mut exits));
        assert!(lease.pending());
        assert_eq!(interrupt.calls.load(Ordering::Relaxed), 0);
    }
    dispatch_exits(exits);
    assert_eq!(interrupt.calls.load(Ordering::Relaxed), 1);
    epoch.pause_host(true);
    assert_eq!(interrupt.calls.load(Ordering::Relaxed), 2);
    drop(lease);
    epoch.park(peer, None);
    epoch.park(caller, None);
}

#[test]
fn last_preemption_handle_is_released_after_the_slot_guard() {
    struct Target(Weak<Epoch<Fixture<false>>>);
    impl trames_engine::ExecutionInterrupt for Target {
        fn request_exit(&self) {}
    }
    impl Drop for Target {
        fn drop(&mut self) {
            let epoch = self.0.upgrade().unwrap();
            assert!(epoch
                .preemption_slots
                .as_ref()
                .unwrap()
                .try_lock()
                .is_some());
        }
    }
    let epoch = epoch::<false>(1);
    let target = Arc::new(Target(Arc::downgrade(&epoch)));
    let retired = Arc::downgrade(&target);
    epoch.bind_execution(0, Instant::now(), target);
    assert!(retired.upgrade().is_some());
    epoch.unbind_execution(0);
    assert!(retired.upgrade().is_none());
}

#[test]
fn page_subscription_returning_late_cannot_displace_the_current_executor() {
    use trames_shared::{IoSignal, IoSubscription, IoWake, ResourceWait};
    struct Wake;
    impl IoWake for Wake {
        fn wake_io(&self, _: &Arc<IoSignal>) {}
    }
    struct Provider {
        owner: OnceLock<Weak<PageWait>>,
        latest: Arc<IoSignal>,
        reentered: AtomicBool,
    }
    impl ResourceWait for Provider {
        fn ready(&self) -> bool {
            false
        }
        fn subscribe(&self, _: &Arc<IoSignal>) -> Vec<IoSubscription> {
            if !self.reentered.swap(true, Ordering::Relaxed) {
                let owner = self.owner.get().unwrap().upgrade().unwrap();
                assert!(owner.subscription.try_lock().is_ok());
                owner.bind(&self.latest);
            }
            Vec::new()
        }
    }
    let wake: Arc<dyn IoWake> = Arc::new(Wake);
    let old = IoSignal::new(1, Arc::downgrade(&wake));
    let provider = Arc::new(Provider {
        owner: Default::default(),
        latest: IoSignal::new(2, Arc::downgrade(&wake)),
        reentered: AtomicBool::new(false),
    });
    let page = trames_memory::PageWait::resource(provider.clone());
    let wait = PageWait::new(page.clone());
    assert!(provider.owner.set(Arc::downgrade(&wait)).is_ok());
    wait.bind(&old);
    page.finish();
    assert!(
        provider.latest.ready(),
        "current executor lost the page wake"
    );
    assert!(!old.ready());
}

fn page_review(maintenance: bool) {
    use trames_execution::SyscallRegisters;
    struct Resource(Instant, Weak<Epoch<Fixture<false>>>);
    impl trames_shared::ResourceWait for Resource {
        fn ready(&self) -> bool {
            assert!(
                self.1.upgrade().unwrap().queues.try_lock().is_some(),
                "page readiness under scheduler lock"
            );
            false
        }
        fn subscribe(
            &self,
            _: &Arc<trames_shared::IoSignal>,
        ) -> Vec<trames_shared::IoSubscription> {
            Vec::new()
        }
        fn deadline(&self) -> Option<Instant> {
            assert!(
                self.1.upgrade().unwrap().queues.try_lock().is_some(),
                "page deadline under scheduler lock"
            );
            Some(self.0)
        }
    }
    let e = epoch::<false>(1);
    let mut m = memory();
    e.add(job(1, &e, &mut m));
    let mut task = e.take_with_engine(0, &mut ()).unwrap();
    task.work.cpu.set_syscall_result(0x5a5a);
    let resource = Arc::new(Resource(Instant::now(), Arc::downgrade(&e)));
    let pending = trames_memory::PageWait::resource(resource);
    let wait = PageWait::new(pending.clone());
    let state = Some(WaitState::page(wait.clone()));
    if maintenance {
        task.waiting = state;
        e.publish_return(task, Return::Maintenance);
    } else {
        e.park(task, state);
    }
    let task = e.take_with_engine(0, &mut ()).unwrap();
    assert_eq!(task.work.cpu.syscall_result(), 0x5a5a);
    assert!(matches!(&task.waiting, Some(WaitState::Page(w, _)) if Arc::ptr_eq(w, &wait)));
    assert!(!wait.ready());
    pending.finish();
    assert!(wait.ready());
}

#[test]
fn page_review_after_parking_preserves_wait_and_registers() {
    page_review(false);
}

#[test]
fn page_review_after_maintenance_preserves_wait_and_registers() {
    page_review(true);
}

#[test]
fn page_reporting_the_query_time_can_resume_without_an_external_wake() {
    struct Credit(AtomicBool);
    impl trames_shared::ResourceWait for Credit {
        fn ready(&self) -> bool {
            self.0.load(Ordering::Relaxed)
        }
        fn subscribe(
            &self,
            _: &Arc<trames_shared::IoSignal>,
        ) -> Vec<trames_shared::IoSubscription> {
            Vec::new()
        }
        fn deadline(&self) -> Option<Instant> {
            Some(Instant::now())
        }
    }
    let e = epoch::<false>(1);
    let mut m = memory();
    let credit = Arc::new(Credit(AtomicBool::new(false)));
    let wait = PageWait::new(trames_memory::PageWait::resource(credit.clone()));
    let mut task = job(1, &e, &mut m);
    task.waiting = Some(WaitState::page(wait.clone()));
    e.add(task);
    assert_eq!(e.sleepers.ids().len(), 1);
    // A runnable peer keeps this regression bounded even if the resource
    // were erroneously rearmed at every query.
    e.add(job(2, &e, &mut m));
    credit.0.store(true, Ordering::Relaxed);
    let peer = e.take_with_engine(0, &mut ()).unwrap();
    assert_eq!(peer.work.pid, 2);
    let q = e.queues.lock();
    assert!(e.sleepers.ids().is_empty());
    assert_eq!(e.runnable.len(), 1);
    e.inspect_ready(&q, |task| {
        assert!(matches!(&task.waiting, Some(WaitState::Page(w, _)) if Arc::ptr_eq(w, &wait)));
    });
}

#[test]
fn mm_scope_keeps_timed_waits_indexed_and_reclaims_a_concurrent_wake_once() {
    for (mapping, stop, upgrade) in [
        (false, false, false),
        (true, false, false),
        (true, true, false),
        (false, false, true),
    ] {
        let e = epoch::<false>(1);
        let mut m = memory();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut exits = ExitRequests::default();
        let mut q = e.queues.lock();
        q.domains.source_lifecycle = true;
        let mut owner = job(1, &e, &mut m);
        q.domains.register(&mut owner, &mut exits);
        let id = owner.domain.as_ref().unwrap().id;
        for pid in 2..=4 {
            let mut waiter = job(pid, &e, &mut m);
            q.domains.register(&mut waiter, &mut exits);
            e.sleepers.for_pid(pid).lock().register(pid);
            waiter.waiting = Some(WaitState::Sleep {
                deadline,
                remaining: 0,
            });
            e.sleepers.insert(&mut q.events, waiter);
        }
        if mapping {
            assert!(q.domains.pause_mappings(id, &mut exits));
        } else {
            q.domains.pause_access(id, &mut exits, true);
        }
        q.domains.hold(owner);
        e.capture_paused(&mut q);
        if stop {
            drop(q);
            dispatch_exits(exits);
            e.cancel();
            let results = e.drain();
            assert_eq!(results.len(), 4);
            drop(results);
            assert!(m.tasks_idle());
            continue;
        }
        if upgrade {
            // An exec or metadata request requires complete sibling custody.
            q.domains.pause_bytes(id, &mut exits);
            e.capture_paused(&mut q);
            let cp = q
                .domains
                .take(!cfg!(trames_interpreter_conformance))
                .unwrap();
            assert_eq!(cp.jobs.len(), 4);
            assert_eq!(cp.withdrawn.len(), 3);
            assert_eq!(e.sleepers.next_deadline(), None);
            drop(q);
            drop(cp);
            dispatch_exits(exits);
            assert!(m.tasks_idle());
            continue;
        }
        let mut cp = q
            .domains
            .take(!cfg!(trames_interpreter_conformance))
            .unwrap();
        assert_eq!(cp.jobs.len(), 1);
        assert_eq!(cp.withdrawn.len(), 3);
        assert_eq!(e.sleepers.next_deadline(), Some(deadline));
        drop(q);
        cp.withdrawn.clear();
        drop(cp.jobs[0].work.memory.take());
        assert!(m.tasks_idle());
        let mut q = e.queues.lock();
        let mut woke = e.sleepers.take(&mut q.events, 3, |_| true).unwrap();
        assert!(woke.work.memory.is_none());
        woke.waiting = None;
        e.ready(&mut q, woke, &mut exits);
        assert!(q.domains.restore(cp, true, &mut exits).0.is_empty());
        e.capture_paused(&mut q);
        let retry = q
            .domains
            .take(!cfg!(trames_interpreter_conformance))
            .unwrap();
        assert_eq!(retry.jobs.len(), 2);
        assert_eq!(retry.jobs.iter().filter(|j| j.work.pid == 3).count(), 1);
        assert!(retry.withdrawn.is_empty());
        assert_eq!(e.sleepers.next_deadline(), Some(deadline));
        assert!(e.sleepers.take(&mut q.events, 3, |_| true).is_none());
        drop(q);
        dispatch_exits(exits);
    }
}

#[test]
fn dormant_wake_joins_only_the_current_open_hardware_group() {
    let e = epoch::<false>(1);
    let mut m = memory();
    let mut exits = ExitRequests::default();
    let mut q = e.queues.lock();
    q.domains.source_lifecycle = true;
    let mut owner = job(1, &e, &mut m);
    q.domains.register(&mut owner, &mut exits);
    let domain = owner.domain.as_ref().unwrap().clone();
    let mut waiting = job(2, &e, &mut m);
    drop(waiting.work.memory.take());
    q.domains.register_waiting(&mut waiting, domain.id);

    // A registered reference lends nothing while the mm is closed, even
    // before the owner has handed back the last active access.
    q.domains.pause_access(domain.id, &mut exits, true);
    assert!(!q.domains.rejoin(&mut waiting));
    q.domains.hold(owner);
    e.capture_paused(&mut q);
    let mut cp = q
        .domains
        .take(!cfg!(trames_interpreter_conformance))
        .unwrap();
    drop(cp.jobs[0].work.memory.take());
    assert!(m.tasks_idle());
    m.publish_joined().unwrap();
    cp.jobs[0].work.memory = Some(Box::new(m.task_memory().unwrap()));
    let (active, _) = q.domains.restore(cp, true, &mut exits);
    assert_eq!(active.len(), 1);
    assert!(!domain.paused());
    e.ready(&mut q, waiting, &mut exits);
    assert!(!domain.paused());
    assert_eq!(e.runnable.len(), 1);
    assert!(q
        .domains
        .take(!cfg!(trames_interpreter_conformance))
        .is_none());
    drop(active);
    assert!(!m.tasks_idle());
    e.inspect_ready(&q, |j| {
        assert_eq!(j.work.pid, 2);
        assert!(j.work.memory.is_some());
    });
    drop(q);
    dispatch_exits(exits);
    drop(e);
    assert!(m.tasks_idle());
}

#[test]
fn last_hardware_user_gone_requires_join_before_a_dormant_wake() {
    let e = epoch::<false>(1);
    let mut m = memory();
    let mut exits = ExitRequests::default();
    let mut q = e.queues.lock();
    q.domains.source_lifecycle = true;
    let mut waiting = job(1, &e, &mut m);
    q.domains.register(&mut waiting, &mut exits);
    let domain = waiting.domain.as_ref().unwrap().clone();
    drop(waiting.work.memory.take());
    assert!(m.tasks_idle());
    e.ready(&mut q, waiting, &mut exits);
    assert!(domain.paused());
    assert_eq!(e.runnable.len(), 0);
    let cp = q
        .domains
        .take(!cfg!(trames_interpreter_conformance))
        .unwrap();
    assert_eq!(cp.jobs.len(), 1);
    assert!(cp.jobs[0].work.memory.is_none());
    drop(q);
    dispatch_exits(exits);
}
