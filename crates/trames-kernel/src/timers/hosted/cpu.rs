// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::{sync::TaskLocks, task_control::Group, timers::CpuWait};
use trames_shared::Published;

enum Owner {
    Process(Weak<Group>),
    Thread(Weak<IoTask>),
}

pub(super) struct CpuClock {
    owner: Owner,
    schedule: Option<Arc<CpuSchedule>>,
}

impl CpuClock {
    pub(super) fn new(
        clock: u32,
        notify: bool,
        caller: &IoTask,
        directory: &IoDirectory,
    ) -> Result<Self, Errno> {
        let schedule = |slot: &Published<Arc<CpuSchedule>>| {
            notify.then(|| slot.get_or_publish(Default::default).clone())
        };
        let (owner, schedule) = if clock == 2 {
            let group = caller.lifecycle();
            (
                Owner::Process(Arc::downgrade(group)),
                schedule(&group.posix_timers),
            )
        } else {
            let task = directory
                .proc_task(caller.tid())
                .filter(|t| core::ptr::eq(t.as_ref(), caller))
                .ok_or(Errno(3))?;
            (
                Owner::Thread(Arc::downgrade(&task)),
                schedule(&task.posix_timers),
            )
        };
        Ok(Self { owner, schedule })
    }

    fn now(&self) -> Option<Duration> {
        match &self.owner {
            Owner::Process(g) => Some(g.upgrade()?.cpu_time()),
            Owner::Thread(t) => Some(t.upgrade().filter(|t| t.live())?.proc_view.elapsed()),
        }
    }

    pub(super) fn remove(&self, id: i32, deadline: Option<Duration>) {
        if let (Some(schedule), Some(deadline)) = (&self.schedule, deadline) {
            schedule.update(id, Some(deadline), None);
        }
    }

