// SPDX-License-Identifier: GPL-3.0-or-later
//! One unified hierarchy per boot namespace. Directory slots are relative
//! to the mount, membership and inode identities are independent of views.
use super::{mounts::index, Node, Root, Vec, DIR, FILE};
use alloc::{format, rc::Rc, vec};
use trames_kernel::files::cgroup::{pids_limit, PIDS_FILES};

pub(super) const MAGIC: u64 = 0x63677270;
const WIDTH: usize = 16;
const BASE: &[(&str, u32)] = &[
    ("", 0o755),
    ("cgroup.procs", 0o644),
    ("cgroup.threads", 0o644),
    ("cgroup.controllers", 0o444),
    ("cgroup.subtree_control", 0o644),
    ("cgroup.stat", 0o444),
    ("cgroup.events", 0o444),
    ("cgroup.type", 0o644),
];
const _: () = assert!(BASE.len() + PIDS_FILES.len() <= WIDTH);

pub(super) fn options(raw: &[u8]) -> Result<(), u32> {
    for key in raw.split(|&b| b == b',') {
        // No nested cgroup namespaces or memory controller in the boot profile.
        match key {
            b""
            | b"nsdelegate"
            | b"memory_recursiveprot"
            | b"memory_localevents"
            | b"favordynmods" => (),
            _ => return Err(22),
        }
    }
    Ok(())
}
fn parts(id: usize) -> (usize, usize) {
    let i = index(id);
    (i / WIDTH, i % WIDTH)
}
fn local(id: usize, g: usize, k: usize) -> usize {
    id - index(id) + g * WIDTH + k
}

#[derive(Default)]
struct Pids {
    max: Option<u64>,
    peak: u64,
    events: u64,
    local: u64,
    serial: u64,
}
#[derive(Default)]
struct Group {
    xattrs: trames_kernel::files::xattr::Attributes,
    name: Vec<u8>,
    parent: usize,
    pin: Rc<()>,
    serial: u64,
    enabled: bool,
    pids: Pids,
}
struct Member {
    slot: usize,
    tid: u32,
    pid: u32,
    group: usize,
}
pub(super) struct Domains {
    groups: Vec<Group>,
    tasks: Vec<Member>,
    serial: u64,
}
impl Default for Domains {
    fn default() -> Self {
        Self {
            groups: vec![Group {
                name: b"/".to_vec(),
                serial: 1,
                ..Default::default()
            }],
            tasks: vec![Member {
                slot: 0,
                tid: 1,
                pid: 1,
                group: 0,
            }],
            serial: 1,
        }
    }
}

