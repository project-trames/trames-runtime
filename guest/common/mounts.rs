// SPDX-License-Identifier: GPL-3.0-or-later
//! Boot namespace. An attachment owns a view of a fixed kernel tree.
//! No pathname, device or mount request crosses the provider boundary.
use super::{parent, ramfs::Ram, Node, Root, Vec, DIR, FILE, MAX, NULL};
use crate::files::pty::Instance;
use alloc::{borrow::Cow, collections::BTreeMap, rc::Rc};
use trames_kernel::files::{mount::*, terminal::devpts::DevptsOptions};

const SLOTS: usize = 32;
pub(super) const FIXED: usize = 32;
pub(super) const RAM_WIDTH: usize = 4096;
// devpts has two fixed entries in addition to 4096 possible slaves.
const WIDTH: usize = 4098;
pub(super) const STORE_BASE: usize = MAX + SLOTS * WIDTH;

const fn entry(name: &'static [u8], mode: u32, data: &'static [u8]) -> Node<'static> {
    Node {
        name,
        data,
        mode,
        uid: 0,
        gid: 0,
        time: 0,
    }
}
const fn dir(name: &'static [u8]) -> Node<'static> {
    entry(name, DIR | 0o555, b"")
}
// Dynamic programs currently have one execution CPU.
const SYS: &[Node] = &[
    dir(b"/sys"),
    dir(b"/sys/class"),
    dir(b"/sys/devices"),
    dir(b"/sys/devices/system"),
    dir(b"/sys/devices/system/cpu"),
    dir(b"/sys/devices/system/cpu/cpu0"),
    entry(b"/sys/devices/system/cpu/online", FILE | 0o444, b"0\n"),
    entry(b"/sys/devices/system/cpu/possible", FILE | 0o444, b"0\n"),
    entry(b"/sys/devices/system/cpu/present", FILE | 0o444, b"0\n"),
    dir(b"/sys/fs"),
    dir(b"/sys/fs/cgroup"),
    dir(b"/sys/kernel"),
];
const DEV: &[Node] = &[
    entry(b"/dev", DIR | 0o755, b""),
    entry(b"/dev/null", NULL | 0o666, b""),
    entry(b"/dev/console", NULL | 0o600, b""),
    entry(b"/dev/tty", NULL | 0o666, b""),
    entry(b"/dev/ptmx", NULL | 0o666, b""),
];
const PTS: &[Node] = &[
    entry(b"/dev/pts", DIR | 0o755, b""),
    entry(b"/dev/pts/ptmx", NULL, b""),
];
pub(super) const PROC: &[Node] = &[
    dir(b"/proc"),
    entry(b"/proc/cmdline", FILE | 0o444, b"\n"),
    entry(
        b"/proc/filesystems",
        FILE | 0o444,
        b"nodev\tproc\nnodev\tsysfs\nnodev\tdevtmpfs\nnodev\ttmpfs\nnodev\tdevpts\n",
    ),
    dir(b"/proc/self"),
    dir(b"/proc/self/fd"),
    dir(b"/proc/self/fdinfo"),
];
const TMP: &[Node] = &[dir(b"/tmpfs")];
const _: () = assert!(SYS.len() <= FIXED && DEV.len() <= FIXED && PROC.len() <= FIXED);

#[derive(Clone, Copy)]
pub struct Tree {
    pub magic: u64,
    pub device: u64,
    pts: Option<DevptsOptions>,
    options: Option<trames_kernel::files::tmpfs::Options>,
    nodes: &'static [Node<'static>],
}
impl Tree {
    pub fn new(
        kind: &[u8],
        data: &[u8],
        owner: trames_kernel::files::permission::Inode,
    ) -> Result<Self, u32> {
        let (magic, device, nodes) = match kind {
            b"sysfs" => (0x62656572, 12, SYS),
            b"proc" => (0x9fa0, 11, PROC),
            b"tmpfs" => (0x01021994, 0, TMP),
            b"devtmpfs" => (0x01021994, 13, DEV),
            b"devpts" => (0x1cd1, 0, PTS),
            _ => return Err(19),
        };
        let options = if matches!(kind, b"tmpfs" | b"devtmpfs") {
            let memory = crate::arena::metadata_capacity() as u64;
            let mut o = trames_kernel::files::tmpfs::Options::parse(
                data,
                memory,
                memory / 2,
                RAM_WIDTH - FIXED + 1,
                if kind == b"tmpfs" { 0o1777 } else { 0o755 },
            )
            .map_err(|e| e.0)?;
            o.uid.get_or_insert(owner.uid);
            o.gid.get_or_insert(owner.gid);
            Some(o)
        } else {
            if kind != b"devpts" && !data.is_empty() {
                return Err(95);
            }
            None
        };
        Ok(Self {
            pts: if kind == b"devpts" {
                Some(DevptsOptions::parse(data).map_err(|e| e.0)?)
            } else {
                None
            },
            magic,
            device,
            options,
            nodes,
        })
    }
}

