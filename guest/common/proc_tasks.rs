// SPDX-License-Identifier: GPL-3.0-or-later
//! Numeric process directories for both built-in and mounted procfs.
//! A directory's lifetime ends at wait/reap, independently of the run
//! slot and bank. Old descriptions pin the name, never the process.
use super::{
    mounts::{index, BUILTIN, PROC, STORE_BASE, WIDTH},
    *,
};
use alloc::{boxed::Box, format, rc::Rc};
use trames_kernel::files::oom::Adjustment;

const FIXED: usize = PROC.len();
const NAMES: [&[u8]; 12] = [
    b"",
    b"comm",
    b"stat",
    b"status",
    b"cgroup",
    b"mountinfo",
    b"mounts",
    b"oom_score",
    b"oom_score_adj",
    b"exe",
    b"maps",
    b"auxv",
];
// A mounted tree and the built-in proc tree each own WIDTH inode IDs.
// Directory cookies and pinned descriptions refer to stable row indices.
const ROWS: usize = (WIDTH - FIXED) / NAMES.len();
const PATH_BYTES: usize = {
    let mut total = 0;
    let mut i = 0;
    while i < NAMES.len() {
        total += b"/proc/4294967295/".len() + NAMES[i].len();
        i += 1;
    }
    assert!(total <= u16::MAX as usize);
    total
};
const COOKIE: usize = MAX + 2;

struct Row {
    pid: u32,
    // Exec belongs to the process, not fs_struct. A thread may unshare
    // cwd without splitting the image or extending its lifetime.
    image: Option<crate::files::ExecFiles>,
    oom: Adjustment,
    paths: [u8; PATH_BYTES],
    offsets: [u16; NAMES.len() + 1],
    live: bool,
    pin: Rc<()>,
}
impl Row {
    fn new(pid: u32, oom: Adjustment, image: Option<crate::files::ExecFiles>) -> Self {
        let base = format!("/proc/{pid}").into_bytes();
        // All paths, even with a ten-digit PID, fit in one row.
        let mut paths = [0; PATH_BYTES];
        let mut offsets = [0; NAMES.len() + 1];
        let mut end = 0;
        for (i, name) in NAMES.iter().enumerate() {
            paths[end..end + base.len()].copy_from_slice(&base);
            end += base.len();
            if i != 0 {
                paths[end] = b'/';
                end += 1;
                paths[end..end + name.len()].copy_from_slice(name);
                end += name.len();
            }
            offsets[i + 1] = end as u16;
        }
        Self {
            pid,
            image,
            oom,
            paths,
            offsets,
            live: true,
            pin: Rc::new(()),
        }
    }
    fn path(&self, k: usize) -> &[u8] {
        &self.paths[self.offsets[k] as usize..self.offsets[k + 1] as usize]
    }
    fn reusable(&self) -> bool {
        !self.live && Rc::strong_count(&self.pin) == 1
    }
}
#[derive(Default)]
pub(super) struct Processes(Vec<Option<Box<Row>>>);

impl Processes {
    fn live(&self, pid: u32) -> Option<(usize, &Row)> {
        self.0.iter().enumerate().find_map(|(i, slot)| {
            let row = slot.as_deref()?;
            (row.live && row.pid == pid).then_some((i, row))
        })
    }

    fn row(&self, i: usize) -> &Row {
        self.0[i].as_deref().unwrap()
    }

    fn trim(&mut self) {
        while self.0.last().is_some_and(Option::is_none) {
            self.0.pop();
        }
    }
}

fn parts(id: usize) -> (usize, usize) {
    let n = index(id) - FIXED;
    (n / NAMES.len(), n % NAMES.len())
}
fn base(dir: usize) -> usize {
    if dir < MAX {
        BUILTIN
    } else {
        dir - index(dir)
    }
}
fn number(row: usize, leaf: usize) -> usize {
    FIXED + row * NAMES.len() + leaf
}

impl Root {
    pub fn reserve_proc(&mut self) -> Result<(), u32> {
        // Last close can occur outside the descriptor table (SCM_RIGHTS,
        // detached mounts). Collect released rows before fork admission.
        // Never move a surviving row to fill a hole.
        let table = &mut self.3.processes;
        for slot in &mut table.0 {
            if slot.as_deref().is_some_and(Row::reusable) {
                *slot = None;
            }
        }
        table.trim();
        if table.0.iter().any(Option::is_none) {
            return Ok(());
        }
        if table.0.len() == ROWS {
            return Err(12);
        }
        table.0.try_reserve(1).map_err(|_| 12)
    }
    fn adjustment(&self, pid: u32) -> Result<&Adjustment, u32> {
        self.3.processes.live(pid).map(|(_, r)| &r.oom).ok_or(3)
    }
    // Threads select their group row via tgid. Exec keeps the row, fork
    // copies the score and its privileged floor as one snapshot.
    pub fn proc_birth(&mut self, pid: u32, parent: Option<u32>) {
        let oom = parent
            .map(|p| self.adjustment(p).unwrap().fork())
            .unwrap_or_default();
        let image = parent.and_then(|p| self.3.processes.live(p)?.1.image.clone());
        let rows = &mut self.3.processes.0;
        let row = Some(Box::new(Row::new(pid, oom, image)));
        if let Some(slot) = rows.iter_mut().find(|s| s.is_none()) {
            *slot = row;
        } else {
            debug_assert!(rows.len() < ROWS);
            rows.push(row);
        }
    }
    pub fn set_image(&mut self, pid: u32, image: Option<crate::files::ExecFiles>) {
        self.3
            .processes
            .0
            .iter_mut()
            .flatten()
            .find(|r| r.live && r.pid == pid)
            .unwrap()
            .image = image;
    }

