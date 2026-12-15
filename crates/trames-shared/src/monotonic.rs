// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux monotonic time stops while the embedding suspends the whole guest.
use crate::prelude::*;
use crate::time::Instant;
use crate::{IoSignal, IoSubscription, Readiness};
use alloc::{sync::Arc, sync::Weak};
use core::{sync::atomic::AtomicU64, sync::atomic::Ordering, time::Duration};
use std::{sync::Mutex, sync::OnceLock};

/// Active sessions share this handle across forks, exec and accepted waits.
/// A standalone resource uses the host monotonic clock directly.
#[derive(Clone, Default)]
pub struct Monotonic(Option<Arc<State>>);
struct State {
    base: Instant,
    epoch: OnceLock<Instant>,
    // Running: accumulated pause duration. Paused: guest ticks at suspension.
    ticks: AtomicU64,
    external: bool,
    observers: Mutex<Vec<Weak<dyn ClockObserver>>>,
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
        if self.paused() == paused {
            return;
        }
        let mut observers = s.observers.lock().unwrap();
        let prior = s.ticks.load(Ordering::Relaxed);
        if (prior & PAUSED != 0) == paused {
            return;
        }
        let ticks = s.base.elapsed().as_nanos() as u64 - (prior & !PAUSED);
        s.ticks.store(
            if paused { ticks | PAUSED } else { ticks },
            Ordering::Release,
        );
        let live: Vec<_> = observers.iter().filter_map(Weak::upgrade).collect();
        observers.retain(|observer| observer.strong_count() != 0);
        drop(observers);
        for observer in live {
            observer.clock_changed();
        }
        if !paused {
            s.resumed.notify_atomic();
        }
    }
    pub fn observe(&self, observer: Arc<dyn ClockObserver>) {
        if let Some(s) = &self.0 {
            let mut observers = s.observers.lock().unwrap();
            observers.retain(|p| p.strong_count() != 0);
            observers.push(Arc::downgrade(&observer));
            drop(observers);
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
            *s.epoch.get_or_init(|| {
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
