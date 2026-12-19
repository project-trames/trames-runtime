// SPDX-License-Identifier: GPL-3.0-or-later
//! Original mapping membership, publication and retirement. A completion
//! pins only this journal, never a View or a worker's stack.
use alloc::{collections::VecDeque, sync::Arc};
use core::{
    any::Any,
    ops::Range,
    sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};
pub(crate) use trames_execution::memory::revocation::Actor;
use trames_shared::{
    prelude::*, state::Slot, IoSignal, IoSubscription, Readiness, ResourceWait,
};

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
        self.actors
            .iter()
            .any(|actor| Arc::strong_count(actor) > 1 && actor.load(Ordering::Acquire) < target)
    }
    fn oldest(&self) -> u64 {
        let mut oldest = u64::MAX;
        for actor in &self.actors {
            if Arc::strong_count(actor) > 1 {
                oldest = oldest.min(actor.load(Ordering::Acquire));
            }
        }
        oldest
    }
    fn since_array(&self, previous: u64, current: u64) -> Option<([Option<Range<u64>>; HISTORY], usize)> {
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
    members: AtomicUsize,
    has_published: AtomicBool,
    changes: Arc<Readiness>,
    #[cfg(not(target_os = "none"))]
    blocking: (parking_lot::Mutex<()>, parking_lot::Condvar),
}
impl Default for Domain {
    fn default() -> Self {
        Self {
            journal: Slot::default(),
            members: AtomicUsize::new(0),
            has_published: AtomicBool::new(false),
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
    pub(crate) fn covers(&self, users: &AtomicUsize) -> bool {
        // Registration counts the user first. Drop removes membership
        // first. An in-flight clone/drop can only cause a decline.
        self.0.members.load(Ordering::Acquire) == users.load(Ordering::Acquire)
    }
    pub(crate) fn unregister(&self, actor: &Actor) {
        let mut released: [Option<Owner>; 8] = [const { None }; 8];
        let mut released_len = 0usize;
        let mut more = false;
        let mut removed = None;
        self.0.journal.with(|j| {
            if let Some(pos) = j.actors.iter().position(|a| actor.ptr_eq(a)) {
                removed = Some(j.actors.swap_remove(pos));
                self.0.members.fetch_sub(1, Ordering::Release);
            }
            if !j.retired.is_empty() {
                let oldest = j.oldest();
                while j
                    .retired
                    .front()
                    .is_some_and(|(epoch, _)| *epoch <= oldest)
                {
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
        } else if released_len != 0 || self.0.has_published.load(Ordering::Acquire) {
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
                    self.0.members.fetch_add(1, Ordering::Release);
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
                    grown.extend(j.actors.drain(..));
                    core::mem::replace(&mut j.actors, grown)
                } else {
                    grown
                }
            });
            drop(old);
        }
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
                let next = epoch
                    .load(Ordering::Relaxed)
                    .checked_add(1)
                    .filter(|v| *v != u64::MAX)
                    .expect("mapping epochs exhausted");
                if j.changes.len() == HISTORY {
                    let _ = j.changes.pop_front();
                }
                j.changes.push_back((next, range.take().unwrap()));
                if let Some(owner) = batch.take() {
                    j.retired.push_back((next, owner));
                }
                self.0.has_published.store(true, Ordering::Release);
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
                        grown.extend(j.changes.drain(..));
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
                        grown.extend(j.retired.drain(..));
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
    pub(crate) fn reclaim(&self) {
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
                        self.0.members.fetch_sub(1, Ordering::Release);
                    } else {
                        i += 1;
                    }
                }
                if j.retired.is_empty() {
                    return;
                }
                let oldest = j.oldest();
                while j
                    .retired
                    .front()
                    .is_some_and(|(epoch, _)| *epoch <= oldest)
                {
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
