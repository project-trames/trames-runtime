// SPDX-License-Identifier: GPL-3.0-or-later
//! Original parent-thread relationships. Structural changes lock this graph;
//! PR_SET/GET_PDEATHSIG operate on the actual task's scalar state.
pub use crate::lifecycle::parents::Parentage;
use crate::lifecycle::{parents::Relationships, Task};
use crate::signal::{Info, IoTask};
use alloc::sync::Arc;
#[cfg(test)]
use trames_shared::prelude::*;
use trames_shared::sync::ControlMutex as Mutex;

impl Task for IoTask {
    fn tid(&self) -> u32 {
        self.tid()
    }
    fn tgid(&self) -> u32 {
        self.tgid()
    }
    fn live(&self) -> bool {
        self.live()
    }
    fn kill_pending(&self) -> bool {
        self.pending_bits() & (1 << 8) != 0
    }
}

// Parent graph -> thread group / child directory. Transfer only the
// bookkeeping here. Notify observers after releasing the graph.
#[derive(Default)]
pub struct Parents(Mutex<Relationships<IoTask>>);
impl Parents {
    pub(crate) fn original(&self, tid: u32) -> Option<Arc<IoTask>> {
        self.0.lock().unwrap().original(tid)
    }
    pub(crate) fn descendant(&self, child: &IoTask, ancestor: &IoTask) -> bool {
        self.0.lock().unwrap().descendant(child, ancestor)
    }
    pub fn publish(&self, task: &Arc<IoTask>, tid: u32, parentage: &Arc<Parentage>) {
        self.publish_from(task, tid, parentage, None);
    }
    /// CLONE_PARENT and CLONE_THREAD take the caller's real parent under the
    /// same graph lock as thread retirement and exec rekeying.
    pub fn publish_from(
        &self,
        task: &Arc<IoTask>,
        tid: u32,
        parentage: &Arc<Parentage>,
        inherit: Option<&Parentage>,
    ) {
        task.bind_parentage(parentage);
        if parentage.published_as(tid) {
            return;
        }
        let notice = self
            .0
            .lock()
            .unwrap()
            .publish(task, tid, parentage, inherit, |old, new| {
                task.lifecycle()
                    .wait_children()
                    .and_then(|c| c.transfer_owner(old, new))
            });
        if let Some(n) = notice {
            n.notify();
        }
    }
    pub fn reparent(&self, child: &Arc<IoTask>, parent_tid: u32) {
        self.0.lock().unwrap().reparent(child, parent_tid);
    }
    /// Successor retains the original thread, including exec's future TID.
    /// Notifications run after the relationship transaction has completed.
    pub fn retire(&self, task: &Arc<IoTask>, successor: Option<(u32, &Arc<IoTask>)>, info: Info) {
        self.retire_with(
            task,
            || successor.map(|(tid, task)| (tid, task.clone())),
            info,
        );
    }
    pub fn retire_with(
        &self,
        task: &Arc<IoTask>,
        choose: impl FnOnce() -> Option<(u32, Arc<IoTask>)>,
        info: Info,
    ) {
        task.release_tracees();
        let changes = {
            let mut graph = self.0.lock().unwrap();
            let waits = task.lifecycle().wait_children();
            graph.retire(
                task,
                choose,
                waits.map(|children| move |old, new| children.transfer_owner(old, new)),
            )
        };
        if let Some(n) = changes.wait_notice {
            n.notify();
        }
        for (target, signal) in changes.deaths {
            target.lifecycle_signal(signal, info);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn task(parents: &Parents, tid: u32, parent: u32) -> (Arc<IoTask>, Arc<Parentage>) {
        let task = Arc::new(IoTask::default());
        let state = Arc::new(Parentage::default());
        state.set_parent_thread(parent);
        parents.publish(&task, tid, &state);
        (task, state)
    }
    fn info(sender: u32) -> Info {
        Info {
            sender,
            uid: 1000,
            ..Default::default()
        }
    }
    #[test]
    fn source_retirement_notifies_original_children_and_retargets_to_original_survivor() {
        let parents = Arc::new(Parents::default());
        let (first, _) = task(&parents, 10, 0);
        let (survivor, _) = task(&parents, 11, 0);
        let (child, child_state) = task(&parents, 30, 10);
        child_state.set_death_signal(35);
        let saved = child_state.clone();
        let source = parents.clone();
        let original = first.clone();
        let next = survivor.clone();
        std::thread::spawn(move || source.retire(&original, Some((11, &next)), info(10)))
            .join()
            .unwrap();
        assert_eq!(saved.parent_thread(), 11);
        assert_eq!(child.process().take(35).unwrap().sender, 10);
        parents.retire(&first, None, info(10));
        assert!(child.process().take(35).is_none());
        parents.retire(&survivor, None, info(11));
        assert_eq!(saved.parent_thread(), 0);
        assert_eq!(child.process().take(35).unwrap().sender, 11);
    }
    #[test]
    fn retired_identity_cannot_notify_children_of_a_reused_numeric_tid() {
        let parents = Parents::default();
        let (old, _) = task(&parents, 10, 0);
        parents.retire(&old, None, info(10));
        let (replacement, _) = task(&parents, 10, 0);
        let (child, state) = task(&parents, 30, 10);
        state.set_death_signal(35);
        parents.retire(&old, None, info(10));
        assert!(child.process().take(35).is_none());
        assert_eq!(state.parent_thread(), 10);
        parents.retire(&replacement, None, info(10));
        assert!(child.process().take(35).is_some());
    }
    #[test]
    fn nonleader_exec_survivor_keeps_original_children_through_future_tid_publication() {
        let parents = Parents::default();
        let (leader, _) = task(&parents, 10, 0);
        let (survivor, survivor_state) = task(&parents, 11, 0);
        let (child, state) = task(&parents, 30, 10);
        state.set_death_signal(35);
        parents.retire(&leader, Some((10, &survivor)), info(10));
        assert!(child.process().take(35).is_some());
        parents.publish(&survivor, 10, &survivor_state);
        assert_eq!(state.parent_thread(), 10);
        let (later, later_state) = task(&parents, 40, 10);
        later_state.set_death_signal(35);
        parents.retire(&survivor, None, info(10));
        assert!(child.process().take(35).is_some());
        assert!(later.process().take(35).is_some());
    }
    #[test]
    fn leader_thread_exit_keeps_the_original_live_process_signal_target() {
        let directory = Arc::new(crate::signal::IoDirectory::default());
        let namespace = trames_vfs::PidNamespace::default();
        let leader = crate::signal::Signals::default();
        let peer = crate::signal::Signals::default();
        peer.io.share_process(&leader.io);
        leader.publish_policy(&namespace, true);
        peer.publish_policy(&namespace, true);
        directory.publish(&leader.io, 10, 10, 10, 0, 0);
        directory.publish(&peer.io, 11, 10, 10, 0, 0);
        leader.io.exit();
        leader.io.reap_thread_presence();
        assert!(
            leader.presence.present(),
            "leader remains the waitable process identity"
        );
        let routes = crate::signal::IoRoutes {
            directory,
            namespace,
            uid: 0,
            euid: 0,
        };
        assert_eq!(
            routes.send(&peer.io, 129, [10, 35, 0, 0, 0, 0]),
            Some(Ok(0))
        );
        assert_eq!(peer.io.process().take(35).unwrap().sender, 10);
    }

    #[test]
    fn simultaneous_individual_exits_keep_one_actual_last_member() {
        let first = Arc::new(IoTask::default());
        let group = first.lifecycle().clone();
        let tasks: Vec<_> = (1..=16)
            .map(|pid| {
                let task = Arc::new(IoTask::default());
                task.share_process(&first);
                group.register(&task, pid);
                (pid, task)
            })
            .collect();
        let barrier = Arc::new(std::sync::Barrier::new(tasks.len()));
        let results = std::thread::scope(|scope| {
            let workers: Vec<_> = tasks
                .iter()
                .map(|(pid, task)| {
                    let barrier = barrier.clone();
                    scope.spawn(move || {
                        barrier.wait();
                        task.try_exit_nonlast(*pid, (*pid as i32) << 8)
                    })
                })
                .collect();
            workers
                .into_iter()
                .map(|w| w.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(results.iter().filter(|&&exited| exited).count(), 15);
        assert_eq!(tasks.iter().filter(|(_, task)| task.live()).count(), 1);
        let (last, task) = group.survivor().unwrap();
        assert!(!task.try_exit_nonlast(last, 23 << 8));
        task.begin_exit(last, 23 << 8);
        assert_eq!(
            task.finish_exit(last),
            None,
            "earlier cleanup is still active"
        );
        assert_eq!(group.exit_status(), None);
        let mut completions = Vec::new();
        for (pid, task) in &tasks {
            completions.extend(task.finish_exit(*pid));
        }
        assert_eq!(completions, [23 << 8]);
        assert_eq!(group.exit_status(), Some(23 << 8));
    }

    #[test]
    fn explicit_reparenting_removes_original_link_before_old_parent_exit() {
        let parents = Parents::default();
        let (first, _) = task(&parents, 10, 0);
        let (second, _) = task(&parents, 11, 0);
        let (child, state) = task(&parents, 30, 10);
        state.set_death_signal(35);
        parents.reparent(&child, 11);
        parents.publish(&child, 30, &state);
        parents.retire(&first, None, info(10));
        assert!(child.process().take(35).is_none());
        parents.retire(&second, None, info(11));
        assert_eq!(child.process().take(35).unwrap().sender, 11);
    }
}
