// SPDX-License-Identifier: GPL-3.0-or-later
//! Boot namespace. An attachment owns a view of a fixed kernel tree.
//! No pathname, device or mount request crosses the provider boundary.
use super::{cgroup, parent, ramfs::Ram, Node, Root, Vec, DIR, FILE, MAX, NULL};
use crate::files::pty::Instance;
use alloc::{borrow::Cow, boxed::Box, collections::BTreeMap, rc::Rc};
use trames_kernel::files::{mount::*, terminal::devpts::DevptsOptions};

#[path = "mount_backing.rs"]
mod backing;
#[path = "mount_pivot.rs"]
mod pivot;
pub(crate) use pivot::TaskRoot;
const TOP: usize = usize::MAX;
use backing::{lane, ARCHIVE, STORE};
#[path = "mount_propagation.rs"]
mod events;
#[path = "mount_namespace.rs"]
mod namespace;
use namespace::View;
#[path = "mount_list.rs"]
mod list;
use events::State;
use propagation::Change;

// Reserve the first slot for anonymous shmem. Public slots grow on
// demand. No slot index or traversal bitmap defines namespace policy.
const SHMEM: usize = 0;
pub(super) const FIXED: usize = 32;
pub(super) const RAM_WIDTH: usize = 4096;
// ID stride, not an allocation. Leave room for devpts and numeric proc
// leaves without shrinking the number of pinned process records.
pub(super) const WIDTH: usize = MAX;
pub(super) const BUILTIN: usize = MAX + (1usize << 32) * WIDTH;
pub(super) const STORE_BASE: usize = BUILTIN + WIDTH;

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
    entry(b"/sys/kernel/uevent_seqnum", FILE | 0o444, b""),
    entry(b"/sys/devices/system/cpu/cpu0/uevent", FILE | 0o644, b""),
];
const DEV: &[Node] = &[
    entry(b"/dev", DIR | 0o755, b""),
    entry(b"/dev/null", NULL | 0o666, b""),
    entry(b"/dev/random", NULL | 0o666, b""),
    entry(b"/dev/urandom", NULL | 0o666, b""),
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
        b"nodev\tproc\nnodev\tsysfs\nnodev\tdevtmpfs\nnodev\ttmpfs\nnodev\tdevpts\nnodev\tcgroup2\n",
    ),
    entry(b"/proc/meminfo", FILE|0o444,b""),
    entry(b"/proc/uptime", FILE|0o444,b""),
    entry(b"/proc/loadavg", FILE|0o444,b""),
    entry(b"/proc/self/comm", FILE | 0o444, b""),
    entry(b"/proc/self/stat", FILE | 0o444, b""),
    entry(b"/proc/self/status", FILE | 0o444, b""),
    dir(b"/proc/self"),
    entry(b"/proc/self/maps", FILE | 0o444, b""),
    entry(b"/proc/self/auxv", FILE | 0o400, b""),
    entry(b"/proc/self/exe", super::LINK | 0o777, b""),
    dir(b"/proc/self/fd"),
    dir(b"/proc/self/fdinfo"),
    entry(b"/proc/self/cgroup", FILE | 0o444, b""),
    entry(b"/proc/self/mountinfo", FILE | 0o444, b""),
    entry(b"/proc/self/mounts", FILE | 0o444, b""),
    entry(b"/proc/self/oom_score", FILE | 0o444, b""),
    entry(b"/proc/self/oom_score_adj", FILE | 0o644, b""),
    entry(b"/proc/mounts", super::LINK | 0o777, b"self/mounts"),
    dir(b"/proc/sys"),
    dir(b"/proc/sys/vm"),
    entry(b"/proc/sys/vm/max_map_count", FILE | 0o644, b""),
    dir(b"/proc/sys/fs"),
    entry(b"/proc/sys/fs/file-max", FILE | 0o644, b""),
    entry(b"/proc/sys/fs/file-nr", FILE | 0o444, b""),
    entry(b"/proc/sys/fs/mount-max", FILE | 0o644, b""),
    entry(b"/proc/sys/fs/nr_open", FILE | 0o644, b""),
    entry(b"/proc/sys/fs/pipe-max-size", FILE | 0o644, b""),
    entry(b"/proc/sys/fs/pipe-user-pages-hard", FILE | 0o644, b""),
    entry(b"/proc/sys/fs/pipe-user-pages-soft", FILE | 0o644, b""),
    dir(b"/proc/sys/kernel"),
    entry(b"/proc/sys/kernel/cap_last_cap", FILE | 0o444, b""),
    entry(b"/proc/sys/kernel/hostname", FILE | 0o644, b""),
    entry(b"/proc/sys/kernel/domainname", FILE | 0o644, b""),
    entry(b"/proc/sys/kernel/ostype", FILE | 0o444, b""),
    entry(b"/proc/sys/kernel/osrelease", FILE | 0o444, b""),
    entry(b"/proc/sys/kernel/version", FILE | 0o444, b""),
    entry(b"/proc/sys/kernel/pid_max", FILE | 0o644, b""),
    entry(b"/proc/sys/kernel/threads-max", FILE | 0o644, b""),
    dir(b"/proc/sys/kernel/random"),
    entry(b"/proc/sys/kernel/random/boot_id", FILE | 0o444, b""),
    entry(b"/proc/sys/kernel/random/uuid", FILE | 0o444, b""),
    entry(b"/proc/sys/kernel/random/entropy_avail", FILE | 0o444, b""),
    entry(b"/proc/sys/kernel/random/poolsize", FILE | 0o444, b""),
    entry(b"/proc/sys/kernel/random/write_wakeup_threshold", FILE | 0o644, b""),
    entry(b"/proc/sys/kernel/random/urandom_min_reseed_secs", FILE | 0o644, b""),
    dir(b"/proc/sys/kernel/keys"),
    entry(b"/proc/sys/kernel/keys/maxkeys", FILE | 0o644, b""),
    entry(b"/proc/sys/kernel/keys/root_maxkeys", FILE | 0o644, b""),
    entry(b"/proc/sys/kernel/keys/maxbytes", FILE | 0o644, b""),
    entry(b"/proc/sys/kernel/keys/root_maxbytes", FILE | 0o644, b""),
    dir(b"/proc/sys/net"),
    dir(b"/proc/sys/net/core"),
    entry(b"/proc/sys/net/core/somaxconn", FILE | 0o644, b""),
    dir(b"/proc/sys/net/unix"),
    entry(b"/proc/sys/net/unix/max_dgram_qlen", FILE | 0o644, b""),
];
const CGROUP: &[Node] = &[dir(b"/cgroup2")];
const TMP: &[Node] = &[dir(b"/tmpfs")];
const _: () = assert!(SYS.len() <= FIXED && DEV.len() <= FIXED);

