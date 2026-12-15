// SPDX-License-Identifier: GPL-3.0-or-later
//! Live /proc/self/fdinfo. Numeric entries are selected from the task's
//! table, never inserted into the archive or sized by RLIMIT_NOFILE.
use super::*;
use crate::schedule;
use alloc::{borrow::Cow, format, vec::Vec};
use core::fmt::Write;
use trames_kernel::files::permission::Inode;

pub(super) const DIR_NAME: &[u8] = b"/proc/self/fdinfo";
pub(super) const DEVICE: u64 = 11;
pub(super) enum Leaf {
    Node(usize),
    Info(Info),
    Missing(usize, Vec<u8>),
}
pub(super) struct Info {
    pub(super) dir: usize,
    pub(super) link: bool,
    _pin: Option<Rc<()>>,
    tid: u32,
    fd: u32,
    image: RefCell<Vec<u8>>,
}
fn number(fd: u32) -> u64 {
    0x100000000 + u64::from(fd)
}
fn descriptor_number(name: &[u8]) -> Result<u32, u32> {
    if name.len() > 1 && name[0] == b'0' || !name.iter().all(u8::is_ascii_digit) {
        return Err(2);
    }
    let fd = core::str::from_utf8(name)
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or(2u32)?;
    Ok(fd)
}
impl Info {
    fn select(files: &Files, dir: usize, name: &[u8]) -> Result<Self, u32> {
        let fd = descriptor_number(name)?;
        if !files.table.contains_key(&fd) {
            return Err(2);
        }
        Ok(Self {
            dir,
            link: files.root.node(dir).name == b"/proc/self/fd",
            _pin: files.root.pin(dir),
            tid: schedule::current().tid,
            fd,
            image: RefCell::default(),
        })
    }
    pub(super) fn stat(&self) -> [u8; 128] {
        let mut b = stream_stat(0);
        let ids = process::ids();
        b[..8].copy_from_slice(&DEVICE.to_le_bytes());
        let ino = number(self.fd) + if self.link { 1 << 32 } else { 0 };
        let mode = if self.link {
            LINK | 0o700
        } else {
            FILE | 0o444
        };
        b[8..16].copy_from_slice(&ino.to_le_bytes());
        b[16..20].copy_from_slice(&mode.to_le_bytes());
        if self.link {
            b[48..56].copy_from_slice(&64u64.to_le_bytes());
        }
        b[24..28].copy_from_slice(&ids[1].to_le_bytes());
        b[28..32].copy_from_slice(&ids[3].to_le_bytes());
        b
    }
    pub(super) fn access(mode: u32) -> ResultCode {
        if mode & 3 != 0 {
            Err(13)
        } else {
            Ok(0)
        }
    }
    fn target(&self, files: &Files) -> Result<Vec<u8>, u32> {
        if !self.link {
            return Err(22);
        }
        let task = schedule::live(self.tid).map_err(|_| 2u32)?;
        let slot = files.table.member(task).get(&self.fd).ok_or(2u32)?;
        if let Object::Node(id) = slot.open.object {
            let id = files.root.pinned_path(id, slot.open._mount.as_ref());
            return files.root.file_label(id).map(Cow::into_owned);
        }
        let stat = files.slot_stat(slot)?;
        let ino = u64::from_le_bytes(stat[8..16].try_into().unwrap());
        Ok(match &slot.open.object {
            Object::Pipe(_) | Object::Stream(_) => format!("pipe:[{ino}]"),
            Object::Socket(_) => format!("socket:[{ino}]"),
            Object::Info(info) => {
                let mut path = files.root.task_path(info.dir, false)?.into_owned();
                path.extend_from_slice(format!("/{}", info.fd).as_bytes());
                return Ok(path);
            }
            Object::Pid(_) => "anon_inode:[pidfd]".into(),
            Object::Fs(_) => "anon_inode:[fscontext]".into(),
            Object::Epoll(_) => "anon_inode:[eventpoll]".into(),
            Object::Event(_) => "anon_inode:[eventfd]".into(),
            Object::Ring(_) => "anon_inode:[io_uring]".into(),
            _ => return Err(95),
        }
        .into_bytes())
    }
    fn render(&self, files: &Files) -> Result<Vec<u8>, u32> {
        let task = schedule::live(self.tid).map_err(|_| 2u32)?;
        let slot = files.table.member(task).get(&self.fd).ok_or(2u32)?;
        let open = &slot.open;
        let flags = open.flags.get() | if slot.flag.get() { O_CLOEXEC } else { 0 };
        let stat = files.slot_stat(slot)?;
        let word = |n: usize| u64::from_le_bytes(stat[n..n + 8].try_into().unwrap());
        let mut text = format!(
            "pos:\t{}\nflags:\t0{:o}\nmnt_id:\t{}\nino:\t{}\n",
            open.pos.borrow().value,
            flags,
            match &open.object {
                Object::Node(id) => files.mount_id(*id),
                Object::Info(info) => files.mount_id(info.dir),
                _ => word(0),
            },
            word(8)
        );
        if let Some(index) = open.pty().and_then(pty::End::tty_index) {
            writeln!(text, "tty-index:\t{index}").unwrap();
        }
        match &open.object {
            Object::Pid(handle) => {
                let p = &handle.0.identity;
                let id = if p.reaped() { -1 } else { p.pid as i64 };
                writeln!(text, "Pid:\t{id}\nNSpid:\t{id}").unwrap()
            }
            Object::Watch(w) => {
                if let Some(mask) = w.signal_mask() {
                    writeln!(text, "sigmask:\t{mask:016x}").unwrap()
                }
            }
            _ => {}
        }
        Ok(text.into_bytes())
    }
    pub(super) fn seek(&self, open: &Description, a: [u64; 6]) -> ResultCode {
        if a[2] as u32 > 1 {
            return Err(22);
        }
        let pos = open
            .pos
            .borrow_mut()
            .seek(Seek::Basic, 0, a[1] as i64, a[2] as u32)
            .map_err(|_| 22u32)?;
        if pos == 0 {
            self.image.borrow_mut().clear()
        }
        Ok(pos)
    }
}

