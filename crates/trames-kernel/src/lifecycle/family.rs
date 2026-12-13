// SPDX-License-Identifier: GPL-3.0-or-later
//! Process-family topology, orphaned jobs and namespace exit dependencies.
//! The owner serializes graph changes. Numeric IDs are lookup keys only.
//! Keep notifications and release of retired resources outside the transaction.
use alloc::{
    collections::{btree_map::Entry as Slot, BTreeMap},
    sync::{Arc, Weak},
    vec::Vec,
};

mod departure;
mod process;
pub use departure::{Departure, Membership, Victim};
pub use process::Process;

/// Return the displaced ownership to the graph owner. Release resources
/// after unlocking, including the old weak topology on numeric PID reuse.
pub enum Displaced<F, B> {
    Refresh(B),
    Replacement(Entry<F, B>),
}

pub trait Identity {
    fn id(&self) -> u32;
    fn live(&self) -> bool;
    fn subreaper(&self) -> bool;
    fn completed(&self) -> bool;
}
pub trait Job {
    type Target;
    fn job_ids(&self) -> (u32, u32);
    fn stopped(&self) -> bool;
    fn survivor(&self) -> Option<Self::Target>;
    fn namespace_id(&self) -> u64;
}

pub struct Entry<F, B> {
    pub family: Arc<F>,
    pub binding: B,
    pub(crate) parent: Weak<F>,
    pub(crate) children: BTreeMap<u32, Weak<F>>,
    pending: Option<i32>,
    waiting: usize,
    dependents: Vec<Weak<F>>,
}
impl<F, B> Entry<F, B> {
    fn new(family: &Arc<F>, binding: B) -> Self {
        Self {
            family: family.clone(),
            binding,
            parent: Weak::new(),
            children: BTreeMap::new(),
            pending: None,
            waiting: 0,
            dependents: Vec::new(),
        }
    }
}
pub struct Graph<F, B> {
    pub(crate) entries: BTreeMap<u32, Entry<F, B>>,
}
impl<F, B> Default for Graph<F, B> {
    fn default() -> Self {
        Self {
            entries: BTreeMap::new(),
        }
    }
}
impl<F: Identity, B> Graph<F, B> {
    pub fn original(&self, family: &Arc<F>) -> Option<&Entry<F, B>> {
        self.entries
            .get(&family.id())
            .filter(|e| Arc::ptr_eq(&e.family, family))
    }
    fn original_mut(&mut self, family: &Arc<F>) -> Option<&mut Entry<F, B>> {
        self.entries
            .get_mut(&family.id())
            .filter(|e| Arc::ptr_eq(&e.family, family))
    }
    pub fn parent_of(&self, family: &Arc<F>) -> Option<Arc<F>> {
        self.original(family)?.parent.upgrade()
    }
    fn unlink(&mut self, id: u32, parent: &Weak<F>) {
        if let Some(parent) = parent.upgrade().and_then(|p| self.original_mut(&p)) {
            parent.children.remove(&id);
        }
    }
    /// Exec refreshes a binding in place. PID reuse replaces the entire entry,
    /// including exit dependencies, and must retire the previous reverse link.
    #[must_use = "drop displaced resources after releasing the graph lock"]
    pub fn bind(&mut self, family: &Arc<F>, binding: B) -> Option<Displaced<F, B>> {
        let id = family.id();
        match self.entries.entry(id) {
            Slot::Occupied(mut slot) if Arc::ptr_eq(&slot.get().family, family) => Some(
                Displaced::Refresh(core::mem::replace(&mut slot.get_mut().binding, binding)),
            ),
            Slot::Occupied(mut slot) => {
                let old = slot.insert(Entry::new(family, binding));
                self.unlink(id, &old.parent);
                Some(Displaced::Replacement(old))
            }
            Slot::Vacant(slot) => {
                slot.insert(Entry::new(family, binding));
                None
            }
        }
    }
    pub fn remove_family(&mut self, id: u32) -> Option<Entry<F, B>> {
        let entry = self.entries.remove(&id)?;
        self.unlink(id, &entry.parent);
        Some(entry)
    }
    pub fn link(&mut self, id: u32, parent: Option<&Arc<F>>) {
        let previous = core::mem::take(&mut self.entries.get_mut(&id).unwrap().parent);
        self.unlink(id, &previous);
        if let Some(parent) = parent {
            let child = Arc::downgrade(&self.entries[&id].family);
            if let Some(entry) = self.original_mut(parent) {
                entry.children.insert(id, child);
                self.entries.get_mut(&id).unwrap().parent = Arc::downgrade(parent);
            }
        }
    }
    /// Only the original namespace init waits for its original victims.
    pub fn wait_for<'a>(&mut self, owner: &Arc<F>, victims: impl IntoIterator<Item = &'a Arc<F>>)
    where
        F: 'a,
    {
        if self.original(owner).is_none() {
            return;
        }
        let mut waiting = 0;
        for victim in victims {
            if victim.completed() {
                continue;
            }
            if let Some(entry) = self.original_mut(victim) {
                entry.dependents.push(Arc::downgrade(owner));
                waiting += 1;
            }
        }
        self.entries.get_mut(&owner.id()).unwrap().waiting += waiting;
    }
    /// Record just the first exit status, then finish the ready dependency
    /// chain iteratively. An ordinary exit has no work-list allocation.
    pub fn complete_ready(
        &mut self,
        family: &Arc<F>,
        status: i32,
        mut finish: impl FnMut(&Self, &Entry<F, B>, i32),
    ) -> bool {
        let Some(root) = self.original_mut(family) else {
            return false;
        };
        root.pending.get_or_insert(status);
        let mut ready = Vec::new();
        let mut next = Some(family.clone());
        while let Some(current) = next.take().or_else(|| ready.pop()) {
            let Some(entry) = self.original(&current) else {
                continue;
            };
            if entry.waiting != 0 || current.completed() {
                continue;
            }
            let Some(status) = entry.pending else {
                continue;
            };
            finish(self, entry, status);
            let dependents =
                core::mem::take(&mut self.entries.get_mut(&current.id()).unwrap().dependents);
            for weak in dependents {
                let Some(dependent) = weak.upgrade() else {
                    continue;
                };
                let Some(entry) = self.original_mut(&dependent) else {
                    continue;
                };
                entry.waiting -= 1;
                if entry.waiting == 0 && entry.pending.is_some() {
                    ready.push(dependent);
                }
            }
        }
        true
    }
}
impl<F: Identity, B: Job> Graph<F, B> {
    pub fn reaper(&self, family: &Arc<F>, namespace: u64, init: u32) -> Option<Arc<F>> {
        let mut ancestor = self.parent_of(family);
        while let Some(current) = ancestor {
            let Some(entry) = self.original(&current) else {
                break;
            };
            if entry.binding.namespace_id() != namespace {
                break;
            }
            if current.subreaper() && current.live() {
                return Some(current);
            }
            let next = entry.parent.upgrade();
            if next.as_ref().is_some_and(|p| Arc::ptr_eq(p, &current)) {
                break;
            }
            ancestor = next;
        }
        self.entries.get(&init).map(|e| e.family.clone())
    }
    /// A live parent in another group of the same session prevents orphaning.
    /// Linux excludes the global init process when evaluating this relationship.
    pub fn job_link(&self, member: &Entry<F, B>) -> Option<u32> {
        let parent = member.parent.upgrade()?;
        let parent = self.original(&parent)?;
        if !parent.family.live() || parent.family.id() == 1 {
            return None;
        }
        let (group, session) = member.binding.job_ids();
        let (other, parent_session) = parent.binding.job_ids();
        (group != 0 && group != other && session == parent_session).then_some(group)
    }
    pub fn orphan_targets(&self, groups: Vec<u32>) -> Vec<B::Target> {
        if groups.is_empty() {
            return Vec::new();
        }
        // An exiting service can have children in many different job groups.
        // Collect the affected memberships in one pass through the family graph.
        let mut affected: BTreeMap<_, Vec<&Entry<F, B>>> =
            groups.into_iter().map(|g| (g, Vec::new())).collect();
        for member in self.entries.values().filter(|e| e.family.live()) {
            if let Some(members) = affected.get_mut(&member.binding.job_ids().0) {
                members.push(member);
            }
        }
        let mut targets = Vec::new();
        for members in affected.into_values() {
            if members.iter().any(|m| m.binding.stopped())
                && !members.iter().any(|m| self.job_link(m).is_some())
            {
                targets.extend(members.into_iter().filter_map(|m| m.binding.survivor()));
            }
        }
        targets
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn process(g: &mut Graph<Process, ()>, id: u32) -> Arc<Process> {
        let p = Arc::new(Process::new(id, ()));
        drop(g.bind(&p, ()));
        p
    }
    fn publish(_: &Graph<Process, ()>, p: &Entry<Process, ()>, status: i32) {
        assert!(p.family.publish_status(status));
    }
    #[test]
    fn exit_chain_runs_iteratively_in_original_status_order() {
        let mut g = Graph::default();
        let chain: Vec<_> = (1..=4096).map(|id| process(&mut g, id)).collect();
        for pair in chain.windows(2) {
            g.wait_for(&pair[0], [&pair[1]]);
            g.complete_ready(&pair[0], pair[0].id() as i32, publish);
            g.complete_ready(&pair[0], -1, publish);
            assert!(!pair[0].completed());
        }
        g.complete_ready(chain.last().unwrap(), 4096, publish);
        for p in chain {
            assert_eq!(p.status(), Some(p.id() as i32));
        }
    }
    #[test]
    fn replacement_cannot_inherit_a_wait_or_receive_an_original_completion() {
        let mut g = Graph::default();
        let parent = process(&mut g, 1);
        let old = process(&mut g, 2);
        let victim = process(&mut g, 3);
        g.link(2, Some(&parent));
        g.wait_for(&old, [&victim]);
        g.complete_ready(&old, 77, publish);
        let new = process(&mut g, 2);
        assert!(g.entries[&1].children.is_empty());
        assert!(!g.complete_ready(&old, 1, publish));
        g.complete_ready(&victim, 3, publish);
        assert!(!new.completed());
        g.complete_ready(&new, 55, publish);
        assert_eq!(new.status(), Some(55));
    }
}
