// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::task_control::Group;
use std::sync::OnceLock;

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
        let schedule = |slot: &OnceLock<Arc<CpuSchedule>>| {
            notify.then(|| slot.get_or_init(Default::default).clone())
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
                .filter(|t| std::ptr::eq(t.as_ref(), caller))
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
        id: i32,
        timer: &Arc<Timer>,
        state: &mut State,
        new: Option<(Times, bool)>,
        output: Option<u64>,
        memory: &mut impl CpuMemory,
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
            write_times(memory, out, prior.interval, prior.value, false)?;
        }
        if let Some((arm, now)) = new {
            let old = state.set(arm).map_err(Errno)?;
            if let Some(schedule) = &self.schedule {
                if let Some(d) = state.deadline.filter(|d| *d <= now) {
                    schedule.expire_one(id, timer, state, old, d, now);
                } else {
                    schedule.update(id, old, state.deadline.map(|d| (d, Arc::downgrade(timer))));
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
    deadline: Duration,
    expired: AtomicBool,
    wake: Mutex<Weak<trames_shared::IoSignal>>,
}
impl CpuSleep {
    pub fn new(task: &IoTask, value: Duration, absolute: bool) -> Result<Arc<Self>, Errno> {
        let group = task.lifecycle();
        let now = group.cpu_time();
        let deadline = if absolute {
            value
        } else {
            now.checked_add(value).ok_or(Errno(22))?
        };
        let schedule = group.posix_timers.get_or_init(Default::default).clone();
        let wait = Arc::new(Self {
            group: Arc::downgrade(group),
            schedule,
            deadline,
            expired: AtomicBool::new(deadline <= now),
            wake: Mutex::default(),
        });
        if deadline > now {
            wait.schedule.events.update(
                wait.key(),
                None,
                Some((deadline, CpuEvent::Sleep(Arc::downgrade(&wait)))),
            );
            wait.schedule.charge(|| group.cpu_time());
        }
        Ok(wait)
    }
    fn key(&self) -> CpuEventId {
        CpuEventId::Sleep(self as *const Self as usize)
    }
    pub fn ready(&self) -> bool {
        self.expired.load(Ordering::Relaxed)
    }
    pub fn remaining(&self) -> Duration {
        self.group.upgrade().map_or(Duration::ZERO, |g| {
            self.deadline.saturating_sub(g.cpu_time())
        })
    }
    pub fn bind(&self, signal: &Arc<trames_shared::IoSignal>) {
        *self.wake.lock().unwrap() = Arc::downgrade(signal);
    }
}
impl Drop for CpuSleep {
    fn drop(&mut self) {
        self.schedule
            .events
            .update(self.key(), Some(self.deadline), None);
    }
}

/// Indexed by the clock being charged, irrespective of the signal recipient.
/// Queue entries never keep the original timer, process or thread alive.
#[derive(Default)]
pub(crate) struct CpuSchedule {
    events: Queue<CpuEventId, CpuEvent>,
}
impl CpuSchedule {
    pub(crate) fn armed(&self) -> bool {
        self.events.next().is_some()
    }
    fn update(&self, id: i32, old: Option<Duration>, new: Option<(Duration, Weak<Timer>)>) {
        self.events.update(
            CpuEventId::Timer(id),
            old,
            new.map(|(d, t)| (d, CpuEvent::Timer(t))),
        );
    }
    pub(crate) fn charge(&self, now: impl FnOnce() -> Duration) {
        let Some(next) = self.events.next() else {
            return;
        };
        let now = now();
        if now < next {
            return;
        }
        let due = self.events.take_due(now);
        for ((deadline, key), event) in due {
            let (id, timer) = match (key, event) {
                (CpuEventId::Timer(id), CpuEvent::Timer(timer)) => (id, timer),
                (CpuEventId::Sleep(_), CpuEvent::Sleep(wait)) => {
                    if let Some(wait) = wait.upgrade() {
                        wait.expired.store(true, Ordering::Relaxed);
                        let wake = wait.wake.lock().unwrap().upgrade();
                        if let Some(wake) = wake {
                            wake.notify();
                        }
                    }
                    continue;
                }
                _ => unreachable!("clock event key and resource disagree"),
            };
            let Some(timer) = timer.upgrade() else {
                continue;
            };
            let mut state = timer.state.lock().unwrap();
            self.expire_one(id, &timer, &mut state, Some(deadline), deadline, now);
        }
    }

    fn expire_one(
        &self,
        id: i32,
        timer: &Arc<Timer>,
        state: &mut State,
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
