// SPDX-License-Identifier: GPL-3.0-or-later
//! Thread group policy. The caller owns the group lock and delivers migration
//! completions and child notifications outside it.
use super::Task;
use crate::usage::{IoUsage, Usage};
use core::time::Duration;

use alloc::{
    collections::BTreeMap,
    sync::{Arc, Weak},
    vec::Vec,
};
use trames_execution::ExecutionInterrupt;

/// Read only local counters inside the existing membership transaction.
/// Implementations must not call an executor or take another group lock.
pub trait Accounting: Task {
    fn cpu_time(&self) -> Duration;
    fn io_usage(&self) -> IoUsage;
}

pub struct TaskGroup<T, W> {
    members: BTreeMap<u32, Member<T, W>>,
    retired: Usage,
    live: usize,
    killed: bool,
    stop: Option<(u32, bool)>,
    exit_status: Option<i32>,
    completed: bool,
}
impl<T, W> Default for TaskGroup<T, W> {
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
struct Member<T, W> {
    task: Weak<T>,
    running: bool,
    held: bool,
    interrupt: Option<Arc<dyn ExecutionInterrupt>>,
    retiring: bool,
    migrations: Vec<Weak<W>>,
}
impl<T, W> Member<T, W> {
    fn new(task: &Arc<T>) -> Self {
        Self {
            task: Arc::downgrade(task),
            running: false,
            held: false,
            interrupt: None,
            retiring: false,
            migrations: Vec::new(),
        }
    }
    fn interrupt(&self) {
        if let Some(i) = &self.interrupt {
            i.request_exit();
        }
    }
}
pub struct Departure<T, W> {
    pub task: Option<Arc<T>>,
    pub migrations: Vec<Weak<W>>,
}
pub struct Cleanup<W> {
    pub migrations: Vec<Weak<W>>,
    /// Emitted once, by the last original member to finish cleanup.
    pub status: Option<i32>,
}
pub struct Continuation {
    pub interrupted: Option<u32>,
    pub status: i32,
    pub code: i32,
}

impl<T: Accounting, W> TaskGroup<T, W> {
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
    fn depart(&mut self, m: Member<T, W>) -> Departure<T, W> {
        if !m.retiring {
            self.live -= 1;
        }
        let task = m.task.upgrade();
        if let Some(original) = &task {
            self.retired
                .include_thread(original.cpu_time(), original.io_usage());
        }
        Departure {
            task,
            migrations: m.migrations,
        }
    }
    /// A displaced leader can release its last projection after exec has
    /// assigned the same number to another thread. The number is only a hint.
    pub fn retire(&mut self, pid: u32, original: &T) -> Option<Departure<T, W>> {
        let same = |m: &Member<T, W>| core::ptr::eq(m.task.as_ptr(), original);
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
    pub fn register(&mut self, task: &Arc<T>, pid: u32) -> Option<Departure<T, W>> {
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
        let member = old
            .and_then(|id| self.members.remove(&id))
            .unwrap_or_else(|| {
                self.live += 1;
                Member::new(task)
            });
        let displaced = self.members.insert(pid, member)?;
        Some(self.depart(displaced))
    }
    pub fn enter(&mut self, task: &Arc<T>, pid: u32) {
        let m = self.members.entry(pid).or_insert_with(|| {
            self.live += 1;
            Member::new(task)
        });
        assert!(
            m.task.as_ptr() == Arc::as_ptr(task) && !m.running,
            "one executor per original task"
        );
        m.running = true;
    }
    // A numeric slot may now belong to a different task. Only search on
    // rekey or displacement; the normal path does a single map lookup.
    fn lease(&mut self, pid: u32, task: &Weak<T>) -> Option<&mut Member<T, W>> {
        match self.members.get_mut(&pid) {
            Some(m) if m.task.ptr_eq(task) => Some(m),
            _ => self.members.values_mut().find(|m| m.task.ptr_eq(task)),
        }
    }
    pub fn bind_interrupt(
        &mut self,
        pid: u32,
        task: &Weak<T>,
        interrupt: Arc<dyn ExecutionInterrupt>,
    ) -> bool {
        let Some(m) = self.lease(pid, task) else {
            return false;
        };
        m.interrupt = Some(interrupt);
        true
    }
    pub fn finish(&mut self, pid: u32, task: &Weak<T>, held: Option<bool>) -> Vec<Weak<W>> {
        let Some(m) = self.lease(pid, task) else {
            return Vec::new();
        };
        m.running = false;
        m.interrupt = None;
        if let Some(held) = held {
            m.held = held;
        }
        core::mem::take(&mut m.migrations)
    }
    pub fn hold(&mut self, pid: u32, held: bool) {
        if let Some(m) = self.members.get_mut(&pid) {
            m.held = held;
        }
    }
    pub fn migrate(&mut self, task: &Arc<T>, create: impl FnOnce() -> Arc<W>) -> Option<Arc<W>> {
        let m = self
            .members
            .values_mut()
            .find(|m| m.task.as_ptr() == Arc::as_ptr(task) && m.running)?;
        let wait = create();
        m.migrations.retain(|w| w.strong_count() != 0);
        m.migrations.push(Arc::downgrade(&wait));
        m.interrupt();
        Some(wait)
    }
    pub fn interrupt_member(&self, pid: u32) {
        if let Some(m) = self.members.get(&pid) {
            m.interrupt();
        }
    }
    pub fn interrupt_all(&self) {
        for m in self.members.values() {
            m.interrupt();
        }
    }
    pub fn quiescent(&self, pid: u32) -> bool {
        self.members.get(&pid).is_none_or(|m| !m.running && !m.held)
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
    pub fn finish_exit(&mut self, pid: u32, task: &Arc<T>) -> Option<Cleanup<W>> {
        let m = self.members.get(&pid)?;
        if !m.retiring || m.task.as_ptr() != Arc::as_ptr(task) {
            return None;
        }
        let removed = self.members.remove(&pid)?;
        self.retired
            .include_thread(task.cpu_time(), task.io_usage());
        let status = if self.members.is_empty() && !self.completed {
            self.completed = true;
            self.exit_status
        } else {
            None
        };
        Some(Cleanup {
            migrations: removed.migrations,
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
                if m.running || m.held || t.kill_pending() {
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