impl Domains {
    fn here(&self, slot: usize) -> usize {
        self.tasks.iter().find(|t| t.slot == slot).unwrap().group
    }
    fn populated(&self, g: usize) -> bool {
        self.tasks.iter().any(|t| t.group == g)
    }
    fn enabled(&self, g: usize) -> bool {
        g == 0 || self.groups[self.groups[g].parent].enabled
    }
    fn visible(&self, g: usize, k: usize) -> bool {
        !self.groups[g].name.is_empty()
            && if k < BASE.len() {
                g != 0 || k < 6
            } else {
                g != 0 && self.enabled(g) && k < BASE.len() + PIDS_FILES.len()
            }
    }
    fn attr(k: usize) -> (&'static str, u32) {
        if k < BASE.len() {
            BASE[k]
        } else {
            PIDS_FILES[k - BASE.len()]
        }
    }
    fn ancestors(&self, g: usize) -> impl Iterator<Item = usize> + '_ {
        core::iter::successors(Some(g), |&n| (n != 0).then(|| self.groups[n].parent))
    }
    fn count(&self, g: usize) -> u64 {
        self.tasks
            .iter()
            .filter(|t| self.ancestors(t.group).any(|a| a == g))
            .count() as u64
    }
    fn peaks(&mut self, mut g: usize) {
        while g != 0 {
            if self.enabled(g) {
                let count = self.count(g);
                let p = &mut self.groups[g].pids;
                p.peak = p.peak.max(count);
            }
            g = self.groups[g].parent;
        }
    }
    fn check_birth(&mut self, mut g: usize) -> Result<(), u32> {
        while g != 0 {
            if self.enabled(g) && self.groups[g].pids.max.is_some_and(|n| self.count(g) >= n) {
                self.groups[g].pids.local += 1;
                while g != 0 {
                    self.groups[g].pids.events += 1;
                    g = self.groups[g].parent;
                }
                return Err(11);
            }
            g = self.groups[g].parent;
        }
        Ok(())
    }
    pub(super) fn number(&self, id: usize) -> u64 {
        let (g, k) = parts(id);
        let serial = if k < BASE.len() {
            self.groups[g].serial
        } else {
            self.groups[g].pids.serial
        };
        (14 << 48) | (serial << 4) | k as u64
    }
    pub(super) fn by_number(&self, via: usize, first: usize, ino: u64) -> Option<usize> {
        // Controller files acquire fresh serials when enabled again.
        let k = ino as usize % WIDTH;
        self.groups.iter().enumerate().find_map(|(g, _)| {
            let id = local(via, g, k);
            (self.visible(g, k)
                && self.number(id) == ino
                && self.ancestors(g).any(|p| p == first / WIDTH))
            .then_some(id)
        })
    }
    pub(super) fn pin(&self, id: usize) -> Rc<()> {
        self.groups[parts(id).0].pin.clone()
    }
    pub(super) fn node(&self, id: usize) -> Node<'_> {
        let (g, k) = parts(id);
        let (file, mode) = Self::attr(k);
        let name = if k == 0 {
            &self.groups[g].name[..]
        } else {
            file.as_bytes()
        };
        Node {
            name,
            mode: mode | if k == 0 { DIR } else { FILE },
            data: &[],
            uid: 0,
            gid: 0,
            time: 0,
        }
    }
    pub(super) fn parent(&self, id: usize) -> usize {
        let (g, k) = parts(id);
        local(
            id,
            if k == 0 && !self.groups[g].name.is_empty() {
                self.groups[g].parent
            } else {
                g
            },
            0,
        )
    }
    pub(super) fn relative(&self, id: usize, first: usize) -> Result<Vec<u8>, u32> {
        let (g, k) = parts(id);
        self.path(g, k, first / WIDTH)
    }
    fn path(&self, mut g: usize, k: usize, first: usize) -> Result<Vec<u8>, u32> {
        let mut names = Vec::new();
        if k != 0 {
            names.push(Self::attr(k).0.as_bytes())
        }
        loop {
            let node = &self.groups[g];
            if node.name.is_empty() {
                return Err(2);
            }
            if g == first {
                break;
            }
            if g == 0 {
                return Err(2);
            }
            names.push(&node.name);
            g = node.parent;
        }
        let mut out = Vec::new();
        for part in names.into_iter().rev() {
            out.push(b'/');
            out.extend_from_slice(part)
        }
        Ok(out)
    }
    pub(super) fn next(&self, id: usize, pos: u64) -> Option<(usize, &[u8], u64)> {
        let (g, k) = parts(id);
        if k != 0 || self.groups[g].name.is_empty() {
            return None;
        }
        let start = (pos - 2) as usize;
        for i in start.max(1)..WIDTH {
            if self.visible(g, i) {
                return Some((local(id, g, i), Self::attr(i).0.as_bytes(), i as u64 + 3));
            }
        }
        self.groups
            .iter()
            .enumerate()
            .skip(start.saturating_sub(WIDTH).max(1))
            .find_map(|(n, c)| {
                (c.parent == g && !c.name.is_empty()).then_some((
                    local(id, n, 0),
                    &c.name[..],
                    (WIDTH + n + 3) as u64,
                ))
            })
    }
    pub(super) fn child(&self, id: usize, name: &[u8]) -> Result<usize, u32> {
        let (g, k) = parts(id);
        if k != 0 || self.groups[g].name.is_empty() {
            return Err(2);
        }
        for i in 1..BASE.len() + PIDS_FILES.len() {
            if self.visible(g, i) && name == Self::attr(i).0.as_bytes() {
                return Ok(local(id, g, i));
            }
        }
        self.groups
            .iter()
            .enumerate()
            .skip(1)
            .find_map(|(n, c)| {
                (c.parent == g && c.name == name && !c.name.is_empty()).then(|| local(id, n, 0))
            })
            .ok_or(2)
    }
    fn mkdir(&mut self, dir: usize, name: &[u8]) -> Result<usize, u32> {
        let g = parts(dir).0;
        if self.groups[g].name.is_empty() {
            return Err(2);
        }
        if PIDS_FILES.iter().any(|(file, _)| name == file.as_bytes())
            || self.child(dir, name).is_ok()
        {
            return Err(17);
        }
        let i = self
            .groups
            .iter()
            .position(|v| v.name.is_empty() && Rc::strong_count(&v.pin) == 1)
            .unwrap_or(self.groups.len());
        // Do not encode a local node in the adjacent mount's ID range.
        if i >= super::mounts::WIDTH / WIDTH {
            return Err(28);
        }
        if i == self.groups.len() {
            self.groups.try_reserve(1).map_err(|_| 12u32)?;
        }
        self.serial += 1;
        let entry = Group {
            name: name.to_vec(),
            parent: g,
            serial: self.serial,
            pids: Pids {
                serial: self.serial,
                ..Default::default()
            },
            ..Default::default()
        };
        if i == self.groups.len() {
            self.groups.push(entry)
        } else {
            self.groups[i] = entry
        }
        Ok(local(dir, i, 0))
    }
    fn remove(&mut self, id: usize) -> Result<(), u32> {
        let (g, k) = parts(id);
        if k != 0 {
            return Err(1);
        }
        if g == 0 || self.populated(g) {
            return Err(16);
        }
        if self
            .groups
            .iter()
            .any(|c| c.parent == g && !c.name.is_empty())
        {
            return Err(16);
        }
        self.groups[g].xattrs.clear();
        self.groups[g].name.clear();
        Ok(())
    }
    fn change(&mut self, g: usize, text: &str) -> Result<(), u32> {
        let mut enable = self.groups[g].enabled;
        for item in text.split_ascii_whitespace() {
            enable = match item {
                "+pids" if self.enabled(g) => true,
                "+pids" => return Err(2),
                "-pids" => false,
                _ => return Err(22),
            };
        }
        if enable == self.groups[g].enabled {
            return Ok(());
        }
        if enable && g != 0 && self.populated(g) {
            return Err(16);
        }
        if !enable
            && self
                .groups
                .iter()
                .skip(1)
                .any(|c| c.parent == g && c.enabled && !c.name.is_empty())
        {
            return Err(16);
        }
        self.groups[g].enabled = enable;
        for i in 1..self.groups.len() {
            if self.groups[i].parent == g && !self.groups[i].name.is_empty() {
                self.serial += 1;
                self.groups[i].pids = Pids {
                    serial: self.serial,
                    peak: self.count(i),
                    ..Default::default()
                };
            }
        }
        Ok(())
    }
    fn write(&mut self, id: usize, slot: usize, bytes: &[u8]) -> Result<(), u32> {
        let (g, k) = parts(id);
        let text = core::str::from_utf8(bytes).map_err(|_| 22u32)?.trim_ascii();
        if text.is_empty() {
            return Err(22);
        }
        match Self::attr(k).0 {
            "cgroup.procs" | "cgroup.threads" => {
                if !text.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(22);
                }
                let tid = text.parse::<u32>().map_err(|_| 22u32)?;
                let task = self
                    .tasks
                    .iter()
                    .find(|t| {
                        if tid == 0 {
                            t.slot == slot
                        } else {
                            t.tid == tid
                        }
                    })
                    .ok_or(3u32)?;
                if k == 2 && task.group != g {
                    return Err(95);
                }
                let pid = task.pid;
                if g != 0 && self.groups[g].enabled {
                    return Err(16);
                }
                for member in &mut self.tasks {
                    if member.pid == pid {
                        member.group = g
                    }
                }
                self.peaks(g);
            }
            "cgroup.subtree_control" => self.change(g, text)?,
            "pids.max" => self.groups[g].pids.max = pids_limit(text).map_err(|e| e.0)?,
            "cgroup.type" if text == "threaded" => return Err(95),
            "cgroup.type" => return Err(22),
            _ => return Err(13),
        }
        Ok(())
    }
    fn read(&self, id: usize) -> Result<Vec<u8>, u32> {
        let (g, k) = parts(id);
        let domain = &self.groups[g];
        let p = &domain.pids;
        Ok(match Self::attr(k).0 {
            "cgroup.procs" | "cgroup.threads" => {
                let mut ids = Vec::new();
                for t in &self.tasks {
                    if t.group == g {
                        ids.push(if k == 1 { t.pid } else { t.tid })
                    }
                }
                ids.sort_unstable();
                ids.dedup();
                let mut data = Vec::new();
                for id in ids {
                    data.extend_from_slice(format!("{id}\n").as_bytes())
                }
                data
            }
            "cgroup.controllers" | "cgroup.subtree_control" => {
                if if k == 3 {
                    self.enabled(g)
                } else {
                    domain.enabled
                } {
                    b"pids\n".to_vec()
                } else {
                    b"\n".to_vec()
                }
            }
            "cgroup.type" => b"domain\n".to_vec(),
            "cgroup.stat" => {
                let n = (1..self.groups.len())
                    .filter(|&i| {
                        i != g
                            && !self.groups[i].name.is_empty()
                            && self.ancestors(i).any(|a| a == g)
                    })
                    .count();
                format!("nr_descendants {n}\nnr_dying_descendants 0\n").into_bytes()
            }
            "cgroup.events" => {
                format!("populated {}\nfrozen 0\n", u8::from(self.count(g) > 0)).into_bytes()
            }
            "pids.max" => p
                .max
                .map_or_else(|| b"max\n".to_vec(), |n| format!("{n}\n").into_bytes()),
            "pids.current" => format!("{}\n", self.count(g)).into_bytes(),
            "pids.peak" => format!("{}\n", p.peak).into_bytes(),
            "pids.events" => format!("max {}\n", p.events).into_bytes(),
            "pids.events.local" => format!("max {}\n", p.local).into_bytes(),
            _ => return Err(22),
        })
    }
}
impl Root {
    pub fn domain(&self, id: usize) -> bool {
        self.mounted(id).is_some_and(|m| m.tree.magic == MAGIC)
    }
    pub fn control(&self, id: usize) -> bool {
        // A newly reserved provider slot has no node until its create
        // completion. Only the boot archive and proc mounts supply procfs.
        if id >= super::mounts::STORE_BASE || self.store_view(id) {
            return false;
        }
        if self.domain(id) {
            parts(id).1 != 0
        } else {
            self.sysctl(id).is_some()
                || self.uevent_file(id).is_some()
                || self
                    .proc_target(id, 0)
                    .is_some_and(|(_, leaf)| !leaf.is_empty())
                || matches!(
                    self.node(id).name,
                    b"/proc/uptime" | b"/proc/loadavg" | b"/proc/meminfo"
                )
        }
    }
    pub fn group_xattrs(
        &mut self,
        id: usize,
    ) -> Result<&mut trames_kernel::files::xattr::Attributes, u32> {
        let (g, k) = parts(id);
        if k != 0 {
            return Err(95);
        }
        let group = &mut self.3.domains.groups[g];
        if group.name.is_empty() {
            return Err(19);
        }
        Ok(&mut group.xattrs)
    }
    pub fn group_create(&mut self, dir: usize, name: &[u8]) -> Result<usize, u32> {
        if self.read_only(dir) {
            return Err(30);
        }
        if crate::arena::metadata_room() < 32768 {
            return Err(12);
        }
        self.3.domains.mkdir(dir, name)
    }
    pub fn group_remove(&mut self, id: usize) -> Result<(), u32> {
        if self.read_only(id) {
            return Err(30);
        }
        self.3.domains.remove(id)
    }
    pub fn group_check(&self, id: usize, ino: u64) -> Result<(), u32> {
        if self.domain(id) {
            let (g, k) = parts(id);
            if !self.3.domains.visible(g, k) || self.number(id) != ino {
                return Err(19);
            }
        }
        Ok(())
    }
    pub fn control_read(
        &mut self,
        id: usize,
        owner: u32,
        source: Option<&alloc::rc::Rc<crate::files::MountEvents>>,
        boundary: Option<&super::TaskRoot>,
    ) -> Result<Vec<u8>, u32> {
        if self.domain(id) {
            return self.3.domains.read(id);
        }
        if let Some(bytes) = crate::system_info::proc_file(self, id) {
            return Ok(bytes);
        }
        let d = &self.3.domains;
        // An inherited /proc/self/cgroup fd still refers to the opener.
        let (pid, leaf) = self.proc_target(id, owner).ok_or(3u32)?;
        if matches!(leaf, b"mounts" | b"mountinfo") {
            return self.read_mount_table(leaf == b"mountinfo", source.ok_or(3u32)?, boundary);
        }
        if matches!(leaf, b"oom_score_adj" | b"oom_score") {
            return self.oom_read(pid, leaf);
        }
        if leaf != b"cgroup" {
            return crate::system_info::process_file(pid, leaf);
        }
        let g = d.tasks.iter().find(|t| t.pid == pid).ok_or(3u32)?.group;
        let mut out = b"0::".to_vec();
        if g == 0 {
            out.push(b'/')
        } else {
            out.extend_from_slice(&d.path(g, 0, 0)?)
        }
        out.push(b'\n');
        Ok(out)
    }
    pub fn group_write(&mut self, id: usize, slot: usize, bytes: &[u8]) -> Result<(), u32> {
        if !self.domain(id) {
            return Err(13);
        }
        if self.read_only(id) {
            return Err(30);
        }
        self.3.domains.write(id, slot, bytes)
    }
    // Admission and publication run in the same non-preemptible Guest
    // syscall. Count a task only once the scheduler actually owns a slot.
    pub fn group_admit(&mut self, parent: usize, target: Option<usize>) -> Result<usize, u32> {
        let d = &mut self.3.domains;
        let g = target.map_or_else(|| d.here(parent), |id| parts(id).0);
        if d.groups[g].name.is_empty() {
            return Err(19);
        }
        if g != 0 && d.groups[g].enabled {
            return Err(16);
        }
        d.check_birth(g)?;
        d.tasks.try_reserve(1).map_err(|_| 12u32)?;
        Ok(g)
    }
    pub fn group_birth(&mut self, g: usize, slot: usize, tid: u32, pid: u32) {
        let d = &mut self.3.domains;
        d.tasks.push(Member {
            slot,
            tid,
            pid,
            group: g,
        });
        d.peaks(g)
    }
    pub fn group_leave(&mut self, slot: usize) {
        self.3.domains.tasks.retain(|t| t.slot != slot)
    }
}