    // Follow the pinned object, not the printable name. A numeric link
    // and an O_PATH handle keep their target process across fork/exec.
    pub fn exe_target(&self, id: usize, opener: Option<u32>) -> Option<Result<usize, u32>> {
        let (pid, leaf) = self.proc_target(id, opener.unwrap_or(0))?;
        if leaf != b"exe" {
            return None;
        }
        Some(self.image_node(pid))
    }

    fn image_node(&self, pid: u32) -> Result<usize, u32> {
        let own = crate::schedule::current().tgid;
        let pid = if pid == 0 { own } else { pid };
        let image = self
            .3
            .processes
            .live(pid)
            .and_then(|(_, r)| r.image.as_ref())
            .ok_or(2u32)?;
        crate::schedule::family::inspect_proc(pid).map_err(|e| if e == 3 { 2 } else { e })?;
        Ok(image.0.image_path(self))
    }

    pub fn open_maps(&self, id: usize, writing: bool) -> Result<Option<crate::memory::Maps>, u32> {
        let Some((pid, kind @ (b"maps" | b"auxv"))) =
            self.proc_target(id, crate::schedule::current().tgid)
        else {
            return Ok(None);
        };
        if writing {
            return Err(13);
        }
        let (index, row) = self.3.processes.live(pid).ok_or(3u32)?;
        let space = if pid == crate::schedule::current().tgid {
            Some(crate::memory::owner_id())
        } else {
            let space = crate::schedule::family::view(pid)?.space;
            if space.is_some() {
                crate::schedule::family::inspect_proc(pid)?;
            }
            space
        };
        Ok(Some(crate::memory::Maps::open(
            space,
            index,
            kind == b"auxv",
            Rc::downgrade(&row.pin),
        )))
    }

    pub(crate) fn maps_alive(&self, index: usize, pin: &alloc::rc::Weak<()>) -> bool {
        self.3
            .processes
            .0
            .get(index)
            .and_then(Option::as_deref)
            .is_some_and(|row| row.live && core::ptr::eq(Rc::as_ptr(&row.pin), pin.as_ptr()))
    }

