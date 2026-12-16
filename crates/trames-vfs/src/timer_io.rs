// SPDX-License-Identifier: GPL-3.0-or-later
//! One timerfd object, shared with workers; no host timer/service thread.
use trames_shared::prelude::*;
#[cfg(not(target_os = "none"))]
mod boottime;
#[cfg(not(target_os = "none"))]
mod clock_watch;
use crate::readiness::Readiness;
use crate::{Errno, Result};
use alloc::sync::Arc;
#[cfg(not(target_os = "none"))]
pub use boottime::BootTimer;
#[cfg(not(target_os = "none"))]
use clock_watch::ClockWatch;
use core::time::Duration;
#[cfg(not(target_os = "none"))]
use std::sync::Mutex;
use trames_shared::time::Instant;

use trames_kernel_files::timerfd::{self, Timer};

struct State {
    deadline: Option<Instant>,
    #[cfg(not(target_os = "none"))]
    boot: Option<BootTimer>,
    timer: Timer,
    #[cfg(not(target_os = "none"))]
    cancel: Option<ClockWatch>,
}
pub struct TimerFd {
    pub monotonic: trames_shared::monotonic::Monotonic,
    pub clock: u32,
    #[cfg(not(target_os = "none"))]
    state: Mutex<State>,
    #[cfg(target_os = "none")]
    state: trames_shared::state::Slot<State>,
    pub(crate) readiness: Arc<Readiness>,
}
impl TimerFd {
    /// Alarm capability controls guest wakeups. Host machine sleep remains the
    /// host's policy; retained continuous timers become ready on host resume.
    pub fn check_alarm(clock: u32, credentials: &crate::Credentials) -> Result<()> {
        timerfd::check_alarm(clock, credentials.has_cap(crate::capabilities::WAKE_ALARM))
    }
    #[cfg(test)]
    pub(crate) fn new(clock: u32) -> Arc<Self> {
        Self::with_clock(clock, Default::default())
    }
    pub(crate) fn with_clock(
        clock: u32,
        monotonic: trames_shared::monotonic::Monotonic,
    ) -> Arc<Self> {
        Arc::new(Self {
            monotonic: if clock == 1 {
                monotonic
            } else {
                Default::default()
            },
            clock,
            state: State {
                deadline: None,
                #[cfg(not(target_os = "none"))]
                boot: None,
                timer: Timer::default(),
                #[cfg(not(target_os = "none"))]
                cancel: None,
            }
            .into(),
            readiness: Arc::default(),
        })
    }
    fn with_state<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
        #[cfg(not(target_os = "none"))]
        {
            f(&mut self.state.lock().unwrap())
        }
        // The fixed guest epoch has no native alarm handles or external
        // clock-setting service. Only counter samples and timer scalars
        // are touched while pinned. Allocation and wakeups follow release.
        #[cfg(target_os = "none")]
        {
            self.state.with(f)
        }
    }
    fn change<T>(&self, f: impl FnOnce(&mut State, Instant) -> T) -> T {
        let (result, changed) = self.with_state(|state| {
            let before = (state.timer.epoch(), state.timer.deferred());
            let result = f(state, self.monotonic.now());
            (
                result,
                (state.timer.epoch(), state.timer.deferred()) != before,
            )
        });
        if changed {
            self.readiness.notify_locked();
        }
        result
    }
    /// Snapshot old state and optionally replace it in the same transaction.
    /// Reset/disarm also notifies waiters so their cached deadline is rebuilt.
    pub fn update(&self, new: Option<(Duration, Option<Instant>)>) -> (Duration, Duration) {
        // This public helper accepts host Instants. The syscall importer already
        // supplies times in the timer's own clock domain to update_mode.
        self.update_mode(new.map(|(interval, deadline)| {
            let deadline = deadline.map(|d| {
                if self.monotonic.enabled() {
                    let remaining = d.saturating_duration_since(Instant::now());
                    self.monotonic.now() + remaining
                } else {
                    d
                }
            });
            (interval, deadline, None)
        }))
        .expect("ordinary timers have no native setup")
    }
    pub fn update_mode(
        &self,
        new: Option<(Duration, Option<Instant>, Option<Duration>)>,
    ) -> Result<(Duration, Duration)> {
        self.update_program(new.map(|(interval, deadline, cancel)| timerfd::Program {
            interval,
            deadline,
            cancel,
            overdue: Duration::ZERO,
        }))
    }
    pub fn update_program(
        &self,
        new: Option<timerfd::Program<Instant>>,
    ) -> Result<(Duration, Duration)> {
        // Native registration completes before changing any timer state.
        #[cfg(not(target_os = "none"))]
        let watcher = if new.as_ref().is_some_and(|p| p.cancel.is_some()) {
            Some(ClockWatch::new()?)
        } else {
            None
        };
        #[cfg(not(target_os = "none"))]
        let boot = if matches!(self.clock, 7..=9) {
            new.as_ref()
                .and_then(|p| p.deadline)
                .map(BootTimer::new)
                .transpose()?
        } else {
            None
        };
        self.change(|state, now| {
            state.tick(now);
            let remaining = state
                .deadline
                .map_or(Duration::ZERO, |d| d.saturating_duration_since(now));
            #[cfg(not(target_os = "none"))]
            let remaining = state.boot.as_ref().map_or(remaining, |boot| {
                boot.deadline
                    .saturating_sub(trames_shared::boottime::continuous())
            });
            let old = (state.timer.interval(), remaining);
            if let Some(program) = new {
                #[cfg(not(target_os = "none"))]
                {
                    state.boot = boot;
                    state.cancel = watcher;
                }
                state.timer.install(&mut state.deadline, program)?;
            } else {
                state.rearm();
            }
            Ok(old)
        })
    }
    #[cfg(not(target_os = "none"))]
    pub(crate) fn native_fds(&self) -> Vec<crate::HostFd> {
        let state = self.state.lock().unwrap();
        state
            .boot
            .as_ref()
            .filter(|_| !state.timer.deferred())
            .and_then(BootTimer::fd)
            .into_iter()
            .chain(state.cancel.as_ref().and_then(ClockWatch::fd))
            .collect()
    }
    pub(crate) fn subscribe(&self, signal: &Arc<crate::IoSignal>) -> Vec<crate::IoSubscription> {
        let mut subscriptions = vec![self.readiness.subscribe(signal)];
        subscriptions.extend(self.monotonic.subscribe(signal));
        #[cfg(not(target_os = "none"))]
        subscriptions.extend(
            self.native_fds()
                .into_iter()
                .map(|fd| crate::IoSubscription::native(Ok(fd), signal)),
        );
        subscriptions
    }
    pub(crate) fn deadline(&self) -> Option<Instant> {
        #[cfg(not(target_os = "none"))]
        if matches!(self.clock, 7..=9) {
            return self.change(|state, now| {
                state.observe(now);
                state.deadline_for_wait()
            });
        }
        self.with_state(|state| state.deadline_for_wait())
            .and_then(|d| self.monotonic.host_deadline(d))
    }
    pub(crate) fn poll(&self, events: u16) -> (u16, [u64; 2]) {
        self.change(|state, now| {
            state.observe(now);
            state.timer.poll(events)
        })
    }
    pub(crate) fn epoch(&self) -> [u64; 2] {
        [self.with_state(|state| state.timer.epoch()), 0]
    }
    pub fn set_ticks(&self, ticks: u64) -> Result<u64> {
        self.change(|state, now| {
            state.observe(now);
            state.timer.set_ticks(ticks)?;
            Ok(0)
        })
    }
    pub(crate) fn read(&self, count: usize) -> Result<Vec<u8>> {
        if count < 8 {
            return Err(Errno(22));
        }
        self.change(|state, now| {
            state.tick(now);
            state.rearm();
            state.timer.take_ticks()
        })
        .map(|count| count.to_le_bytes().to_vec())
    }
}
impl State {
    fn deadline_for_wait(&self) -> Option<Instant> {
        self.timer.deadline(self.deadline)
    }
    fn observe(&mut self, now: Instant) {
        // Only read/gettime/reset need to count missed periods. A clock
        // step is observable even when the previous ticks remain unread.
        #[cfg(not(target_os = "none"))]
        let watch = self.cancel.is_some();
        #[cfg(target_os = "none")]
        let watch = false;
        if !self.timer.deferred() || watch {
            self.tick(now);
        }
    }
    fn rearm(&mut self) {
        if self.timer.rearm() {
            #[cfg(not(target_os = "none"))]
            if let Some(boot) = self.boot.as_mut() {
                boot.arm(
                    boot.deadline
                        .saturating_sub(trames_shared::boottime::continuous()),
                )
                .expect("rearm original native boottime timer");
            }
        }
    }
    #[cfg(not(target_os = "none"))]
    fn tick_boot(&mut self, now: Instant, continuous: Duration) {
        let Some(boot) = self.boot.as_mut() else {
            return;
        };
        if continuous < boot.deadline {
            if !self.timer.deferred() && (continuous >= boot.armed || boot.needs_rearm()) {
                boot.drain();
                boot.arm(boot.deadline - continuous)
                    .expect("rearm original native boottime timer");
            }
            self.deadline = now.checked_add(boot.deadline - continuous);
            return;
        }
        if !self.timer.deferred() {
            boot.drain();
        }
        if let Some(left) = self.timer.expire(continuous - boot.deadline) {
            boot.deadline = continuous.saturating_add(left);
            self.deadline = now.checked_add(left);
        } else {
            self.boot = None;
            self.deadline = None;
        }
    }
    fn tick(&mut self, now: Instant) {
        #[cfg(not(target_os = "none"))]
        if self.cancel.as_ref().is_some_and(ClockWatch::changed) {
            // The absolute target remains in realtime coordinates after a
            // clock step. Cancellation is reported once; an unrearmed timer
            // still expires at that target, rather than the stale host Instant.
            self.deadline = self.timer.clock_changed().and_then(|target| {
                let real = trames_shared::time::SystemTime::now()
                    .duration_since(trames_shared::time::UNIX_EPOCH)
                    .ok()?;
                now.checked_add(target.saturating_sub(real))
            });
            if let (Some(boot), Some(deadline)) = (&mut self.boot, self.deadline) {
                let delay = deadline.saturating_duration_since(now);
                boot.deadline = trames_shared::boottime::continuous() + delay;
                boot.arm(delay)
                    .expect("rearm original realtime alarm after clock step");
            }
        }
        #[cfg(not(target_os = "none"))]
        if self.boot.is_some() {
            self.tick_boot(now, trames_shared::boottime::continuous());
            return;
        }
        self.timer
            .advance(&mut self.deadline, now, |at, delay| at.checked_add(delay));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Vfs, O_NONBLOCK};
    #[test]
    fn periodic_rearm_rebuilds_waits_without_consuming_gettime_ticks() {
        struct Wake;
        impl crate::IoWake for Wake {
            fn wake_io(&self, _: &Arc<crate::IoSignal>) {}
        }
        let target: Arc<dyn crate::IoWake> = Arc::new(Wake);
        for clock in [1, 7] {
            for gettime in [true, false] {
                let timer = TimerFd::new(clock);
                let interval = Duration::from_secs(60);
                timer.update(Some((interval, Some(Instant::now()))));
                let first = timer.poll(1);
                assert_eq!(first.0, 1);
                assert!(timer.native_fds().is_empty());
                let signal = crate::IoSignal::new(7, Arc::downgrade(&target));
                let _subs = timer.subscribe(&signal);
                for _ in 0..1024 {
                    assert_eq!(timer.poll(1), first);
                    assert!(timer.deadline().is_none());
                }
                assert!(!signal.ready());
                if gettime {
                    assert_eq!(timer.update(None).0, interval);
                    assert_eq!(timer.poll(1), first);
                } else {
                    assert_eq!(timer.read(8).unwrap(), 1u64.to_le_bytes());
                    assert_eq!(timer.poll(1).0, 0);
                }
                assert!(signal.ready());
                assert!(timer.deadline().is_some());
                assert_eq!(timer.native_fds().len(), usize::from(clock == 7));
            }
        }
    }
    #[test]
    fn unread_periodic_timer_waits_for_read_or_gettime_before_another_edge() {
        let interval = Duration::from_secs(3600);
        for gettime in [false, true] {
            let timer = TimerFd::new(1);
            timer.update(Some((interval, Some(Instant::now()))));
            let first = timer.poll(1);
            assert_eq!(first.0, 1);
            assert_eq!(timer.read(7), Err(Errno(22)));
            {
                let mut state = timer.state.lock().unwrap();
                let next = state.deadline.unwrap();
                state.tick(next + interval * 3);
            }
            assert_eq!(timer.poll(1), first);
            assert!(timer.deadline().is_none());
            if gettime {
                assert_eq!(timer.update(None).0, interval);
                assert_eq!(timer.poll(1), first);
                assert!(timer.deadline().is_some());
                timer.state.lock().unwrap().deadline = Some(Instant::now());
                assert_ne!(timer.poll(1), first);
            }
            assert_eq!(
                timer.read(8).unwrap(),
                (5 + u64::from(gettime)).to_le_bytes()
            );
            assert!(timer.deadline().is_some());
            assert_eq!(timer.read(8), Err(Errno(11)));
        }
    }
    #[test]
    fn monotonic_timer_keeps_its_remaining_time_across_session_pause() {
        let clock = trames_shared::monotonic::Monotonic::session(true, true);
        let timer = TimerFd::with_clock(1, clock.clone());
        let delay = Duration::from_millis(10);
        timer
            .update_mode(Some((Duration::ZERO, Some(clock.now() + delay), None)))
            .unwrap();
        std::thread::sleep(delay * 2);
        assert_eq!(timer.update(None).1, delay);
        assert_eq!(timer.read(8), Err(Errno(11)));
        assert!(timer.deadline().is_none());
        clock.set_paused(false);
        let remaining = timer
            .deadline()
            .unwrap()
            .saturating_duration_since(Instant::now());
        std::thread::sleep(remaining);
        assert_eq!(timer.read(8).unwrap(), 1u64.to_le_bytes());
        assert_eq!(timer.read(8), Err(Errno(11)));
    }
    #[test]
    fn alarm_clocks_enforce_guest_capabilities_and_use_sleep_aware_native_waits() {
        let mut v = Vfs::default();
        for clock in [8, 9] {
            let fd = v.timerfd(clock, O_NONBLOCK).unwrap();
            let timer = v.timerfd_resource(fd).unwrap();
            timer.update(Some((
                Duration::ZERO,
                Some(Instant::now() + Duration::from_millis(1)),
            )));
            let native = timer.native_fds();
            assert_eq!(native.len(), 1);
            let now = Instant::now();
            let mut state = timer.state.lock().unwrap();
            let deadline = state.boot.as_ref().unwrap().deadline;
            state.tick_boot(now, deadline + Duration::from_secs(10));
            assert_eq!(state.timer.take_ticks(), Ok(1));
            drop(state);
            v.credentials = crate::Credentials::user(1000, 1000);
            assert_eq!(TimerFd::check_alarm(clock, &v.credentials), Err(Errno(1)));
            assert_eq!(v.timerfd(clock, O_NONBLOCK), Err(Errno(1)));
            v.credentials = crate::Credentials::default();
        }
    }
    #[test]
    fn owner_worker_read_and_edge_oneshot_epoll_share_timer_state() {
        let mut v = Vfs::default();
        let fd = v.timerfd(1, O_NONBLOCK).unwrap();
        let ep = v.epoll_create(0).unwrap();
        v.epoll_ctl(ep, 1, fd, 0xc0000001, 42).unwrap();
        let files = v.direct_descriptors();
        v.timerfd_set(fd, Duration::from_secs(3600), Some(Instant::now()))
            .unwrap();
        assert_eq!(files.get(ep).unwrap().epoll_wait(1).unwrap(), [(1, 42)]);
        assert!(files.get(ep).unwrap().next_deadline().is_none());
        assert_eq!(v.read(fd, 8).unwrap(), 1u64.to_le_bytes());
        assert_eq!(files.get(fd).unwrap().read(8), Err(Errno(11)));
        v.epoll_ctl(ep, 3, fd, 0x80000001, 43).unwrap();
        let fresh = v.direct_descriptors();
        assert!(fresh.get(ep).unwrap().next_deadline().is_some());
        v.timerfd_set(fd, Duration::ZERO, Some(Instant::now()))
            .unwrap();
        assert_eq!(fresh.get(ep).unwrap().epoll_wait(1).unwrap(), [(1, 43)]);
        assert!(v.epoll_wait(ep, 1, |_, _| Ok(None)).unwrap().is_empty());
        assert_eq!(fresh.get(fd).unwrap().read(8).unwrap(), 1u64.to_le_bytes());
        assert_eq!(v.read(fd, 8), Err(Errno(11)));
        // A retained resource is not a retained open description/watch.
        let mut child = v.clone();
        child.close(fd).unwrap();
        child.direct_descriptors();
        v.close(fd).unwrap();
        assert!(child
            .direct_descriptors()
            .get(ep)
            .unwrap()
            .epoll_wait(1)
            .unwrap()
            .is_empty());
    }
}

