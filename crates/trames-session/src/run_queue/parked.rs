// SPDX-License-Identifier: GPL-3.0-or-later
//! Bind the common blocked queue to the original job and host clock.
use super::{Cpu, Job};
use trames_kernel::parked::{Interest, Wait};
use trames_shared::prelude::*;

pub(super) type Parked<C> = trames_kernel::parked::Parked<Box<Job<C>>>;

impl<C: Cpu> Wait for Box<Job<C>> {
    type Time = trames_shared::time::Instant;

    fn deadline(&self) -> Option<Self::Time> {
        self.wake_deadline()
    }

    fn interest(&self) -> Interest {
        // Producer changes notify the original job signal and rearm the
        // registration. No native fd or backend handle is copied here.
        let external = self.io.waiting().is_some_and(|io| io.external_wait())
            || self.uring.as_ref().is_some_and(|ring| ring.external())
            || matches!(self.waiting, Some(super::WaitState::Page(..)))
            || matches!(&self.waiting, Some(super::WaitState::Signal(wait)) if wait.external())
            || matches!(&self.waiting, Some(super::WaitState::Child(wait)) if wait.external())
            || matches!(&self.waiting, Some(super::WaitState::Delivery(wait)) if wait.external());
        Interest {
            external,
            device: self.gpu_pending.is_some(),
            compiling: self
                .gpu_pending
                .as_ref()
                .is_some_and(|gpu| gpu.compile.is_some()),
        }
    }

    fn registration(&mut self) -> &mut Interest {
        &mut self.parked_interest
    }
}

#[cfg(all(test, trames_interpreter_conformance))]
pub(super) fn update<C: Cpu>(queue: &mut Parked<C>, pid: u32, operation: impl FnOnce(&mut Job<C>)) {
    let mut job = queue.remove(&pid).unwrap();
    operation(&mut job);
    queue.insert(pid, job);
}

// Only a timer frontier or an active external/device interest is global.
// The original wait, including a timed one, lives in exactly one bucket.
// PID selects a lock, never an identity. Every asynchronous removal still
// validates its generation under that lock.
use super::{ControlLock, Instant};
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

pub(super) struct Buckets<C: Cpu>(Box<[Bucket<C>]>);
struct Bucket<C: Cpu> {
    jobs: ControlLock<Parked<C>>,
    entering: AtomicU64,
}

pub(super) struct Entering<'a>(&'a AtomicU64);
impl Drop for Entering<'_> {
    fn drop(&mut self) {
        self.0.store(0, Relaxed);
    }
}
impl<C: Cpu> Buckets<C> {
    pub(super) fn new(count: usize) -> Self {
        Self(
            (0..count)
                .map(|_| Bucket {
                    jobs: ControlLock::new(Parked::default()),
                    entering: AtomicU64::new(0),
                })
                .collect(),
        )
    }
}

