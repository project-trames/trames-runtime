// SPDX-License-Identifier: GPL-3.0-or-later
//! Exchange the two attachment edges without cloning a live namespace.
//! Launch filesystems have implicit edges until the first pivot. Promote
//! those edges once, keeping existing mounts, open paths and inode pins.
use super::*;

#[derive(Clone)]
pub(crate) struct TaskRoot {
    pub(crate) id: usize,
    _node: Option<Rc<()>>,
    mount: Option<Rc<()>>,
}
impl Root {
    pub(crate) fn boundary(&self) -> Option<TaskRoot> {
        self.3.boundary.clone()
    }
    pub(crate) fn switch_boundary(&mut self, next: Option<TaskRoot>) -> Option<TaskRoot> {
        core::mem::replace(&mut self.3.boundary, next)
    }
    pub(crate) fn pin_root(&self, id: usize) -> TaskRoot {
        TaskRoot {
            id,
            _node: self.pin(id),
            mount: self
                .mounted(id)
                .map(|m| m.pin.clone())
                .or_else(|| self.launch_pin(id)),
        }
    }
    pub(crate) fn root_id(&self, root: &TaskRoot) -> usize {
        self.pinned_path(root.id, root.mount.as_ref())
    }
    pub(crate) fn absolute_root(&self) -> usize {
        self.3
            .boundary
            .as_ref()
            .map_or_else(|| self.namespace_root(), |b| self.root_id(b))
    }
    pub(super) fn namespace_root(&self) -> usize {
        self.3
            .edges
            .get(&(self.3.current, TOP))
            .copied()
            .unwrap_or(0)
    }

    pub(crate) fn launch_pin(&self, id: usize) -> Option<Rc<()>> {
        if slot(id).is_some() {
            return None;
        }
        let view = &self.3.views[&self.3.current];
        Some(view.launch_pins[lane(self.launch_index(id).0)].clone())
    }

    // A pre-pivot directory FD still traverses the old subtree, even
    // following MNT_DETACH. Compare the token, never a reusable slot id.
    pub(crate) fn pinned_path(&self, id: usize, pin: Option<&Rc<()>>) -> usize {
        let Some(pin) = pin else {
            return id;
        };
        if slot(id).is_some() {
            return id;
        }
        let (dev, off) = self.launch_index(id);
        if Rc::ptr_eq(pin, &self.3.views[&self.3.current].launch_pins[lane(dev)]) {
            return id;
        }
        self.3
            .slots
            .iter()
            .position(|m| {
                m.as_ref()
                    .is_some_and(|m| m.tree.device == dev && Rc::ptr_eq(pin, &m.pin))
            })
            .map_or(id, |i| base(i) + off)
    }

    fn promote_launch(&mut self) -> Result<usize, u32> {
        let space = self.3.current;
        let proc = if self.3.builtin_proc {
            Some(self.find(b"/proc")?)
        } else {
            None
        };
        let mut roots = [None; 3];
        let mut guards = Vec::new();
        for id in [Some(0), self.1.as_ref().map(|v| v.dir), proc]
            .into_iter()
            .flatten()
        {
            let root = self.copy_launch(id, true)?;
            let m = self.mounted(root).unwrap();
            guards.push(m.pin.clone());
            roots[lane(m.tree.device)] = Some(root);
        }
        let archive = roots[0].unwrap();
        let mut links = Vec::new();
        for (&(s, at), &child) in &self.3.edges {
            if s != space || slot(at).is_some() {
                continue;
            }
            let (device, offset) = self.launch_index(at);
            links.push((
                child,
                roots[lane(device)].unwrap() + offset,
                self.mounted(child).unwrap()._target.clone(),
            ));
        }
        // All fallible admission precedes changes to published edges.
        for (i, root) in roots.into_iter().enumerate() {
            let Some(id) = root else { continue };
            let m = self.3.slots[slot(id).unwrap()].as_mut().unwrap();
            m.pin = core::mem::take(&mut self.3.views.get_mut(&space).unwrap().launch_pins[i]);
        }
        let view = self.3.views.get_mut(&space).unwrap();
        view.launch = Default::default();
        view.attached += roots.iter().flatten().count();
        for (child, at, pin) in links {
            self.link_tree(child, at, pin);
        }
        if let Some(id) = roots[1] {
            self.link_tree(id, archive + self.1.as_ref().unwrap().dir, None);
        }
        if let Some(id) = roots[2] {
            self.link_tree(id, archive + proc.unwrap(), None);
        }
        Ok(archive)
    }

