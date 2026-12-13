// SPDX-License-Identifier: GPL-3.0-or-later
//! Real parent threads and deferred parent-death notifications.
use super::Task;
use alloc::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicU32, Ordering};

#[derive(Default)]
pub struct Parentage {
    tid: AtomicU32,
    thread: AtomicU32,
    signal: AtomicU32,
}
impl Parentage {
    /// Ordinary capture skips the relationship lock after birth/exec.
    pub fn published_as(&self, tid: u32) -> bool {
        self.tid.load(Ordering::Relaxed) == tid
    }

    pub fn parent_thread(&self) -> u32 {
        self.thread.load(Ordering::Relaxed)
    }
    pub fn set_parent_thread(&self, tid: u32) {
        self.thread.store(tid, Ordering::Relaxed);
    }
    pub fn death_signal(&self) -> u32 {
        self.signal.load(Ordering::Relaxed)
    }
    pub fn set_death_signal(&self, signal: u32) {
        self.signal.store(signal, Ordering::Relaxed);
    }
}

/// The weak task reference keeps its allocation distinct even after a
/// numeric TID has been reused. An exec successor can inherit children
/// before its own TID has changed.
pub struct Relationships<T> {
    tasks: BTreeMap<usize, Node<T>>,
    tids: BTreeMap<u32, usize>,
}
impl<T> Default for Relationships<T> {
    fn default() -> Self {
        Self {
            tasks: BTreeMap::new(),
            tids: BTreeMap::new(),
        }
    }
}

pub struct Retirement<T, N> {
    pub deaths: Vec<(Arc<T>, u32)>,
    pub wait_notice: Option<N>,
}

struct Node<T> {
    original: Weak<T>,
    parentage: Arc<Parentage>,
    tid: u32,
    parent: Option<usize>,
    children: BTreeSet<usize>,
}
fn key<T>(task: &Arc<T>) -> usize {
    Arc::as_ptr(task) as usize
}
impl<T: Task> Relationships<T> {
    fn link(&mut self, child: usize, parent: Option<usize>, tid: u32) {
        let previous = self.tasks.get(&child).and_then(|t| t.parent);
        if previous != parent {
            if let Some(old) = previous.and_then(|p| self.tasks.get_mut(&p)) {
                old.children.remove(&child);
            }
            if let Some(new) = parent.and_then(|p| self.tasks.get_mut(&p)) {
                new.children.insert(child);
            }
        }
        if let Some(task) = self.tasks.get_mut(&child) {
            task.parent = parent;
            task.parentage.set_parent_thread(tid);
        }
    }
    pub fn original(&self, tid: u32) -> Option<Arc<T>> {
        self.tasks.get(self.tids.get(&tid)?)?.original.upgrade()
    }
    /// Compare original process leaders under the same graph lock as reparent
    /// and nonleader exec. A recycled numeric PID never becomes an ancestor.
    pub fn descendant(&self, child: &T, ancestor: &T) -> bool {
        if [child, ancestor]
            .into_iter()
            .any(|task| self.tids.get(&task.tid()) != Some(&(core::ptr::from_ref(task) as usize)))
        {
            return false;
        }
        let mut at = self.tids.get(&child.tgid()).copied();
        let wanted = self.tids.get(&ancestor.tgid()).copied();
        if wanted.is_none() || !ancestor.live() || !child.live() {
            return false;
        }
        for _ in 0..self.tasks.len() {
            let Some(id) = at else { break };
            if Some(id) == wanted {
                return true;
            }
            let Some(parent) = self
                .tasks
                .get(&id)
                .and_then(|t| t.parent)
                .and_then(|p| self.tasks.get(&p))
                .and_then(|p| p.original.upgrade())
            else {
                break;
            };
            at = self.tids.get(&parent.tgid()).copied();
        }
        false
    }
    /// Resolve CLONE_PARENT/CLONE_THREAD under the same transaction as
    /// reparenting. Transfer zombies in the wait queue before changing the
    /// shared Parentage records of children still in the live graph.
    pub fn publish<N>(
        &mut self,
        task: &Arc<T>,
        tid: u32,
        parentage: &Arc<Parentage>,
        inherit: Option<&Parentage>,
        transfer: impl FnOnce(u32, u32) -> Option<N>,
    ) -> Option<N> {
        let id = key(task);
        let mut wait_notice = None;
        if let Some(old) = self.tasks.get(&id).map(|t| t.tid).filter(|&old| old != tid) {
            if self.tids.get(&old) == Some(&id) {
                self.tids.remove(&old);
            }
            wait_notice = transfer(old, tid);
            let children = &self.tasks[&id].children;
            for child in children {
                self.tasks[child].parentage.set_parent_thread(tid);
            }
        }
        self.tids.insert(tid, id);
        self.tasks
            .entry(id)
            .or_insert_with(|| Node {
                original: Arc::downgrade(task),
                parentage: parentage.clone(),
                tid,
                parent: None,
                children: BTreeSet::new(),
            })
            .tid = tid;
        let parent_tid = inherit.unwrap_or(parentage).parent_thread();
        let parent = self.tids.get(&parent_tid).copied().filter(|&p| p != id);
        self.link(id, parent, parent_tid);
        parentage.tid.store(tid, Ordering::Relaxed);
        wait_notice
    }
    pub fn reparent(&mut self, child: &Arc<T>, parent_tid: u32) {
        let id = key(child);
        let parent = self.tids.get(&parent_tid).copied().filter(|&p| p != id);
        self.link(id, parent, parent_tid);
    }
    /// A wait queue can still contain zombies after all live children
    /// departed. Select a successor lazily, including for that case.
    pub fn retire<N>(
        &mut self,
        task: &Arc<T>,
        choose: impl FnOnce() -> Option<(u32, Arc<T>)>,
        transfer: Option<impl FnOnce(u32, u32) -> Option<N>>,
    ) -> Retirement<T, N> {
        let mut result = Retirement {
            deaths: Vec::new(),
            wait_notice: None,
        };
        let id = key(task);
        let Some(removed) = self.tasks.remove(&id) else {
            return result;
        };
        if self.tids.get(&removed.tid) == Some(&id) {
            self.tids.remove(&removed.tid);
        }
        if let Some(parent) = removed.parent.and_then(|p| self.tasks.get_mut(&p)) {
            parent.children.remove(&id);
        }
        if removed.children.is_empty() && transfer.is_none() {
            return result;
        }
        let (next_tid, next) = choose()
            .filter(|(_, task)| self.tasks.contains_key(&key(task)) && task.live())
            .map_or((0, None), |(tid, task)| (tid, Some(key(&task))));
        if next_tid != 0 && next_tid != removed.tid {
            result.wait_notice = transfer.and_then(|move_waits| move_waits(removed.tid, next_tid));
        }
        for child in removed.children {
            self.link(child, next, next_tid);
            if let Some(child) = self.tasks.get(&child) {
                let signal = child.parentage.death_signal();
                if signal != 0 {
                    if let Some(target) = child.original.upgrade().filter(|t| t.live()) {
                        result.deaths.push((target, signal));
                    }
                }
            }
        }
        result
    }
}
