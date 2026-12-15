// SPDX-License-Identifier: GPL-3.0-or-later
//! Sorted, immutable archive with optional mutable object grants.
//! The mutable file cache is separate from static archive references.
use alloc::{borrow::Cow, vec::Vec};
use trames_kernel::files::{
    open::{validate_path, Resolve, MAX_PATH},
    permission::Inode,
};

// Keep small launches in one 64 KiB block. Larger application
// archives grow into the boot heap's pre-mapped extent pool. Reserve
// enough IDs for one header per sector of the entire 36-bit IPA space.
// This is an ID partition only. Actual growth uses fallible allocation.
const INITIAL: usize = 1024;
const MAX: usize = (1usize << 36) / 512;
const USTAR_PATH: usize = 155 + 1 + 100;
pub const NULL: u32 = 0o020000;
pub const DIR: u32 = 0o040000;
pub const FILE: u32 = 0o100000;
pub const FIFO: u32 = 0o010000;
pub const SOCK: u32 = 0o140000;
pub const LINK: u32 = 0o120000;

pub type Node<'a> = NamedNode<&'a [u8]>;
type ArchiveNode = NamedNode<Cow<'static, [u8]>>;

#[derive(Clone, Copy)]
pub struct NamedNode<N> {
    pub name: N,
    pub data: &'static [u8],
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub time: u64,
}

impl<N> NamedNode<N> {
    fn with_name<T>(&self, name: T) -> NamedNode<T> {
        NamedNode {
            name,
            data: self.data,
            mode: self.mode,
            uid: self.uid,
            gid: self.gid,
            time: self.time,
        }
    }
    pub fn kind(&self) -> u32 {
        self.mode & 0o170000
    }
}
impl Node<'_> {
    pub fn inode(self) -> Inode {
        Inode {
            uid: self.uid,
            gid: self.gid,
            mode: self.mode,
            directory: self.kind() == DIR,
        }
    }
}

#[path = "cgroup.rs"]
mod cgroup;
#[path = "mounts.rs"]
mod mounts;
#[path = "proc_tasks.rs"]
mod proc_tasks;
#[path = "ramfs.rs"]
mod ramfs;
pub(crate) use mounts::index as mount_index;
pub(crate) use mounts::TaskRoot;
pub use mounts::Tree;
pub(crate) use ramfs::Retired;
#[path = "store.rs"]
mod store;
pub use store::{xattr_reply, Attribute, Edit, Entry, BLOCK_SIZE};
pub struct Root(Vec<ArchiveNode>, Option<store::Volume>, u64, mounts::Mounts);

fn field(bytes: &[u8]) -> &[u8] {
    bytes.split(|&b| b == 0).next().unwrap()
}
fn octal(bytes: &[u8]) -> Option<u64> {
    let digits = bytes.trim_ascii_start();
    let end = digits
        .iter()
        .position(|&b| b == 0 || b == b' ')
        .unwrap_or(digits.len());
    if end == 0 || digits[end..].iter().any(|&b| b != 0 && b != b' ') {
        return None;
    }
    let mut value = 0u64;
    for &c in &digits[..end] {
        if !(b'0'..=b'7').contains(&c) {
            return None;
        }
        value = value.checked_mul(8)?.checked_add(u64::from(c - b'0'))?;
    }
    Some(value)
}

