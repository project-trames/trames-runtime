// SPDX-License-Identifier: GPL-3.0-or-later
//! Bind the launch filesystems without copying archive data or grants.
//! IDs in a view select an attachment and a filesystem-local index.
//! The provider, cache and inode notifications only see backing IDs.
use super::*;

pub(super) const ARCHIVE: u64 = 1;
pub(super) const STORE: u64 = 2;
const LAUNCH: &[Node] = &[dir(b"/")];

pub(super) fn lane(device: u64) -> usize {
    match device {
        ARCHIVE => 0,
        STORE => 1,
        11 => 2,
        _ => unreachable!(),
    }
}

impl Tree {
    pub fn launch(&self) -> bool {
        matches!(self.device, ARCHIVE | STORE)
    }
    fn backing(device: u64) -> Self {
        Self {
            device,
            magic: trames_kernel::files::statfs::TRAMES,
            nodes: LAUNCH,
            options: None,
            pts: None,
        }
    }
}

impl Root {
    // Store leaf zero follows the root. Keep all 65535 leaf slots distinct.
    pub(crate) fn store_view(&self, id: usize) -> bool {
        self.mounted(id).is_some_and(|m| m.tree.device == STORE)
    }
    pub(in crate::root) fn grant_id(&self, id: usize) -> usize {
        if !self.store_view(id) {
            return id;
        }
        let v = self.1.as_ref().unwrap();
        match index(id) {
            0 => v.dir,
            n => v.base + n - 1,
        }
    }
    pub(in crate::root) fn in_view(&self, dir: usize, real: usize) -> usize {
        if !self.store_view(dir) {
            return real;
        }
        let v = self.1.as_ref().unwrap();
        dir - index(dir) + if real == v.dir { 0 } else { real - v.base + 1 }
    }
    pub(super) fn launch_index(&self, id: usize) -> (u64, usize) {
        if let Some(v) = &self.1 {
            if id == v.dir {
                return (STORE, 0);
            }
            if id >= v.base {
                return (STORE, id - v.base + 1);
            }
        }
        if self.3.builtin_proc {
            if id >= BUILTIN {
                return (11, index(id));
            }
            let path = self.node(id).name;
            if path == b"/proc" || path.starts_with(b"/proc/") {
                if let Some(i) = PROC.iter().position(|n| n.name == path) {
                    return (11, i);
                }
            }
        }
        (ARCHIVE, id)
    }
    pub(super) fn launch_root(&self, id: usize) -> bool {
        slot(id).is_none()
            && self.namespace_root() == 0
            && (id == 0
                || self.volume_root(id)
                || self.3.builtin_proc && self.find(b"/proc") == Ok(id))
    }
    pub(super) fn launch_target(&self, device: u64, offset: usize) -> Option<usize> {
        match device {
            ARCHIVE if offset < self.0.len() => Some(offset),
            STORE => self.1.as_ref().map(|v| {
                if offset == 0 {
                    v.dir
                } else {
                    v.base + offset - 1
                }
            }),
            11 if self.3.builtin_proc => {
                if let Some(n) = PROC.get(offset) {
                    self.find(n.name).ok()
                } else {
                    Some(BUILTIN + offset)
                }
            }
            _ => None,
        }
    }
    pub(in crate::root) fn builtin_inode(&self, id: usize) -> Option<u64> {
        if id >= MAX || !self.3.builtin_proc || !self.node(id).name.starts_with(b"/proc") {
            return None;
        }
        let (dev, i) = self.launch_index(id);
        (dev == 11).then_some((11 << 48) | (i + 1) as u64)
    }
    pub(super) fn copy_launch(&mut self, id: usize, promote: bool) -> Result<usize, u32> {
        let (dev, first) = self.launch_index(id);
        let (tree, flags) = match dev {
            STORE => (Tree::backing(STORE), self.1.as_ref().unwrap().flags),
            11 => (
                Tree {
                    device: 11,
                    magic: 0x9fa0,
                    nodes: PROC,
                    pts: None,
                    options: None,
                },
                MS_NOSUID | MS_NODEV | MS_NOEXEC,
            ),
            _ => (Tree::backing(ARCHIVE), MS_NOSUID | MS_RDONLY),
        };
        let state = self.parent_state(id).clone();
        if !promote && state.unbindable {
            return Err(22);
        }
        let pin = if dev == STORE || self.proc_numeric(id) {
            self.pin(id)
        } else {
            None
        };
        let dst = self.detached_tree(tree, None, flags)?;
        let m = self.3.slots[slot(dst).unwrap()].as_mut().unwrap();
        m.first = first;
        m.state = state;
        m._source = pin;
        Ok(dst + first)
    }

    // Synthetic mounts occupy no slots until cloned. Treat them as edges
    // when walking the original archive, including overmounts on their roots.
    pub(super) fn copy_children(&self, source: usize, clone: usize) -> Vec<(usize, usize)> {
        let base = clone - index(clone);
        let mut out = Vec::new();
        let raw = slot(source).is_none();
        let dev = self.mounted(clone).unwrap().tree.device;
        if raw && dev == ARCHIVE {
            for dir in [
                self.1.as_ref().map(|v| v.dir),
                self.3
                    .builtin_proc
                    .then(|| self.find(b"/proc").ok())
                    .flatten(),
            ]
            .into_iter()
            .flatten()
            {
                if self.archive_contains(source, dir) {
                    out.push((base + dir, dir));
                }
            }
        }
        for (&(space, target), &child) in &self.3.edges {
            if raw {
                if target == TOP || slot(target).is_some() || space != self.3.current {
                    continue;
                }
                let (kind, offset) = self.launch_index(target);
                if kind == dev && self.within(target, source) {
                    out.push((base + offset, child));
                }
            } else if self.within(target, source) {
                out.push((base + index(target), child));
            }
        }
        out
    }
    fn archive_contains(&self, root: usize, id: usize) -> bool {
        root == 0
            || id == root
            || self
                .node(id)
                .name
                .strip_prefix(self.node(root).name)
                .is_some_and(|tail| tail.starts_with(b"/"))
    }
    pub(super) fn launch_contains(&self, mut id: usize, root: usize) -> bool {
        let kind = self.launch_index(root).0;
        if kind != self.launch_index(id).0 {
            return false;
        }
        if kind == ARCHIVE {
            return self.archive_contains(root, id);
        }
        while id != root {
            let Ok(parent) = self.parent_id(id) else {
                return false;
            };
            if parent == id || self.launch_index(parent).0 != kind {
                return false;
            }
            id = parent;
        }
        true
    }
    pub(super) fn store_relative(&self, id: usize, first: usize) -> Result<Vec<u8>, u32> {
        let v = self.1.as_ref().unwrap();
        let mut current = self.grant_id(id);
        let stop = self.grant_id(id - index(id) + first);
        let mut parts = Vec::new();
        while current != stop {
            if current == v.dir {
                return Err(2);
            }
            let name = self.node(current).name;
            if name.is_empty() {
                return Err(2);
            }
            parts.push(name);
            current = v.parent(current);
        }
        let mut path = Vec::new();
        for name in parts.into_iter().rev() {
            path.push(b'/');
            path.extend_from_slice(name);
        }
        Ok(path)
    }
}
