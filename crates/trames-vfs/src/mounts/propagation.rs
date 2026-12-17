// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared/slave topology updates execute under the original related-namespace
//! structural lease. Ordinary file IO never consults this state. No service
//! thread, guest-wide pause, host mount or polling bus participates.
pub(super) use super::groups::{Group, Groups};
use super::*;
use alloc::collections::BTreeSet;
use trames_kernel_files::mount::propagation::{Change, REC};
use trames_shared::state::Slot;

pub(super) type State = trames_kernel_files::mount::propagation::State<Arc<Group>>;
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Placement {
    New,
    Move,
}

// A previous move may have put a child before its parent in the table.
// Walk attachment edges once, returning the source first in all cases.
pub(super) fn subtree(ns: &MountNamespace, root: &Arc<Mount>) -> Vec<Arc<Mount>> {
    let mut children: BTreeMap<u64, Vec<Arc<Mount>>> = BTreeMap::new();
    for child in &ns.0.borrow().mounts {
        if let Some(parent) = child.parent.borrow().as_ref() {
            children
                .entry(parent.parent.id)
                .or_default()
                .push(child.clone());
        }
    }
    let mut tree = vec![root.clone()];
    let mut i = 0;
    while i < tree.len() {
        if let Some(nested) = children.remove(&tree[i].id) {
            tree.extend(nested);
        }
        i += 1;
    }
    tree
}

fn members(namespaces: &[MountNamespace]) -> Vec<Arc<Mount>> {
    namespaces
        .iter()
        .flat_map(|ns| ns.0.borrow().mounts.clone())
        .collect()
}
pub(super) fn live_groups(namespaces: &[MountNamespace]) -> BTreeSet<u64> {
    members(namespaces)
        .iter()
        .filter_map(|m| Some(m.propagation().shared?.id))
        .collect()
}
pub(super) fn normalize(mounts: &[Arc<Mount>]) {
    let alive: BTreeSet<_> = mounts
        .iter()
        .filter_map(|m| Some(m.propagation().shared?.id))
        .collect();
    for mount in mounts {
        let old = mount.propagation();
        let next = old.clone().resolved(|g| alive.contains(&g.id));
        if old != next {
            mount.set_propagation(next);
        }
    }
}
impl Mount {
    pub(super) fn propagation(&self) -> State {
        self.propagation
            .load()
            .as_deref()
            .cloned()
            .unwrap_or_default()
    }
    pub(super) fn set_propagation(&self, state: State) {
        let next = (state != State::default()).then(|| Arc::new(state));
        drop(self.propagation.replace(next));
    }
}
pub(super) type Metadata = Slot<Option<Arc<State>>>;

impl MountNamespace {
    pub(super) fn create(
        table: Table,
        charge: Option<user_namespace::NamespaceCharge>,
        policy: &Arc<MountPolicy>,
    ) -> Self {
        let id = table.id;
        let table = Arc::new(MountTable {
            current: trames_shared::state::SingleWriter::new(table),
            _charge: charge,
            registry: Some(Arc::downgrade(policy)),
        });
        table.borrow().admin.register(&table);
        policy
            .namespaces
            .edit(|entries| entries.insert(id, Arc::downgrade(&table)));
        Self(table)
    }
}

fn child_at(ns: &MountNamespace, parent: &Mount, node: &NodeRef) -> Option<Arc<Mount>> {
    ns.0.borrow()
        .mounts
        .iter()
        .rev()
        .find(|mount| {
            mount
                .parent
                .borrow()
                .as_ref()
                .is_some_and(|a| a.parent.id == parent.id && Arc::ptr_eq(&a.node, node))
        })
        .cloned()
}