    pub(super) fn update(
        &self,
        caller: &IoTask,
        id: i32,
        timer: &Arc<Timer>,
        mut state: MutexGuard<'_, State>,
        new: Option<(Times, bool)>,
        output: Option<u64>,
        memory: &mut Output,
    ) -> Result<u64, Errno> {
        let now = self.now();
        let new = new
            .map(|(times, absolute)| {
                let now = now.ok_or(Errno(3))?;
                let arm = Arm::new(times, now, absolute.then_some(now)).map_err(Errno)?;
                Ok::<_, Errno>((arm, now))
            })
            .transpose()?;
        if let Some(out) = output {
            let prior = match now {
                Some(now) if state.deadline.is_some() => {
                    state.read(now, self.schedule.is_none(), Duration::from_nanos(1))
                }
                _ => Times::default(),
            };
            memory.record(out, &prior.encode(false));
        }
        if let Some((arm, now)) = new {
            let old = state.set(arm).map_err(Errno)?;
            if let Some(schedule) = &self.schedule {
                let enabled = state.deadline.is_some();
                schedule.arm(id, timer, state, old, now, || self.now());
                if enabled && schedule.armed() {
                    match &self.owner {
                        Owner::Process(g) => {
                            if let Some(group) = g.upgrade() {
                                group.cpu_deadline_changed(Some(caller));
                            }
                        }
                        Owner::Thread(t) => {
                            if let Some(task) =
                                t.upgrade().filter(|t| !core::ptr::eq(t.as_ref(), caller))
                            {
                                task.lifecycle().interrupt_member(&task);
                            }
                        }
                    }
                }
            }
        }
        Ok(0)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CpuEventId {
    Timer(i32),
    Sleep(usize),
}
enum CpuEvent {
    Timer(Weak<Timer>),
    Sleep(Weak<CpuSleep>),
}

/// One sleeper on its own process clock. The clock's existing accounting
/// schedule owns a weak entry, so cancellation needs no timer ID or signal.
pub struct CpuSleep {
    group: Weak<Group>,
    schedule: Arc<CpuSchedule>,
    state: CpuWait<TaskLocks, trames_shared::IoSignal>,
}
impl CpuSleep {
    pub fn new(task: &IoTask, value: Duration, absolute: bool) -> Result<Arc<Self>, Errno> {
        let group = task.lifecycle();
        let wait = CpuWait::new(group.cpu_time(), value, absolute).map_err(Errno)?;
        let deadline = wait.deadline();
        let schedule = group.posix_timers.get_or_publish(Default::default).clone();
        let wait = Arc::new(Self {
            group: Arc::downgrade(group),
            schedule,
            state: wait,
        });
        if !wait.ready() {
            let earlier = wait.schedule.events.update(
                wait.key(),
                None,
                Some((deadline, CpuEvent::Sleep(Arc::downgrade(&wait)))),
            );
            wait.schedule.charge(|| group.cpu_time());
            if earlier && !wait.ready() {
                group.cpu_deadline_changed(Some(task));
            }
        }
        Ok(wait)
    }
    fn key(&self) -> CpuEventId {
        CpuEventId::Sleep(self as *const Self as usize)
    }
    pub fn ready(&self) -> bool {
        self.state.ready()
    }
    pub fn remaining(&self) -> Duration {
        self.group
            .upgrade()
            .map_or(Duration::ZERO, |g| self.state.remaining(g.cpu_time()))
    }
    pub fn bind(&self, signal: &Arc<trames_shared::IoSignal>) {
        self.state.bind(signal);
    }
}
impl Drop for CpuSleep {
    fn drop(&mut self) {
        if self.ready() {
            return;
        }
        self.schedule
            .events
            .update(self.key(), Some(self.state.deadline()), None);
    }
}

/// Indexed by the clock being charged, irrespective of the signal recipient.
/// Queue entries never keep the original timer, process or thread alive.
#[derive(Default)]
pub(crate) struct CpuSchedule {
    events: Queue<CpuEventId, CpuEvent>,
    // Periodic timers remain armed while their expiry is detached for delivery.
    delivering: core::sync::atomic::AtomicUsize,
}
impl CpuSchedule {
    pub(crate) fn armed(&self) -> bool {
        self.events.next().is_some()
            || self.delivering.load(core::sync::atomic::Ordering::Acquire) != 0
    }
    fn update(&self, id: i32, old: Option<Duration>, new: Option<(Duration, Weak<Timer>)>) {
        self.events.update(
            CpuEventId::Timer(id),
            old,
            new.map(|(d, t)| (d, CpuEvent::Timer(t))),
        );
    }
    fn arm(
        &self,
        id: i32,
        timer: &Arc<Timer>,
        state: MutexGuard<'_, State>,
        old: Option<Duration>,
        now: Duration,
        resample: impl FnOnce() -> Option<Duration>,
    ) {
        if let Some(d) = state.deadline.filter(|d| *d <= now) {
            self.expire_one(id, timer, state, old, d, now);
            return;
        }
        let armed = state.deadline;
        self.update(id, old, armed.map(|d| (d, Arc::downgrade(timer))));
        drop(state);
        // The last charge may land between the first sample and insertion.
        // Recheck only an armed clock. Delivery can reenter this timer.
        if let Some(deadline) = armed {
            if let Some(sample) = resample().filter(|sample| *sample >= deadline) {
                self.charge(|| sample);
            }
        }
    }
    pub(crate) fn charge(&self, now: impl FnOnce() -> Duration) {
        let Some(now) = self.events.due_sample(now) else {
            return;
        };
        self.delivering
            .fetch_add(1, core::sync::atomic::Ordering::AcqRel);
        let due = self.events.take_due(now);
        for ((deadline, key), event) in due {
            let (id, timer) = match (key, event) {
                (CpuEventId::Timer(id), CpuEvent::Timer(timer)) => (id, timer),
                (CpuEventId::Sleep(_), CpuEvent::Sleep(wait)) => {
                    if let Some(wait) = wait.upgrade() {
                        wait.state.expire(now, trames_shared::IoSignal::notify);
                    }
                    continue;
                }
                _ => unreachable!("clock event key and resource disagree"),
            };
            let Some(timer) = timer.upgrade() else {
                continue;
            };
            let state = timer.state.lock().unwrap();
            self.expire_one(id, &timer, state, Some(deadline), deadline, now);
        }
        self.delivering
            .fetch_sub(1, core::sync::atomic::Ordering::Release);
    }

    fn expire_one(
        &self,
        id: i32,
        timer: &Arc<Timer>,
        mut state: MutexGuard<'_, State>,
        old: Option<Duration>,
        deadline: Duration,
        now: Duration,
    ) {
        if state.expire(deadline, now) {
            self.update(id, old, state.deadline.map(|d| (d, Arc::downgrade(timer))));
            timer.deliver(id, state);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{call, setup};
    use super::*;

    #[test]
    fn arm_rechecks_last_charge_after_insertion_without_timer_guard() {
        let ns = Duration::from_nanos;
        let schedule = CpuSchedule::default();
        let timer = Arc::new(Timer {
            clock: 2,
            cpu: None,
            signal: 14,
            value: 0,
            target: None,
            state: Default::default(),
        });
        let mut state = timer.state.lock().unwrap();
        let old = state
            .set(
                Arm::new(
                    Times {
                        interval: ns(0),
                        value: ns(5),
                    },
                    ns(0),
                    None,
                )
                .unwrap(),
            )
            .unwrap();
        schedule.charge(|| panic!("no entry published yet"));
        schedule.arm(7, &timer, state, old, ns(0), || {
            assert!(timer.state.try_lock().is_ok());
            assert!(schedule.armed());
            Some(ns(5))
        });
        assert!(!schedule.armed());
        assert_eq!(timer.state.lock().unwrap().deadline(), None);
    }
    #[test]
    fn earlier_sleep_registered_during_clock_sample_observes_last_charge() {
        let (_, _, task, _) = setup();
        let group = task.lifecycle();
        group.register(&task, 42);
        let ns = Duration::from_nanos;
        let late = CpuSleep::new(&task, ns(100), false).unwrap();
        let mut early = None;
        late.schedule.charge(|| {
            // The original hint was 100. Another task may register a
            // shorter sleep before this accounting sample becomes visible.
            early = Some(CpuSleep::new(&task, ns(5), false).unwrap());
            task.proc_view.account(ns(5), 0);
            group.cpu_time()
        });
        let early = early.unwrap();
        assert_eq!(early.remaining(), Duration::ZERO);
        assert!(
            early.ready(),
            "the final CPU charge missed a shorter deadline"
        );
        assert!(!late.ready());
        assert_eq!(late.schedule.events.next(), Some(ns(100)));
    }
    #[test]
    fn process_sleep_uses_group_execution_and_cancels_its_exact_entry() {
        let (_, directory, leader, _) = setup();
        let peer = Arc::new(IoTask::default());
        peer.share_process(&leader);
        directory.publish(&peer, 43, 42, 42, 0, 0);
        let group = leader.lifecycle();
        group.register(&leader, 42);
        group.register(&peer, 43);
        let ns = Duration::from_nanos;
        peer.proc_view.account(ns(7), 1);
        let relative = CpuSleep::new(&leader, ns(5), false).unwrap();
        let absolute = CpuSleep::new(&peer, ns(12), true).unwrap();
        let cancelled = CpuSleep::new(&leader, ns(12), true).unwrap();
        let schedule = &relative.schedule;
        assert_eq!(schedule.events.keys().len(), 3);
        drop(cancelled);
        assert_eq!(schedule.events.keys().len(), 2);
        for _ in 0..3 {
            leader.check_cpu_timers();
        }
        assert_eq!(relative.remaining(), ns(5));
        assert!(!relative.ready());
        peer.proc_view.account(ns(5), 1);
        peer.check_cpu_timers();
        assert!(relative.ready() && absolute.ready());
        assert!(schedule.events.keys().is_empty());
        assert_eq!(schedule.events.next(), None);
        assert!(CpuSleep::new(&peer, ns(1), true).unwrap().ready());
    }
    #[test]
    fn process_and_thread_alarms_follow_their_original_clocks() {
        let (timers, directory, leader, mut memory) = setup();
        let peer = Arc::new(IoTask::default());
        peer.share_process(&leader);
        directory.publish(&peer, 43, 42, 42, 0, 0);
        let group = leader.lifecycle();
        group.register(&leader, 42);
        group.register(&peer, 43);
        peer.proc_view.account(Duration::from_nanos(2), 1);
        assert!(!leader.has_cpu_deadline());
        assert!(!peer.has_cpu_deadline());
        let mut ids = Vec::new();
        for clock in [2, 3] {
            timers
                .call(
                    107,
                    [clock, 0, 0x1000, 0, 0, 0],
                    &mut memory,
                    Instant::now(),
                    &peer,
                    &directory,
                    &PidNamespace::default(),
                )
                .unwrap();
            let id = u32::from_le_bytes(memory.read_array(0x1000).unwrap()) as u64;
            ids.push(id);
            // A different thread arms the timer relative to the original clock.
            write_times(
                &mut memory,
                0x1100,
                Duration::from_nanos(4),
                Duration::from_nanos(10),
                false,
            )
            .unwrap();
            call(
                &timers,
                &directory,
                &mut memory,
                110,
                [id, 0, 0x1100, 0x1100, 0, 0],
            )
            .unwrap();
            assert_eq!(memory.read_array::<32>(0x1100).unwrap(), [0; 32]);
        }
        assert!(timers.next_deadline().is_none());
        assert!(leader.has_cpu_deadline());
        assert!(peer.has_cpu_deadline());
        leader.check_cpu_timers();
        assert_eq!(leader.process().bits(), 0);
        leader.proc_view.account(Duration::from_nanos(21), 0);
        leader.check_cpu_timers();
        assert_eq!(
            leader.process().take(14).unwrap().timer,
            Some((ids[0] as i32, 2, ids[0]))
        );
        call(
            &timers,
            &directory,
            &mut memory,
            111,
            [ids[0], 0, 0, 0, 0, 0],
        )
        .unwrap();
        call(
            &timers,
            &directory,
            &mut memory,
            108,
            [ids[1], 0x1200, 0, 0, 0, 0],
        )
        .unwrap();
        assert_eq!(memory.read_u64(0x1218).unwrap(), 10);
        peer.proc_view.account(Duration::from_nanos(10), 1);
        peer.check_cpu_timers();
        assert_eq!(
            leader.process().take(14).unwrap().timer,
            Some((ids[1] as i32, 0, ids[1]))
        );
        // An absolute expiration already in the past fires inside settime.
        write_times(
            &mut memory,
            0x1100,
            Duration::ZERO,
            Duration::from_nanos(1),
            false,
        )
        .unwrap();
        call(
            &timers,
            &directory,
            &mut memory,
            110,
            [ids[1], 1, 0x1100, 0, 0, 0],
        )
        .unwrap();
        assert!(leader.process().take(14).is_some());
        peer.exit();
        call(
            &timers,
            &directory,
            &mut memory,
            108,
            [ids[1], 0x1200, 0, 0, 0, 0],
        )
        .unwrap();
        assert_eq!(memory.read_array::<32>(0x1200).unwrap(), [0; 32]);
        assert_eq!(
            call(
                &timers,
                &directory,
                &mut memory,
                110,
                [ids[1], 0, 0x1100, 0, 0, 0]
            ),
            Err(Errno(3))
        );
        timers.clear_process(42, true);
        assert_eq!(
            call(
                &timers,
                &directory,
                &mut memory,
                109,
                [ids[1], 0, 0, 0, 0, 0]
            ),
            Err(Errno(22))
        );
    }

    #[test]
    fn silent_cpu_timer_keeps_phase_without_installing_accounting_work() {
        let (timers, directory, task, mut memory) = setup();
        memory.write_array(0x140c, 1u32.to_le_bytes()).unwrap();
        call(
            &timers,
            &directory,
            &mut memory,
            107,
            [3, 0x1400, 0x1000, 0, 0, 0],
        )
        .unwrap();
        let id = u32::from_le_bytes(memory.read_array(0x1000).unwrap()) as u64;
        write_times(
            &mut memory,
            0x1100,
            Duration::from_nanos(10),
            Duration::from_nanos(3),
            false,
        )
        .unwrap();
        call(
            &timers,
            &directory,
            &mut memory,
            110,
            [id, 1, 0x1100, 0, 0, 0],
        )
        .unwrap();
        task.proc_view.account(Duration::from_nanos(26), 0);
        task.check_cpu_timers();
        call(
            &timers,
            &directory,
            &mut memory,
            108,
            [id, 0x1200, 0, 0, 0, 0],
        )
        .unwrap();
        assert_eq!(memory.read_u64(0x1218).unwrap(), 7);
        assert!(task.posix_timers.get().is_none());
        assert_eq!(task.process().bits(), 0);
    }
}
