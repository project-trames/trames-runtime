// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared POSIX/interval timers. Existing executors drive the original deadline
//! index; no timer thread, guest pointer retention or syscall RPC is required.
mod call;
mod cpu;
use super::{Arm, DeadlineQueue, Event, Input, State, Times};
use crate::signal::{IoDirectory, IoTask, TimerTarget};
pub use call::Call;
use cpu::CpuClock;
pub(crate) use cpu::CpuSchedule;
pub use cpu::CpuSleep;
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, RwLock, Weak,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use trames_memory::CpuMemory;
use trames_vfs::{Errno, PidNamespace};

type Registry = super::Registry<Arc<Timer>>;
type Queue<K, V> = DeadlineQueue<K, V, Mutex<BTreeMap<(Duration, K), V>>>;
#[cfg(all(test, feature = "guest-amd64"))]
use super::ALARM;
#[cfg(feature = "guest-amd64")]
use crate::clock::alarm_remaining;

pub trait TimerWake: Send + Sync {
    fn timers_changed(&self);
}
struct Timer {
    clock: u32,
    cpu: Option<CpuClock>,
    signal: u32,
    value: u64,
    target: Option<TimerTarget>,
    state: Mutex<State>,
}
impl Timer {
    fn deliver(&self, id: i32, state: &mut State) {
        if let Some(target) = &self.target {
            state.notify(id, self.value, |info| target.signal(self.signal, info));
        }
    }
}

pub struct Timers {
    registry: Arc<RwLock<Registry>>,
    schedules: [DeadlineIndex; 2],
    wake: Mutex<Option<Weak<dyn TimerWake>>>,
}
struct DeadlineIndex {
    clock: trames_shared::monotonic::Monotonic,
    schedule: Queue<i32, ()>,
    origin: Instant,
}
impl Default for Timers {
    fn default() -> Self {
        Self::with_clock(Default::default())
    }
}
impl Timers {
    pub fn monotonic(&self) -> &trames_shared::monotonic::Monotonic {
        &self.schedules[1].clock
    }
    pub fn with_clock(clock: trames_shared::monotonic::Monotonic) -> Self {
        Self {
            registry: Default::default(),
            schedules: [trames_shared::monotonic::Monotonic::default(), clock].map(|clock| {
                DeadlineIndex {
                    origin: clock.now(),
                    clock,
                    schedule: Default::default(),
                }
            }),
            wake: Default::default(),
        }
    }
}
fn write_times(
    memory: &mut impl CpuMemory,
    address: u64,
    interval: Duration,
    left: Duration,
    micros: bool,
) -> Result<(), Errno> {
    let bytes = Times {
        interval,
        value: left,
    }
    .encode(micros);
    memory.write_array(address, bytes).map_err(|_| Errno(14))
}

/// Process-owned ITIMER_VIRTUAL and ITIMER_PROF. Guest CPU accounting currently
/// attributes all charged execution to user time, so both use the group clock.
#[derive(Default)]
pub(crate) struct CpuIntervals {
    armed: AtomicBool,
    entries: Mutex<[State; 2]>,
}
impl CpuIntervals {
    pub(crate) fn armed(&self) -> bool {
        self.armed.load(Ordering::Relaxed)
    }
    fn publish(&self, entries: &[State; 2]) {
        self.armed.store(
            entries.iter().any(|e| e.deadline.is_some()),
            Ordering::Relaxed,
        );
    }
    fn call(
        &self,
        index: usize,
        now: impl FnOnce() -> Duration,
        new: Option<Times>,
        output: Option<u64>,
        memory: &mut impl CpuMemory,
    ) -> Result<u64, Errno> {
        let mut entries = self.entries.lock().unwrap();
        let entry = &mut entries[index];
        let now = now();
        if let Some(address) = output {
            let times = entry.read(now, false, Duration::from_micros(1));
            write_times(memory, address, times.interval, times.value, true)?;
        }
        if let Some(times) = new {
            entry
                .set(Arm::new(times, now, None).map_err(Errno)?)
                .map_err(Errno)?;
            self.publish(&entries);
        }
        Ok(0)
    }
    pub(crate) fn expire(&self, now: Duration) -> [bool; 2] {
        let mut entries = self.entries.lock().unwrap();
        let mut expired = [false; 2];
        for (entry, due) in entries.iter_mut().zip(&mut expired) {
            *due = entry.deadline.is_some_and(|d| entry.expire(d, now));
        }
        if expired.contains(&true) {
            self.publish(&entries);
        }
        expired
    }
}