#[derive(Default)]
pub(super) struct Events {
    timed: Vec<(Instant, usize)>,
    external: usize,
    device: usize,
    compiling: usize,
}
impl Events {
    pub(super) fn new(count: usize) -> Self {
        // At most one timer frontier per bucket, regardless of task count.
        Self {
            timed: Vec::with_capacity(count),
            external: 0,
            device: 0,
            compiling: 0,
        }
    }
}
impl Events {
    pub(super) fn next_deadline(&self) -> Option<Instant> {
        self.timed.first().map(|(d, _)| *d)
    }
    pub(super) fn device_pending(&self) -> bool {
        self.device != 0
    }
    pub(super) fn external(&self) -> bool {
        self.external != 0
    }
    pub(super) fn compile_count(&self) -> usize {
        self.compiling
    }
}
impl<C: Cpu> Buckets<C> {
    pub(super) fn for_pid(&self, pid: u32) -> &ControlLock<Parked<C>> {
        &self.0[pid as usize % self.0.len()].jobs
    }
    // Only the epoch owner can publish an indexed wait. Order its final
    // readiness check against a missing-job lookup using the same bucket
    // as local parking. No bucket is held across callbacks. An earlier
    // notify is visible to the check, a later one sees the marker or job.
    pub(super) fn begin_park(&self, pid: u32) -> Entering<'_> {
        let bucket = &self.0[pid as usize % self.0.len()];
        let _jobs = bucket.jobs.lock();
        bucket.entering.store(u64::from(pid) + 1, Relaxed);
        Entering(&bucket.entering)
    }
    // Called under for_pid(pid). A stale positive only takes the slow path.
    pub(super) fn entering(&self, pid: u32) -> bool {
        self.0[pid as usize % self.0.len()].entering.load(Relaxed) == u64::from(pid) + 1
    }
    fn edit<R>(
        &self,
        events: &mut Events,
        bucket: usize,
        change: impl FnOnce(&mut Parked<C>) -> R,
    ) -> R {
        let mut jobs = self.0[bucket].jobs.lock();
        let before = jobs.next_deadline();
        let compiling = jobs.compile_count();
        let external = usize::from(jobs.external());
        let device = usize::from(jobs.device_pending());
        let result = change(&mut jobs);
        let after = jobs.next_deadline();
        events.external = events.external - external + usize::from(jobs.external());
        events.device = events.device - device + usize::from(jobs.device_pending());
        events.compiling = events.compiling - compiling + jobs.compile_count();
        drop(jobs);
        if before != after {
            if let Some(old) = before {
                let i = events
                    .timed
                    .binary_search(&(old, bucket))
                    .expect("active timer");
                events.timed.remove(i);
            }
            if let Some(next) = after {
                let i = events.timed.binary_search(&(next, bucket)).unwrap_err();
                events.timed.insert(i, (next, bucket));
            }
        }
        result
    }
    pub(super) fn insert(&self, events: &mut Events, job: Box<Job<C>>) {
        let id = job.work.pid;
        self.edit(events, id as usize % self.0.len(), |jobs| {
            assert!(jobs.insert(id, job).is_none());
        })
    }
    pub(super) fn take(
        &self,
        events: &mut Events,
        pid: u32,
        matches: impl FnOnce(&Job<C>) -> bool,
    ) -> Option<Box<Job<C>>> {
        self.edit(events, pid as usize % self.0.len(), |jobs| {
            if !matches(jobs.get(&pid)?) {
                return None;
            }
            jobs.remove(&pid)
        })
    }
    pub(super) fn pop_expired(&self, events: &mut Events, now: Instant) -> Option<Box<Job<C>>> {
        while let Some(&(at, i)) = events.timed.first() {
            if at > now {
                break;
            }
            if let Some(job) = self.edit(events, i, |jobs| jobs.pop_expired(now, Instant::now)) {
                return Some(job);
            }
        }
        None
    }
    pub(super) fn reindex(&self, events: &mut Events) {
        for i in 0..self.0.len() {
            self.edit(events, i, |jobs| jobs.reindex_deadlines());
        }
    }
    pub(super) fn capture(&self, events: &mut Events, domains: &mut super::domains::Domains<C>) {
        let all = domains.all_paused();
        for i in 0..self.0.len() {
            self.edit(events, i, |jobs| {
                jobs.transfer_if(
                    |job| all || job.domain.as_ref().expect("registered parked job").paused(),
                    |job| domains.hold(job),
                )
            });
        }
    }
    pub(super) fn drain(&self, events: &mut Events, detached: &mut super::local::Lane<C>) {
        for i in 0..self.0.len() {
            for job in self.edit(events, i, core::mem::take).into_values() {
                detached.detach_owner(job);
            }
        }
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    pub(super) fn update(
        &self,
        events: &mut Events,
        pid: u32,
        operation: impl FnOnce(&mut Job<C>),
    ) {
        self.edit(events, pid as usize % self.0.len(), |jobs| {
            update(jobs, pid, operation)
        });
    }
    #[cfg(test)]
    pub(super) fn ids(&self) -> Vec<u32> {
        let mut ids = Vec::new();
        for bucket in &self.0 {
            ids.extend(bucket.jobs.lock().keys().copied());
        }
        ids.sort_unstable();
        ids
    }
}
