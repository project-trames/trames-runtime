// SPDX-License-Identifier: GPL-3.0-or-later
//! A wait lives in one owner bucket together with its deadline index.
//! The owning task stores the registration snapshot. Interests may change
//! before removal, so withdrawal must never re-query the resource.
use alloc::{collections::BTreeMap, vec::Vec};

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

/// A slot belongs to a task from admission to retirement. Only the
/// execution right moves on park/wake. A PID routes the notification,
/// the original subscription still decides whether it matches.
struct Slot<J> {
    job: Option<J>,
    deadline: Option<usize>,
}
pub struct Parked<J: Wait> {
    slots: BTreeMap<u32, Slot<J>>,
    index: Index<J::Time>,
}
struct Index<T> {
    // Indexed min heap, one possible deadline per admitted task.
    // Neither publication nor withdrawal grows or shrinks its storage.
    deadlines: Vec<(T, u32)>,
    count: usize,
    external: usize,
    device: usize,
    compiling: usize,
}
impl<T> Index<T> {
    fn withdraw(&mut self, interest: &Interest) {
        self.count -= 1;
        self.external -= usize::from(interest.external);
        self.device -= usize::from(interest.device);
        self.compiling -= usize::from(interest.compiling);
    }
}
impl<J: Wait> Default for Parked<J> {
    fn default() -> Self {
        Self {
            slots: BTreeMap::new(),
            index: Index {
                deadlines: Vec::new(),
                count: 0,
                external: 0,
                device: 0,
                compiling: 0,
            },
        }
    }
}
impl<J: Wait> core::ops::Index<&u32> for Parked<J> {
    type Output = J;
    fn index(&self, id: &u32) -> &J {
        self.get(id).expect("parked task")
    }
}
impl<J: Wait> Parked<J> {
    pub fn register(&mut self, pid: u32) {
        let slots = self.slots.len() + 1;
        self.index
            .deadlines
            .reserve(slots - self.index.deadlines.len());
        assert!(self
            .slots
            .insert(
                pid,
                Slot {
                    job: None,
                    deadline: None
                }
            )
            .is_none());
    }
    pub fn retire(&mut self, pid: u32) {
        let slot = self.slots.remove(&pid).expect("registered task");
        assert!(slot.job.is_none() && slot.deadline.is_none());
    }
    pub fn len(&self) -> usize {
        self.index.count
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn get(&self, id: &u32) -> Option<&J> {
        self.slots.get(id)?.job.as_ref()
    }
    pub fn contains_key(&self, id: &u32) -> bool {
        self.get(id).is_some()
    }
    pub fn iter(&self) -> impl Iterator<Item = (&u32, &J)> {
        self.slots
            .iter()
            .filter_map(|(id, slot)| Some((id, slot.job.as_ref()?)))
    }
    pub fn values(&self) -> impl Iterator<Item = &J> {
        self.iter().map(|(_, job)| job)
    }
    pub fn keys(&self) -> impl Iterator<Item = &u32> {
        self.iter().map(|(id, _)| id)
    }
    pub fn directed(&self, id: u32, interest: Interest) -> bool {
        !interest.external
            && !interest.device
            && !interest.compiling
            && self.slots[&id].deadline.is_none()
    }
    pub fn insert_directed(&mut self, id: u32, mut job: J) -> Result<(), J> {
        let interest = job.interest();
        if interest.external || interest.device || interest.compiling || job.deadline().is_some() {
            return Err(job);
        }
        *job.registration() = interest;
        let slot = self.slots.get_mut(&id).expect("registered task");
        assert!(slot.job.is_none() && slot.deadline.is_none());
        slot.job = Some(job);
        self.index.count += 1;
        Ok(())
    }
    pub fn insert(&mut self, id: u32, mut job: J) -> Option<J> {
        let interest = job.interest();
        *job.registration() = interest;
        let deadline = job.deadline();
        let old = self.remove(&id);
        self.slots.get_mut(&id).expect("registered task").job = Some(job);
        if let Some(at) = deadline {
            self.arm(id, at);
        }
        self.index.count += 1;
        self.index.external += usize::from(interest.external);
        self.index.device += usize::from(interest.device);
        self.index.compiling += usize::from(interest.compiling);
        old
    }
    pub fn remove(&mut self, id: &u32) -> Option<J> {
        let slot = self.slots.get_mut(id)?;
        let mut job = slot.job.take()?;
        if let Some(i) = slot.deadline.take() {
            self.disarm(i);
        }
        self.index.withdraw(job.registration());
        Some(job)
    }
    fn arm(&mut self, id: u32, at: J::Time) {
        let heap = &mut self.index.deadlines;
        let i = heap.len();
        heap.push((at, id));
        self.repair(i);
    }
    fn disarm(&mut self, i: usize) {
        self.index.deadlines.swap_remove(i);
        if i < self.index.deadlines.len() {
            self.repair(i);
        }
    }
    fn repair(&mut self, mut i: usize) {
        let heap = &mut self.index.deadlines;
        let entry = heap[i];
        loop {
            let next = if i > 0 && heap[(i - 1) / 2] > entry {
                (i - 1) / 2
            } else {
                let left = 2 * i + 1;
                if left >= heap.len() {
                    break;
                }
                let smaller = if left + 1 < heap.len() && heap[left + 1] < heap[left] {
                    left + 1
                } else {
                    left
                };
                if heap[smaller] >= entry {
                    break;
                }
                smaller
            };
            heap[i] = heap[next];
            self.slots.get_mut(&heap[i].1).unwrap().deadline = Some(i);
            i = next;
        }
        heap[i] = entry;
        self.slots.get_mut(&entry.1).unwrap().deadline = Some(i);
    }
    pub fn transfer_if(&mut self, selected: impl Fn(&J) -> bool, mut receive: impl FnMut(J)) {
        if self.is_empty() {
            return;
        }
        for job in self.extract_if(selected) {
            receive(job);
        }
    }
    // Real pauses may move only part of a domain. Do not re-query
    // untouched providers, including timers whose expiry was already issued.
    fn extract_if<'a>(
        &'a mut self,
        mut take: impl FnMut(&J) -> bool + 'a,
    ) -> impl Iterator<Item = J> + 'a {
        use core::ops::Bound::{Excluded, Unbounded};
        let mut start = Unbounded;
        core::iter::from_fn(move || {
            let id = self
                .slots
                .range((start, Unbounded))
                .find_map(|(&id, slot)| take(slot.job.as_ref()?).then_some(id))?;
            start = Excluded(id);
            self.remove(&id)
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
    pub fn reindex_deadlines(&mut self) {
        self.index.deadlines.clear();
        for (&id, slot) in &mut self.slots {
            slot.deadline = slot.job.as_ref().and_then(Wait::deadline).map(|at| {
                let i = self.index.deadlines.len();
                self.index.deadlines.push((at, id));
                i
            });
        }
        // Sorting gives a valid heap with no additional allocation.
        self.index.deadlines.sort_unstable();
        for (i, &(_, id)) in self.index.deadlines.iter().enumerate() {
            self.slots.get_mut(&id).unwrap().deadline = Some(i);
        }
    }
    pub fn expired(&mut self, now: J::Time) -> Vec<u32> {
        core::iter::from_fn(|| self.due_id(now, || now)).collect()
    }
    pub fn pop_expired(&mut self, now: J::Time, clock: impl FnMut() -> J::Time) -> Option<J> {
        let id = self.due_id(now, clock)?;
        self.remove(&id)
    }
    fn due_id(&mut self, now: J::Time, mut clock: impl FnMut() -> J::Time) -> Option<u32> {
        while let Some(&(at, id)) = self.index.deadlines.first() {
            if at > now {
                break;
            }
            self.slots.get_mut(&id).unwrap().deadline = None;
            self.disarm(0);
            if let Some(current) = self[&id].deadline() {
                if current <= now || current <= clock() {
                    return Some(id);
                }
                self.arm(id, current);
            }
        }
        None
    }
    pub fn into_values(self) -> impl Iterator<Item = J> {
        self.slots.into_values().filter_map(|slot| slot.job)
    }
}
pub struct Drain<J>(alloc::collections::btree_map::IntoIter<u32, Slot<J>>);
impl<J> Iterator for Drain<J> {
    type Item = (u32, J);
    fn next(&mut self) -> Option<Self::Item> {
        self.0.find_map(|(id, slot)| Some((id, slot.job?)))
    }
}
impl<J: Wait> IntoIterator for Parked<J> {
    type Item = (u32, J);
    type IntoIter = Drain<J>;
    fn into_iter(self) -> Self::IntoIter {
        Drain(self.slots.into_iter())
    }
}

#[cfg(test)]
mod tests;
