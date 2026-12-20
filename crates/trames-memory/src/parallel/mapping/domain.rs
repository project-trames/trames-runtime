// SPDX-License-Identifier: GPL-3.0-or-later
//! Original mapping membership, publication and retirement. A completion
//! pins only this journal, never a View or a worker's stack.
use alloc::{collections::VecDeque, sync::Arc};
#[cfg(test)]
use core::sync::atomic::AtomicUsize;
use core::{
    any::Any,
    ops::Range,
    sync::atomic::{AtomicU64, Ordering},
};
pub(crate) use trames_execution::memory::revocation::Actor;
use trames_shared::{prelude::*, state::Slot, IoSignal, IoSubscription, Readiness, ResourceWait};

const HISTORY: usize = 8;

pub(crate) type Owner = Arc<dyn Any + Send + Sync>;

#[derive(Default)]
struct Journal {
    actors: Vec<Arc<AtomicU64>>,
    changes: VecDeque<(u64, Range<u64>)>,
    retired: VecDeque<(u64, Owner)>,
}

impl Journal {
    fn pending(&self, target: u64) -> bool {
        self.actors.iter().any(|actor| {
            Arc::strong_count(actor) > 1 && Actor::observed_epoch(actor, target) < target
        })
    }
    fn oldest(&self) -> u64 {
        let target = self.retired.back().expect("pending retirements").0;
        let mut oldest = u64::MAX;
        for actor in &self.actors {
            if Arc::strong_count(actor) > 1 {
                oldest = oldest.min(Actor::observed_epoch(actor, target));
            }
        }
        oldest
    }
    fn since_array(
        &self,
        previous: u64,
        current: u64,
    ) -> Option<([Option<Range<u64>>; HISTORY], usize)> {
        let mut expected = previous.checked_add(1)?;
        let mut out: [Option<Range<u64>>; HISTORY] = [const { None }; HISTORY];
        let mut len = 0usize;
        for (epoch, range) in &self.changes {
            if *epoch < expected {
                continue;
            }
            if *epoch > current {
                break;
            }
            if *epoch != expected {
                return None;
            }
            out[len] = Some(range.clone());
            len += 1;
            expected = expected.checked_add(1)?;
        }
        (expected == current.checked_add(1)?).then_some((out, len))
    }
}

struct Domain {
    journal: Slot<Journal>,
    #[cfg(test)]
    reclaims: AtomicUsize,
    changes: Arc<Readiness>,
    #[cfg(not(target_os = "none"))]
    blocking: (parking_lot::Mutex<()>, parking_lot::Condvar),
}
impl Default for Domain {
    fn default() -> Self {
        Self {
            journal: Slot::default(),
            #[cfg(test)]
            reclaims: AtomicUsize::new(0),
            changes: Arc::default(),
            #[cfg(not(target_os = "none"))]
            blocking: Default::default(),
        }
    }
}
#[derive(Default)]
pub(crate) struct Publication(Arc<Domain>);
struct Completion {
    domain: Arc<Domain>,
    target: u64,
}
impl ResourceWait for Completion {
    fn ready(&self) -> bool {
        !self.domain.journal.with(|j| j.pending(self.target))
    }
    fn subscribe(&self, signal: &Arc<IoSignal>) -> Vec<IoSubscription> {
        vec![self.domain.changes.subscribe(signal)]
    }
}

