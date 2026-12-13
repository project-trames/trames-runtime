// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared process identity. The graph serializes relationship changes.
//! Numeric PID reuse never transfers these fields to a new process.
use super::Identity;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

pub struct Process<R = ()> {
    id: AtomicU32,
    parent: AtomicU32,
    subreaper: AtomicBool,
    live: AtomicBool,
    exec_generation: AtomicU64,
    parent_changed: AtomicBool,
    status: AtomicU64,
    pub resources: R,
}
impl<R: Default> Default for Process<R> {
    fn default() -> Self {
        Self::new(0, R::default())
    }
}
impl<R> Process<R> {
    pub fn new(id: u32, resources: R) -> Self {
        Self {
            id: AtomicU32::new(id),
            parent: AtomicU32::new(0),
            subreaper: AtomicBool::new(false),
            live: AtomicBool::new(true),
            exec_generation: AtomicU64::new(0),
            parent_changed: AtomicBool::new(false),
            status: AtomicU64::new(0),
            resources,
        }
    }
    pub fn publish_id(&self, id: u32) {
        self.id.store(id, Ordering::Relaxed);
    }
    pub fn parent_changed(&self) -> bool {
        self.parent_changed.load(Ordering::Relaxed)
    }
    pub fn attach_parent(&self, parent: u32) {
        self.parent.store(parent, Ordering::Relaxed);
        self.parent_changed.store(false, Ordering::Relaxed);
    }
    pub fn retire(&self) {
        self.live.store(false, Ordering::Relaxed);
    }
    // Bit 32 distinguishes all i32 statuses, including zero, from "pending".
    // Acquire pairs with the original completion publication. Retirement and
    // status are independent while namespace victims finish.
    pub fn status(&self) -> Option<i32> {
        let word = self.status.load(Ordering::Acquire);
        (word != 0).then_some(word as i32)
    }
    pub fn publish_status(&self, status: i32) -> bool {
        let word = (1u64 << 32) | u64::from(status as u32);
        self.status
            .compare_exchange(0, word, Ordering::Release, Ordering::Relaxed)
            .is_ok()
    }
    pub fn execed(&self) -> bool {
        self.exec_generation() != 0
    }
    pub fn exec_generation(&self) -> u64 {
        self.exec_generation.load(Ordering::Relaxed)
    }
    pub fn mark_exec(&self) {
        self.exec_generation.fetch_add(1, Ordering::Relaxed);
    }
    pub fn parent(&self) -> u32 {
        self.parent.load(Ordering::Relaxed)
    }
    /// Birth/bootstrap only; an existing relationship moves through the graph.
    pub fn set_parent(&self, parent: u32) {
        self.parent.store(parent, Ordering::Relaxed);
        self.parent_changed.store(true, Ordering::Relaxed);
    }
    pub fn subreaper(&self) -> bool {
        self.subreaper.load(Ordering::Relaxed)
    }
    pub fn set_subreaper(&self, value: bool) {
        self.subreaper.store(value, Ordering::Relaxed);
    }
    pub fn live(&self) -> bool {
        self.live.load(Ordering::Relaxed)
    }
}
impl<R> Identity for Process<R> {
    fn id(&self) -> u32 {
        self.id.load(Ordering::Relaxed)
    }
    fn live(&self) -> bool {
        self.live()
    }
    fn subreaper(&self) -> bool {
        self.subreaper()
    }
    fn completed(&self) -> bool {
        self.status().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lifecycle::family::Graph;
    use alloc::{rc::Rc, sync::Arc};
    use core::cell::Cell;
    #[test]
    fn original_process_keeps_retirement_separate_from_first_status() {
        for status in [0, -1, i32::MIN, i32::MAX, 9, 123 << 8] {
            let process = Process::new(5, ());
            assert!(process.live());
            process.set_parent(1);
            assert!(process.parent_changed());
            process.attach_parent(3);
            assert_eq!(process.parent(), 3);
            assert!(!process.parent_changed());
            process.set_subreaper(true);
            process.mark_exec();
            process.mark_exec();
            assert!(process.execed() && process.subreaper());
            assert_eq!(process.exec_generation(), 2);
            process.retire();
            assert!(!process.live());
            assert_eq!(process.status(), None);
            assert!(process.publish_status(status));
            assert!(!process.publish_status(!status));
            assert_eq!(process.status(), Some(status));
        }
    }
    #[test]
    fn refresh_and_reuse_retire_resources_after_graph_transaction() {
        struct Resource(Rc<Cell<bool>>, Rc<Cell<u32>>);
        impl Drop for Resource {
            fn drop(&mut self) {
                assert!(!self.0.get(), "resource dropped inside graph transaction");
                self.1.set(self.1.get() + 1);
            }
        }
        let busy = Rc::new(Cell::new(false));
        let drops = Rc::new(Cell::new(0));
        let mut g = Graph::default();
        let old = Arc::new(Process::new(7, ()));
        let replacement = Arc::new(Process::new(7, ()));
        for (index, process) in [&old, &old, &replacement].into_iter().enumerate() {
            busy.set(true);
            let retired = g.bind(process, Resource(busy.clone(), drops.clone()));
            busy.set(false);
            drop(retired);
            assert_eq!(drops.get(), index as u32);
        }
        assert!(g.original(&old).is_none());
        assert!(g.original(&replacement).is_some());
        drop(g);
        assert_eq!(drops.get(), 3);
    }
}
