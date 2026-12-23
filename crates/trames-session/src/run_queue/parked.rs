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
use super::{ControlLock, Duration, Instant};
use core::sync::atomic::{
    AtomicU64,
    Ordering::{Acquire, Relaxed, Release},
};

pub(super) struct Buckets<C: Cpu> {
    slots: Box<[Bucket<C>]>,
    pub(super) origin: Instant,
}
struct Bucket<C: Cpu> {
    jobs: ControlLock<Parked<C>>,
    entering: AtomicU64,
    deadline: AtomicU64,
}

pub(super) struct Entering<'a>(&'a AtomicU64);
impl Drop for Entering<'_> {
    fn drop(&mut self) {
        self.0.store(0, Relaxed);
    }
}
impl<C: Cpu> Buckets<C> {
    pub(super) fn new(count: usize) -> Self {
        Self {
            slots: (0..count)
                .map(|_| Bucket {
                    jobs: ControlLock::new(Parked::default()),
                    entering: AtomicU64::new(0),
                    deadline: AtomicU64::new(u64::MAX),
                })
                .collect(),
            origin: Instant::now(),
        }
    }

    pub(super) fn ticks(&self, deadline: Instant) -> u64 {
        deadline
            .saturating_duration_since(self.origin)
            .as_nanos()
            .min((u64::MAX - 1) as u128) as u64
    }
    // The original heap and registration stay in the PID bucket. Only the
    // earliest instant is read across buckets. Writers hold the bucket lock.
    fn publish(&self, index: usize, at: Option<Instant>) {
        let slot = &self.slots[index].deadline;
        let next = at.map_or(u64::MAX, |time| self.ticks(time));
        if slot.load(Relaxed) != next {
            slot.store(next, Release);
        }
    }
    pub(super) fn publish_local(&self, pid: u32, jobs: &Parked<C>) {
        self.publish(pid as usize % self.slots.len(), jobs.next_deadline());
    }
    fn earliest(&self) -> Option<(u64, usize)> {
        self.slots
            .iter()
            .enumerate()
            .map(|(i, b)| (b.deadline.load(Acquire), i))
            .min()
            .filter(|&(at, _)| at != u64::MAX)
    }
    pub(super) fn next_deadline(&self) -> Option<Instant> {
        self.origin
            .checked_add(Duration::from_nanos(self.earliest()?.0))
    }
}

#[derive(Default)]
pub(super) struct Events {
    external: usize,
    device: usize,
    compiling: usize,
}
impl Events {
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
        &self.slots[pid as usize % self.slots.len()].jobs
    }
    // Only the epoch owner can publish an indexed wait. Order its final
    // readiness check against a missing-job lookup using the same bucket
    // as local parking. No bucket is held across callbacks. An earlier
    // notify is visible to the check, a later one sees the marker or job.
    pub(super) fn begin_park(&self, pid: u32) -> Entering<'_> {
        let bucket = &self.slots[pid as usize % self.slots.len()];
        let _jobs = bucket.jobs.lock();
        bucket.entering.store(u64::from(pid) + 1, Relaxed);
        Entering(&bucket.entering)
    }
    // Called under for_pid(pid). A stale positive only takes the slow path.
    pub(super) fn entering(&self, pid: u32) -> bool {
        self.slots[pid as usize % self.slots.len()]
            .entering
            .load(Relaxed)
            == u64::from(pid) + 1
    }
    fn edit<R>(
        &self,
        events: &mut Events,
        bucket: usize,
        change: impl FnOnce(&mut Parked<C>) -> R,
    ) -> R {
        let mut jobs = self.slots[bucket].jobs.lock();
        let compiling = jobs.compile_count();
        let external = usize::from(jobs.external());
        let device = usize::from(jobs.device_pending());
        let result = change(&mut jobs);
        let after = jobs.next_deadline();
        events.external = events.external - external + usize::from(jobs.external());
        events.device = events.device - device + usize::from(jobs.device_pending());
        events.compiling = events.compiling - compiling + jobs.compile_count();
        self.publish(bucket, after);
        result
    }
    pub(super) fn insert(&self, events: &mut Events, job: Box<Job<C>>) {
        let id = job.work.pid;
        self.edit(events, id as usize % self.slots.len(), |jobs| {
            assert!(jobs.insert(id, job).is_none());
        })
    }
    pub(super) fn take(
        &self,
        events: &mut Events,
        pid: u32,
        matches: impl FnOnce(&Job<C>) -> bool,
    ) -> Option<Box<Job<C>>> {
        self.edit(events, pid as usize % self.slots.len(), |jobs| {
            if !matches(jobs.get(&pid)?) {
                return None;
            }
            jobs.remove(&pid)
        })
    }
    pub(super) fn pop_expired(&self, events: &mut Events, now: Instant) -> Option<Box<Job<C>>> {
        while let Some((at, i)) = self.earliest() {
            if at > self.ticks(now) {
                break;
            }
            if let Some(job) = self.edit(events, i, |jobs| jobs.pop_expired(now, Instant::now)) {
                return Some(job);
            }
        }
        None
    }
    pub(super) fn reindex(&self, events: &mut Events) {
        for i in 0..self.slots.len() {
            self.edit(events, i, |jobs| jobs.reindex_deadlines());
        }
    }
    pub(super) fn capture(&self, events: &mut Events, domains: &mut super::domains::Domains<C>) {
        for i in 0..self.slots.len() {
            // Use the detached jobs' existing links. Preserve queue order
            // and release the bucket before growing the domain collection.
            let mut detached = self.edit(events, i, |jobs| {
                let mut head = None;
                let mut tail = &mut head;
                for job in jobs.extract_if(|job| domains.capture_wait(job)) {
                    tail = &mut tail.insert(job).next;
                }
                head
            });
            while let Some(mut job) = detached {
                detached = job.next.take();
                domains.hold(job);
            }
        }
    }
    pub(super) fn drain(&self, events: &mut Events, detached: &mut super::local::Lane<C>) {
        for i in 0..self.slots.len() {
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
        self.edit(events, pid as usize % self.slots.len(), |jobs| {
            update(jobs, pid, operation)
        });
    }
    #[cfg(test)]
    pub(super) fn ids(&self) -> Vec<u32> {
        let mut ids = Vec::new();
        for bucket in &self.slots {
            ids.extend(bucket.jobs.lock().keys().copied());
        }
        ids.sort_unstable();
        ids
    }
}
