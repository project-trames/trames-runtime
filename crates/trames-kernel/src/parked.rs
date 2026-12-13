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
    deadlines: BTreeSet<(J::Time, u32)>,
    indexed: BTreeMap<u32, J::Time>,
    external: usize,
    device: usize,
    compiling: usize,
}
impl<J: Wait> Default for Parked<J> {
    fn default() -> Self {
        Self {
            jobs: BTreeMap::new(),
            deadlines: BTreeSet::new(),
            indexed: BTreeMap::new(),
            external: 0,
            device: 0,
            compiling: 0,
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
        let mut old = self.jobs.insert(id, job);
        if let Some(previous) = &mut old {
            self.withdraw(id, previous.registration());
        }
        if let Some(at) = deadline {
            self.deadlines.insert((at, id));
            self.indexed.insert(id, at);
        }
        self.external += usize::from(interest.external);
        self.device += usize::from(interest.device);
        self.compiling += usize::from(interest.compiling);
        old
    }
    fn withdraw(&mut self, id: u32, interest: &Interest) {
        if let Some(at) = self.indexed.remove(&id) {
            self.deadlines.remove(&(at, id));
        }
        self.external -= usize::from(interest.external);
        self.device -= usize::from(interest.device);
        self.compiling -= usize::from(interest.compiling);
    }
    pub fn remove(&mut self, id: &u32) -> Option<J> {
        let mut job = self.jobs.remove(id)?;
        self.withdraw(*id, job.registration());
        Some(job)
    }
    pub fn external(&self) -> bool {
        self.external != 0
    }
    pub fn device_pending(&self) -> bool {
        self.device != 0
    }
    pub fn compile_count(&self) -> usize {
        self.compiling
    }
    pub fn next_deadline(&self) -> Option<J::Time> {
        self.deadlines.first().map(|&(at, _)| at)
    }
    /// Only a change of clock projection requires visiting unrelated waiters.
    pub fn reindex_deadlines(&mut self) {
        self.deadlines.clear();
        self.indexed.clear();
        for (&id, job) in &self.jobs {
            if let Some(at) = job.deadline() {
                self.deadlines.insert((at, id));
                self.indexed.insert(id, at);
            }
        }
    }
    /// Recheck due records only. Keep the original job in the queue: delivering
    /// an earlier expiry can transfer its siblings to an address-space owner.
    pub fn expired(&mut self, now: J::Time) -> Vec<u32> {
        let mut due = Vec::new();
        while let Some(&(at, id)) = self.deadlines.first() {
            if at > now {
                break;
            }
            self.deadlines.pop_first();
            self.indexed.remove(&id);
            if let Some(current) = self.jobs[&id].deadline() {
                if current <= now {
                    due.push(id);
                } else {
                    self.deadlines.insert((current, id));
                    self.indexed.insert(id, current);
                }
            }
        }
        due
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
