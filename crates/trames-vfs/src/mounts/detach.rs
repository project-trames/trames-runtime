// SPDX-License-Identifier: GPL-3.0-or-later
//! Reverse dentry invalidation uses original mount resources and namespace
//! admission. A contended namespace returns its readiness to the existing caller.
use super::*;
use alloc::collections::{BTreeSet, VecDeque};

pub(crate) struct Invalidate {
    registry: registry::Snapshot,
    policy: Arc<MountPolicy>,
    detached: Arc<Retired>,
}
struct Plan {
    mounts: Vec<Arc<Mount>>,
    parents: BTreeMap<u64, Option<Attachment>>,
    children: BTreeMap<u64, Vec<u64>>,
    removed: BTreeSet<u64>,
    namespaces: Vec<MountNamespace>,
    admins: Vec<Arc<admin::Admin>>,
}
impl Invalidate {
    pub(crate) fn capture(v: &Vfs) -> Self {
        Self {
            registry: v.mount_registry.snapshot(),
            policy: v.pseudo.borrow().mount_policy.clone(),
            detached: v.detached_mounts.clone(),
        }
    }
    fn plan(&self, entry: &Arc<fuse::Entry>) -> Plan {
        self.registry
            .observe(|publishing| self.scan(entry, publishing))
    }
    fn scan(&self, entry: &Arc<fuse::Entry>, publishing: &registry::Publications) -> Plan {
        let mounts = self.registry.mounts();
        let parents: BTreeMap<_, _> = mounts
            .iter()
            .map(|mount| (mount.id, mount.parent.snapshot()))
            .collect();
        let mut children = BTreeMap::<u64, Vec<u64>>::new();
        let mut queue = VecDeque::new();
        for (&id, parent) in &parents {
            if let Some(parent) = parent {
                children.entry(parent.parent.id).or_default().push(id);
                if parent
                    .fuse_entry
                    .as_ref()
                    .is_some_and(|point| point.below(entry))
                {
                    queue.push_back(id);
                }
            }
        }
        let mut removed = BTreeSet::new();
        while let Some(id) = queue.pop_front() {
            if removed.insert(id) {
                queue.extend(children.get(&id).into_iter().flatten().copied());
            }
        }
        let private_namespaces: BTreeSet<_> = mounts
            .iter()
            .filter(|mount| removed.contains(&mount.id))
            .filter_map(|mount| fd::detached_namespace(mount, &parents))
            .collect();
        let weak_namespaces: Vec<_> = self
            .policy
            .namespaces
            .inspect(|entries| entries.iter().map(|(_, ns)| ns.clone()).collect());
        let namespaces: Vec<_> = weak_namespaces
            .iter()
            .filter_map(alloc::sync::Weak::upgrade)
            .map(MountNamespace)
            .filter(|namespace| {
                private_namespaces.contains(&namespace.id())
                    || namespace
                        .0
                        .borrow()
                        .mounts
                        .iter()
                        .any(|mount| removed.contains(&mount.id))
            })
            .collect();
        let admins = namespaces
            .iter()
            .map(|namespace| namespace.0.borrow().admin.clone())
            .chain(publishing.iter().filter_map(|((mount, _), (owner, _))| {
                removed.contains(mount).then(|| owner.upgrade()).flatten()
            }))
            .map(|admin| (Arc::as_ptr(&admin) as usize, admin))
            .collect::<BTreeMap<_, _>>()
            .into_values()
            .collect();
        Plan {
            mounts,
            parents,
            children,
            removed,
            namespaces,
            admins,
        }
    }
    pub(crate) fn run(
        &self,
        entry: &Arc<fuse::Entry>,
    ) -> core::result::Result<(), Arc<admin::Admin>> {
        let initial = self.plan(entry);
        if initial.removed.is_empty() {
            return Ok(());
        }
        let mut leases = Vec::new();
        for admin in &initial.admins {
            let Some(lease) = admin.try_enter() else {
                return Err(admin.clone());
            };
            leases.push(lease);
        }
        // The name is already unhashed. New target attachments reject that
        // original entry; an intervening move/clone is re-observed under its
        // actual namespace admission before any topology is changed.
        let plan = self.plan(entry);
        if let Some(admin) = plan
            .admins
            .iter()
            .find(|admin| !initial.admins.iter().any(|old| Arc::ptr_eq(old, admin)))
        {
            return Err(admin.clone());
        }
        self.policy.path_changes.fetch_add(1, Ordering::AcqRel);
        let _change = PathChange(self.policy.clone());
        fd::remove_detached_members(&plan.mounts, &plan.removed);
        let mut events = Vec::new();
        for namespace in &plan.namespaces {
            namespace.0.current.edit(|table| {
                let before = table.mounts.len();
                table
                    .mounts
                    .retain(|mount| !plan.removed.contains(&mount.id));
                if table.mounts.len() != before {
                    events.push(table.events.clone());
                }
            });
        }
        let mut detached = Vec::new();
        for mount in &plan.mounts {
            if !plan.removed.contains(&mount.id) {
                continue;
            }
            if plan.parents[&mount.id]
                .as_ref()
                .is_some_and(|parent| !plan.removed.contains(&parent.parent.id))
            {
                mount.parent.set(None);
            }
            mount.set_propagation(propagation::State::default());
            detached.push(mount.clone());
        }
        for root in plan.mounts.iter().filter(|mount| {
            plan.removed.contains(&mount.id)
                && plan.parents[&mount.id]
                    .as_ref()
                    .is_some_and(|parent| !plan.removed.contains(&parent.parent.id))
        }) {
            let mut component = BTreeSet::new();
            let mut queue = VecDeque::from([root.id]);
            while let Some(id) = queue.pop_front() {
                if component.insert(id) {
                    queue.extend(plan.children.get(&id).into_iter().flatten().copied());
                }
            }
            fd::restore_detached_members(
                root,
                plan.mounts
                    .iter()
                    .filter(|mount| component.contains(&mount.id))
                    .cloned()
                    .collect(),
            );
        }
        self.detached.retire(detached);
        let related: BTreeMap<_, _> = initial
            .admins
            .iter()
            .flat_map(|admin| admin.namespaces())
            .map(|namespace| (namespace.id(), namespace))
            .collect();
        let remaining = related
            .values()
            .flat_map(|namespace| namespace.0.borrow().mounts.clone())
            .collect::<Vec<_>>();
        propagation::normalize(&remaining);
        drop(leases);
        for event in events {
            event.changed();
        }
        Ok(())
    }
    pub(crate) fn reap(&self) {
        self.detached.reap();
    }
}

