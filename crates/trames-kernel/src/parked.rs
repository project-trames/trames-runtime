// SPDX-License-Identifier: GPL-3.0-or-later
//! Blocked actors and their deadline projections share one scheduler guard.
//! The owning task stores the registration snapshot. Interests may change
//! before removal, so withdrawal must never re-query the resource.
use alloc::{
    collections::{BTreeMap, BTreeSet},
    vec::Vec,
};

#[derive(Clone, Copy, Default)]
pub struct Interest {
    pub external: bool,
    pub device: bool,
    pub compiling: bool,
}

/// An index deadline can end a syscall, release a scheduling delay, or
/// request another check of an accepted resource. Only the first may publish
/// a syscall result. Rechecks keep the exact operation and its subscriptions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Expiry {
    Complete,
    Retry,
    Recheck,
}

impl Expiry {
    pub fn apply<W, R>(self, slot: &mut Option<W>, finish: impl FnOnce(W) -> R) -> Option<R> {
        match self {
            Self::Complete => slot.take().map(finish),
            Self::Retry => {
                *slot = None;
                None
            }
            Self::Recheck => None,
        }
    }
}

/// Queue-visible hints for an already subscribed resource. The executing
/// task samples the provider before entering the scheduler. The queue reads
/// only these values and a latched wake. Neither a wake nor a deadline
/// retires the original operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Review<T> {
    Ready,
    Pending(Option<T>),
}
impl<T: Copy> Review<T> {
    pub fn sample(ready: impl FnOnce() -> bool, deadline: impl FnOnce() -> Option<T>) -> Self {
        if ready() {
            Self::Ready
        } else {
            Self::Pending(deadline())
        }
    }
    pub fn deadline(&self) -> Option<T> {
        match *self {
            Self::Ready => None,
            Self::Pending(at) => at,
        }
    }
    pub fn runnable(&self, notified: impl FnOnce() -> bool) -> bool {
        matches!(self, Self::Ready) || notified()
    }
}

pub trait Wait {
    type Time: Copy + Ord;
    fn deadline(&self) -> Option<Self::Time>;
    fn interest(&self) -> Interest;
    fn registration(&mut self) -> &mut Interest;
}

