// SPDX-License-Identifier: GPL-3.0-or-later
//! Numeric process directories for both built-in and mounted procfs.
//! A directory's lifetime ends at wait/reap, independently of the run
//! slot and bank. Old descriptions pin the name, never the process.
use super::{
    mounts::{index, BUILTIN, FIXED, STORE_BASE, WIDTH},
    *,
};
use alloc::{boxed::Box, format, rc::Rc};
const NAMES: [&[u8]; 7] = [
    b"",
    b"comm",
    b"stat",
    b"status",
    b"cgroup",
    b"mountinfo",
    b"mounts",
];
const LIMIT: usize = 813;
const _: () = assert!(NAMES.len() * LIMIT <= WIDTH - FIXED);
const PATH_BYTES: usize = (b"/proc/4294967295/".len() + b"mountinfo".len()) * NAMES.len();
const COOKIE: usize = MAX + 2;

struct Row {
    pid: u32,
    paths: [u8; PATH_BYTES],
    offsets: [u8; NAMES.len() + 1],
    live: bool,
    pin: Rc<()>,
}
impl Row {
    fn new(pid: u32) -> Self {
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
            offsets[i + 1] = end as u8;
        }
        Self {
            pid,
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
pub(super) struct Processes(Vec<Box<Row>>);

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
    pub fn proc_room(&self) -> bool {
        let rows = &self.3.processes.0;
        rows.len() < LIMIT || rows.iter().any(|r| r.reusable())
    }
    pub fn proc_birth(&mut self, pid: u32) {
        let rows = &mut self.3.processes.0;
        if let Some(row) = rows.iter_mut().find(|row| row.reusable()) {
            **row = Row::new(pid);
        } else {
            assert!(rows.len() < LIMIT);
            rows.push(Box::new(Row::new(pid)));
        }
    }
    pub fn proc_reap(&mut self, pid: u32) {
        self.3
            .processes
            .0
            .iter_mut()
            .find(|r| r.pid == pid && r.live)
            .unwrap()
            .live = false;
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
        (11 << 48) | (1 << 40) | ((self.3.processes.0[i].pid as u64) << 4) | k as u64
    }
    pub(super) fn proc_pin(&self, id: usize) -> Rc<()> {
        self.3.processes.0[parts(id).0].pin.clone()
    }
    pub(super) fn proc_node(&self, id: usize) -> Node<'_> {
        let (i, k) = parts(id);
        let row = &self.3.processes.0[i];
        Node {
            name: row.path(k),
            mode: if k == 0 { DIR | 0o555 } else { FILE | 0o444 },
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
        let rows = &self.3.processes.0;
        if self.proc_numeric(dir) {
            let (i, k) = parts(dir);
            if !rows[i].live {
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
            rows.iter()
                .position(|r| r.live && &r.path(0)[b"/proc/".len()..] == part)
                .map(|i| base(dir) + number(i, 0))
                .ok_or(2),
        )
    }
    pub(super) fn proc_next(&self, dir: usize, pos: u64) -> Option<(usize, &[u8], u64)> {
        let rows = &self.3.processes.0;
        if self.proc_numeric(dir) {
            let (i, k) = parts(dir);
            if !rows[i].live || k != 0 {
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
            .find(|(_, r)| r.live)
            .map(|(i, r)| {
                (
                    base(dir) + number(i, 0),
                    &r.path(0)[b"/proc/".len()..],
                    (COOKIE + i + 1) as u64,
                )
            })
    }
    pub fn mount_table(&self, id: usize) -> bool {
        self.proc_target(id, 0)
            .is_some_and(|(_, leaf)| matches!(leaf, b"mounts" | b"mountinfo"))
    }
    pub(super) fn proc_target(&self, id: usize, owner: u32) -> Option<(u32, &[u8])> {
        if self.proc_numeric(id) {
            let (i, k) = parts(id);
            return Some((self.3.processes.0[i].pid, NAMES[k]));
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