impl Vfs {
    pub(super) fn plan_propagation(
        &self,
        selected: &[Arc<Mount>],
        operation: u64,
    ) -> Result<Vec<(Arc<Mount>, State)>> {
        let change = Change::decode(operation).map_err(|e| Errno(e.0))?;
        let namespace = self.mounts.as_ref().ok_or(Errno(22))?;
        let namespaces = namespace.0.borrow().admin.namespaces();
        let mounts = members(&namespaces);
        let alive: BTreeSet<_> = mounts
            .iter()
            .filter_map(|m| Some(m.propagation().shared?.id))
            .collect();
        let mut updates = Vec::with_capacity(selected.len());
        for mount in selected {
            let state = mount
                .propagation()
                .resolved(|g| alive.contains(&g.id))
                .changed(
                    change,
                    |group| {
                        mounts.iter().any(|m| {
                            m.id != mount.id && m.propagation().shared.as_ref() == Some(group)
                        })
                    },
                    || self.pseudo.borrow().mount_policy.groups.allocate(),
                )?;
            updates.push((mount.clone(), state));
        }
        Ok(updates)
    }
    pub(super) fn normalize_propagation(&self) {
        let Some(namespace) = self.mounts.as_ref() else {
            return;
        };
        let namespaces = namespace.0.borrow().admin.namespaces();
        normalize(&members(&namespaces));
        for ns in namespaces {
            ns.0.borrow().events.changed();
        }
    }
    pub(super) fn change_propagation(&self, target: &ResolvedPath, flags: u64) -> Result<()> {
        let operation = flags & !REC;
        if Change::decode(operation).is_err() || !self.is_mount_root(target) {
            return Err(Errno(22));
        }
        let namespace = self.mounts.as_ref().ok_or(Errno(22))?;
        let selected = target.mount.as_ref().ok_or(Errno(22))?;
        let selected = if flags & REC != 0 {
            subtree(namespace, selected)
        } else {
            vec![selected.clone()]
        };
        for (mount, state) in self.plan_propagation(&selected, operation)? {
            mount.set_propagation(state);
        }
        self.normalize_propagation();
        Ok(())
    }

    // Follow peers and downstream slaves, never masters. Return each original
    // parent once, together with its immediate upstream parent peer group.
    fn propagation_parents(
        &self,
        parent: &Arc<Mount>,
    ) -> Result<Vec<(MountNamespace, Arc<Mount>, u64)>> {
        let namespace = self.mounts.as_ref().ok_or(Errno(22))?;
        let shared = parent.propagation().shared;
        let mut result = vec![(namespace.clone(), parent.clone(), 0)];
        let Some(shared) = shared else {
            return Ok(result);
        };
        let namespaces = namespace.0.borrow().admin.namespaces();
        normalize(&members(&namespaces));
        let mut pending = vec![(shared.id, 0)];
        let mut groups = BTreeSet::new();
        let mut seen = BTreeSet::from([parent.id]);
        while let Some((peer, upstream)) = pending.pop() {
            if !groups.insert(peer) {
                continue;
            }
            for ns in &namespaces {
                for mount in &ns.0.borrow().mounts {
                    let state = mount.propagation();
                    if state.shared.as_ref().is_some_and(|g| g.id == peer) {
                        if seen.insert(mount.id) {
                            result.push((ns.clone(), mount.clone(), upstream));
                        }
                    } else if state.master.as_ref().is_some_and(|g| g.id == peer) {
                        if let Some(shared) = state.shared {
                            pending.push((shared.id, peer));
                        } else if seen.insert(mount.id) {
                            result.push((ns.clone(), mount.clone(), peer));
                        }
                    }
                }
            }
        }
        Ok(result)
    }