fn copy_link(data: &[u8], a: [u64; 6]) -> ResultCode {
    let len = data.len().min(a[3] as usize);
    memory::store(a[2], &data[..len])?;
    Ok(len as u64)
}
impl Files {
    pub(super) fn readlink(&self, fd: u32, a: [u64; 6]) -> ResultCode {
        if a[3] as i32 <= 0 {
            return Err(22);
        }
        let mut opener = None;
        let id = if a[1] != 0 && empty_path(a[1], 0x1000)? {
            let open = &self.slot(fd)?.open;
            opener = open.control.as_ref().map(|c| c.owner);
            match &open.object {
                Object::Info(info) => return copy_link(&info.target(self)?, a),
                Object::Node(id) => *id,
                _ => return Err(22),
            }
        } else {
            match self.lookup_leaf(fd, a[1], false)? {
                Leaf::Info(info) => return copy_link(&info.target(self)?, a),
                Leaf::Node(id) => id,
                Leaf::Missing(..) => return Err(2),
            }
        };
        if self.root.node(id).kind() != LINK {
            return Err(22);
        }
        if let Some(target) = self.root.exe_target(id, opener) {
            return copy_link(&self.root.file_label(target?)?, a);
        }
        copy_link(self.root.link_data(id), a)
    }
    pub(super) fn descriptor_node(&self, name: &[u8]) -> Result<usize, u32> {
        let fd = descriptor_number(name)?;
        let open = &self.table.get(&fd).ok_or(2u32)?.open;
        match open.object {
            Object::Node(id) => {
                if let Some(c) = &open.control {
                    self.root.group_check(id, c.inode)?
                }
                Ok(self.root.pinned_path(id, open._mount.as_ref()))
            }
            _ => Err(6),
        }
    }
    pub(super) fn leaf(
        &self,
        base: usize,
        path: &[u8],
        follow: bool,
        search: impl Fn(Inode) -> Result<u32, u32>,
    ) -> Result<Leaf, u32> {
        self.leaf_policy(base, path, follow, search, open::Resolve::new(0).unwrap())
    }
    pub(super) fn leaf_policy(
        &self,
        base: usize,
        path: &[u8],
        follow: bool,
        search: impl Fn(Inode) -> Result<u32, u32>,
        policy: open::Resolve,
    ) -> Result<Leaf, u32> {
        let mut missing = None;
        match self.root.walk_policy(
            base,
            path,
            (follow, policy),
            search,
            Some(&mut missing),
            |name| self.descriptor_node(name),
        ) {
            Ok(id) => Ok(Leaf::Node(id)),
            Err(2) if missing.is_some() => {
                let (dir, part) = missing.unwrap();
                if matches!(self.root.node(dir).name, DIR_NAME | b"/proc/self/fd") {
                    Info::select(self, dir, &part).map(Leaf::Info)
                } else {
                    Ok(Leaf::Missing(dir, part))
                }
            }
            Err(e) => Err(e),
        }
    }
    pub(super) fn lookup_leaf(&self, fd: u32, at: u64, follow: bool) -> Result<Leaf, u32> {
        let mut buf = [0; MAX_PATH];
        let name = path(at, &mut buf)?;
        let base = if name.first() == Some(&b'/') {
            0
        } else {
            self.base(fd)?
        };
        self.leaf(base, name, follow, process::check_execute)
    }
    pub(super) fn dirent(&self, dir: usize, pos: u64) -> Option<(u64, u8, Cow<'_, [u8]>, u64)> {
        let links = self.root.node(dir).name == b"/proc/self/fd";
        if pos >= 2 && (links || self.root.node(dir).name == DIR_NAME) {
            let start = u32::try_from(pos - 2).ok()?;
            let (&fd, _) = self.table.range(start..).next()?;
            return Some((
                if links {
                    number(fd) + (1 << 32)
                } else {
                    number(fd)
                },
                if links { 10 } else { 8 },
                Cow::Owned(format!("{fd}").into_bytes()),
                u64::from(fd) + 3,
            ));
        }
        let (id, name, next) = self.root.next(dir, pos)?;
        Some((
            self.root
                .pts(id)
                .map_or_else(|| self.root.number(id), |p| p.ino(id)),
            (self.root.node(id).kind() >> 12) as u8,
            Cow::Borrowed(name),
            next,
        ))
    }
}

