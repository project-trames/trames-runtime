// SPDX-License-Identifier: GPL-3.0-or-later
//! A stopped operation keeps one original subscription until selection.
//! Only providers with a clock can be sampled. Callbacks move their own
//! record, never a numeric ID, through the existing completion FIFO.
use crate::{clock::deadline::Deadline, sync::batch::Batch};
use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use trames_shared::{
    collections::CatalogMap, queue::Completions, state::Catalog, time::Instant, IoSignal,
    IoSubscription, Published, ResourceWait,
};

pub type Entry<T> = (T, Option<Registration>);
pub type Receipt<T> = trames_shared::queue::Receipt<Entry<T>>;
pub struct ResourceQueue<T> {
    pub records: Completions<Entry<T>>,
    clocks: Published<Arc<Clocks>>,
}
impl<T> Default for ResourceQueue<T> {
    fn default() -> Self {
        Self {
            records: Completions::default(),
            clocks: Default::default(),
        }
    }
}

type Resources = Batch<Arc<dyn ResourceWait>>;
struct Clock {
    signal: Weak<IoSignal>,
    timer: Arc<Deadline<Resources>>,
}
struct Clocks {
    origin: Instant,
    entries: Catalog<CatalogMap<u64, Arc<Clock>>>,
    serial: AtomicU64,
}
impl Clocks {
    fn ticks(&self, at: Instant) -> u64 {
        at.saturating_duration_since(self.origin)
            .as_nanos()
            .min((u64::MAX - 1) as u128) as u64
    }
    fn next(&self, sources: &Resources) -> Option<u64> {
        sources
            .iter()
            .filter_map(|s| s.deadline())
            .min()
            .map(|at| self.ticks(at))
    }
    fn instant(&self, ticks: u64) -> Option<Instant> {
        self.origin.checked_add(Duration::from_nanos(ticks))
    }
}
struct Alarm {
    clocks: Arc<Clocks>,
    id: u64,
}
impl Drop for Alarm {
    fn drop(&mut self) {
        self.clocks.entries.edit(|entries| entries.remove(&self.id));
    }
}

/// Drop only outside the consumer's selection gate. Unsubscribing or
/// releasing the last object of a provider can reenter this same queue.
pub struct Registration {
    _alarm: Option<Alarm>,
    _signal: Arc<IoSignal>,
    _subscriptions: Vec<IoSubscription>,
}
impl<T> ResourceQueue<T> {
    pub fn push(&self, value: T) {
        self.records.push((value, None));
    }
    /// Subscribe before the final failed admission. A callback that wins
    /// before publication is latched by the exact signal used for this wait.
    pub fn park(
        &self,
        receipt: Receipt<T>,
        value: T,
        signal: Arc<IoSignal>,
        subscriptions: Vec<IoSubscription>,
    ) -> Option<Instant>
    where
        T: Send + 'static,
    {
        let mut sources = Resources::default();
        for source in subscriptions
            .iter()
            .filter_map(IoSubscription::timer_source)
        {
            sources.append(source.clone());
        }
        let mut deadline = None;
        let alarm = if !sources.is_empty() && !signal.ready() {
            let clocks = self
                .clocks
                .get_or_publish(|| {
                    Arc::new(Clocks {
                        origin: Instant::now(),
                        entries: Default::default(),
                        serial: AtomicU64::new(0),
                    })
                })
                .clone();
            let next = clocks.next(&sources);
            deadline = next.and_then(|n| clocks.instant(n));
            let id = clocks.serial.fetch_add(1, Ordering::Relaxed);
            let clock = Arc::new(Clock {
                signal: Arc::downgrade(&signal),
                timer: Deadline::new(sources, next),
            });
            assert!(clocks
                .entries
                .edit(|entries| entries.insert(id, clock.clone()))
                .is_none());
            Some(Alarm { clocks, id })
        } else {
            None
        };
        if deadline.is_some_and(|at| at <= Instant::now()) {
            signal.notify();
        }
        receipt.submit(
            signal.clone(),
            (
                value,
                Some(Registration {
                    _alarm: alarm,
                    _signal: signal.clone(),
                    _subscriptions: subscriptions,
                }),
            ),
        );
        deadline.filter(|_| !signal.ready())
    }
    pub fn timed(&self) -> bool {
        self.clocks
            .get()
            .is_some_and(|clocks| clocks.entries.inspect(|entries| !entries.is_empty()))
    }
    /// Read only the published hint while selecting a CPU. No provider call.
    pub fn deadline(&self) -> Option<Instant> {
        let clocks = self.clocks.get()?;
        let ticks = clocks.entries.inspect(|entries| {
            entries
                .values()
                .filter_map(|clock| clock.timer.next())
                .min()
        })?;
        clocks.instant(ticks)
    }
    /// Call outside scheduler, reader and queue gates. A stopped or
    /// replaced consumer can never redirect a late sample to a new waiter.
    pub fn sample(&self) {
        let Some(clocks) = self.clocks.get() else {
            return;
        };
        clocks.entries.with_snapshot(|entries| {
            for clock in entries.values() {
                let Some(signal) = clock.signal.upgrade().filter(|s| !s.ready()) else {
                    continue;
                };
                let Some(probe) = clock.timer.probe() else {
                    continue;
                };
                probe.refresh(|sources| clocks.next(sources));
                if clock
                    .timer
                    .next()
                    .is_some_and(|n| n <= clocks.ticks(Instant::now()))
                {
                    signal.notify();
                }
            }
        });
    }
}