// Pin a whole retired tree as one handle. Copying the catalog must not
// inflate each mount's reference count during the last-user test.
#[derive(Default)]
pub(crate) struct Retired(trames_shared::state::Catalog<Vec<Arc<Vec<Arc<Mount>>>>>);
impl Retired {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.inspect(Vec::is_empty)
    }
    pub(super) fn retire(&self, mounts: Vec<Arc<Mount>>) {
        if mounts.is_empty() {
            return;
        }
        let tree = Arc::new(mounts);
        self.0.edit(|trees| {
            // Lazy unmount and a later FUSE invalidation can name the same
            // forest. Two retirement entries would pin one another forever.
            if trees.is_empty() {
                trees.push(tree.clone());
                return;
            }
            let known: BTreeSet<_> = trees
                .iter()
                .flat_map(|old| old.iter().map(|m| m.id))
                .collect();
            let fresh: Vec<_> = tree
                .iter()
                .filter(|mount| !known.contains(&mount.id))
                .cloned()
                .collect();
            if !fresh.is_empty() {
                trees.push(Arc::new(fresh));
            }
        });
    }
    pub(super) fn reap(&self) {
        if self.is_empty() {
            return;
        }
        self.0.with_snapshot(|snapshot| {
            let mut done = BTreeSet::new();
            for tree in snapshot {
                // Only child edges inside this tree are internal references.
                let mut children = BTreeMap::<u64, usize>::new();
                for mount in tree.iter() {
                    if let Some(parent) = mount.parent.borrow() {
                        *children.entry(parent.parent.id).or_default() += 1;
                    }
                }
                let pinned = tree.iter().any(|mount| {
                    let internal = 1 + children.get(&mount.id).copied().unwrap_or(0);
                    Arc::strong_count(mount) > internal
                        || mount.directory_users.load(Ordering::Relaxed) != 0
                });
                if !pinned {
                    done.insert(Arc::as_ptr(tree));
                }
            }
            if !done.is_empty() {
                // The snapshot still owns every removed version. Destructors
                // run after publication, outside the catalog and parent slots.
                self.0
                    .edit(|trees| trees.retain(|tree| !done.contains(&Arc::as_ptr(tree))));
            }
        });
    }
}