#[cfg(test)]
mod sleep_tests {
    use super::*;
    use trames_platform::fd::AsRawFd;
    #[test]
    fn sleep_elapsed_expires_boottime_and_preserves_periodic_phase_without_advancing_monotonic() {
        let now = Instant::now();
        let timer = TimerFd::new(7);
        timer.update(Some((
            Duration::from_secs(2),
            Some(now + Duration::from_secs(1)),
        )));
        let mut state = timer.state.lock().unwrap();
        let target = state.boot.as_ref().unwrap().deadline;
        state.tick_boot(now, target + Duration::from_secs(9));
        assert_eq!(state.timer.take_ticks(), Ok(5));
        assert_eq!(state.deadline, Some(now + Duration::from_secs(1)));
        drop(state);
        let monotonic = TimerFd::new(1);
        monotonic.update(Some((Duration::ZERO, Some(now + Duration::from_secs(1)))));
        monotonic.state.lock().unwrap().tick(now);
        assert_eq!(monotonic.poll(1).0, 0);
    }
    #[test]
    fn large_boottime_interval_keeps_canonical_remaining_without_overflowing_native_units() {
        let now = Instant::now();
        let timer = TimerFd::new(7);
        timer.update(Some((Duration::from_secs(i64::MAX as u64), Some(now))));
        let mut state = timer.state.lock().unwrap();
        let target = state.boot.as_ref().unwrap().deadline;
        state.tick_boot(now, target + Duration::from_millis(1));
        assert_eq!(state.timer.take_ticks(), Ok(1));
        assert!(state.boot.as_ref().unwrap().deadline > target + Duration::from_secs(100));
    }
    #[test]
    fn sleep_aware_timer_uses_a_native_readiness_fd() {
        let timer = TimerFd::new(7);
        timer.update(Some((
            Duration::ZERO,
            Some(Instant::now() + Duration::from_millis(5)),
        )));
        let fd = timer.native_fds().pop().unwrap();
        let mut poll = trames_platform::pollfd {
            fd: fd.as_raw_fd(),
            events: trames_platform::POLLIN,
            revents: 0,
        };
        let end = Instant::now() + Duration::from_secs(1);
        loop {
            assert!(
                Instant::now() < end,
                "native timer never reached its precise target"
            );
            assert_eq!(unsafe { trames_platform::poll(&mut poll, 1, 1000) }, 1);
            match timer.read(8) {
                Ok(bytes) => {
                    assert_eq!(bytes, 1u64.to_le_bytes());
                    break;
                }
                Err(Errno(11)) => continue, // native timer can wake before its precise target
                other => panic!("{other:?}"),
            }
        }
    }
}