pub(super) struct Read {
    open: Rc<Description>,
    at: Option<u64>,
    buffers: vectors::Buffers,
}
impl Read {
    pub(super) fn new(open: &Rc<Description>, n: u32, a: [u64; 6]) -> Result<Self, u32> {
        if !matches!(n, 63 | 65 | 67) || open.flags.path_only() {
            return Err(9);
        }
        if n == 67 && (a[3] as i64) < 0 {
            return Err(22);
        }
        Ok(Self::from_buffers(
            open,
            (n == 67).then_some(a[3]),
            vectors::Buffers::import(n == 65, a[1], a[2])?,
        ))
    }
    pub(super) fn from_buffers(
        open: &Rc<Description>,
        at: Option<u64>,
        buffers: vectors::Buffers,
    ) -> Self {
        Self {
            open: open.clone(),
            at,
            buffers,
        }
    }
    pub(super) fn run(&mut self, files: &Files) -> wait::Progress {
        let Object::Info(info) = &self.open.object else {
            unreachable!()
        };
        let pos = self.at.unwrap_or_else(|| self.open.pos.borrow().value);
        if self.buffers.remaining == 0 {
            return wait::Progress::Ready(Ok(0));
        }
        if pos == 0 || info.image.borrow().is_empty() {
            match info.render(files) {
                Ok(bytes) => *info.image.borrow_mut() = bytes,
                Err(e) => return wait::Progress::Ready(Err(e)),
            }
        }
        let image = info.image.borrow();
        let data = image.get(pos as usize..).unwrap_or_default();
        let n = data.len().min(self.buffers.remaining);
        if let Some(page) = self.buffers.pending(&files.root, n, true) {
            return wait::Progress::Page(page);
        }
        let before = self.buffers.remaining;
        let copy = self.buffers.store(&data[..n]);
        let done = (before - self.buffers.remaining) as u64;
        if self.at.is_none() {
            self.open.pos.borrow_mut().value = pos + done
        }
        wait::Progress::Ready(if done == 0 { copy.map(|_| 0) } else { Ok(done) })
    }
}
