// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared/slave topology updates execute under the original related-namespace
//! structural lease. Ordinary file IO never consults this state. No service
//! thread, guest-wide pause, host mount or polling bus participates.
pub(super) use super::groups::{Group, Groups};
use super::*;

type SlaveMount = (MountNamespace, Arc<Mount>, Option<u64>);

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
        let mut shared_counts: trames_shared::collections::HashMap<u64, usize> =
            trames_shared::collections::HashMap::default();
        for m in &mounts {
            if let Some(group) = m.propagation().shared {
                *shared_counts.entry(group.id).or_default() += 1;
            }
        }
        let mut updates = Vec::with_capacity(selected.len());
        for mount in selected {
            let own_shared = mount.propagation().shared.map(|g| g.id);
            let state = mount
                .propagation()
                .resolved(|g| alive.contains(&g.id))
                .changed(
                    change,
                    |group| {
                        let count = shared_counts.get(&group.id).copied().unwrap_or(0);
                        count > usize::from(own_shared == Some(group.id))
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
        let mut by_shared: trames_shared::collections::HashMap<
            u64,
            Vec<(MountNamespace, Arc<Mount>)>,
        > = trames_shared::collections::HashMap::default();
        let mut by_master: trames_shared::collections::HashMap<u64, Vec<SlaveMount>> =
            trames_shared::collections::HashMap::default();
        for ns in &namespaces {
            for mount in &ns.0.borrow().mounts {
                let state = mount.propagation();
                let shared_id = state.shared.as_ref().map(|g| g.id);
                if let Some(id) = shared_id {
                    by_shared
                        .entry(id)
                        .or_default()
                        .push((ns.clone(), mount.clone()));
                }
                if let Some(master) = state.master.as_ref() {
                    by_master.entry(master.id).or_default().push((
                        ns.clone(),
                        mount.clone(),
                        shared_id,
                    ));
                }
            }
        }
        let mut pending = vec![(shared.id, 0)];
        let mut groups = BTreeSet::new();
        let mut seen = BTreeSet::from([parent.id]);
        while let Some((peer, upstream)) = pending.pop() {
            if !groups.insert(peer) {
                continue;
            }
            if let Some(peers) = by_shared.get(&peer) {
                for (ns, mount) in peers {
                    if seen.insert(mount.id) {
                        result.push((ns.clone(), mount.clone(), upstream));
                    }
                }
            }
            if let Some(slaves) = by_master.get(&peer) {
                for (ns, mount, slave_shared) in slaves {
                    if let Some(shared_id) = slave_shared {
                        pending.push((*shared_id, peer));
                    } else if seen.insert(mount.id) {
                        result.push((ns.clone(), mount.clone(), peer));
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
        let indexed_existing = recipients.len() > 1;
        let mut existing_at = trames_shared::collections::HashMap::default();
        if indexed_existing {
            let mut visited_ns = trames_shared::collections::HashSet::default();
            for (ns, ..) in &recipients {
                let ns_id = ns.id();
                if visited_ns.insert(ns_id) {
                    for mount in &ns.0.borrow().mounts {
                        if let Some(a) = mount.parent.borrow().as_ref() {
                            if Arc::ptr_eq(&a.node, &attachment.node) {
                                existing_at.insert((ns_id, a.parent.id), mount.clone());
                            }
                        }
                    }
                }
            }
        }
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
            let existing = if indexed_existing {
                existing_at.get(&(ns.id(), parent.id)).cloned()
            } else {
                child_at(&ns, &parent, &attachment.node)
            };
            if let Some(existing) = existing {
                // Moving from a slave to the same dentry on its master
                // propagates back to the slot being vacated. The original
                // must stay at the destination, not above this new copy.
                if !Arc::ptr_eq(&existing, root) {
                    covered.push((existing, copy.clone()));
                }
            }
            copy.set_parent(Some(Attachment {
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
                copies[&mount.id].set_parent(Some(Attachment {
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
            self.register_mounts_unreaped(&publishing)?;
            for (mount, state) in added.iter().zip(states) {
                mount.set_propagation(state);
            }
            root.set_parent(Some(attachment));
            // Apply superblock options after all fallible validation and before mount watchers wake.
            apply_options();
            // A propagated mount goes beneath the mount already visible at
            // that dentry. Keeping a single parent edge per mountpoint also lets
            // unmount uncover the original tree without losing its descendants.
            for (previous, below) in covered {
                previous.set_parent(Some(Attachment {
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
            let mut by_ns: BTreeMap<u64, (MountNamespace, Vec<Arc<Mount>>)> = BTreeMap::new();
            for (ns, mounts) in plans {
                by_ns
                    .entry(ns.id())
                    .or_insert_with(|| (ns, Vec::new()))
                    .1
                    .extend(mounts);
            }
            for (_, (ns, mounts)) in by_ns {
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

    pub(super) fn unmount_propagated(
        &self,
        mount: &Arc<Mount>,
        flags: u64,
        sync: &mut UnmountSync,
    ) -> Result<()> {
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
        // Group removed attachments by (parent shared group, mountpoint node)
        // so large stacked subtrees (e.g. 65k self-binds) resolve each
        // propagation group once instead of O(N^2).
        let mut candidates = BTreeMap::new();
        let mut shared_queries: trames_shared::collections::HashMap<(u64, usize), Option<u64>> =
            trames_shared::collections::HashMap::default();
        for source in &subtree {
            let a = source.parent.snapshot().ok_or(Errno(22))?;
            if let Some(shared) = a.parent.propagation().shared {
                let key = (shared.id, Arc::as_ptr(&a.node) as usize);
                shared_queries
                    .entry(key)
                    .and_modify(|skip| {
                        if *skip != Some(a.parent.id) {
                            *skip = None;
                        }
                    })
                    .or_insert(Some(a.parent.id));
            }
        }
        if !shared_queries.is_empty() {
            let namespaces = ns.0.borrow().admin.namespaces();
            normalize(&members(&namespaces));
            let mut by_shared: trames_shared::collections::HashMap<
                u64,
                Vec<(MountNamespace, Arc<Mount>)>,
            > = trames_shared::collections::HashMap::default();
            let mut by_master: trames_shared::collections::HashMap<u64, Vec<SlaveMount>> =
                trames_shared::collections::HashMap::default();
            let mut child_index: trames_shared::collections::HashMap<
                (u64, u64, usize),
                Arc<Mount>,
            > = trames_shared::collections::HashMap::default();
            for peer_ns in &namespaces {
                let ns_id = peer_ns.id();
                for mount in &peer_ns.0.borrow().mounts {
                    let state = mount.propagation();
                    let shared_id = state.shared.as_ref().map(|g| g.id);
                    if let Some(id) = shared_id {
                        by_shared
                            .entry(id)
                            .or_default()
                            .push((peer_ns.clone(), mount.clone()));
                    }
                    if let Some(master) = state.master.as_ref() {
                        by_master.entry(master.id).or_default().push((
                            peer_ns.clone(),
                            mount.clone(),
                            shared_id,
                        ));
                    }
                    if let Some(att) = mount.parent.borrow().as_ref() {
                        child_index.insert(
                            (ns_id, att.parent.id, Arc::as_ptr(&att.node) as usize),
                            mount.clone(),
                        );
                    }
                }
            }
            let mut group_targets: trames_shared::collections::HashMap<
                u64,
                Vec<(MountNamespace, Arc<Mount>)>,
            > = trames_shared::collections::HashMap::default();
            for ((group_id, node_ptr), skip_parent) in shared_queries {
                let targets = group_targets.entry(group_id).or_insert_with(|| {
                    let mut out = Vec::new();
                    let mut pending = vec![group_id];
                    let mut visited_groups = trames_shared::collections::HashSet::default();
                    let mut seen_mounts = trames_shared::collections::HashSet::default();
                    while let Some(peer) = pending.pop() {
                        if !visited_groups.insert(peer) {
                            continue;
                        }
                        if let Some(peers) = by_shared.get(&peer) {
                            for (peer_ns, mount) in peers {
                                if seen_mounts.insert(mount.id) {
                                    out.push((peer_ns.clone(), mount.clone()));
                                }
                            }
                        }
                        if let Some(slaves) = by_master.get(&peer) {
                            for (peer_ns, mount, slave_shared) in slaves {
                                if let Some(shared_id) = slave_shared {
                                    pending.push(*shared_id);
                                } else if seen_mounts.insert(mount.id) {
                                    out.push((peer_ns.clone(), mount.clone()));
                                }
                            }
                        }
                    }
                    out
                });
                for (peer_ns, parent) in targets {
                    if skip_parent == Some(parent.id) {
                        continue;
                    }
                    if let Some(peer) = child_index.get(&(peer_ns.id(), parent.id, node_ptr)) {
                        if !removed.contains_key(&peer.id) {
                            candidates.insert(peer.id, (peer_ns.clone(), peer.clone()));
                        }
                    }
                }
            }
        }

        // Postorder is determined by dependencies, independent of namespace
        // registry order. A peer with its own surviving submount stays put.
        if !candidates.is_empty() {
            let mut submount_count: trames_shared::collections::HashMap<u64, usize> =
                trames_shared::collections::HashMap::default();
            let mut parent_of_nonroot: trames_shared::collections::HashMap<u64, u64> =
                trames_shared::collections::HashMap::default();
            let mut scanned_ns = trames_shared::collections::HashSet::default();
            for (ns, _) in candidates.values() {
                if scanned_ns.insert(ns.id()) {
                    for child in &ns.0.borrow().mounts {
                        if removed.contains_key(&child.id) {
                            continue;
                        }
                        if let Some(att) = child.parent.borrow().as_ref() {
                            if !Arc::ptr_eq(&att.node, &att.parent.root) {
                                *submount_count.entry(att.parent.id).or_default() += 1;
                                parent_of_nonroot.insert(child.id, att.parent.id);
                            }
                        }
                    }
                }
            }
            let mut ready: Vec<u64> = candidates
                .keys()
                .copied()
                .filter(|id| submount_count.get(id).copied().unwrap_or(0) == 0)
                .collect();
            while let Some(id) = ready.pop() {
                let Some((ns, peer)) = candidates.remove(&id) else {
                    continue;
                };
                if !lazy && (peer.in_use() || peer.writers.active()) {
                    return Err(Errno(16));
                }
                removed.insert(id, (ns, peer));
                if let Some(&parent_id) = parent_of_nonroot.get(&id) {
                    if let Some(count) = submount_count.get_mut(&parent_id) {
                        *count -= 1;
                        if *count == 0 && candidates.contains_key(&parent_id) {
                            ready.push(parent_id);
                        }
                    }
                }
            }
        }
        if !lazy {
            // Reuse the existing worker's filesystem writeback at successful
            // ordinary unmount. Lazy detach retains its original last-owner
            // boundary; it must not synchronously drain surviving open files.
            // Reuse the submitted request across device waits. Restarting a
            // dirty file from scratch loses its completion on every wake.
            // The retained FsHandle keeps the identity alive even if a peer
            // detaches during the wait. Only current targets participate.
            for (_, entry) in removed.values() {
                if entry.fs.has_overlay() || entry.fs.borrow().disk.is_some() {
                    sync.0
                        .get_or_insert_with(Default::default)
                        .entry(entry.fs.identity())
                        .or_insert_with(|| storage::FilesystemSync::new(entry.fs.clone()))
                        .run()?;
                }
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
                    child.set_parent(link);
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
                    m.set_parent(None);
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
