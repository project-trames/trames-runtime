// SPDX-License-Identifier: GPL-3.0-or-later
//! Thread group policy. The caller owns the group lock and delivers migration
//! completions and child notifications outside it.
mod control;
mod execution;
use super::Task;
use crate::usage::{IoUsage, Usage};
pub use control::{Targets, Termination};
use core::time::Duration;
pub use execution::{Binding, Execution, Migration, Release};

use alloc::{
    collections::BTreeMap,
    sync::{Arc, Weak},
};

/// Read only local counters inside the existing membership transaction.
/// Implementations must not call an executor or take another group lock.
pub trait Participant: Task {
    type Wait;
    type Interrupt: Clone;
    fn execution(&self) -> &Execution<Self::Wait, Self::Interrupt>;
    fn cpu_time(&self) -> Duration;
    fn io_usage(&self) -> IoUsage;
}

/// The group owns membership, stop state and final usage. Running state
/// belongs to the thread and remains valid through a nonleader exec.
pub struct TaskGroup<T> {
    members: BTreeMap<u32, Member<T>>,
    retired: Usage,
    live: usize,
    killed: bool,
    stop: Option<(u32, bool)>,
    exit_status: Option<i32>,
    completed: bool,
}
impl<T> Default for TaskGroup<T> {
    fn default() -> Self {
        Self {
            members: BTreeMap::new(),
            retired: Usage::default(),
            live: 0,
            killed: false,
            stop: None,
            exit_status: None,
            completed: false,
        }
    }
}
struct Member<T> {
    task: Weak<T>,
    retiring: bool,
}
pub struct Departure<T: Participant> {
    pub task: Option<Arc<T>>,
    pub release: Option<Release<T::Wait, T::Interrupt>>,
}
pub struct Cleanup<T: Participant> {
    pub release: Release<T::Wait, T::Interrupt>,
    /// Emitted once, by the last original member to finish cleanup.
    pub status: Option<i32>,
}
pub struct Continuation {
    pub interrupted: Option<u32>,
    pub status: i32,
    pub code: i32,
}