    pub(crate) fn publish_mounts(
        &self,
        namespace: &MountNamespace,
        added: Vec<Arc<Mount>>,
        apply_options: impl FnOnce(),
    ) -> Result<()> {
        let root = added.first().ok_or(Errno(22))?;
        let attachment = root.parent.snapshot().ok_or(Errno(22))?;
        self.publish_mounts_at(namespace, added, attachment, Placement::New, apply_options)
    }
    pub(super) fn publish_mounts_at(
        &self,
        namespace: &MountNamespace,
        added: Vec<Arc<Mount>>,
        attachment: Attachment,
        placement: Placement,
        apply_options: impl FnOnce(),
    ) -> Result<()> {
        let root = added.first().ok_or(Errno(22))?;
        let parents = self.propagation_parents(&attachment.parent)?;
        let parent_group = attachment.parent.propagation().shared.map_or(0, |g| g.id);
        if parent_group != 0 && added.iter().any(|m| m.propagation().unbindable) {
            return Err(Errno(22));
        }
        // Charge every recipient table before cloning any trees. A shared
        // self-bind can double the topology in a single syscall.
        let recipients: Vec<_> = parents
            .iter()
            .skip(1)
            .filter_map(|(ns, parent, upstream)| {
                let key = parent.key_of(&attachment.node)?;
                Some((ns.clone(), parent.clone(), *upstream, key))
            })
            .collect();
        let mut charges = BTreeMap::new();
        let limit = self.mount_limit();
        let origin = (placement == Placement::New).then_some(namespace);
        for ns in origin
            .into_iter()
            .chain(recipients.iter().map(|(ns, ..)| ns))
        {
            let total = charges
                .entry(ns.id())
                .or_insert_with(|| ns.0.borrow().mounts.len());
            *total = total.checked_add(added.len()).ok_or(Errno(28))?;
            if *total > limit {
                return Err(Errno(28));
            }
            if added.iter().any(|m| matches!(&m.namespace, Some(linux_namespace::NamespaceHandle::Mount(target)) if ns.id() >= target.id())) {
                return Err(Errno(22));
            }
        }
        // Every descendant becomes shared under a shared destination.
        // Allocate the peer groups for the complete tree before changing
        // any live mount. Slave copies follow the corresponding member,
        // not the root of the tree.
        let mut states = Vec::with_capacity(added.len());
        let mut child_groups = BTreeMap::new();
        for m in &added {
            let mut state = m.propagation();
            if parent_group != 0 && state.shared.is_none() {
                state.shared = Some(self.pseudo.borrow().mount_policy.groups.allocate()?);
            }
            for (_, parent, _) in &parents {
                let peer = parent.propagation().shared.map_or(0, |g| g.id);
                if peer != 0 && !child_groups.contains_key(&(m.id, peer)) {
                    let group = if peer == parent_group {
                        state.shared.clone().ok_or(Errno(22))?
                    } else {
                        self.pseudo.borrow().mount_policy.groups.allocate()?
                    };
                    child_groups.insert((m.id, peer), group);
                }
            }
            states.push(state);
        }
        let parent_states: BTreeMap<_, _> = parents
            .iter()
            .map(|(_, m, _)| {
                let p = m.propagation();
                (p.shared.as_ref().map_or(0, |g| g.id), p)
            })
            .collect();
        let mut plans = Vec::new();
        if placement == Placement::New {
            plans.push((namespace.clone(), added.clone()));
        }
        let mut covered = Vec::new();
        for (ns, parent, upstream, key) in recipients {
            let mut copies = BTreeMap::new();
            let less_privileged =
                namespace.0.borrow().user_namespace != ns.0.borrow().user_namespace;
            for mount in &added {
                let copy = copy_mount(mount)?;
                if less_privileged {
                    let attachment_lock = if Arc::ptr_eq(mount, root) {
                        0
                    } else {
                        LOCK_ATTACHMENT
                    };
                    copy.inherited.fetch_or(
                        attachment_lock | ATIME_FLAGS | (mount.flags.get() & 15),
                        Ordering::Relaxed,
                    );
                }
                copies.insert(mount.id, copy);
            }
            let copy = copies[&root.id].clone();
            if let Some(existing) = child_at(&ns, &parent, &attachment.node) {
                // Moving from a slave to the same dentry on its master
                // propagates back to the slot being vacated. The original
                // must stay at the destination, not above this new copy.
                if !Arc::ptr_eq(&existing, root) {
                    covered.push((existing, copy.clone()));
                }
            }
            copy.parent.set(Some(Attachment {
                parent: parent.clone(),
                node: attachment.node.clone(),
                fuse_entry: attachment.fuse_entry.clone(),
                fallback: key,
            }));
            let peer = parent.propagation().shared.map_or(0, |g| g.id);
            for (mount, state) in added.iter().zip(&states) {
                copies[&mount.id].set_propagation(if upstream == 0 {
                    state.clone()
                } else {
                    let mut chain = vec![child_groups[&(mount.id, upstream)].clone()];
                    let mut at = upstream;
                    while at != parent_group {
                        at = parent_states[&at].master.as_ref().map_or(0, |g| g.id);
                        if at == 0 {
                            break;
                        }
                        chain.push(child_groups[&(mount.id, at)].clone());
                    }
                    if let Some(master) = &state.master {
                        chain.push(master.clone());
                        chain.extend_from_slice(&state.lineage);
                    }
                    State {
                        shared: child_groups.get(&(mount.id, peer)).cloned(),
                        master: Some(chain[0].clone()),
                        lineage: chain[1..].to_vec(),
                        unbindable: false,
                    }
                });
            }
            for mount in added.iter().skip(1) {
                let a = mount.parent.snapshot().ok_or(Errno(22))?;
                copies[&mount.id].parent.set(Some(Attachment {
                    parent: copies[&a.parent.id].clone(),
                    node: a.node,
                    fuse_entry: a.fuse_entry.clone(),
                    fallback: a.fallback,
                }));
            }
            plans.push((ns, added.iter().map(|m| copies[&m.id].clone()).collect()));
        }
        let entry = attachment.fuse_entry.clone();
        let admin = namespace.0.borrow().admin.clone();
        let publishing: Vec<_> = plans
            .iter()
            .flat_map(|(_, mounts)| mounts.iter().cloned())
            .collect();
        let _publication = self.mount_registry.publishing(&admin, &publishing);
        self.reap_detached_mounts();
        let events = fuse::Entry::attach(entry.as_ref(), || {
            for (_, mounts) in &plans {
                self.register_mounts_unreaped(mounts)?;
            }
            for (mount, state) in added.iter().zip(states) {
                mount.set_propagation(state);
            }
            root.parent.set(Some(attachment));
            // Apply superblock options after all fallible validation and before mount watchers wake.
            apply_options();
            // A propagated mount goes beneath the mount already visible at
            // that dentry. Keeping a single parent edge per mountpoint also lets
            // unmount uncover the original tree without losing its descendants.
            for (previous, below) in covered {
                previous.parent.set(Some(Attachment {
                    node: below.root.clone(),
                    fuse_entry: below
                        .root_entry
                        .clone()
                        .or_else(|| fuse::Entry::directory(&below.root)),
                    fallback: below.root_path(),
                    parent: below,
                }));
            }
            let mut changed = BTreeMap::new();
            if placement == Placement::Move {
                changed.insert(namespace.id(), namespace.0.borrow().events.clone());
            }
            for (ns, mounts) in plans {
                ns.0.current.edit(|table| {
                    table.mounts.extend(mounts);
                    changed.insert(table.id, table.events.clone());
                });
            }
            Ok(changed.into_values())
        })?;
        for event in events {
            event.changed();
        }
        Ok(())
    }

