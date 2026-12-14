// SPDX-License-Identifier: GPL-3.0-or-later
//! Boot namespace. An attachment owns a view of a fixed kernel tree.
//! No pathname, device or mount request crosses the provider boundary.
use super::{parent, Node, Root, Vec, DIR, FILE, MAX, NULL};
use alloc::{borrow::Cow, collections::BTreeMap, rc::Rc};
use trames_kernel::files::mount::*;

const SLOTS: usize = 32;
const WIDTH: usize = 32;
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
];
pub(super) const PROC: &[Node] = &[
    dir(b"/proc"),
    entry(b"/proc/cmdline", FILE | 0o444, b"\n"),
    entry(
        b"/proc/filesystems",
        FILE | 0o444,
        b"nodev\tproc\nnodev\tsysfs\nnodev\tdevtmpfs\n",
    ),
    dir(b"/proc/self"),
    dir(b"/proc/self/fd"),
    dir(b"/proc/self/fdinfo"),
];
const _: () = assert!(SYS.len() <= WIDTH && DEV.len() <= WIDTH && PROC.len() <= WIDTH);

#[derive(Clone, Copy)]
pub struct Tree {
    pub magic: u64,
    pub device: u64,
    pub bytes: u64,
    nodes: &'static [Node<'static>],
}
impl Tree {
    pub fn new(kind: &[u8], data: &[u8], tty: bool) -> Result<Self, u32> {
        let (magic, device, nodes) = match kind {
            b"sysfs" => (0x62656572, 12, SYS),
            b"proc" => (0x9fa0, 11, PROC),
            b"devtmpfs" => (0x01021994, 13, if tty { DEV } else { &DEV[..3] }),
            _ => return Err(19),
        };
        let mut bytes = 0;
        if !data.is_empty() {
            if kind != b"devtmpfs" {
                return Err(95);
            }
            // The device inventory is fixed, with no user-allocatable pages.
            for opt in data.split(|&b| b == b',') {
                match opt {
                    b"mode=0755" | b"mode=755" => (),
                    _ if opt.starts_with(b"size=") => {
                        let n = &opt[5..];
                        let scale = match n.last() {
                            Some(b'k' | b'K') => 1024,
                            Some(b'm' | b'M') => 1 << 20,
                            Some(b'g' | b'G') => 1 << 30,
                            _ => 1,
                        };
                        let digits = &n[..n.len() - usize::from(scale != 1)];
                        if !digits.iter().all(u8::is_ascii_digit) {
                            return Err(22);
                        }
                        bytes = core::str::from_utf8(digits)
                            .ok()
                            .and_then(|s| s.parse::<u64>().ok())
                            .and_then(|n| n.checked_mul(scale))
                            .and_then(|n| n.checked_next_multiple_of(4096))
                            .ok_or(22u32)?;
                    }
                    _ => return Err(95),
                }
            }
        }
        Ok(Self {
            magic,
            device,
            bytes,
            nodes,
        })
    }
}

pub struct Mount {
    pub tree: Tree,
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
    // Kernel tree aliases share inode identity independent of attachment.
    pub(super) fn number(&self, id: usize) -> u64 {
        (self.tree.device << 48) | (index(id) + 1) as u64
    }
    pub fn is_root(&self, id: usize) -> bool {
        index(id) == self.first
    }
    pub(super) fn node(&self, id: usize) -> Node<'static> {
        self.tree.nodes[index(id)]
    }
    fn local(&self, id: usize, i: usize) -> usize {
        id - index(id) + i
    }
    pub(super) fn child(&self, dir: usize, part: &[u8]) -> Result<usize, u32> {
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
    pub(super) fn next(&self, dir: usize, pos: u64) -> Option<(usize, &'static [u8], u64)> {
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
                    if Rc::strong_count(&m.pin) > 1 {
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
    pub fn mount_root(&self, id: usize) -> bool {
        self.mounted(id).is_some_and(|m| m.is_root(id))
    }
    pub(super) fn view_parent(&self, mut id: usize) -> Result<usize, u32> {
        while let Some(m) = self.mounted(id) {
            if !m.is_root(id) {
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
            let prefix = m.tree.nodes[m.first].name;
            parts.push(&m.node(dir).name[prefix.len()..]);
            dir = m.covered.ok_or(2u32)?;
        }
        let mut path = self.directory_path(dir)?.into_owned();
        for part in parts.into_iter().rev() {
            path.extend_from_slice(part);
        }
        Ok(Cow::Owned(path))
    }
    pub fn attach_tree(
        &mut self,
        target: usize,
        tree: Tree,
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
        let guard = if self.writable(target) {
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
        let m = Mount {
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
        if !lazy
            && (Rc::strong_count(&m.pin) > 1
                || self.3.edges.keys().any(|&key| slot(key) == Some(i)))
        {
            return Err(16);
        }
        self.3.edges.remove(&m.covered.take().unwrap());
        m._target = None;
        self.3.collect();
        Ok(())
    }
}
