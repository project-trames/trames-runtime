// SPDX-License-Identifier: GPL-3.0-or-later
//! One token namespace for GPU jobs, display endpoints and grant retirement.
//! Registration precedes submission. A late event cannot name a new owner.
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use trames_shared::{collections::CatalogMap, io, state::Catalog, Readiness};

#[derive(Default)]
pub(super) struct Bell {
    epoch: AtomicU64,
    done: AtomicBool,
    value: AtomicU64,
    clean_device: AtomicU64,
    pub(super) ready: Arc<Readiness>,
}
impl Bell {
    pub(super) fn signal(&self) {
        self.epoch.fetch_add(1, Ordering::Release);
        self.ready.notify_atomic();
    }
    pub(super) fn complete(&self, value: u64, clean_device: u64) {
        self.value.store(value, Ordering::Relaxed);
        self.clean_device.store(clean_device, Ordering::Relaxed);
        self.done.store(true, Ordering::Release);
        self.signal();
    }
    pub(super) fn take_completion(&self) -> Option<(u64, u64)> {
        if self.done.swap(false, Ordering::Acquire) {
            Some((
                self.value.load(Ordering::Relaxed),
                self.clean_device.load(Ordering::Relaxed),
            ))
        } else {
            None
        }
    }
    pub(super) fn generation(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }
}

pub struct Events {
    next: AtomicU64,
    live: Catalog<CatalogMap<u64, Arc<Bell>>>,
}
impl Default for Events {
    fn default() -> Self {
        Self {
            next: AtomicU64::new(1),
            live: Catalog::default(),
        }
    }
}
impl Events {
    fn reserve(&self, count: u64) -> io::Result<u64> {
        self.next
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                v.checked_add(count)
            })
            .map_err(|_| io::Error::from_raw_os_error(75))
    }
    pub fn grant(&self) -> io::Result<u64> {
        self.reserve(1)
    }
    pub fn register<const N: usize>(self: &Arc<Self>) -> io::Result<Routes<N>> {
        const {
            assert!(N != 0);
        }
        let first = self.reserve(N as u64)?;
        let bells = core::array::from_fn(|_| Arc::new(Bell::default()));
        self.live.edit(|live| {
            for (i, bell) in bells.iter().enumerate() {
                live.insert(first + i as u64, bell.clone());
            }
        });
        Ok(Routes {
            events: self.clone(),
            first,
            bells,
        })
    }
    pub fn deliver(&self, id: u64) -> bool {
        let Some(bell) = self.live.with_snapshot(|r| r.get(&id).cloned()) else {
            return false;
        };
        bell.signal();
        true
    }
    pub fn complete(&self, id: u64, value: u64, clean_device: u64) -> bool {
        let Some(bell) = self.live.with_snapshot(|r| r.get(&id).cloned()) else {
            return false;
        };
        bell.complete(value, clean_device);
        true
    }
}
pub struct Routes<const N: usize> {
    events: Arc<Events>,
    first: u64,
    bells: [Arc<Bell>; N],
}
impl<const N: usize> Routes<N> {
    pub fn first(&self) -> u64 {
        self.first
    }
    pub fn generation(&self, index: usize) -> u64 {
        self.bells[index].generation()
    }
    pub fn changes(&self, index: usize) -> &Arc<Readiness> {
        &self.bells[index].ready
    }
}
impl Routes<1> {
    pub(super) fn bell(&self) -> &Bell {
        &self.bells[0]
    }
}
impl<const N: usize> Drop for Routes<N> {
    fn drop(&mut self) {
        self.events.live.edit(|live| {
            for i in 0..N {
                live.remove(&(self.first + i as u64));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_and_late_callbacks_do_not_alias_jobs_ports_or_grants() {
        let events = Arc::new(Events::default());
        let job = events.register::<1>().unwrap();
        let port = events.register::<2>().unwrap();
        let grant = events.grant().unwrap();
        let others: alloc::vec::Vec<_> =
            (0..128).map(|_| events.register::<1>().unwrap()).collect();
        let token = job.first();
        assert!(events.deliver(token));
        assert_eq!(job.generation(0), 1);
        job.bell().signal(); // Local cancellation wakes only this waiter.
        assert_eq!(job.generation(0), 2);
        drop(job);
        let next = events.register::<1>().unwrap();
        assert!(!events.deliver(token));
        assert!(!events.deliver(grant));
        assert!(events.deliver(port.first() + 1));
        assert_eq!((port.generation(0), port.generation(1)), (0, 1));
        assert_eq!(next.generation(0), 0);
        assert!(others.iter().all(|r| r.generation(0) == 0));
    }

    #[test]
    fn tokens_do_not_wrap_or_partially_register_a_pair() {
        let events = Arc::new(Events::default());
        events.next.store(u64::MAX - 1, Ordering::Relaxed);
        assert!(events.register::<2>().is_err());
        assert!(!events.deliver(u64::MAX - 1));
        assert_eq!(events.grant().unwrap(), u64::MAX - 1);
        assert!(events.register::<1>().is_err());
    }

    #[test]
    fn completion_payload_is_consumed_once_and_respects_cancellation() {
        let events = Arc::new(Events::default());
        let job = events.register::<1>().unwrap();
        let token = job.first();
        assert_eq!(job.bell().take_completion(), None);
        assert!(events.complete(token, 0, 77));
        assert_eq!(job.generation(0), 1);
        assert_eq!(job.bell().take_completion(), Some((0, 77)));
        assert_eq!(job.bell().take_completion(), None);

        drop(job);
        assert!(!events.complete(token, 0, 88));
    }
}