#[derive(Clone, Copy)]
pub struct Tree {
    pub magic: u64,
    pub device: u64,
    pts: Option<DevptsOptions>,
    options: Option<trames_kernel::files::tmpfs::Options>,
    nodes: &'static [Node<'static>],
}
impl Tree {
    pub fn kind(&self) -> &'static [u8] {
        match self.nodes[0].name {
            b"/" => b"trames",
            b"/cgroup2" => b"cgroup2",
            b"/sys" => b"sysfs",
            b"/dev" => b"devtmpfs",
            b"/proc" => b"proc",
            b"/dev/pts" => b"devpts",
            _ => b"tmpfs",
        }
    }
    pub fn new(
        kind: &[u8],
        data: &[u8],
        owner: trames_kernel::files::permission::Inode,
    ) -> Result<Self, u32> {
        let (magic, device, nodes) = match kind {
            b"cgroup2" => (cgroup::MAGIC, 14, CGROUP),
            b"sysfs" => (0x62656572, 12, SYS),
            b"proc" => (0x9fa0, 11, PROC),
            b"tmpfs" => (0x01021994, 0, TMP),
            b"devtmpfs" => (0x01021994, 13, DEV),
            b"devpts" => (0x1cd1, 0, PTS),
            _ => return Err(19),
        };
        let options = if matches!(kind, b"tmpfs" | b"devtmpfs") {
            // tmpfs quotas are logical limits against MemTotal. The
            // allocator independently admits each actual resident page.
            let memory = crate::memory::usage().0 as u64;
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
            if kind == b"cgroup2" {
                cgroup::options(data)?
            } else if kind != b"devpts" && !data.is_empty() {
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
    pts: Option<u64>,
    space: u64,
    pub ram: Option<u64>,
    _source: Option<Rc<()>>,
    pub flags: u64,
    pub serial: u64,
    first: usize,
    covered: Option<usize>,
    _target: Option<Rc<()>>,
    pub pin: Rc<()>,
    // A context owns the filesystem independently of a mount descriptor.
    // It keeps a detached tree alive but does not prevent umount.
    pub context: Rc<()>,
    pub writers: Rc<()>,
    movable: bool,
    state: State,
}
fn base(slot: usize) -> usize {
    MAX + slot * WIDTH
}
fn slot(id: usize) -> Option<usize> {
    (MAX..BUILTIN).contains(&id).then(|| (id - MAX) / WIDTH)
}
pub(crate) fn index(id: usize) -> usize {
    (id - MAX) % WIDTH
}
impl Mount {
    pub fn writers_active(&self) -> bool {
        Rc::strong_count(&self.writers) > 1
    }
    fn busy(&self) -> bool {
        Rc::strong_count(&self.pin) > 1
    }
    // Kernel tree aliases share inode identity independent of attachment.
    pub(super) fn number(&self, owner: &Root, id: usize) -> u64 {
        if self.tree.device == ARCHIVE {
            return (index(id) + 1) as u64;
        }
        if self.tree.device == STORE {
            return owner.number(owner.grant_id(id));
        }
        if self.tree.magic == cgroup::MAGIC {
            return owner.3.domains.number(id);
        }
        if let Some(r) = owner.ram(id) {
            return r.number(id);
        }
        (self.tree.device << 48) | (index(id) + 1) as u64
    }
    pub fn is_root(&self, id: usize) -> bool {
        index(id) == self.first
    }
    pub(super) fn node<'a>(&'a self, owner: &'a Root, id: usize) -> Node<'a> {
        if self.tree.device == ARCHIVE {
            return owner.archive_node(index(id));
        }
        if self.tree.device == STORE {
            return owner.node(owner.grant_id(id));
        }
        if let Some(r) = owner.ram(id) {
            return r.node(id);
        }
        if self.tree.magic == cgroup::MAGIC {
            return owner.3.domains.node(id);
        }
        if let Some(pts) = owner.pts(id) {
            return pts.node(id);
        }
        self.tree.nodes[index(id)]
    }
    fn local(&self, id: usize, i: usize) -> usize {
        id - index(id) + i
    }
    pub(super) fn child(&self, owner: &Root, dir: usize, part: &[u8]) -> Result<usize, u32> {
        if self.tree.device == ARCHIVE {
            let real = index(dir);
            if owner.3.builtin_proc && owner.node(real).name == b"/proc" {
                return Err(2);
            }
            return owner.archive_child(real, part).map(|i| self.local(dir, i));
        }
        if self.tree.device == STORE {
            return owner
                .1
                .as_ref()
                .unwrap()
                .child(owner.grant_id(dir), part)
                .map(|id| owner.in_view(dir, id));
        }
        if let Some(pts) = owner.pts(dir) {
            return pts.child(dir, part).ok_or(2);
        }
        if self.tree.magic == cgroup::MAGIC {
            return owner.3.domains.child(dir, part);
        }
        if let Some(r) = owner.ram(dir) {
            if let Some(id) = r.child(dir, part) {
                return Ok(id);
            }
            if !self.is_root(dir) || self.first != 0 {
                return Err(2);
            }
        }
        let path = self.node(owner, dir).name;
        self.tree
            .nodes
            .iter()
            .position(|n| {
                parent(n.name) == path && n.name.rsplit(|&b| b == b'/').next() == Some(part)
            })
            .map(|i| self.local(dir, i))
            .ok_or(2)
    }
    pub(super) fn next<'a>(
        &'a self,
        owner: &'a Root,
        dir: usize,
        pos: u64,
    ) -> Option<(usize, &'a [u8], u64)> {
        if self.tree.magic == cgroup::MAGIC {
            return owner.3.domains.next(dir, pos);
        }
        if self.tree.device == ARCHIVE {
            let real = index(dir);
            if owner.3.builtin_proc && owner.node(real).name == b"/proc" {
                return None;
            }
            return owner
                .archive_next(real, pos)
                .map(|(i, name, next)| (self.local(dir, i), name, next));
        }
        if self.tree.device == STORE {
            let v = owner.1.as_ref().unwrap();
            return v
                .next(
                    owner.grant_id(dir),
                    (pos as usize - 2).saturating_sub(v.base),
                )
                .map(|(id, name, next)| (owner.in_view(dir, id), name, next));
        }
        if (!self.is_root(dir) || self.first != 0) && self.ram.is_some() {
            return owner.ram(dir)?.next(dir, pos);
        }
        let path = self.node(owner, dir).name;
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
            .or_else(|| owner.pts(dir)?.next(dir, pos))
            .or_else(|| owner.ram(dir)?.next(dir, pos))
    }
}
#[derive(Default)]
pub(super) struct Mounts {
    pub(super) builtin_proc: bool,
    pub(super) processes: super::proc_tasks::Processes,
    pub(super) domains: cgroup::Domains,
    slots: Vec<Option<Box<Mount>>>,
    next_free: usize,
    // A bind or cloned tree has its own flags and namespace edges. Its
    // filesystem stays in this single-owner table until the last view dies.
    rams: BTreeMap<u64, alloc::boxed::Box<Ram>>,
    terminals: BTreeMap<u64, alloc::boxed::Box<Instance>>,
    edges: BTreeMap<(u64, usize), usize>,
    current: u64,
    boundary: Option<TaskRoot>,
    views: BTreeMap<u64, View>,
    serial: u64,
    next_group: u64,
}
impl Mounts {
    pub(super) fn new(builtin_proc: bool) -> Self {
        Self {
            builtin_proc,
            slots: Vec::from([None]),
            next_free: 1,
            views: BTreeMap::from([(0, View::initial())]),
            ..Self::default()
        }
    }
    pub(super) fn cross(&self, mut id: usize) -> usize {
        while let Some(&root) = self.edges.get(&Self::key(self.current, id)) {
            id = root;
        }
        id
    }
    // Preserve detached subtrees as a unit, including their internal edges,
    // while any open description or cwd can still traverse them.
    fn children(&self, i: usize) -> impl Iterator<Item = usize> + '_ {
        self.edges
            .range((0, base(i))..(0, base(i + 1)))
            .map(|(_, &child)| slot(child).unwrap())
    }
    fn group(&self, mut i: usize) -> Option<usize> {
        loop {
            let m = self.slots[i].as_ref().unwrap();
            i = slot(match m.covered {
                Some(id) => id,
                None => return Some(i),
            })?;
        }
    }
    fn inside(&self, mut i: usize, ancestor: usize) -> bool {
        loop {
            if i == ancestor {
                return true;
            }
            let Some(parent) = self.slots[i].as_ref().unwrap().covered.and_then(slot) else {
                return false;
            };
            i = parent;
        }
    }
    fn collect(&mut self) {
        self.collect_views();
        if !self
            .slots
            .iter()
            .skip(1)
            .flatten()
            .any(|m| m.covered.is_none())
        {
            return;
        }
        let mut keep = alloc::vec![false;self.slots.len()];
        keep[SHMEM] = true;
        let groups = self.roots();
        for (i, item) in self.slots.iter().enumerate() {
            if let Some(m) = item {
                if m.busy() || Rc::strong_count(&m.context) > 1 {
                    keep[groups[i]] = true;
                }
            }
        }
        for (i, m) in self.slots.iter().enumerate() {
            if m.as_ref().is_some_and(|m| m.covered.is_some()) && groups[i] == i {
                keep[i] = true;
            }
        }
        let mut lost_group = false;
        for (i, item) in self.slots.iter_mut().enumerate() {
            if item.is_some() && !keep[groups[i]] {
                self.next_free = self.next_free.min(i);
                let removed = item.take().unwrap();
                lost_group |= removed.state.shared.is_some();
                if let Some(id) = removed.covered {
                    self.edges.remove(&Self::key(removed.space, id));
                }
            }
        }
        if lost_group {
            self.normalize_groups();
        }
        self.terminals
            .retain(|key, _| self.slots.iter().flatten().any(|m| m.pts == Some(*key)));
        self.rams
            .retain(|key, _| self.slots.iter().flatten().any(|m| m.ram == Some(*key)));
    }
}
impl Root {
    // A matching name in a supplied archive, tmpfs or volume must never
    // grant access to kernel policy. Bind views keep the source identity.
    pub(crate) fn proc_sys_path(&self, id: usize) -> Option<&[u8]> {
        if id < MAX {
            if !self.3.builtin_proc {
                return None;
            }
        } else if self.mounted(id)?.tree.magic != 0x9fa0 {
            return None;
        }
        let name = self.node(id).name;
        (name == b"/proc/sys" || name.starts_with(b"/proc/sys/")).then_some(name)
    }
    // Resolve by mounted tree and original node, including bind views.
    pub fn uevent_file(&self, id: usize) -> Option<bool> {
        if self.mounted(id)?.tree.magic != 0x62656572 {
            return None;
        }
        match self.node(id).name {
            b"/sys/devices/system/cpu/cpu0/uevent" => Some(true),
            b"/sys/kernel/uevent_seqnum" => Some(false),
            _ => None,
        }
    }
    pub fn cover(&self, id: usize) -> usize {
        self.3.cross(id)
    }
    pub fn mounted(&self, id: usize) -> Option<&Mount> {
        self.3.slots.get(slot(id)?)?.as_deref()
    }
    pub fn pts(&self, id: usize) -> Option<&Instance> {
        self.3.terminals.get(&self.mounted(id)?.pts?).map(|p| &**p)
    }
    pub fn pts_mut(&mut self, id: usize) -> Option<&mut Instance> {
        let key = self.mounted(id)?.pts?;
        self.3.terminals.get_mut(&key).map(|p| &mut **p)
    }
    pub fn dev_pts(&self, id: usize) -> Result<usize, u32> {
        let m = self.mounted(id).ok_or(19u32)?;
        let dir = self.cover(m.child(self, m.local(id, 0), b"pts").map_err(|_| 19u32)?);
        self.pts(dir).and_then(|p| p.child(dir, b"ptmx")).ok_or(19)
    }
    pub fn shared_bytes(&self) -> u64 {
        // Bind mounts refer to one Ram. Its allocated file bytes are
        // already charged to the arena or the shared frame pool.
        self.3
            .rams
            .values()
            .map(|ram| {
                let c = ram.capacity();
                c.bytes - c.available
            })
            .sum()
    }
    pub fn ram_root(&self, id: usize) -> Option<&Ram> {
        self.3.rams.get(&self.mounted(id)?.ram?).map(|r| r.as_ref())
    }
    pub fn ram(&self, id: usize) -> Option<&Ram> {
        let r = self.ram_root(id)?;
        (!(1..FIXED).contains(&index(id))).then_some(r)
    }
    pub(super) fn grant_busy(&self, flags: Option<u64>) -> bool {
        self.3.slots.iter().flatten().any(|m| {
            m.tree.device == STORE
                && flags.is_none_or(|flags| flags & MS_RDONLY != 0 && m.writers_active())
        })
    }
    pub fn read_only(&self, id: usize) -> bool {
        self.volume_flags(id)
            .is_some_and(|flags| flags & MS_RDONLY != 0)
            || self
                .mounted(id)
                .is_some_and(|m| m.tree.device == ARCHIVE || m.flags & MS_RDONLY != 0)
            || self.ram_root(id).is_some_and(|r| r.readonly)
    }
    pub fn noexec(&self, id: usize) -> bool {
        self.volume_flags(id)
            .is_some_and(|flags| flags & MS_NOEXEC != 0)
            || self.mounted(id).is_some_and(|m| m.flags & MS_NOEXEC != 0)
    }
    pub fn ram_mut(&mut self, id: usize) -> Result<&mut Ram, u32> {
        if self.read_only(id) {
            return Err(30);
        }
        let m = self.3.slots[slot(id).ok_or(30u32)?].as_mut().ok_or(30u32)?;
        self.3
            .rams
            .get_mut(&m.ram.ok_or(30u32)?)
            .map(|r| r.as_mut())
            .ok_or(30)
    }
    pub fn reclaim_frames(&mut self) {
        self.reap_ram();
        for r in self.3.rams.values_mut() {
            r.reclaim_frames();
        }
    }
    pub fn reap_ram(&mut self) {
        self.3.collect();
        for r in self.3.rams.values_mut() {
            r.reap();
        }
    }
    /// Resolve only within the chosen view. Never interpret an inode
    /// supplied by a task as a table index or a provider token.
    pub fn by_number(&self, anchor: usize, ino: u64, connected: bool) -> Option<usize> {
        let m = self.mounted(anchor)?;
        let first = if connected { index(anchor) } else { m.first };
        if self.domain(anchor) {
            if connected && self.node(anchor).kind() != DIR && self.number(anchor) != ino {
                return None;
            }
            return self.3.domains.by_number(anchor, first, ino);
        }
        if let Some(r) = self.ram_root(anchor) {
            if let Some(id) = r.by_number(anchor, first, ino) {
                return Some(id);
            }
        }
        // Fixed sysfs and devtmpfs entries have no dynamic name slots.
        let root = m.tree.nodes.get(first)?.name;
        m.tree.nodes.iter().enumerate().find_map(|(i, n)| {
            let id = m.local(anchor, i);
            (self.number(id) == ino
                && (i == first
                    || n.name
                        .strip_prefix(root)
                        .is_some_and(|p| p.starts_with(b"/"))))
            .then_some(id)
        })
    }
    pub fn mount_root(&self, id: usize) -> bool {
        self.mounted(id).is_some_and(|m| m.is_root(id))
    }
    pub(super) fn view_parent(&self, mut id: usize) -> Result<usize, u32> {
        while let Some(m) = self.mounted(id) {
            if !m.is_root(id) {
                if m.tree.device == ARCHIVE {
                    return Ok(m.local(id, self.find(parent(self.node(id).name))?));
                }
                if m.tree.device == STORE {
                    return Ok(self.in_view(id, self.1.as_ref().unwrap().parent(self.grant_id(id))));
                }
                if m.tree.magic == cgroup::MAGIC {
                    return Ok(self.3.domains.parent(id));
                }
                if let Some(r) = self.ram(id) {
                    return Ok(r.parent(id));
                }
                if self.proc_numeric(id) {
                    return self.proc_parent(id);
                }
                let path = parent(m.node(self, id).name);
                let i = m
                    .tree
                    .nodes
                    .iter()
                    .position(|n| n.name == path)
                    .ok_or(2u32)?;
                return Ok(m.local(id, i));
            }
            let Some(target) = m.covered.filter(|&id| id != TOP) else {
                return Ok(id);
            };
            id = target;
        }
        self.parent_id(id)
    }
    pub(super) fn view_path(&self, mut dir: usize) -> Result<Cow<'_, [u8]>, u32> {
        let mut parts = Vec::new();
        while let Some(m) = self.mounted(dir) {
            if m.tree.device == STORE {
                parts.push(self.store_relative(dir, m.first)?);
            } else if m.tree.device == ARCHIVE && m.first == 0 {
                if index(dir) != 0 {
                    parts.push(self.node(dir).name.to_vec());
                }
            } else if m.tree.magic == cgroup::MAGIC {
                parts.push(self.3.domains.relative(dir, m.first)?)
            } else if let Some(r) = self.ram(dir) {
                parts.push(r.relative(dir, m.first)?);
            } else {
                let prefix = self.node(dir - index(dir) + m.first).name;
                parts.push(self.node(dir).name[prefix.len()..].to_vec());
            }
            dir = m.covered.ok_or(2u32)?;
        }
        let mut path = if dir == TOP {
            Vec::new()
        } else {
            self.directory_path(dir)?.into_owned()
        };
        for part in parts.into_iter().rev() {
            path.extend_from_slice(&part);
        }
        if path.is_empty() {
            path.push(b'/');
        }
        Ok(Cow::Owned(path))
    }
    fn target_pin(&self, target: usize) -> Result<Option<Rc<()>>, u32> {
        self.target_pin_in(self.3.current, target)
    }
    fn target_pin_in(&self, space: u64, target: usize) -> Result<Option<Rc<()>>, u32> {
        if target == 0 {
            return Err(16);
        }
        if self.node(target).name.is_empty() {
            return Err(2);
        }
        if self.3.edges.contains_key(&Mounts::key(space, target)) {
            return Err(16);
        }
        Ok(
            if self.writable(target) || self.domain(target) || self.proc_numeric(target) {
                self.pin(target)
            } else {
                None
            },
        )
    }
    pub fn attach_tree(&mut self, target: usize, tree: Tree, flags: u64) -> Result<(), u32> {
        if self.node(target).kind() != DIR {
            return Err(20);
        }
        let guard = self.target_pin(target)?;
        if slot(target).is_some_and(|i| !self.3.local(i)) {
            return Err(22);
        }
        let id = self.detached_tree(tree, None, flags)?;
        if flags & MS_RDONLY != 0 && self.ram_root(id).is_some() {
            self.reconfigure(id, &[], Some(true))?;
        }
        self.publish_tree(id, target, guard)
    }
    // One internal shmem instance for the lifetime of the Guest.
    pub fn shmem(&mut self, owner: trames_kernel::files::permission::Inode) -> Result<usize, u32> {
        let id = base(SHMEM);
        if self.mounted(id).is_some() {
            return Ok(id);
        }
        let mut tree = Tree::new(b"tmpfs", b"", owner)?;
        tree.device = 16;
        // Internal shmem is limited by the instance's physical grants,
        // independently of a mounted tmpfs or Hosted storage policy.
        tree.options.as_mut().unwrap().bytes = crate::memory::usage().0 as u64;
        self.new_tree(tree, None, MS_NOSUID | MS_NODEV, true)
    }

    // Allocate the instance and its stable id before publishing any edge.
    // The caller must acquire a descriptor/context reference or attach it
    // before yielding the file owner.
    pub fn detached_tree(
        &mut self,
        tree: Tree,
        source: Option<usize>,
        flags: u64,
    ) -> Result<usize, u32> {
        self.new_tree(tree, source, flags, false)
    }

    fn new_tree(
        &mut self,
        mut tree: Tree,
        source: Option<usize>,
        flags: u64,
        shmem: bool,
    ) -> Result<usize, u32> {
        if crate::arena::metadata_room() < 24576 {
            return Err(12);
        }
        self.3.collect();
        let i = if shmem {
            SHMEM
        } else {
            let i = self
                .3
                .slots
                .iter()
                .enumerate()
                .skip(self.3.next_free)
                .find(|(_, m)| m.is_none())
                .map_or(self.3.slots.len(), |(i, _)| i);
            if i == self.3.slots.len() {
                self.3.slots.try_reserve(1).map_err(|_| 12u32)?;
            }
            i
        };
        let first = source.map_or(0, index);
        self.3.serial += 1;
        if tree.device == 0 {
            tree.device = 64 + self.3.serial;
        }
        let ram = if let Some(src) = source {
            self.mounted(src).unwrap().ram
        } else {
            tree.options.map(|opts| {
                let key = self.3.serial;
                self.3.rams.insert(
                    key,
                    alloc::boxed::Box::new(Ram::new(base(i), key, opts, tree.nodes[0].name)),
                );
                key
            })
        };
        let source_pin = source.and_then(|id| {
            if self.store_view(id) {
                self.pin(self.grant_id(id))
            } else if self.domain(id) || self.proc_numeric(id) {
                self.pin(id)
            } else {
                self.ram(id).map(|r| r.pin(id))
            }
        });
        let m = Mount {
            space: self.3.current,
            pts: if let Some(src) = source {
                self.mounted(src).unwrap().pts
            } else {
                tree.pts.map(|o| {
                    let key = self.3.serial;
                    self.3
                        .terminals
                        .insert(key, alloc::boxed::Box::new(Instance::new(o)));
                    key
                })
            },
            ram,
            _source: source_pin,
            tree,
            flags,
            serial: self.3.serial + 16,
            first,
            covered: None,
            _target: None,
            context: Rc::new(()),
            writers: Rc::new(()),
            movable: !shmem,
            state: source
                .and_then(|id| self.mounted(id))
                .map(|m| m.state.clone())
                .unwrap_or_default(),
            pin: Rc::new(()),
        };
        if i >= self.3.slots.len() {
            self.3.slots.resize_with(i + 1, || None);
        }
        self.3.slots[i] = Some(Box::new(m));
        if !shmem {
            self.3.next_free = i + 1;
        }
        Ok(base(i) + first)
    }
    fn link_tree(&mut self, id: usize, target: usize, guard: Option<Rc<()>>) {
        self.link_in(self.3.current, id, target, guard);
    }
    fn link_in(&mut self, space: u64, id: usize, target: usize, guard: Option<Rc<()>>) {
        let m = self.3.slots[slot(id).unwrap()].as_mut().unwrap();
        if let Some(old) = m.covered.replace(target) {
            self.3.edges.remove(&Mounts::key(m.space, old));
        }
        m.space = space;
        m._target = guard;
        self.3.edges.insert(Mounts::key(space, target), id);
    }
    pub fn move_tree(&mut self, id: usize, target: usize) -> Result<(), u32> {
        if (self.node(id).kind() == DIR) != (self.node(target).kind() == DIR) {
            return Err(20);
        }
        let source = slot(id).ok_or(22u32)?;
        let m = self.mounted(id).ok_or(22u32)?;
        if !m.is_root(id) || m.covered == Some(TOP) || !m.movable {
            return Err(22);
        }
        if self.3.owner(source).is_some_and(|s| s != self.3.current)
            || slot(target)
                .and_then(|i| self.3.owner(i))
                .is_some_and(|s| s != self.3.current)
        {
            return Err(22);
        }
        if self.3.group(source).is_some_and(|g| g != source) {
            return Err(22);
        }
        if let Some(dest) = slot(target) {
            if self.3.inside(dest, source) {
                return Err(22);
            }
            if let Some(g) = self.3.group(dest) {
                if m.covered.is_some() || !self.3.slots[g].as_ref().unwrap().movable {
                    return Err(22);
                }
            }
        }
        if m.covered
            .is_some_and(|at| self.parent_state(at).shared.is_some())
        {
            return Err(22);
        }
        let guard = self.target_pin(target)?;
        self.publish_tree(id, target, guard)
    }
    fn clone_one(&mut self, id: usize) -> Result<usize, u32> {
        if slot(id).is_none() {
            return self.copy_launch(id, false);
        }
        let m = self.mounted(id).ok_or(22u32)?;
        if m.state.unbindable {
            return Err(22);
        }
        self.detached_tree(m.tree, Some(id), m.flags)
    }
    fn within(&self, mut target: usize, ancestor: usize) -> bool {
        if target == TOP || slot(target) != slot(ancestor) {
            return false;
        }
        if slot(target).is_none() {
            return self.launch_contains(target, ancestor);
        }
        while target != ancestor {
            if self.mount_root(target) {
                return false;
            }
            let Ok(dir) = self.view_parent(target) else {
                return false;
            };
            if dir == target {
                return false;
            }
            target = dir;
        }
        true
    }
    pub fn clone_tree(&mut self, id: usize, recursive: bool) -> Result<usize, u32> {
        Ok(self.copy_views(id, recursive)?[0].1)
    }
    fn copy_views(&mut self, id: usize, recursive: bool) -> Result<Vec<(usize, usize)>, u32> {
        let copy = self.clone_one(id)?;
        if !recursive {
            return Ok(Vec::from([(id, copy)]));
        }
        // Keep the incomplete tree private, including during slot collection.
        // On failure the temporary pin drops and the next collection reaps
        // every edge created below this root.
        let _guard = self.mounted(copy).unwrap().pin.clone();
        let mut views = Vec::from([(id, copy)]);
        let mut next = 0;
        while let Some(&(source, clone)) = views.get(next) {
            next += 1;
            for (dst, child) in self.copy_children(source, clone) {
                if self.parent_state(child).unbindable {
                    continue;
                }
                let pin = self.target_pin(dst)?;
                let member = self.clone_one(child)?;
                self.link_tree(member, dst, pin);
                views.push((child, member));
            }
        }
        Ok(views)
    }
    /// Collect all affected mounts before applying any attribute. Failure on
    /// a child must also leave the parent unchanged.
    pub fn change_mounts(
        &mut self,
        id: usize,
        recursive: bool,
        a: Attributes,
        check: impl Fn(&Self, u64) -> Result<(), u32>,
    ) -> Result<(), u32> {
        if slot(id)
            .and_then(|i| self.3.owner(i))
            .is_some_and(|s| s != self.3.current)
        {
            return Err(22);
        }
        let change = if a.propagation == 0 {
            None
        } else {
            Some(Change::decode(a.propagation).map_err(|e| e.0)?)
        };
        if slot(id).is_none() && (a.set | a.clear) != 0 {
            return Err(95);
        }
        let selected = self.selected(id, recursive)?;
        for (i, m) in self.3.slots.iter().enumerate() {
            let Some(m) = m else { continue };
            if !selected[i] {
                continue;
            }
            if a.set & !m.flags & MS_RDONLY != 0 && (m.ram.is_some() || m.tree.device == STORE) {
                if m.writers_active() {
                    return Err(16);
                }
                check(self, m.serial)?;
            }
        }
        if let Some(change) = change {
            self.apply_change(id, recursive, &selected, change)?;
        }
        for (i, m) in self.3.slots.iter_mut().enumerate() {
            if selected[i] {
                let m = m.as_mut().unwrap();
                m.flags = (m.flags & !a.clear) | a.set;
            }
        }
        Ok(())
    }
    pub fn reconfigure(
        &mut self,
        id: usize,
        data: &[u8],
        readonly: Option<bool>,
    ) -> Result<(), u32> {
        let key = self.mounted(id).ok_or(22u32)?.ram;
        if readonly == Some(true)
            && key.is_some()
            && self
                .3
                .slots
                .iter()
                .flatten()
                .any(|m| m.ram == key && m.writers_active())
        {
            return Err(16);
        }
        let m = self.3.slots[slot(id).ok_or(22u32)?].as_mut().ok_or(22u32)?;
        if !data.is_empty() {
            if let Some(key) = m.ram {
                self.3.rams.get_mut(&key).unwrap().reconfigure(data)?;
            } else if let Some(key) = m.pts {
                self.3
                    .terminals
                    .get_mut(&key)
                    .unwrap()
                    .reconfigure(DevptsOptions::parse(data).map_err(|e| e.0)?);
            } else if m.tree.magic == cgroup::MAGIC {
                cgroup::options(data)?
            } else {
                return Err(95);
            }
        }
        if let Some(ro) = readonly {
            if let Some(key) = m.ram {
                self.3.rams.get_mut(&key).unwrap().readonly = ro;
            } else {
                m.flags = (m.flags & !MS_RDONLY) | u64::from(ro);
            }
        }
        Ok(())
    }
    pub fn visible_mount(&self, id: usize) -> bool {
        self.launch_root(id) || self.attached(id).is_ok()
    }
    fn attached(&self, id: usize) -> Result<usize, u32> {
        let i = slot(id).ok_or(22u32)?;
        if !self.mount_root(id) || !self.3.local(i) {
            return Err(22);
        }
        Ok(i)
    }
    pub fn remount(&mut self, id: usize, options: Options, data: &[u8]) -> Result<(), u32> {
        let i = self.attached(id)?;
        let m = self.3.slots[i].as_ref().unwrap();
        let readonly = options.flags & MS_RDONLY != 0;
        if readonly && m.writers_active() {
            return Err(16);
        }
        // MS_REMOUNT changes the underlying tmpfs as well as this view.
        // MS_BIND limits the change (and writer check) to this attachment.
        if options.flags & BIND == 0 && (m.ram.is_some() || !data.is_empty()) {
            self.reconfigure(id, data, Some(readonly))?;
        }
        let m = self.3.slots[i].as_mut().unwrap();
        let times = if options.preserve_atime {
            m.flags & ATIME_FLAGS
        } else {
            0
        };
        m.flags = (options.flags & ATTRS) | times;
        Ok(())
    }
}