pub struct Mount {
    pub tree: Tree,
    pub pts: Option<alloc::boxed::Box<Instance>>,
    pub ram: Option<alloc::boxed::Box<Ram>>,
    pub flags: u64,
    pub serial: u64,
    first: usize,
    covered: Option<usize>,
    _target: Option<Rc<()>>,
    pub(super) pin: Rc<()>,
}
fn base(slot: usize) -> usize {
    MAX + slot * WIDTH
}
fn slot(id: usize) -> Option<usize> {
    (MAX..STORE_BASE).contains(&id).then(|| (id - MAX) / WIDTH)
}
fn index(id: usize) -> usize {
    (id - MAX) % WIDTH
}
impl Mount {
    fn busy(&self) -> bool {
        Rc::strong_count(&self.pin) > 1 || self.ram.as_ref().is_some_and(|r| r.busy())
    }
    fn dynamic(&self, id: usize) -> Option<&Ram> {
        if index(id) == 0 || index(id) >= FIXED {
            self.ram.as_deref()
        } else {
            None
        }
    }
    // Kernel tree aliases share inode identity independent of attachment.
    pub(super) fn number(&self, id: usize) -> u64 {
        if let Some(r) = self.dynamic(id) {
            return r.number(id);
        }
        (self.tree.device << 48) | (index(id) + 1) as u64
    }
    pub fn is_root(&self, id: usize) -> bool {
        index(id) == self.first
    }
    pub(super) fn node(&self, id: usize) -> Node<'_> {
        if let Some(r) = self.dynamic(id) {
            return r.node(id);
        }
        if let Some(pts) = &self.pts {
            return pts.node(id);
        }
        self.tree.nodes[index(id)]
    }
    fn local(&self, id: usize, i: usize) -> usize {
        id - index(id) + i
    }
    pub(super) fn child(&self, dir: usize, part: &[u8]) -> Result<usize, u32> {
        if let Some(pts) = &self.pts {
            return pts.child(part).ok_or(2);
        }
        if let Some(r) = self.dynamic(dir) {
            if let Some(id) = r.child(dir, part) {
                return Ok(id);
            }
            if !self.is_root(dir) {
                return Err(2);
            }
        }
        let path = self.node(dir).name;
        self.tree
            .nodes
            .iter()
            .position(|n| {
                parent(n.name) == path && n.name.rsplit(|&b| b == b'/').next() == Some(part)
            })
            .map(|i| self.local(dir, i))
            .ok_or(2)
    }
    pub(super) fn next(&self, dir: usize, pos: u64) -> Option<(usize, &[u8], u64)> {
        if !self.is_root(dir) && self.ram.is_some() {
            return self.dynamic(dir)?.next(dir, pos);
        }
        let path = self.node(dir).name;
        self.tree
            .nodes
            .iter()
            .enumerate()
            .skip((pos - 2) as usize)
            .find_map(|(i, node)| {
                (parent(node.name) == path).then(|| {
                    (
                        self.local(dir, i),
                        node.name.rsplit(|&b| b == b'/').next().unwrap(),
                        i as u64 + 3,
                    )
                })
            })
            .or_else(|| self.pts.as_ref()?.next(pos))
            .or_else(|| self.dynamic(dir)?.next(dir, pos))
    }
}
#[derive(Default)]
pub(super) struct Mounts {
    slots: Vec<Option<Mount>>,
    edges: BTreeMap<usize, usize>,
    serial: u64,
}
impl Mounts {
    pub(super) fn cross(&self, mut id: usize) -> usize {
        while let Some(&root) = self.edges.get(&id) {
            id = root;
        }
        id
    }
    // Preserve detached subtrees as a unit, including their internal edges,
    // while any open description or cwd can still traverse them.
    fn group(&self, mut i: usize) -> Option<usize> {
        loop {
            let m = self.slots[i].as_ref().unwrap();
            i = slot(match m.covered {
                Some(id) => id,
                None => return Some(i),
            })?;
        }
    }
    fn collect(&mut self) {
        let mut keep = 0u32;
        let mut groups = [None; SLOTS];
        for (i, item) in self.slots.iter().enumerate() {
            if let Some(m) = item {
                groups[i] = self.group(i);
                if let Some(g) = groups[i] {
                    if m.busy() {
                        keep |= 1 << g;
                    }
                }
            }
        }
        for (i, item) in self.slots.iter_mut().enumerate() {
            if groups[i].is_some_and(|g| keep & (1 << g) == 0) {
                if let Some(id) = item.take().unwrap().covered {
                    self.edges.remove(&id);
                }
            }
        }
    }
}
impl Root {
    pub fn cover(&self, id: usize) -> usize {
        self.3.cross(id)
    }
    pub fn mounted(&self, id: usize) -> Option<&Mount> {
        self.3.slots.get(slot(id)?)?.as_ref()
    }
    pub fn pts(&self, id: usize) -> Option<&Instance> {
        self.mounted(id)?.pts.as_deref()
    }
    pub fn pts_mut(&mut self, id: usize) -> Option<&mut Instance> {
        self.3
            .slots
            .get_mut(slot(id)?)?
            .as_mut()?
            .pts
            .as_deref_mut()
    }
    pub fn dev_pts(&self, id: usize) -> Result<usize, u32> {
        let m = self.mounted(id).ok_or(19u32)?;
        let dir = self.cover(m.child(m.local(id, 0), b"pts").map_err(|_| 19u32)?);
        self.pts(dir).and_then(|p| p.child(b"ptmx")).ok_or(19)
    }
    pub fn ram(&self, id: usize) -> Option<&Ram> {
        self.mounted(id)?.dynamic(id)
    }
    pub fn read_only(&self, id: usize) -> bool {
        self.mounted(id).is_some_and(|m| m.flags & MS_RDONLY != 0)
    }
    pub fn noexec(&self, id: usize) -> bool {
        self.mounted(id).is_some_and(|m| m.flags & MS_NOEXEC != 0)
    }
    pub fn ram_mut(&mut self, id: usize) -> Result<&mut Ram, u32> {
        if self.read_only(id) {
            return Err(30);
        }
        let m = self.3.slots[slot(id).ok_or(30u32)?].as_mut().ok_or(30u32)?;
        m.ram.as_deref_mut().ok_or(30)
    }
    pub fn reclaim_frames(&mut self) {
        self.reap_ram();
        for m in self.3.slots.iter_mut().flatten() {
            if let Some(r) = &mut m.ram {
                r.reclaim_frames();
            }
        }
    }
    pub fn reap_ram(&mut self) {
        self.3.collect();
        for m in self.3.slots.iter_mut().flatten() {
            if let Some(r) = &mut m.ram {
                r.reap();
            }
        }
    }
    pub fn mount_root(&self, id: usize) -> bool {
        self.mounted(id).is_some_and(|m| m.is_root(id))
    }
    pub(super) fn view_parent(&self, mut id: usize) -> Result<usize, u32> {
        while let Some(m) = self.mounted(id) {
            if !m.is_root(id) {
                if let Some(r) = m.dynamic(id) {
                    return Ok(r.parent(id));
                }
                let path = parent(m.node(id).name);
                let i = m
                    .tree
                    .nodes
                    .iter()
                    .position(|n| n.name == path)
                    .ok_or(2u32)?;
                return Ok(m.local(id, i));
            }
            let Some(target) = m.covered else {
                return Ok(id);
            };
            id = target;
        }
        self.parent_id(id)
    }
    pub(super) fn view_path(&self, mut dir: usize) -> Result<Cow<'_, [u8]>, u32> {
        let mut parts = Vec::new();
        while let Some(m) = self.mounted(dir) {
            if let Some(r) = m.dynamic(dir) {
                parts.push(r.relative(dir)?);
            } else {
                let prefix = m.tree.nodes[m.first].name;
                parts.push(m.node(dir).name[prefix.len()..].to_vec());
            }
            dir = m.covered.ok_or(2u32)?;
        }
        let mut path = self.directory_path(dir)?.into_owned();
        for part in parts.into_iter().rev() {
            path.extend_from_slice(&part);
        }
        Ok(Cow::Owned(path))
    }
    pub fn attach_tree(
        &mut self,
        target: usize,
        mut tree: Tree,
        source: Option<usize>,
        flags: u64,
    ) -> Result<(), u32> {
        if target == 0 {
            return Err(16);
        }
        if self.node(target).kind() != DIR {
            return Err(20);
        }
        if slot(target).is_some_and(|i| self.3.group(i).is_some()) {
            return Err(22);
        }
        if self.node(target).name.is_empty() {
            return Err(2);
        }
        if source.is_some() && (tree.options.is_some() || tree.pts.is_some()) {
            return Err(95);
        }
        if crate::arena::metadata_room() < 24576 {
            return Err(12);
        }
        let guard = if self.writable(target) && self.ram(target).is_none() {
            self.pin(target)
        } else {
            None
        };
        self.3.collect();
        let i = self
            .3
            .slots
            .iter()
            .position(Option::is_none)
            .unwrap_or(self.3.slots.len());
        if i == SLOTS {
            return Err(28);
        }
        let first = source.map_or(0, index);
        self.3.serial += 1;
        if tree.device == 0 {
            tree.device = 64 + self.3.serial;
        }
        let ram = tree.options.map(|opts| {
            alloc::boxed::Box::new(Ram::new(base(i), self.3.serial, opts, tree.nodes[0].name))
        });
        let m = Mount {
            pts: tree
                .pts
                .map(|o| alloc::boxed::Box::new(Instance::new(base(i), o))),
            ram,
            tree,
            flags,
            serial: self.3.serial + 16,
            first,
            covered: Some(target),
            _target: guard,
            pin: Rc::new(()),
        };
        if i == self.3.slots.len() {
            self.3.slots.push(None);
        }
        self.3.slots[i] = Some(m);
        self.3.edges.insert(target, base(i) + first);
        Ok(())
    }
    fn attached(&self, id: usize) -> Result<usize, u32> {
        let i = slot(id).ok_or(22u32)?;
        if !self.mount_root(id) || self.3.group(i).is_some() {
            return Err(22);
        }
        Ok(i)
    }
    pub fn remount(&mut self, id: usize, options: Options) -> Result<(), u32> {
        let i = self.attached(id)?;
        let m = self.3.slots[i].as_mut().unwrap();
        let times = if options.preserve_atime {
            m.flags & ATIME_FLAGS
        } else {
            0
        };
        m.flags = (options.flags & ATTRS) | times;
        Ok(())
    }
    pub fn detach_tree(&mut self, id: usize, lazy: bool) -> Result<(), u32> {
        let i = self.attached(id)?;
        let m = self.3.slots[i].as_mut().unwrap();
        if !lazy && (m.busy() || self.3.edges.keys().any(|&key| slot(key) == Some(i))) {
            return Err(16);
        }
        self.3.edges.remove(&m.covered.take().unwrap());
        m._target = None;
        self.3.collect();
        Ok(())
    }
}