    pub fn proc_reap(&mut self, pid: u32) {
        let table = &mut self.3.processes;
        let i = table.live(pid).unwrap().0;
        let row = table.0[i].as_deref_mut().unwrap();
        row.live = false;
        if row.reusable() {
            table.0[i] = None;
            table.trim();
        }
    }
    pub fn proc_numeric(&self, id: usize) -> bool {
        id >= MAX
            && id < STORE_BASE
            && index(id) >= FIXED
            && (id >= BUILTIN || self.mounted(id).is_some_and(|m| m.tree.magic == 0x9fa0))
    }
    fn proc_root(&self, id: usize) -> bool {
        if id < MAX {
            self.3.builtin_proc && self.node(id).name == b"/proc"
        } else {
            id < BUILTIN
                && index(id) == 0
                && self.mounted(id).is_some_and(|m| m.tree.magic == 0x9fa0)
        }
    }
    pub(super) fn proc_number(&self, id: usize) -> u64 {
        let (i, k) = parts(id);
        (11 << 48) | (1 << 40) | ((self.3.processes.row(i).pid as u64) << 4) | k as u64
    }
    pub(super) fn proc_pin(&self, id: usize) -> Rc<()> {
        self.3.processes.row(parts(id).0).pin.clone()
    }
    pub(super) fn proc_node(&self, id: usize) -> Node<'_> {
        let (i, k) = parts(id);
        let row = self.3.processes.row(i);
        Node {
            name: row.path(k),
            mode: match NAMES[k] {
                b"" => DIR | 0o555,
                b"exe" => LINK | 0o777,
                b"auxv" => FILE | 0o400,
                b"oom_score_adj" => FILE | 0o644,
                _ => FILE | 0o444,
            },
            uid: 0,
            gid: 0,
            time: 0,
            data: b"",
        }
    }
    pub(super) fn proc_parent(&self, id: usize) -> Result<usize, u32> {
        let k = parts(id).1;
        if k != 0 {
            Ok(id - k)
        } else if id >= BUILTIN {
            self.find(b"/proc")
        } else {
            Ok(base(id))
        }
    }
    pub(super) fn proc_child(&self, dir: usize, part: &[u8]) -> Option<Result<usize, u32>> {
        if self.proc_numeric(dir) {
            let (i, k) = parts(dir);
            if !self.3.processes.row(i).live {
                return Some(Err(3));
            }
            if k != 0 {
                return Some(Err(20));
            }
            return Some(
                NAMES
                    .iter()
                    .position(|&n| n == part && !n.is_empty())
                    .map(|k| dir + k)
                    .ok_or(2),
            );
        }
        if !part.first().is_some_and(u8::is_ascii_digit) || !self.proc_root(dir) {
            return None;
        }
        Some(
            self.3
                .processes
                .0
                .iter()
                .position(|r| {
                    r.as_deref()
                        .is_some_and(|r| r.live && &r.path(0)[b"/proc/".len()..] == part)
                })
                .map(|i| base(dir) + number(i, 0))
                .ok_or(2),
        )
    }
    pub(super) fn proc_next(&self, dir: usize, pos: u64) -> Option<(usize, &[u8], u64)> {
        let rows = &self.3.processes.0;
        if self.proc_numeric(dir) {
            let (i, k) = parts(dir);
            if !self.3.processes.row(i).live || k != 0 {
                return None;
            }
            let leaf = pos as usize - 1;
            return Some((dir.checked_add(leaf)?, *NAMES.get(leaf)?, pos + 1));
        }
        if !self.proc_root(dir) {
            return None;
        }
        rows.iter()
            .enumerate()
            .skip((pos as usize).saturating_sub(COOKIE))
            .filter_map(|(i, slot)| Some((i, slot.as_deref()?)))
            .find(|(_, r)| r.live)
            .map(|(i, r)| {
                (
                    base(dir) + number(i, 0),
                    &r.path(0)[b"/proc/".len()..],
                    (COOKIE + i + 1) as u64,
                )
            })
    }
    // Only stat and access checks need target credentials. A /proc/self
    // description passed to another process keeps the original target.
    pub fn task_node(&self, id: usize, opener: Option<u32>) -> Node<'_> {
        let mut node = self.node(id);
        if !node.name.ends_with(b"/maps")
            && !node.name.ends_with(b"/auxv")
            && !node.name.ends_with(b"/exe")
            && !node.name.ends_with(b"/oom_score_adj")
            && !node.name.ends_with(b"/oom_score")
        {
            return node;
        }
        if let Some((pid, _)) = self.proc_target(
            id,
            opener.unwrap_or_else(|| crate::schedule::current().tgid),
        ) {
            if let Ok(view) = crate::schedule::family::view(pid) {
                if view.task.dumpable && view.space.is_some() {
                    node.uid = view.task.uid[1];
                    node.gid = view.task.gid[1];
                }
            }
        }
        node
    }
    pub fn oom_file(&self, id: usize) -> bool {
        self.proc_target(id, 0)
            .is_some_and(|(_, leaf)| matches!(leaf, b"oom_score_adj" | b"oom_score"))
    }
    pub fn oom_target(&self, id: usize, owner: u32) -> Option<u32> {
        let (pid, leaf) = self.proc_target(id, owner)?;
        (leaf == b"oom_score_adj").then_some(pid)
    }
    pub fn oom_write(&self, pid: u32, input: &[u8]) -> Result<usize, u32> {
        use trames_kernel::credentials::capabilities::SYS_RESOURCE;
        self.adjustment(pid)?
            .write(input, crate::process::has_cap(SYS_RESOURCE))
            .map_err(|e| e.0)
    }
    pub(super) fn oom_read(&self, pid: u32, leaf: &[u8]) -> Result<Vec<u8>, u32> {
        let adj = self.adjustment(pid)?;
        if leaf == b"oom_score_adj" {
            return Ok(format!("{}\n", adj.snapshot().0).into_bytes());
        }
        let view = crate::schedule::family::view(pid)?;
        let points = match view.space {
            Some(space) if pid != 1 => {
                let (_, pages) = crate::memory::footprint(space);
                adj.points(pages * 4096, crate::memory::usage().0)
            }
            _ => 0,
        };
        Ok(format!("{points}\n").into_bytes())
    }
    pub fn mount_table_pid(&self, id: usize) -> Option<u32> {
        self.proc_target(id, 0)
            .and_then(|(pid, leaf)| matches!(leaf, b"mounts" | b"mountinfo").then_some(pid))
    }
    pub(super) fn proc_target(&self, id: usize, owner: u32) -> Option<(u32, &[u8])> {
        if self.proc_numeric(id) {
            let (i, k) = parts(id);
            return Some((self.3.processes.row(i).pid, NAMES[k]));
        }
        if (id < MAX && self.3.builtin_proc)
            || self.mounted(id).is_some_and(|m| m.tree.magic == 0x9fa0)
        {
            let leaf = self.node(id).name.strip_prefix(b"/proc/self/")?;
            if NAMES.contains(&leaf) {
                return Some((owner, leaf));
            }
        }
        None
    }
}
