// SPDX-License-Identifier: GPL-3.0-or-later
//! Retire one original process under the graph transaction. The deployment
//! attaches child resources quietly, then issues notifications after unlock.
use super::{Entry, Graph, Identity, Job, Process};
use alloc::{sync::Arc, vec::Vec};

pub trait Membership: Job {
    type Control;
    fn control(&self) -> Self::Control;
    fn namespace_init(&self) -> u32;
    fn nested(&self) -> bool;
    fn terminate_namespace(&self);
    fn contains(&self, other: &Self) -> bool;
    fn adopter(&self) -> Option<(u32, Self::Target)>;
}
pub struct Victim<F, C> {
    pub id: u32,
    pub family: Arc<F>,
    pub control: C,
}
pub struct Departure<F, B: Membership> {
    pub victims: Vec<Victim<F, B::Control>>,
    pub orphaned: Vec<B::Target>,
}
impl<R, B: Membership> Graph<Process<R>, B> {
    /// Birth and job changes also publish the selected original parent.
    pub fn attach_parent(&mut self, id: u32, parent: Option<&Arc<Process<R>>>) {
        self.link(id, parent);
        let entry = &self.entries[&id];
        entry
            .family
            .attach_parent(entry.parent.upgrade().map_or(0, |p| p.id()));
    }
    pub fn retire(
        &mut self,
        family: &Arc<Process<R>>,
        mut adopt: impl FnMut(&Entry<Process<R>, B>, Option<&Entry<Process<R>, B>>, u32),
    ) -> Option<Departure<Process<R>, B>> {
        let entry = self.original(family)?;
        if !family.live() {
            return None;
        }
        let id = family.id();
        let init = entry.binding.namespace_init();
        if id == init && entry.binding.nested() {
            family.retire();
            entry.binding.terminate_namespace();
            let victims: Vec<_> = self
                .entries
                .values()
                .filter(|e| e.family.id() != id && entry.binding.contains(&e.binding))
                .map(|e| Victim {
                    id: e.family.id(),
                    family: e.family.clone(),
                    control: e.binding.control(),
                })
                .collect();
            self.wait_for(family, victims.iter().map(|v| &v.family));
            return Some(Departure {
                victims,
                orphaned: Vec::new(),
            });
        }
        // Only the links removed by this exit can newly orphan a group.
        let mut affected = Vec::new();
        affected.extend(self.job_link(entry));
        for child in entry.children.keys().filter_map(|id| self.entries.get(id)) {
            if child.family.live() {
                affected.extend(self.job_link(child));
            }
        }
        family.retire();
        let reaper = self.reaper(family, entry.binding.namespace_id(), init);
        let children = core::mem::take(&mut self.entries.get_mut(&id)?.children);
        if !children.is_empty() {
            let task = reaper
                .as_ref()
                .and_then(|f| self.original(f))
                .and_then(|e| e.binding.adopter());
            let tid = task.as_ref().map_or(0, |r| r.0);
            for (child_id, weak) in children {
                let Some(child) = weak.upgrade() else {
                    continue;
                };
                if child.id() != child_id || self.original(&child).is_none() {
                    continue;
                }
                self.attach_parent(child_id, reaper.as_ref());
                adopt(
                    &self.entries[&child_id],
                    reaper.as_ref().and_then(|p| self.original(p)),
                    tid,
                );
            }
        }
        Some(Departure {
            victims: Vec::new(),
            orphaned: self.orphan_targets(affected),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::Cell;
    struct Member {
        id: u32,
        root: u32,
        closed: Cell<bool>,
    }
    impl Job for Member {
        type Target = u32;
        fn job_ids(&self) -> (u32, u32) {
            (self.id, 1)
        }
        fn stopped(&self) -> bool {
            self.id == 12
        }
        fn survivor(&self) -> Option<u32> {
            Some(self.id)
        }
        fn namespace_id(&self) -> u64 {
            self.root.into()
        }
    }
    impl Membership for Member {
        type Control = u32;
        fn control(&self) -> u32 {
            self.id
        }
        fn namespace_init(&self) -> u32 {
            self.root
        }
        fn nested(&self) -> bool {
            self.root != 1
        }
        fn terminate_namespace(&self) {
            self.closed.set(true);
        }
        fn contains(&self, other: &Self) -> bool {
            self.root == other.root || self.root == 10 && other.root == 20
        }
        fn adopter(&self) -> Option<(u32, u32)> {
            Some((self.id + 100, self.id))
        }
    }
    fn add(
        g: &mut Graph<Process, Member>,
        id: u32,
        root: u32,
        parent: &Arc<Process>,
    ) -> Arc<Process> {
        let p = Arc::new(Process::new(id, ()));
        drop(g.bind(
            &p,
            Member {
                id,
                root,
                closed: Cell::new(false),
            },
        ));
        g.attach_parent(id, Some(parent));
        p
    }
    #[test]
    fn retire_selects_live_subreaper_and_closes_only_its_namespace() {
        let mut g = Graph::default();
        let outside = Arc::new(Process::new(1, ()));
        drop(g.bind(
            &outside,
            Member {
                id: 1,
                root: 1,
                closed: Cell::new(false),
            },
        ));
        let init = add(&mut g, 10, 10, &outside);
        let sub = add(&mut g, 11, 10, &init);
        sub.set_subreaper(true);
        let parent = add(&mut g, 13, 10, &sub);
        let child = add(&mut g, 12, 10, &parent);
        let nested = add(&mut g, 20, 20, &sub);
        let sibling = add(&mut g, 30, 30, &outside);
        let mut calls = 0;
        let exit = g
            .retire(&parent, |e, reaper, tid| {
                calls += 1;
                assert!(Arc::ptr_eq(&e.family, &child));
                assert!(Arc::ptr_eq(&reaper.unwrap().family, &sub));
                assert_eq!((tid, e.family.parent()), (111, 11));
            })
            .unwrap();
        assert_eq!(calls, 1);
        assert!(exit.orphaned.is_empty() && exit.victims.is_empty());
        assert!(g.retire(&parent, |_, _, _| panic!()).is_none());
        let exit = g.retire(&init, |_, _, _| panic!()).unwrap();
        assert!(g.original(&init).unwrap().binding.closed.get());
        assert_eq!(
            exit.victims.iter().map(|v| v.control).collect::<Vec<_>>(),
            [11, 12, 13, 20]
        );
        assert!(sibling.live() && outside.live());
        assert!(!g.original(&sibling).unwrap().binding.closed.get());
        let finish = |_: &Graph<Process, Member>, e: &Entry<Process, Member>, s| {
            assert!(e.family.publish_status(s));
        };
        for p in [&init, &child, &sub, &parent] {
            g.complete_ready(p, 7, finish);
        }
        assert_eq!(init.status(), None);
        g.complete_ready(&nested, 9, finish);
        assert_eq!(init.status(), Some(7));
    }
}