impl Timers {
    pub fn bind(&self, wake: Weak<dyn TimerWake>) {
        *self.wake.lock().unwrap() = Some(wake);
    }
    pub fn next_deadline(&self) -> Option<Instant> {
        self.schedules
            .iter()
            .filter_map(DeadlineIndex::next_deadline)
            .min()
    }
    pub fn due(&self) -> bool {
        self.next_deadline().is_some_and(|d| d <= Instant::now())
    }
}
impl DeadlineIndex {
    fn now(&self) -> Duration {
        self.clock.now().saturating_duration_since(self.origin)
    }
    fn next_deadline(&self) -> Option<Instant> {
        self.clock
            .host_deadline(self.origin.checked_add(self.schedule.next()?)?)
    }
    fn arm(
        &self,
        times: Times,
        absolute: bool,
        realtime: bool,
        started: Instant,
    ) -> Result<Arm, Errno> {
        let sample = self.clock.now();
        let reference = if !absolute || times.value.is_zero() {
            None
        } else if realtime {
            Some(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_err(|_| Errno(5))?,
            )
        } else {
            Some(sample.saturating_duration_since(self.clock.epoch(started)))
        };
        let arm = Arm::new(
            times,
            sample.saturating_duration_since(self.origin),
            reference,
        )
        .map_err(Errno)?;
        if let Some(deadline) = arm.deadline() {
            self.origin.checked_add(deadline).ok_or(Errno(22))?;
        }
        Ok(arm)
    }
}
impl Timers {
    fn reschedule(
        &self,
        clock: u32,
        id: i32,
        old: Option<Duration>,
        new: Option<Duration>,
    ) -> bool {
        old != new
            && self.schedules[usize::from(clock == 1)].schedule.update(
                id,
                old,
                new.map(|d| (d, ())),
            )
    }
    fn wake_earlier(&self, earlier: bool) {
        if earlier {
            let wake = self.wake.lock().unwrap().as_ref().and_then(Weak::upgrade);
            if let Some(wake) = wake {
                wake.timers_changed();
            }
        }
    }
    fn lookup(&self, tgid: u32, id: i32) -> Result<Arc<Timer>, Errno> {
        self.registry
            .read()
            .unwrap()
            .lookup(tgid, id)
            .cloned()
            .ok_or(Errno(22))
    }
    fn retire(&self, id: i32, timer: &Timer, state: &mut State) {
        let old = state.retire();
        if let Some(cpu) = &timer.cpu {
            cpu.remove(id, old);
        } else if timer.signal != 0 {
            self.reschedule(timer.clock, id, old, None);
        }
    }
    pub fn clear_process(&self, tgid: u32, exec: bool) {
        let removed = self.registry.write().unwrap().clear_process(tgid, exec);
        for (id, timer) in removed {
            self.retire(id, &timer, &mut timer.state.lock().unwrap());
        }
    }
    /// Called outside the execution-queue mutex. Timer state -> deadline index
    /// is the only nested order; the index is released before any signal wake.
    pub fn tick(&self) {
        if !self.due() {
            return;
        }
        for index in &self.schedules {
            self.tick_index(index);
        }
    }
    fn tick_index(&self, index: &DeadlineIndex) {
        let due = index.schedule.take_due(index.now());
        let mut earlier = false;
        for ((deadline, id), ()) in due {
            let timer = self.registry.read().unwrap().scheduled(id).cloned();
            let Some(timer) = timer else { continue };
            let mut state = timer.state.lock().unwrap();
            if state.expire(deadline, index.now()) {
                earlier |= self.reschedule(timer.clock, id, Some(deadline), state.deadline);
                timer.deliver(id, &mut state);
            }
        }
        self.wake_earlier(earlier);
    }
    #[allow(clippy::too_many_arguments)]
    pub fn call(
        &self,
        number: u32,
        a: [u64; 6],
        memory: &mut impl CpuMemory,
        started: Instant,
        caller: &IoTask,
        directory: &IoDirectory,
        namespace: &PidNamespace,
    ) -> Result<u64, Errno> {
        let input = Input::import(number, a, memory)?;
        let mut prepared = self.prepare(number, a, input, started, caller, directory, namespace)?;
        prepared.output.progress(memory).map_err(|_| Errno(14))?;
        if let Some(create) = prepared.create.take() {
            create.publish(caller, directory)?;
        }
        Ok(prepared.value)
    }
    #[allow(clippy::too_many_arguments)]
    fn prepare(
        &self,
        number: u32,
        a: [u64; 6],
        input: Input,
        started: Instant,
        caller: &IoTask,
        directory: &IoDirectory,
        namespace: &PidNamespace,
    ) -> Result<call::Prepared, Errno> {
        #[cfg(feature = "guest-amd64")]
        let alarm = matches!(input, Input::Alarm(_));
        #[cfg(feature = "guest-amd64")]
        let (number, a, input) = match input {
            Input::Alarm(seconds) => (
                103,
                [0; 6],
                Input::Interval(Some(Times {
                    interval: Duration::ZERO,
                    value: Duration::from_secs(u64::from(seconds)),
                })),
            ),
            input => (number, a, input),
        };
        #[cfg(feature = "guest-amd64")]
        let mut value = 0;
        #[cfg(not(feature = "guest-amd64"))]
        let value = 0;
        let tgid = caller.tgid();
        let mut output = crate::user_copy::Output::default();
        match input {
            Input::Interval(times) => {
                let which = a[0] as u32;
                if which > 2 {
                    return Err(Errno(22));
                }
                let address = if number == 102 {
                    Some(a[1])
                } else {
                    (a[2] != 0).then_some(a[2])
                };
                if which != 0 {
                    let group = caller.lifecycle();
                    group.cpu_intervals.call(
                        (which - 1) as usize,
                        || group.cpu_time(),
                        times,
                        address,
                        &mut output,
                    )?;
                } else {
                    let id = -(tgid as i32);
                    let index = &self.schedules[1];
                    let new = times
                        .map(|t| index.arm(t.real(), false, false, started))
                        .transpose()?;
                    let timer = if number == 103 {
                        let target = Some(directory.timer_target(tgid, None)?);
                        let mut registry = self.registry.write().unwrap();
                        Some(
                            registry
                                .real(tgid, || {
                                    Arc::new(Timer {
                                        clock: 1,
                                        cpu: None,
                                        signal: 14,
                                        value: 0,
                                        target,
                                        state: Default::default(),
                                    })
                                })
                                .clone(),
                        )
                    } else {
                        self.lookup(tgid, id).ok()
                    };
                    if let Some(timer) = timer {
                        let mut state = timer.state.lock().unwrap();
                        if state.deleted {
                            return Err(Errno(22));
                        }
                        #[cfg(feature = "guest-amd64")]
                        if alarm {
                            value = alarm_remaining(
                                state.read(index.now(), false, Duration::ZERO).value,
                            );
                        }
                        if let Some(address) = address {
                            let prior = state.read(index.now(), false, Duration::ZERO);
                            write_times(&mut output, address, prior.interval, prior.value, true)?;
                        }
                        if let Some(arm) = new {
                            let old = state.set(arm).map_err(Errno)?;
                            let earlier = self.reschedule(timer.clock, id, old, state.deadline);
                            drop(state);
                            self.wake_earlier(earlier);
                        }
                    } else if let Some(address) = address {
                        write_times(&mut output, address, Duration::ZERO, Duration::ZERO, true)?;
                    }
                }
            }
            #[cfg(feature = "guest-amd64")]
            Input::Alarm(_) => unreachable!("scalar alarm normalized to ITIMER_REAL"),
            Input::Create(event) => {
                let clock = a[0] as u32;
                if clock > 3 {
                    return Err(Errno(22));
                }
                let mut create = call::Create::reserve(self.registry.clone(), clock, tgid)?;
                let Event {
                    signal,
                    value,
                    thread,
                } = Event::parse(create.id, event, |pid| namespace.global(pid)).map_err(Errno)?;
                create.signal = signal;
                create.value = value;
                create.target = if signal == 0 {
                    None
                } else {
                    Some(directory.timer_target(tgid, thread)?)
                };
                output
                    .write_array(a[2], create.id.to_le_bytes())
                    .map_err(|_| Errno(14))?;
                return Ok(call::Prepared {
                    output,
                    create: Some(create),
                    value: 0,
                });
            }
            Input::Posix(new) => {
                let id = a[0] as i32;
                if id < 1 {
                    return Err(Errno(22));
                }
                let timer = self.lookup(tgid, id)?;
                let mut state = timer.state.lock().unwrap();
                if state.deleted {
                    return Err(Errno(22));
                }
                match number {
                    109 => {
                        return Ok(call::Prepared {
                            output,
                            create: None,
                            value: state.overrun as u64,
                        });
                    }
                    111 => {
                        self.retire(id, &timer, &mut state);
                        drop(state);
                        self.registry.write().unwrap().remove(id);
                    }
                    108 | 110 => {
                        let address = if number == 108 {
                            Some(a[1])
                        } else {
                            (a[3] != 0).then_some(a[3])
                        };
                        let new = new.map(Times::bounded);
                        let absolute = a[1] as u32 & 1 != 0;
                        if let Some(cpu) = &timer.cpu {
                            cpu.update(
                                id,
                                &timer,
                                &mut state,
                                new.map(|t| (t, absolute)),
                                address,
                                &mut output,
                            )?;
                        } else {
                            let index = &self.schedules[usize::from(timer.clock == 1)];
                            let new = new
                                .map(|t| index.arm(t, absolute, timer.clock == 0, started))
                                .transpose()?;
                            if let Some(address) = address {
                                let prior =
                                    state.read(index.now(), timer.signal == 0, Duration::ZERO);
                                write_times(
                                    &mut output,
                                    address,
                                    prior.interval,
                                    prior.value,
                                    false,
                                )?;
                            }
                            if let Some(arm) = new {
                                let old = state.set(arm).map_err(Errno)?;
                                let earlier = timer.signal != 0
                                    && self.reschedule(timer.clock, id, old, state.deadline);
                                drop(state);
                                self.wake_earlier(earlier);
                            }
                        }
                    }
                    _ => return Err(Errno(38)),
                }
            }
        }
        Ok(call::Prepared {
            output,
            create: None,
            value,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signal::IoTask;
    use trames_memory::{Memory, Permissions, PAGE_SIZE};
    pub(super) fn setup() -> (Timers, Arc<IoDirectory>, Arc<IoTask>, Memory) {
        let directory = Arc::new(IoDirectory::default());
        let task = Arc::new(IoTask::default());
        directory.publish(&task, 42, 42, 42, 0, 0);
        let mut m = Memory::default();
        m.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        (Timers::default(), directory, task, m)
    }
    pub(super) fn call(
        t: &Timers,
        d: &IoDirectory,
        m: &mut Memory,
        n: u32,
        a: [u64; 6],
    ) -> Result<u64, Errno> {
        t.call(
            n,
            a,
            m,
            Instant::now(),
            &d.proc_task(42).unwrap(),
            d,
            &PidNamespace::default(),
        )
    }
    fn create(t: &Timers, d: &IoDirectory, m: &mut Memory) -> i32 {
        call(t, d, m, 107, [1, 0, 0x1000, 0, 0, 0]).unwrap();
        m.read_u64(0x1000).unwrap() as i32
    }
    #[test]
    fn cpu_intervals_share_execution_across_threads_and_keep_independent_phase() {
        let (timers, directory, leader, mut memory) = setup();
        let peer = Arc::new(IoTask::default());
        peer.share_process(&leader);
        directory.publish(&peer, 43, 42, 42, 0, 0);
        let group = leader.lifecycle();
        group.register(&leader, 42);
        group.register(&peer, 43);
        // One-shot virtual alarm after 10us, profiling every 4us starting at 7us.
        for (which, period, value) in [(1, 0u64, 10u64), (2, 4, 7)] {
            memory.write_array(0x1108, period.to_le_bytes()).unwrap();
            memory.write_array(0x1118, value.to_le_bytes()).unwrap();
            call(
                &timers,
                &directory,
                &mut memory,
                103,
                [which, 0x1100, 0x1100, 0, 0, 0],
            )
            .unwrap();
            assert_eq!(memory.read_array::<32>(0x1100).unwrap(), [0; 32]);
        }
        assert!(timers.next_deadline().is_none());
        assert!(leader.has_cpu_deadline());
        assert!(
            peer.has_cpu_deadline(),
            "process CPU timers bind every peer's quantum"
        );
        assert!(!IoTask::default().has_cpu_deadline());
        assert!(!IoTask::default().lifecycle().cpu_intervals.armed());
        timers.clear_process(42, true);
        leader.proc_view.account(Duration::from_micros(4), 0);
        peer.proc_view.account(Duration::from_micros(2), 1);
        peer.check_cpu_timers();
        assert_eq!(leader.process().bits(), 0);
        peer.proc_view.account(Duration::from_micros(11), 1);
        peer.check_cpu_timers();
        for sig in [26, 27] {
            assert_eq!(leader.process().take(sig).unwrap().code, 128);
        }
        leader.check_cpu_timers();
        assert_eq!(leader.process().bits(), 0);
        call(
            &timers,
            &directory,
            &mut memory,
            102,
            [1, 0x1200, 0, 0, 0, 0],
        )
        .unwrap();
        assert_eq!(memory.read_array::<32>(0x1200).unwrap(), [0; 32]);
        call(
            &timers,
            &directory,
            &mut memory,
            103,
            [2, 0, 0x1200, 0, 0, 0],
        )
        .unwrap();
        assert_eq!(memory.read_u64(0x1208).unwrap(), 4);
        assert_eq!(memory.read_u64(0x1218).unwrap(), 2);
        assert!(!group.cpu_intervals.armed());
    }
    #[test]
    fn timer_abi_faults_aliases_and_retirement_preserve_original_state() {
        let (t, d, _task, mut m) = setup();
        let id = create(&t, &d, &mut m);
        for (at, value) in [(0x1100, 0u64), (0x1108, 0), (0x1110, 60), (0x1118, 0)] {
            m.write_array(at, value.to_le_bytes()).unwrap();
        }
        call(&t, &d, &mut m, 110, [id as u64, 0, 0x1100, 0x1100, 0, 0]).unwrap();
        assert_eq!(m.read_array::<32>(0x1100).unwrap(), [0; 32]);
        m.write_array(0x1118, 1_000_000_000u64.to_le_bytes())
            .unwrap();
        assert_eq!(
            call(&t, &d, &mut m, 110, [id as u64, 0, 0x1100, 0, 0, 0]),
            Err(Errno(22))
        );
        m.write_array(0x1118, 0u64.to_le_bytes()).unwrap();
        m.write_array(0x1110, 120u64.to_le_bytes()).unwrap();
        assert_eq!(
            call(&t, &d, &mut m, 110, [id as u64, 0, 0x1100, 0x1ff8, 0, 0]),
            Err(Errno(14))
        );
        call(&t, &d, &mut m, 108, [id as u64, 0x1200, 0, 0, 0, 0]).unwrap();
        assert!(m.read_u64(0x1210).unwrap() >= 119);
        assert!(t.next_deadline().is_some());
        call(&t, &d, &mut m, 111, [id as u64, 0, 0, 0, 0, 0]).unwrap();
        assert!(t.next_deadline().is_none());
        assert_eq!(
            call(&t, &d, &mut m, 108, [id as u64, 0x1200, 0, 0, 0, 0]),
            Err(Errno(22))
        );
    }
    #[test]
    fn expiration_batches_do_not_spin_and_keep_pending_overrun_and_target_identity() {
        let (t, d, task, mut m) = setup();
        let id = create(&t, &d, &mut m);
        let timer = t.lookup(42, id).unwrap();
        let deadline = Duration::ZERO;
        {
            let mut s = timer.state.lock().unwrap();
            s.set(
                Arm::new(
                    Times {
                        interval: Duration::from_nanos(1),
                        value: Duration::from_nanos(1),
                    },
                    deadline,
                    Some(Duration::from_millis(1)),
                )
                .unwrap(),
            )
            .unwrap();
        }
        t.reschedule(timer.clock, id, None, Some(deadline));
        t.tick();
        assert!(task.process().bits() & (1 << 13) != 0);
        let first = task.process().take(14).unwrap();
        assert_eq!(first.timer.unwrap().0, id);
        assert!(first.timer.unwrap().1 > 0);
        // One tick handles each due timer once even when its period is shorter
        // than the maintenance work. It remains armed for the next dispatch.
        assert!(t.next_deadline().is_some());
        task.exit();
        let replacement = Arc::new(IoTask::default());
        d.publish(&replacement, 42, 42, 42, 0, 0);
        t.tick();
        assert!(!replacement.ready());
        t.clear_process(42, false);
        assert!(t.next_deadline().is_none());
    }
    #[test]
    fn exec_removes_posix_timers_but_keeps_process_real_interval_timer() {
        let (t, d, _task, mut m) = setup();
        let id = create(&t, &d, &mut m);
        m.write_array(0x1110, 60u64.to_le_bytes()).unwrap();
        call(&t, &d, &mut m, 103, [0, 0x1100, 0, 0, 0, 0]).unwrap();
        t.clear_process(42, true);
        assert_eq!(
            call(&t, &d, &mut m, 109, [id as u64, 0, 0, 0, 0, 0]),
            Err(Errno(22))
        );
        call(&t, &d, &mut m, 102, [0, 0x1200, 0, 0, 0, 0]).unwrap();
        assert!(m.read_u64(0x1210).unwrap() >= 59);
        t.clear_process(42, false);
        assert!(t.next_deadline().is_none());
    }
    #[test]
    fn absolute_periodic_timer_keeps_phase_before_index_origin() {
        let (t, d, task, mut m) = setup();
        m.write_array(0x140c, 1u32.to_le_bytes()).unwrap();
        call(&t, &d, &mut m, 107, [1, 0x1400, 0x1000, 0, 0, 0]).unwrap();
        let id = m.read_u64(0x1000).unwrap();
        m.write_array(0x1100, 60u64.to_le_bytes()).unwrap();
        m.write_array(0x1110, 1u64.to_le_bytes()).unwrap();
        let started = Instant::now() - Duration::from_secs(91);
        t.call(
            110,
            [id, 1, 0x1100, 0, 0, 0],
            &mut m,
            started,
            &task,
            &d,
            &PidNamespace::default(),
        )
        .unwrap();
        call(&t, &d, &mut m, 108, [id, 0x1200, 0, 0, 0, 0]).unwrap();
        let left = m.read_u64(0x1210).unwrap();
        assert!((25..=30).contains(&left), "remaining seconds {left}");
        assert!(t.next_deadline().is_none());
    }
    #[test]
    fn notification_free_timers_keep_periodic_phase_without_a_deadline_or_signal() {
        let (t, d, task, mut m) = setup();
        m.write_array(0x140c, 1u32.to_le_bytes()).unwrap();
        call(&t, &d, &mut m, 107, [1, 0x1400, 0x1000, 0, 0, 0]).unwrap();
        let id = m.read_u64(0x1000).unwrap() as i32;
        m.write_array(0x1108, 1000u64.to_le_bytes()).unwrap();
        m.write_array(0x1118, 1u64.to_le_bytes()).unwrap();
        call(&t, &d, &mut m, 110, [id as u64, 0, 0x1100, 0, 0, 0]).unwrap();
        assert!(t.next_deadline().is_none());
        t.lookup(42, id).unwrap().state.lock().unwrap().deadline = Some(Duration::ZERO);
        call(&t, &d, &mut m, 108, [id as u64, 0x1200, 0, 0, 0, 0]).unwrap();
        assert!(m.read_u64(0x1218).unwrap() > 0 && m.read_u64(0x1218).unwrap() <= 1000);
        assert_eq!(call(&t, &d, &mut m, 109, [id as u64, 0, 0, 0, 0, 0]), Ok(0));
        assert!(!task.ready());
        assert!(t.next_deadline().is_none());
    }
    #[test]
    fn earlier_wake_can_reenter_the_timer_and_the_registry() {
        struct Probe {
            timers: Weak<Timers>,
            id: i32,
            count: std::sync::atomic::AtomicUsize,
        }
        impl TimerWake for Probe {
            fn timers_changed(&self) {
                let t = self.timers.upgrade().unwrap();
                let timer = t
                    .registry
                    .try_read()
                    .unwrap()
                    .lookup(42, self.id)
                    .unwrap()
                    .clone();
                let state = timer.state.try_lock().unwrap();
                assert_eq!(
                    t.schedules[1].schedule.keys(),
                    [(state.deadline.unwrap(), self.id)]
                );
                assert!(t.wake.try_lock().is_ok());
                self.count.fetch_add(1, Ordering::Relaxed);
            }
        }
        let (t, d, _task, mut m) = setup();
        let t = Arc::new(t);
        let id = create(&t, &d, &mut m);
        let probe = Arc::new(Probe {
            timers: Arc::downgrade(&t),
            id,
            count: Default::default(),
        });
        let wake: Arc<dyn TimerWake> = probe.clone();
        t.bind(Arc::downgrade(&wake));
        for (seconds, count) in [(60u64, 1), (120, 1), (30, 2), (0, 2)] {
            m.write_array(0x1110, seconds.to_le_bytes()).unwrap();
            call(&t, &d, &mut m, 110, [id as u64, 0, 0x1100, 0, 0, 0]).unwrap();
            assert_eq!(probe.count.load(Ordering::Relaxed), count);
        }
    }
    #[test]
    fn concurrent_rearming_and_expiry_leave_exactly_the_live_deadline_index() {
        let (t, d, task, mut m) = setup();
        let ids = [create(&t, &d, &mut m), create(&t, &d, &mut m)];
        let phase = std::sync::Barrier::new(3);
        std::thread::scope(|scope| {
            let phase = &phase;
            for id in ids {
                let t = &t;
                scope.spawn(move || {
                    let timer = t.lookup(42, id).unwrap();
                    for i in 0..1000 {
                        // Force the first batch to expire, then race the
                        // collector with alternating due and future arms.
                        if i == 1 {
                            phase.wait();
                            phase.wait();
                        }
                        let mut s = timer.state.lock().unwrap();
                        let now = t.schedules[1].now();
                        let arm = Arm::new(
                            Times {
                                interval: Duration::ZERO,
                                value: Duration::from_secs(60),
                            },
                            now,
                            (i % 2 == 0).then_some(Duration::from_secs(60)),
                        )
                        .unwrap();
                        let old = s.set(arm).unwrap();
                        t.reschedule(timer.clock, id, old, s.deadline);
                    }
                });
            }
            let t = &t;
            scope.spawn(move || {
                phase.wait();
                t.tick();
                phase.wait();
                for _ in 1..1000 {
                    t.tick();
                }
            });
        });
        let mut delivered = ids.map(|_| task.process().take(14).unwrap().timer.unwrap().0);
        delivered.sort_unstable();
        assert_eq!(delivered, ids);
        let expected: std::collections::BTreeSet<_> = ids
            .into_iter()
            .map(|id| {
                (
                    t.lookup(42, id)
                        .unwrap()
                        .state
                        .lock()
                        .unwrap()
                        .deadline
                        .unwrap(),
                    id,
                )
            })
            .collect();
        assert_eq!(
            t.schedules[1].schedule.keys(),
            expected.iter().copied().collect::<Vec<_>>()
        );
        assert_eq!(
            t.next_deadline(),
            expected.first().map(|(d, _)| t.schedules[1].origin + *d)
        );
    }
}