impl Root {
    // Restricted ustar or GNU short-name input. Fail the entire mount on
    // unsupported records, collisions or a missing parent directory.
    pub fn mount(mut bytes: &'static [u8]) -> Option<Self> {
        const _: () = assert!(size_of::<ArchiveNode>() * INITIAL <= 65536);
        let archive = bytes.len() as u64;
        let mut nodes = Vec::with_capacity(INITIAL);
        loop {
            let h = bytes.get(..512)?;
            if h.iter().all(|&b| b == 0) {
                if bytes.len() < 1024 || bytes.iter().any(|&b| b != 0) {
                    return None;
                }
                break;
            }
            let sum = h[..148]
                .iter()
                .chain(&h[156..])
                .map(|&b| u64::from(b))
                .sum::<u64>()
                + 8 * 32;
            if sum != octal(&h[148..156])? || &h[257..262] != b"ustar" || nodes.len() == MAX {
                return None;
            }
            let kind = match h[156] {
                b'0' | 0 => FILE,
                b'2' => LINK,
                b'5' => DIR,
                b'6' => FIFO,
                _ => return None,
            };
            let leaf = field(&h[..100]);
            let prefix = field(&h[345..500]);
            // Only POSIX ustar uses the prefix as part of the path.
            // Borrow ordinary names. Root owns and releases only joins.
            let name = if prefix.is_empty() {
                let path = leaf.strip_prefix(b".")?;
                Cow::Borrowed(if kind == DIR && path != b"/" {
                    path.strip_suffix(b"/").unwrap_or(path)
                } else {
                    path
                })
            } else {
                if h[262] != 0 || &h[263..265] != b"00" || leaf.is_empty() {
                    return None;
                }
                let prefix = prefix.strip_prefix(b".")?;
                let mut path = Vec::with_capacity(prefix.len() + 1 + leaf.len());
                path.extend_from_slice(prefix);
                path.push(b'/');
                path.extend_from_slice(leaf);
                if kind == DIR && path.ends_with(b"/") {
                    path.pop();
                }
                Cow::Owned(path)
            };
            if !name.starts_with(b"/")
                || name.as_ref() != b"/"
                    && name[1..]
                        .split(|&b| b == b'/')
                        .any(|p| matches!(p, b"" | b"." | b".."))
            {
                return None;
            }
            let size = usize::try_from(octal(&h[124..136])?).ok()?;
            if size > bytes.len() - 512 || kind != FILE && size != 0 {
                return None;
            }
            let data = if kind == LINK {
                field(&h[157..257])
            } else {
                &bytes[512..512 + size]
            };
            if kind == LINK && data.is_empty() {
                return None;
            }
            nodes.try_reserve(1).ok()?;
            nodes.push(ArchiveNode {
                name,
                data,
                mode: kind | (octal(&h[100..108])? as u32 & 0o7777),
                uid: octal(&h[108..116])?.try_into().ok()?,
                gid: octal(&h[116..124])?.try_into().ok()?,
                time: octal(&h[136..148])?,
            });
            bytes = bytes.get(512 + size.next_multiple_of(512)..)?;
        }
        // Reserve the built-in devices in the Guest namespace. Archive
        // entries must never redirect a shell's implicit background I/O.
        if nodes
            .iter()
            .any(|n| n.name.as_ref() == b"/dev" && n.kind() == DIR)
        {
            #[cfg(target_arch = "aarch64")]
            let devices: &[&'static [u8]] = &[b"/dev/null", b"/dev/random", b"/dev/urandom"];
            #[cfg(not(target_arch = "aarch64"))]
            let devices: &[&'static [u8]] = &[b"/dev/null"];
            if nodes.len() + devices.len() > MAX {
                return None;
            }
            nodes.try_reserve(devices.len()).ok()?;
            for &name in devices {
                nodes.push(ArchiveNode {
                    name: Cow::Borrowed(name),
                    data: &[],
                    mode: NULL | 0o666,
                    uid: 0,
                    gid: 0,
                    time: 0,
                });
            }
        }
        // The dynamic ARM profile resolves numeric fdinfo leaves from
        // the active table. Mount its directories before assigning IDs.
        let builtin_proc = !nodes.iter().any(|n| {
            n.name.starts_with(b"/proc/") || n.name.as_ref() == b"/proc" && n.kind() != DIR
        });
        if builtin_proc {
            for &node in mounts::PROC {
                if nodes.iter().any(|n| n.name == node.name) {
                    continue;
                }
                if nodes.len() == MAX {
                    return None;
                }
                nodes.try_reserve(1).ok()?;
                nodes.push(node.with_name(Cow::Borrowed(node.name)));
            }
        }
        nodes.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        if nodes.first()?.name.as_ref() != b"/"
            || nodes[0].kind() != DIR
            || nodes.windows(2).any(|w| w[0].name == w[1].name)
        {
            return None;
        }
        let root = Self(nodes, None, archive, mounts::Mounts::new(builtin_proc));
        for node in &root.0[1..] {
            let parent = root.find(parent(&node.name)).ok()?;
            if root.node(parent).kind() != DIR {
                return None;
            }
        }
        Some(root)
    }

    pub fn archive_size(&self) -> (u64, u64) {
        (self.2, self.0.len() as u64)
    }

    // Install only before attaching a writable overlay or issuing any
    // descriptors. Later insertions could invalidate live node indices.
    #[cfg(target_arch = "aarch64")]
    pub fn add_tty(&mut self) -> Option<usize> {
        if self.1.is_some()
            || self.0.len() >= MAX
            || self.node(self.find(b"/dev").ok()?).kind() != DIR
        {
            return None;
        }
        let id = self
            .0
            .binary_search_by(|n| n.name.as_ref().cmp(b"/dev/tty"))
            .err()?;
        self.0.try_reserve(1).ok()?;
        self.0.insert(
            id,
            ArchiveNode {
                name: Cow::Borrowed(b"/dev/tty"),
                data: &[],
                mode: NULL | 0o666,
                uid: 0,
                gid: 0,
                time: 0,
            },
        );
        Some(id)
    }
    pub fn node(&self, id: usize) -> Node<'_> {
        if let Some(v) = &self.1 {
            if let Some(slot) = id.checked_sub(v.base) {
                return v.node(slot);
            }
        }
        if self.proc_numeric(id) {
            return self.proc_node(id);
        }
        if id >= MAX {
            return self.mounted(id).unwrap().node(self, id);
        }
        self.0[id].with_name(&self.0[id].name)
    }
    fn archive_node(&self, id: usize) -> Node<'_> {
        let mut node = self.0[id].with_name(self.0[id].name.as_ref());
        if let Some(v) = self.1.as_ref().filter(|v| v.dir == id) {
            (node.mode, node.uid, node.gid) = v.original;
        }
        node
    }
    fn find(&self, name: &[u8]) -> Result<usize, u32> {
        self.0
            .binary_search_by(|n| n.name.as_ref().cmp(name))
            .map_err(|_| 2)
    }