/// The task number locates a record. The caller must still verify an
/// asynchronous notification against its original subscription before remove.
pub struct Parked<J: Wait> {
    jobs: BTreeMap<u32, J>,
    index: Index<J::Time>,
}
struct Index<T> {
    deadlines: BTreeSet<(T, u32)>,
    indexed: BTreeMap<u32, T>,
    external: usize,
    device: usize,
    compiling: usize,
}
impl<T: Ord> Index<T> {
    fn withdraw(&mut self, id: u32, interest: &Interest) {
        if let Some(at) = self.indexed.remove(&id) {
            self.deadlines.remove(&(at, id));
        }
        self.external -= usize::from(interest.external);
        self.device -= usize::from(interest.device);
        self.compiling -= usize::from(interest.compiling);
    }
}
impl<J: Wait> Default for Parked<J> {
    fn default() -> Self {
        Self {
            jobs: BTreeMap::new(),
            index: Index {
                deadlines: BTreeSet::new(),
                indexed: BTreeMap::new(),
                external: 0,
                device: 0,
                compiling: 0,
            },
        }
    }
}
impl<J: Wait> core::ops::Deref for Parked<J> {
    type Target = BTreeMap<u32, J>;
    fn deref(&self) -> &Self::Target {
        &self.jobs
    }
}
impl<J: Wait> Parked<J> {
    pub fn insert(&mut self, id: u32, mut job: J) -> Option<J> {
        let interest = job.interest();
        *job.registration() = interest;
        let deadline = job.deadline();
        self.install(id, job, interest, deadline)
    }
    fn install(
        &mut self,
        id: u32,
        job: J,
        interest: Interest,
        deadline: Option<J::Time>,
    ) -> Option<J> {
        let mut old = self.jobs.insert(id, job);
        if let Some(previous) = &mut old {
            self.index.withdraw(id, previous.registration());
        }
        if let Some(at) = deadline {
            self.index.deadlines.insert((at, id));
            self.index.indexed.insert(id, at);
        }
        self.index.external += usize::from(interest.external);
        self.index.device += usize::from(interest.device);
        self.index.compiling += usize::from(interest.compiling);
        old
    }
    pub fn remove(&mut self, id: &u32) -> Option<J> {
        let mut job = self.jobs.remove(id)?;
        self.index.withdraw(*id, job.registration());
        Some(job)
    }
    /// The domain predicate must stay stable under the scheduler guard.
    /// A sparse pause leaves unrelated nodes untouched. If fewer than one
    /// third survive, bulk drain instead of deleting almost every time key.
    /// Copy retained snapshots verbatim: querying a provider here could
    /// rearm an expiry already handed to the scheduler.
    pub fn transfer_if(&mut self, selected: impl Fn(&J) -> bool, mut receive: impl FnMut(J)) {
        if self.jobs.is_empty() {
            return;
        }
        let limit = self.jobs.len().div_ceil(3);
        let survivors = self
            .jobs
            .values()
            .filter(|job| !selected(job))
            .take(limit)
            .count();
        if survivors == 0 {
            for job in core::mem::take(self).into_values() {
                receive(job);
            }
        } else if survivors < limit {
            let old = core::mem::take(self);
            for (id, mut job) in old.jobs {
                if selected(&job) {
                    receive(job);
                } else {
                    let interest = *job.registration();
                    let deadline = old.index.indexed.get(&id).copied();
                    self.install(id, job, interest, deadline);
                }
            }
        } else {
            for job in self.extract_if(selected) {
                receive(job);
            }
        }
    }
    /// Withdraw only selected records. Stopping early leaves unvisited
    /// entries fully registered, with no new calls to resource providers.
    fn extract_if<'a>(
        &'a mut self,
        mut take: impl FnMut(&J) -> bool + 'a,
    ) -> impl Iterator<Item = J> + 'a {
        let index = &mut self.index;
        self.jobs
            .extract_if(.., move |_, job| take(job))
            .map(move |(id, mut job)| {
                index.withdraw(id, job.registration());
                job
            })
    }
    pub fn external(&self) -> bool {
        self.index.external != 0
    }
    pub fn device_pending(&self) -> bool {
        self.index.device != 0
    }
    pub fn compile_count(&self) -> usize {
        self.index.compiling
    }
    pub fn next_deadline(&self) -> Option<J::Time> {
        self.index.deadlines.first().map(|&(at, _)| at)
    }
    /// Only a change of clock projection requires visiting unrelated waiters.
    pub fn reindex_deadlines(&mut self) {
        self.index.deadlines.clear();
        self.index.indexed.clear();
        for (&id, job) in &self.jobs {
            if let Some(at) = job.deadline() {
                self.index.deadlines.insert((at, id));
                self.index.indexed.insert(id, at);
            }
        }
    }
    /// Recheck due records only. Keep the original job in the queue: delivering
    /// an earlier expiry can transfer its siblings to an address-space owner.
    pub fn expired(&mut self, now: J::Time) -> Vec<u32> {
        core::iter::from_fn(|| self.due_id(now, || now)).collect()
    }

    /// Keep the scan bounded by the initial cutoff. A resource that just
    /// became ready may return the time of the query itself. If its new
    /// deadline advanced, sample time after the query before rearming it.
    pub fn pop_expired(&mut self, now: J::Time, clock: impl FnMut() -> J::Time) -> Option<J> {
        let id = self.due_id(now, clock)?;
        self.remove(&id)
    }

    fn due_id(&mut self, now: J::Time, mut clock: impl FnMut() -> J::Time) -> Option<u32> {
        while let Some(&(at, id)) = self.index.deadlines.first() {
            if at > now {
                break;
            }
            self.index.deadlines.pop_first();
            self.index.indexed.remove(&id);
            if let Some(current) = self.jobs[&id].deadline() {
                if current <= now || current <= clock() {
                    return Some(id);
                } else {
                    self.index.deadlines.insert((current, id));
                    self.index.indexed.insert(id, current);
                }
            }
        }
        None
    }
    pub fn into_values(self) -> alloc::collections::btree_map::IntoValues<u32, J> {
        self.jobs.into_values()
    }
}
impl<J: Wait> IntoIterator for Parked<J> {
    type Item = (u32, J);
    type IntoIter = alloc::collections::btree_map::IntoIter<u32, J>;
    fn into_iter(self) -> Self::IntoIter {
        self.jobs.into_iter()
    }
}

#[cfg(test)]
mod tests;