    pub(super) fn unmount_propagated(&self, mount: &Arc<Mount>, flags: u64) -> Result<()> {
        let ns = self.mounts.as_ref().ok_or(Errno(22))?;
        if !ns.0.borrow().mounts.iter().any(|m| Arc::ptr_eq(m, mount)) {
            return Err(Errno(22));
        }
        if mount.inherited.load(Ordering::Relaxed) & LOCK_ATTACHMENT != 0 {
            return Err(Errno(22));
        }
        if Arc::ptr_eq(mount, &ns.0.borrow().root) {
            return Err(Errno(16));
        }
        let lazy = flags & 2 != 0;
        let subtree = subtree(ns, mount);
        if !lazy && (subtree.len() > 1 || mount.in_use() || mount.writers.active()) {
            return Err(Errno(16));
        }
        let mut removed = subtree
            .iter()
            .map(|m| (m.id, (ns.clone(), m.clone())))
            .collect::<BTreeMap<_, _>>();

        // Every attachment removed from the source subtree can propagate
        // independently, including events crossing a nested shared mount.
        let mut candidates = BTreeMap::new();
        for source in &subtree {
            let a = source.parent.snapshot().ok_or(Errno(22))?;
            for (peer_ns, parent, _) in self.propagation_parents(&a.parent)?.into_iter().skip(1) {
                if let Some(peer) = child_at(&peer_ns, &parent, &a.node) {
                    if !removed.contains_key(&peer.id) {
                        candidates.insert(peer.id, (peer_ns, peer));
                    }
                }
            }
        }

        // Postorder is determined by dependencies, independent of namespace
        // registry order. A peer with its own surviving submount stays put.
        loop {
            let before = candidates.len();
            for id in candidates.keys().copied().collect::<Vec<_>>() {
                let (ns, peer) = &candidates[&id];
                let retains_submount =
                    ns.0.borrow().mounts.iter().any(|child| {
                        !removed.contains_key(&child.id)
                            && child.parent.borrow().as_ref().is_some_and(|a| {
                                a.parent.id == id && !Arc::ptr_eq(&a.node, &peer.root)
                            })
                    });
                if retains_submount {
                    continue;
                }
                if !lazy && (peer.in_use() || peer.writers.active()) {
                    return Err(Errno(16));
                }
                removed.insert(id, candidates.remove(&id).unwrap());
            }
            if before == candidates.len() {
                break;
            }
        }
        if !lazy {
            // Reuse the existing worker's filesystem writeback at successful
            // ordinary unmount. Lazy detach retains its original last-owner
            // boundary; it must not synchronously drain surviving open files.
            let mut filesystems = BTreeMap::new();
            for (_, entry) in removed.values() {
                if entry.fs.borrow().disk.is_some() || entry.fs.has_overlay() {
                    filesystems
                        .entry(entry.fs.identity())
                        .or_insert_with(|| entry.fs.clone());
                }
            }
            for fs in filesystems.into_values() {
                storage::FilesystemSync::new(fs).run()?;
            }
        }
        let mut affected = BTreeMap::new();
        for (ns, m) in removed.values() {
            affected
                .entry(ns.id())
                .or_insert_with(|| (ns.clone(), Vec::new()))
                .1
                .push(m.clone());
        }
        for (ns, detached) in affected.into_values() {
            ns.0.current.edit(|table| {
                for child in &table.mounts {
                    if removed.contains_key(&child.id) {
                        continue;
                    }
                    let mut link = child.parent.snapshot();
                    if !link
                        .as_ref()
                        .is_some_and(|a| removed.contains_key(&a.parent.id))
                    {
                        continue;
                    }
                    // Restore the bottom of the surviving stack to the original
                    // mountpoint before clearing the removed layers' parent edges.
                    while let Some(a) = &link {
                        if !removed.contains_key(&a.parent.id) {
                            break;
                        }
                        let next = a.parent.parent.snapshot();
                        link = next;
                    }
                    child.parent.set(link);
                }
                table.mounts.retain(|m| !removed.contains_key(&m.id));
            });
            let events = ns.0.borrow().events.clone();
            for m in &detached {
                let boundary = m
                    .parent
                    .borrow()
                    .as_ref()
                    .is_some_and(|a| !removed.contains_key(&a.parent.id));
                if boundary {
                    m.parent.set(None);
                }
                m.set_propagation(State::default());
            }
            if lazy {
                self.detached_mounts.retire(detached);
            }
            events.changed();
        }
        normalize(&members(&ns.0.borrow().admin.namespaces()));
        Ok(())
    }
}