    fn parent_id(&self, dir: usize) -> Result<usize, u32> {
        if let Some(v) = &self.1 {
            if dir >= v.base {
                return Ok(v.parent(dir));
            }
        }
        if self.proc_numeric(dir) && !self.mount_root(dir) {
            return self.proc_parent(dir);
        }
        if self.mounted(dir).is_some() {
            return self.view_parent(dir);
        }
        self.find(parent(self.node(dir).name))
    }
    // The open dentry determines deletion, even when another hardlink
    // is still reachable. Never look the old name up in the new directory.
    pub(crate) fn file_label(&self, mut id: usize) -> Result<Cow<'_, [u8]>, u32> {
        if let Some(label) = self.ram(id).and_then(|r| r.memfd_target(id)) {
            return Ok(Cow::Borrowed(label));
        }
        let mut path = Vec::new();
        while let Some(part) = self.detached_name(id) {
            path.push(part);
            id = self.parent_id(id)?;
        }
        let base = self.task_path(id, false)?;
        if path.is_empty() && self.ram(id).and_then(|r| r.tmp_label(id)).is_none() {
            return Ok(base);
        }
        let mut label = base.into_owned();
        for part in path.into_iter().rev() {
            if !label.ends_with(b"/") {
                label.push(b'/');
            }
            label.extend_from_slice(part);
        }
        label.extend_from_slice(b" (deleted)");
        Ok(Cow::Owned(label))
    }
    pub fn directory_path(&self, mut dir: usize) -> Result<alloc::borrow::Cow<'_, [u8]>, u32> {
        if let Some(v) = &self.1 {
            if dir >= v.base {
                let mut names = Vec::new();
                while dir != v.dir {
                    let name = self.node(dir).name;
                    if name.is_empty() {
                        return Err(2);
                    }
                    names.push(name);
                    dir = v.parent(dir)
                }
                let mut path = self.node(dir).name.to_vec();
                for part in names.into_iter().rev() {
                    path.push(b'/');
                    path.extend_from_slice(part)
                }
                return Ok(Cow::Owned(path));
            }
        }
        if self.mounted(dir).is_some() {
            return self.view_path(dir);
        }
        Ok(Cow::Borrowed(self.node(dir).name))
    }
    pub fn child(&self, dir: usize, part: &[u8]) -> Result<usize, u32> {
        self.lookup_child(dir, part).map(|id| self.3.cross(id))
    }
    fn lookup_child(&self, dir: usize, part: &[u8]) -> Result<usize, u32> {
        if let Some(found) = self.proc_child(dir, part) {
            return found;
        }
        if let Some(m) = self.mounted(dir) {
            return m.child(self, dir, part);
        }
        if let Some(v) = &self.1 {
            if dir == v.dir || dir >= v.base {
                return v.child(dir, part);
            }
        }
        self.archive_child(dir, part)
    }
    fn archive_child(&self, dir: usize, part: &[u8]) -> Result<usize, u32> {
        let mut name = [0; USTAR_PATH];
        let base = if dir == 0 {
            &[][..]
        } else {
            self.node(dir).name
        };
        let end = base.len() + 1 + part.len();
        if end > name.len() {
            return Err(2);
        }
        name[..base.len()].copy_from_slice(base);
        name[base.len()] = b'/';
        name[base.len() + 1..end].copy_from_slice(part);
        self.find(&name[..end])
    }
    // Cookies index slots independently of the user buffer size.
    pub fn next(&self, dir: usize, pos: u64) -> Option<(usize, &[u8], u64)> {
        if pos >= 2 && self.proc_numeric(dir) {
            return self.proc_next(dir, pos);
        }
        self.fixed_next(dir, pos)
            .or_else(|| self.proc_next(dir, pos))
    }
    fn fixed_next(&self, dir: usize, pos: u64) -> Option<(usize, &[u8], u64)> {
        let path = self.node(dir).name;
        if path.is_empty() {
            return None;
        }
        match pos {
            0 => return Some((dir, b".", 1)),
            1 => return Some((self.parent_id(dir).ok()?, b"..", 2)),
            _ => {}
        }
        if let Some(v) = &self.1 {
            if dir == v.dir || dir >= v.base {
                return v.next(dir, (pos as usize - 2).saturating_sub(v.base));
            }
        }
        if let Some(m) = self.mounted(dir) {
            return m.next(self, dir, pos);
        }
        self.archive_next(dir, pos)
    }
    fn archive_next(&self, dir: usize, pos: u64) -> Option<(usize, &[u8], u64)> {
        let path = self.node(dir).name;
        let mut i = (pos as usize - 2).max(dir + 1);
        while let Some(node) = self.0.get(i) {
            let suffix = node.name.strip_prefix(path)?;
            if let Some(name) = if dir == 0 {
                Some(suffix)
            } else {
                suffix.strip_prefix(b"/")
            } {
                if !name.contains(&b'/') {
                    return Some((i, name, i as u64 + 3));
                }
            }
            i += 1;
        }
        None
    }

    // A bounded suffix buffer avoids allocating a Vec for every component.
    // Follow ".." only after resolving links, never above the volume root.
    // Capture only a missing final component, after expanding symlinks.
    // The caller may create it without a second walk of the original path.
    pub fn walk(
        &self,
        start: usize,
        path: &[u8],
        follow: bool,
        search: impl Fn(Inode) -> Result<u32, u32>,
        missing: Option<&mut Option<(usize, Vec<u8>)>>,
        descriptor: impl Fn(&[u8]) -> Result<usize, u32>,
    ) -> Result<usize, u32> {
        self.walk_policy(
            start,
            path,
            (follow, Resolve::new(0).unwrap()),
            search,
            missing,
            descriptor,
        )
    }

    pub(crate) fn walk_policy(
        &self,
        start: usize,
        path: &[u8],
        (follow, policy): (bool, Resolve),
        search: impl Fn(Inode) -> Result<u32, u32>,
        mut missing: Option<&mut Option<(usize, Vec<u8>)>>,
        descriptor: impl Fn(&[u8]) -> Result<usize, u32>,
    ) -> Result<usize, u32> {
        use trames_kernel::files::Errno;
        let error = |e| Errno::open(e).0;
        validate_path(path).map_err(error)?;
        let root = if policy.in_root() {
            start
        } else {
            self.absolute_root()
        };
        let mut current = if path[0] == b'/' {
            policy.leave_base().map_err(error)?;
            root
        } else {
            start
        };
        let crossing = |from, to| {
            if policy.no_xdev() && from != to {
                let identity = |id| {
                    self.mounted(id)
                        .map(|m| Ok(m.serial))
                        .unwrap_or_else(|| Err(self.device(id)))
                };
                if identity(from) != identity(to) {
                    return Err(18u32);
                }
            }
            Ok(to)
        };
        let magic = |from, to| {
            if let Some(e) = policy.magic_error() {
                return Err(error(e));
            }
            crossing(from, to)
        };
        let mut pending = [0u8; MAX_PATH];
        let mut pos = MAX_PATH - path.len();
        pending[pos..].copy_from_slice(path);
        let mut links = 0;
        while pos < MAX_PATH {
            let dir = self.node(current);
            if dir.kind() != DIR {
                return Err(20);
            }
            let fsuid = search(dir.inode())?;
            while pos < MAX_PATH && pending[pos] == b'/' {
                pos += 1
            }
            let begin = pos;
            while pos < MAX_PATH && pending[pos] != b'/' {
                pos += 1
            }
            let part = &pending[begin..pos];
            match part {
                b"" | b"." => continue,
                b".." => {
                    if policy.scoped() && current == start {
                        policy.leave_base().map_err(error)?;
                    } else if current != root {
                        current = crossing(current, self.parent_id(current)?)?;
                    }
                    continue;
                }
                _ if part.len() > 255 => return Err(36),
                _ => {}
            }
            // /proc/self/fd jumps to a pinned path, even if the name was
            // renamed or overmounted. Never re-resolve its printable name.
            if dir.name == b"/proc/self/fd" && (pos < MAX_PATH || follow) {
                policy.check_link(links, false).map_err(|_| 40u32)?;
                if self
                    .mounted(current)
                    .is_some_and(|m| m.flags & trames_kernel::files::mount::MS_NOSYMFOLLOW != 0)
                {
                    return Err(40);
                }
                links += 1;
                if policy.cached() {
                    return Err(11);
                }
                current = magic(current, descriptor(part)?)?;
                continue;
            }
            let child = self.child(current, part);
            if policy.cached() && self.query_needed() {
                self.discard_query();
                return Err(11);
            }
            let next = match child {
                Err(2) if pos == MAX_PATH => {
                    if let Some(slot) = missing.take() {
                        *slot = Some((current, part.to_vec()))
                    }
                    return Err(2);
                }
                result => result?,
            };
            crossing(current, next)?;
            let node = self.node(next);
            if node.kind() == LINK && (pos < MAX_PATH || follow) {
                if self
                    .mounted(next)
                    .is_some_and(|m| m.flags & trames_kernel::files::mount::MS_NOSYMFOLLOW != 0)
                {
                    return Err(40);
                }
                // As in Hosted, a sticky world-writable directory
                // protects the final link even from a privileged follower.
                if pos == MAX_PATH
                    && dir.mode & 0o1002 == 0o1002
                    && node.uid != fsuid
                    && node.uid != dir.uid
                {
                    return Err(13);
                }
                policy.check_link(links, false).map_err(|_| 40u32)?;
                links += 1;
                if let Some(target) = self.exe_target(next, None) {
                    if policy.cached() {
                        return Err(11);
                    }
                    current = magic(next, target?)?;
                    continue;
                }
                let target = self.link_data(next);
                if target.is_empty() {
                    return Err(2);
                }
                if target.len() >= pos {
                    return Err(36);
                }
                let end = pos;
                pos -= target.len();
                pending[pos..end].copy_from_slice(target);
                if target[0] == b'/' {
                    policy.leave_base().map_err(error)?;
                    current = crossing(next, root)?;
                }
            } else {
                current = next
            }
        }
        Ok(current)
    }
}

fn parent(path: &[u8]) -> &[u8] {
    &path[..path.iter().rposition(|&b| b == b'/').unwrap().max(1)]
}