impl<T: Participant> TaskGroup<T> {
    pub fn live_members(&self) -> impl Iterator<Item = (u32, Arc<T>)> + '_ {
        self.members
            .iter()
            .filter_map(|(&id, m)| m.task.upgrade().filter(|t| t.live()).map(|t| (id, t)))
    }
    /// Include retiring members until cleanup transfers their accounting.
    pub fn originals(&self) -> impl Iterator<Item = Arc<T>> + '_ {
        self.members.values().filter_map(|m| m.task.upgrade())
    }
    /// Retiring threads continue contributing here until removal. Include
    /// both counters in one traversal when collecting a child for wait.
    pub fn usage(&self, peak_bytes: usize) -> Usage {
        let mut usage = Usage {
            peak_bytes,
            ..self.retired
        };
        for task in self.originals() {
            usage.include_thread(task.cpu_time(), task.io_usage());
        }
        usage
    }
    pub fn cpu_time(&self) -> Duration {
        self.originals().fold(self.retired.cpu, |sum, task| {
            sum.saturating_add(task.cpu_time())
        })
    }
    pub fn io_usage(&self) -> IoUsage {
        self.originals().fold(self.retired.io, |mut sum, task| {
            sum.include(task.io_usage());
            sum
        })
    }
    pub fn has_live_members(&self) -> bool {
        self.live != 0
    }
    fn depart(&mut self, m: Member<T>) -> Departure<T> {
        if !m.retiring {
            self.live -= 1;
        }
        let task = m.task.upgrade();
        if let Some(original) = &task {
            self.retired
                .include_thread(original.cpu_time(), original.io_usage());
        }
        let release = task.as_ref().map(|t| t.execution().detach());
        Departure { task, release }
    }
    /// A displaced leader can release its last projection after exec has
    /// assigned the same number to another thread. The number is only a hint.
    pub fn retire(&mut self, pid: u32, original: &T) -> Option<Departure<T>> {
        let same = |m: &Member<T>| core::ptr::eq(m.task.as_ptr(), original);
        let key = if self.members.get(&pid).is_some_and(same) {
            pid
        } else {
            self.members
                .iter()
                .find_map(|(&id, m)| same(m).then_some(id))?
        };
        let member = self.members.remove(&key)?;
        Some(self.depart(member))
    }
    /// Rekey the original member on nonleader exec, including its running
    /// lease and migration waits. Late projections cannot resurrect a task.
    pub fn register(&mut self, task: &Arc<T>, pid: u32) -> Option<Departure<T>> {
        if !task.live() {
            return None;
        }
        let identity = Arc::downgrade(task);
        if self
            .members
            .get(&pid)
            .is_some_and(|m| m.task.ptr_eq(&identity))
        {
            return None;
        }
        let old = self
            .members
            .iter()
            .find_map(|(&id, m)| m.task.ptr_eq(&identity).then_some(id));
        let member = if let Some(id) = old {
            self.members.remove(&id).unwrap()
        } else {
            if !task.execution().attach(self.killed, false) {
                return None;
            }
            self.live += 1;
            Member {
                task: identity,
                retiring: false,
            }
        };
        let displaced = self.members.insert(pid, member)?;
        Some(self.depart(displaced))
    }
    /// A stop projection can establish a new member but never displace one.
    pub fn hold(&mut self, pid: u32, task: &Arc<T>, held: bool) {
        if task.execution().hold(held) || !task.live() {
            return;
        }
        if let alloc::collections::btree_map::Entry::Vacant(slot) = self.members.entry(pid) {
            if task.execution().attach(self.killed, held) {
                slot.insert(Member {
                    task: Arc::downgrade(task),
                    retiring: false,
                });
                self.live += 1;
            }
        }
    }
    pub fn begin_exit(
        &mut self,
        pid: u32,
        task: &Arc<T>,
        status: i32,
        nonlast: bool,
        mark: impl FnOnce(),
    ) -> Option<bool> {
        let m = self.members.get_mut(&pid)?;
        if m.task.as_ptr() != Arc::as_ptr(task) || m.retiring || nonlast && self.live <= 1 {
            return None;
        }
        mark();
        m.retiring = true;
        self.live -= 1;
        if self.live == 0 {
            self.begin_group_exit(status);
        }
        Some(self.live == 0)
    }
    pub fn begin_group_exit(&mut self, status: i32) -> i32 {
        *self.exit_status.get_or_insert(status)
    }
    /// Only a successful cleanup can publish the final status.
    pub fn finish_exit(&mut self, pid: u32, task: &Arc<T>) -> Option<Cleanup<T>> {
        let m = self.members.get(&pid)?;
        if !m.retiring || m.task.as_ptr() != Arc::as_ptr(task) {
            return None;
        }
        self.members.remove(&pid)?;
        self.retired
            .include_thread(task.cpu_time(), task.io_usage());
        let status = if self.members.is_empty() && !self.completed {
            self.completed = true;
            self.exit_status
        } else {
            None
        };
        Some(Cleanup {
            release: task.execution().detach(),
            status,
        })
    }
    pub fn exit_status(&self) -> Option<i32> {
        self.completed.then_some(self.exit_status).flatten()
    }
    pub fn killed(&self) -> bool {
        self.killed
    }
    pub fn kill(&mut self) {
        self.killed = true;
        for task in self.originals() {
            task.execution().kill();
        }
    }
    pub fn stop(&self) -> Option<(u32, bool)> {
        self.stop
    }
    pub fn begin_stop(&mut self, signal: u32, take: impl FnOnce() -> bool) -> Option<bool> {
        if self.killed || !take() {
            return None;
        }
        let first = self.stop.is_none();
        self.stop.get_or_insert((signal, false));
        Some(first)
    }
    pub fn acknowledge(&mut self) -> Option<u32> {
        let (signal, announced) = self.stop?;
        if announced || self.killed {
            return None;
        }
        let mut live = false;
        for m in self.members.values() {
            if let Some(t) = m.task.upgrade().filter(|t| t.live()) {
                if !t.execution().quiescent() || t.kill_pending() {
                    return None;
                }
                live = true;
            }
        }
        if !live {
            return None;
        }
        self.stop = Some((signal, true));
        Some(signal)
    }
    /// An interrupted stop still reports CLD_STOPPED while wait records CONT.
    pub fn resume(&mut self) -> Option<Continuation> {
        let (signal, announced) = self.stop.take()?;
        Some(Continuation {
            interrupted: (!announced).then_some(signal),
            status: if announced { 18 } else { signal as i32 },
            code: if announced { 6 } else { 5 },
        })
    }
}