    // Both dentry and attachment must match. Two stacked mounts can
    // print the same path but only one is the task's root.
    pub(super) fn relative_path(
        &self,
        id: usize,
        root: usize,
    ) -> Result<Option<Cow<'_, [u8]>>, u32> {
        if id == root {
            return Ok(Some(Cow::Borrowed(b"/")));
        }
        let mut dir = id;
        while dir != root {
            if let Some(m) = self.mounted(dir).filter(|m| m.is_root(dir)) {
                let Some(at) = m.covered.filter(|&at| at != TOP) else {
                    return Ok(None);
                };
                dir = at;
            } else {
                let parent = self.parent_id(dir)?;
                if parent == dir {
                    return Ok(None);
                }
                dir = parent;
            }
        }
        let path = self.directory_path(id)?;
        if root == self.namespace_root() {
            return Ok(Some(path));
        }
        let prefix = self.directory_path(root)?;
        if prefix.as_ref() == b"/" {
            return Ok(Some(path));
        }
        let suffix = path.strip_prefix(prefix.as_ref()).ok_or(2u32)?;
        Ok(Some(Cow::Owned(if suffix.is_empty() {
            b"/".to_vec()
        } else {
            suffix.to_vec()
        })))
    }
    pub(crate) fn task_path(&self, id: usize, cwd: bool) -> Result<Cow<'_, [u8]>, u32> {
        if let Some(path) = self.relative_path(id, self.absolute_root())? {
            return Ok(path);
        }
        let path = self.directory_path(id)?;
        if !cwd {
            return Ok(path);
        }
        let mut out = b"(unreachable)".to_vec();
        out.extend_from_slice(&path);
        Ok(Cow::Owned(out))
    }

    pub(crate) fn pivot_root(&mut self, new: usize, put: usize) -> Result<u64, u32> {
        if self.node(new).kind() != DIR || self.node(put).kind() != DIR {
            return Err(20);
        }
        let previous = self.absolute_root();
        let link = if previous == 0 {
            (TOP, None)
        } else {
            let i = self.attached(previous)?;
            let m = self.3.slots[i].as_ref().unwrap();
            (m.covered.unwrap(), m._target.clone())
        };
        if link.0 != TOP && self.parent_state(link.0).shared.is_some() {
            return Err(22);
        }
        if self.parent_state(put).shared.is_some() {
            return Err(22);
        }
        if slot(previous) == slot(new) || slot(previous) == slot(put) {
            return Err(16);
        }
        let src = self.attached(new)?;
        if slot(previous).is_some_and(|old| !self.3.inside(src, old)) {
            return Err(22);
        }
        let dst = slot(put).ok_or(22u32)?;
        let at = self.mounted(new).unwrap().covered.unwrap();
        if at == TOP || self.parent_state(at).shared.is_some() || !self.3.inside(dst, src) {
            return Err(22);
        }
        let pin = self.target_pin(put)?;
        let old = if previous == 0 {
            self.promote_launch()?
        } else {
            previous
        };
        // The old backpointer must not remove the replacement edge.
        self.3.slots[slot(old).unwrap()].as_mut().unwrap().covered = None;
        self.link_tree(new, link.0, link.1);
        self.link_tree(old, put, pin);
        Ok(self.3.current)
    }
}