impl Publication {
    pub(crate) fn activate(&self, actor: &Actor, epoch: &AtomicU64) {
        if actor.parked() {
            // The actor remains idle until this read validates. A retry can
            // only move it forward, before it acquires any new capability.
            actor.acknowledge(epoch.load(Ordering::Acquire));
        }
    }
    pub(crate) fn unregister(&self, actor: &Actor) {
        let mut released: [Option<Owner>; 8] = [const { None }; 8];
        let mut released_len = 0usize;
        let mut more = false;
        let mut removed = None;
        let mut outstanding = false;
        self.0.journal.with(|j| {
            if let Some(pos) = j.actors.iter().position(|a| actor.ptr_eq(a)) {
                outstanding = j
                    .changes
                    .back()
                    .is_some_and(|(last, _)| actor.epoch() < *last);
                removed = Some(j.actors.swap_remove(pos));
            }
            if !j.retired.is_empty() {
                let oldest = j.oldest();
                while j.retired.front().is_some_and(|(epoch, _)| *epoch <= oldest) {
                    if released_len == released.len() {
                        more = true;
                        break;
                    }
                    released[released_len] = Some(j.retired.pop_front().unwrap().1);
                    released_len += 1;
                }
            }
        });
        drop(removed);
        for slot in &mut released[..released_len] {
            drop(slot.take());
        }
        if more {
            self.reclaim();
        } else if released_len != 0 || outstanding {
            self.notify();
        }
    }
    pub(crate) fn register(&self, epoch: &AtomicU64) -> Actor {
        let actor = Actor::new(0);
        let mut shared = Some(actor.shared());
        loop {
            let need_cap = self.0.journal.with(|j| {
                if j.actors.len() < j.actors.capacity() {
                    actor.acknowledge(epoch.load(Ordering::Acquire));
                    j.actors.push(shared.take().unwrap());
                    None
                } else {
                    Some((j.actors.capacity() * 2).max(16))
                }
            });
            let Some(cap) = need_cap else {
                return actor;
            };
            let mut grown = Vec::with_capacity(cap);
            let old = self.0.journal.with(|j| {
                if j.actors.capacity() < cap {
                    grown.append(&mut j.actors);
                    core::mem::replace(&mut j.actors, grown)
                } else {
                    grown
                }
            });
            drop(old);
        }
    }
    /// No software reader can race this check and then admit old spare
    /// rows: registration uses the same guard and loads the published epoch.
    /// The caller holds the mm writer and retires frames after hardware ack.
    pub(crate) fn advance_unobserved(&self, epoch: &AtomicU64) -> bool {
        self.0.journal.with(|j| {
            if !j.actors.is_empty() {
                return false;
            }
            epoch.store(Self::next(epoch), Ordering::Release);
            true
        })
    }
    fn next(epoch: &AtomicU64) -> u64 {
        epoch
            .load(Ordering::Relaxed)
            .checked_add(1)
            .filter(|v| *v != u64::MAX)
            .expect("mapping epochs exhausted")
    }
    #[cfg(test)]
    pub(crate) fn software_work(&self) -> (usize, usize, usize) {
        self.0
            .journal
            .with(|j| (j.actors.len(), j.changes.len(), j.retired.len()))
    }
    pub(crate) fn publish(&self, epoch: &AtomicU64, range: Range<u64>, owners: Vec<Owner>) -> u64 {
        // A whole revoked VMA may own many frames. Retaining one batch per edit
        // keeps retirement queues bounded and O(1) to move outside the gate.
        let mut batch = (!owners.is_empty()).then(|| Arc::new(owners) as Owner);
        let mut range = Some(range);
        loop {
            let need = self.0.journal.with(|j| {
                if j.changes.capacity() < HISTORY {
                    return Some((true, HISTORY));
                }
                if batch.is_some() && j.retired.len() == j.retired.capacity() {
                    return Some((false, (j.retired.capacity() * 2).max(16)));
                }
                let next = Self::next(epoch);
                if j.changes.len() == HISTORY {
                    let _ = j.changes.pop_front();
                }
                j.changes.push_back((next, range.take().unwrap()));
                if let Some(owner) = batch.take() {
                    j.retired.push_back((next, owner));
                }
                epoch.store(next, Ordering::Release);
                None
            });
            let Some((for_changes, cap)) = need else {
                return epoch.load(Ordering::Relaxed);
            };
            if for_changes {
                let mut grown = VecDeque::with_capacity(cap);
                let old = self.0.journal.with(|j| {
                    if j.changes.capacity() < cap {
                        grown.append(&mut j.changes);
                        core::mem::replace(&mut j.changes, grown)
                    } else {
                        grown
                    }
                });
                drop(old);
            } else {
                let mut grown = VecDeque::with_capacity(cap);
                let old = self.0.journal.with(|j| {
                    if j.retired.capacity() < cap {
                        grown.append(&mut j.retired);
                        core::mem::replace(&mut j.retired, grown)
                    } else {
                        grown
                    }
                });
                drop(old);
            }
        }
    }
    pub(crate) fn since(&self, previous: u64, current: u64) -> Option<Vec<Range<u64>>> {
        let (items, len) = self.0.journal.with(|j| j.since_array(previous, current))?;
        let mut out = Vec::with_capacity(len);
        for item in items.into_iter().take(len) {
            out.push(item.unwrap());
        }
        Some(out)
    }
    pub(crate) fn park(&self, actor: &Actor, epoch: &AtomicU64) {
        if !actor.parked() && actor.park_before(epoch) {
            self.reclaim();
        }
    }
    #[cfg(test)]
    pub(crate) fn reclaims(&self) -> usize {
        self.0.reclaims.load(Ordering::Relaxed)
    }
    pub(crate) fn reclaim(&self) {
        #[cfg(test)]
        self.0.reclaims.fetch_add(1, Ordering::Relaxed);
        loop {
            let mut released: [Option<Owner>; 8] = [const { None }; 8];
            let mut len = 0usize;
            let mut dead: [Option<Arc<AtomicU64>>; 8] = [const { None }; 8];
            let mut dead_len = 0usize;
            let mut more = false;
            self.0.journal.with(|j| {
                let mut i = 0;
                while i < j.actors.len() {
                    if Arc::strong_count(&j.actors[i]) == 1 {
                        if dead_len == dead.len() {
                            more = true;
                            break;
                        }
                        dead[dead_len] = Some(j.actors.swap_remove(i));
                        dead_len += 1;
                    } else {
                        i += 1;
                    }
                }
                if j.retired.is_empty() {
                    return;
                }
                let oldest = j.oldest();
                while j.retired.front().is_some_and(|(epoch, _)| *epoch <= oldest) {
                    if len == released.len() {
                        more = true;
                        break;
                    }
                    released[len] = Some(j.retired.pop_front().unwrap().1);
                    len += 1;
                }
            });
            for slot in &mut dead[..dead_len] {
                drop(slot.take());
            }
            for slot in &mut released[..len] {
                drop(slot.take());
            }
            if !more {
                break;
            }
        }
        self.notify();
    }
    fn notify(&self) {
        #[cfg(not(target_os = "none"))]
        {
            let (gate, changed) = &self.0.blocking;
            let _guard = gate.lock();
            changed.notify_all();
        }
        self.0.changes.notify_atomic();
    }
    pub(crate) fn completion(&self, target: u64) -> Option<Arc<dyn ResourceWait>> {
        self.0.journal.with(|j| j.pending(target)).then(|| {
            Arc::new(Completion {
                domain: self.0.clone(),
                target,
            }) as Arc<dyn ResourceWait>
        })
    }
    #[cfg(not(target_os = "none"))]
    pub(crate) fn wait(&self, target: u64) {
        if !self.0.journal.with(|j| j.pending(target)) {
            return;
        }
        let (gate, changed) = &self.0.blocking;
        let mut guard = gate.lock();
        while self.0.journal.with(|j| j.pending(target)) {
            changed.wait(&mut guard);
        }
    }
}
