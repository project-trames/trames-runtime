// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux monotonic time stops while the embedding suspends the whole guest.
use crate::prelude::*;
use crate::time::Instant;
use crate::{state::Catalog, Published};
use crate::{IoSignal, IoSubscription, Readiness};
use alloc::{sync::Arc, sync::Weak};
use core::{sync::atomic::AtomicU64, sync::atomic::Ordering, time::Duration};

/// Active sessions share this handle across forks, exec and accepted waits.
/// A standalone resource uses the host monotonic clock directly.
#[derive(Clone, Default)]
pub struct Monotonic(Option<Arc<State>>);
struct State {
    base: Instant,
    epoch: Published<Instant>,
    // Running: accumulated pause duration. Paused: guest ticks at suspension.
    ticks: AtomicU64,
    external: bool,
    observers: Catalog<Vec<Weak<dyn ClockObserver>>>,
    resumed: Arc<Readiness>,
}
pub trait ClockObserver: Send + Sync {
    fn clock_changed(&self);
}
const PAUSED: u64 = 1 << 63;
impl Monotonic {
    pub fn session(external: bool, paused: bool) -> Self {
        Self(Some(Arc::new(State {
            base: Instant::now(),
            epoch: Default::default(),
            ticks: AtomicU64::new(if paused { PAUSED } else { 0 }),
            external,
            observers: Default::default(),
            resumed: Default::default(),
        })))
    }
    pub fn enabled(&self) -> bool {
        self.0.is_some()
    }
    pub fn paused(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(|s| s.ticks.load(Ordering::Acquire) & PAUSED != 0)
    }
    pub fn runtime_pause(&self, paused: bool) {
        if self.0.as_ref().is_some_and(|s| !s.external) {
            self.set_paused(paused);
        }
    }
    pub fn set_paused(&self, paused: bool) {
        let Some(s) = &self.0 else { return };
        let mut prior = s.ticks.load(Ordering::Acquire);
        loop {
            if (prior & PAUSED != 0) == paused {
                return;
            }
            let elapsed = s.base.elapsed().as_nanos().min((PAUSED - 1) as u128) as u64;
            let ticks = elapsed.saturating_sub(prior & !PAUSED);
            let next = if paused { ticks | PAUSED } else { ticks };
            match s
                .ticks
                .compare_exchange(prior, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => break,
                Err(observed) => prior = observed,
            }
        }
        // The registration either precedes this snapshot or samples the
        // new state in observe. Never run vDSO/scheduler callbacks under a lock.
        s.observers.with_snapshot(|observers| {
            for observer in observers.iter().filter_map(Weak::upgrade) {
                observer.clock_changed();
            }
        });
        if !paused {
            s.resumed.notify_atomic();
        }
    }
    pub fn observe(&self, observer: Arc<dyn ClockObserver>) {
        if let Some(s) = &self.0 {
            s.observers.edit(|observers| {
                observers.retain(|p| p.strong_count() != 0);
                observers.push(Arc::downgrade(&observer));
            });
            observer.clock_changed();
        }
    }
    pub fn subscribe(&self, signal: &Arc<IoSignal>) -> Option<IoSubscription> {
        self.0.as_ref().map(|s| s.resumed.subscribe(signal))
    }
    pub fn now(&self) -> Instant {
        let Some(s) = &self.0 else {
            return Instant::now();
        };
        loop {
            let ticks = s.ticks.load(Ordering::Acquire);
            if ticks & PAUSED != 0 {
                return s.base + Duration::from_nanos(ticks & !PAUSED);
            }
            let now = Instant::now();
            if s.ticks.load(Ordering::Acquire) == ticks {
                return now - Duration::from_nanos(ticks);
            }
        }
    }
    pub fn epoch(&self, started: Instant) -> Instant {
        self.0.as_ref().map_or(started, |s| {
            *s.epoch.get_or_publish(|| {
                let ticks = s.ticks.load(Ordering::Acquire);
                if ticks & PAUSED != 0 {
                    s.base + Duration::from_nanos(ticks & !PAUSED)
                } else {
                    started - Duration::from_nanos(ticks)
                }
            })
        })
    }
    /// Convert only when programming a host wait. The guest deadline stays fixed.
    pub fn host_deadline(&self, guest: Instant) -> Option<Instant> {
        let Some(s) = &self.0 else { return Some(guest) };
        let ticks = s.ticks.load(Ordering::Acquire);
        if ticks & PAUSED != 0 {
            None
        } else {
            guest.checked_add(Duration::from_nanos(ticks))
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::{boottime::Boottime, IoWake};
    struct Observer(AtomicU64);
    impl ClockObserver for Observer {
        fn clock_changed(&self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
    impl IoWake for Observer {
        fn wake_io(&self, _: &Arc<IoSignal>) {}
    }

    #[test]
    fn pause_retains_epoch_while_continuous_time_and_resume_progress() {
        let clock = Monotonic::session(true, true);
        let now = clock.now();
        let boot = Boottime::default();
        let epoch = clock.epoch(now);
        let deadline = now + Duration::from_secs(5);
        let target: Arc<dyn IoWake> = Arc::new(Observer(0.into()));
        let signal = IoSignal::new(7, Arc::downgrade(&target));
        let _keep = clock.subscribe(&signal).unwrap();
        clock.runtime_pause(false);
        assert!(clock.paused());
        assert!(clock.host_deadline(deadline).is_none());
        let before = boot.elapsed();
        assert!(boot.elapsed() >= before);
        assert_eq!(clock.now(), now);
        assert!(!signal.ready());
        clock.set_paused(false);
        assert!(signal.ready());
        assert_eq!(clock.epoch(deadline), epoch);
        assert!(clock.host_deadline(deadline).unwrap() >= deadline);
        assert!(clock.now() >= now);
        #[cfg(not(feature = "hosted"))]
        assert_eq!(crate::boottime::continuous(), Instant::now().since_boot());
    }

    #[test]
    fn concurrent_pause_commits_once_and_observers_can_register_during_notification() {
        struct Reentrant(Monotonic, Arc<Observer>, AtomicU64);
        impl ClockObserver for Reentrant {
            fn clock_changed(&self) {
                if self.2.fetch_add(1, Ordering::Relaxed) == 1 {
                    self.0.observe(self.1.clone());
                }
            }
        }
        let clock = Monotonic::session(false, false);
        let observer = Arc::new(Reentrant(
            clock.clone(),
            Arc::new(Observer(0.into())),
            0.into(),
        ));
        clock.observe(observer.clone());
        let start = std::sync::Barrier::new(8);
        for paused in [true, false] {
            std::thread::scope(|scope| {
                for _ in 0..8 {
                    scope.spawn(|| {
                        start.wait();
                        clock.runtime_pause(paused);
                    });
                }
            });
            assert_eq!(clock.paused(), paused);
        }
        assert_eq!(observer.2.load(Ordering::Relaxed), 3);
        assert_eq!(observer.1 .0.load(Ordering::Relaxed), 2);
    }
}
