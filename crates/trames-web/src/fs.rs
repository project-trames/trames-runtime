// SPDX-License-Identifier: GPL-3.0-or-later
//! In-memory namespace and shared open descriptions. No path in this
//! namespace is ever resolved by the browser or sent to the web server.
use crate::{Result, BLOCK, EINVAL};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    rc::Rc,
};

pub const CWD: u64 = (-100i64) as u64;
const MAX_BYTES: usize = 32 << 20;
const MAX_NODES: usize = 4096;
use trames_kernel_files::{open::OpenHow, pipe::PipeData, CloseOnExec, FileSlot};
pub const CLOEXEC: u64 = 0x80000;
pub const DIR: u32 = 0o040000;
pub const REG: u32 = 0o100000;
pub const LINK: u32 = 0o120000;
pub const TTY: u32 = 0o020000;
const KIND: u32 = 0o170000;
pub const BADFD: i32 = 9;
pub const NOENT: i32 = 2;
pub const NOTDIR: i32 = 20;
const EXIST: i32 = 17;
const ISDIR: i32 = 21;

mod home;
mod proc;
pub const HOME: &str = "/home/demo";
#[derive(Default)]
struct Disk {
    size: Cell<usize>,
    epoch: Cell<u32>,
}
impl Disk {
    fn changed(&self) -> u32 {
        let next = self.epoch.get().wrapping_add(1);
        self.epoch.set(next);
        next
    }
}
pub struct Node {
    version: Cell<u32>,
    ino: u64,
    pub binary: Cell<bool>,
    pub mode: Cell<u32>,
    pub data: RefCell<Vec<u8>>,
    pub modified: Cell<u64>,
    disk: Rc<Disk>,
}
impl Drop for Node {
    fn drop(&mut self) {
        self.disk
            .size
            .set(self.disk.size.get() - self.data.get_mut().len());
    }
}
impl Node {
    pub fn changed(&self) {
        self.modified.set(crate::now());
        self.version.set(self.disk.changed());
    }
    pub fn link(&self) -> bool {
        self.mode.get() & KIND == LINK
    }
    pub fn dir(&self) -> bool {
        self.mode.get() & KIND == DIR
    }
    pub fn resize(&self, n: u64) -> Result<()> {
        if self.dir() {
            return Err(ISDIR);
        }
        if n > MAX_BYTES as u64 {
            return Err(27);
        }
        let mut data = self.data.borrow_mut();
        let new = self.disk.size.get() - data.len() + n as usize;
        if new > MAX_BYTES {
            return Err(28);
        }
        self.disk.size.set(new);
        data.resize(n as usize, 0);
        if data.capacity() > data.len().saturating_mul(4).max(4096) {
            data.shrink_to_fit()
        }
        self.changed();
        Ok(())
    }
    pub fn stat(&self) -> [u8; 128] {
        let len = self.data.borrow().len() as u64;
        let mut s = [0; 128];
        let time = self.modified.get() / 1000;
        for (at, value) in [
            (0, 1u64),
            (8, self.ino),
            (16, self.mode.get() as u64 | ((1 + self.dir() as u64) << 32)),
            (48, len),
            (56, 4096),
            (64, len.div_ceil(512)),
            (72, time),
            (88, time),
            (104, time),
        ] {
            s[at..at + 8].copy_from_slice(&value.to_le_bytes());
        }
        s
    }
}

pub struct Fs {
    nodes: BTreeMap<String, Rc<Node>>,
    disk: Rc<Disk>,
    // Reading live counters must not dirty IndexedDB or consume guest disk space.
    proc_disk: Rc<Disk>,
    next: u64,
}
pub fn parent(path: &str) -> &str {
    match path.rsplit_once('/') {
        Some(("", _)) | None => "/",
        Some((base, _)) => base,
    }
}
impl Fs {
    /// Follow both absolute and parent-relative Alpine links inside the guest.
    /// A missing final component can be created by the caller.
    pub fn walk(&self, cwd: &str, path: &str, follow: bool) -> Result<String> {
        use trames_kernel_files::open::{prepend_link, split_path, validate_path};
        if path.is_empty() {
            return Err(NOENT);
        }
        validate_path(path.as_bytes()).map_err(|_| 36)?;
        let mut base = if path.starts_with('/') {
            "/".to_string()
        } else {
            cwd.to_string()
        };
        let mut parts = split_path(path.as_bytes());
        if follow && path.ends_with('/') {
            parts.push_back(vec![b'.']);
        }
        let mut links = 0;
        while let Some(part) = parts.pop_front() {
            self.dir(&base)?;
            if part == b"." {
                continue;
            }
            if part == b".." {
                base.truncate(parent(&base).len());
                continue;
            }
            if part.len() > 255 {
                return Err(36);
            }
            let name = std::str::from_utf8(&part).map_err(|_| EINVAL)?;
            let next = format!("{}/{name}", base.trim_end_matches('/'));
            if next.len() >= 4096 {
                return Err(36);
            }
            if let Some(node) = self
                .nodes
                .get(&next)
                .filter(|n| n.link() && (follow || !parts.is_empty()))
            {
                links += 1;
                if links > 40 {
                    return Err(40);
                }
                let target = node.data.borrow();
                if target.starts_with(b"/") {
                    base = "/".into();
                }
                prepend_link(&mut parts, &target).map_err(|_| 36)?;
            } else {
                base = next;
            }
        }
        Ok(base)
    }
    pub fn new(guest: &[u8]) -> Result<Self> {
        let mut fs = Self {
            nodes: BTreeMap::new(),
            disk: Rc::default(),
            proc_disk: Rc::default(),
            next: 1,
        };
        fs.create("/", DIR | 0o755)?;
        let alpine = !guest.starts_with(b"\x7fELF");
        if alpine {
            fs.unpack(guest)?;
        }
        for path in [
            "/bin",
            "/dev",
            "/etc",
            "/home",
            "/home/demo",
            "/root",
            "/tmp",
            "/usr",
            "/usr/bin",
            "/proc",
            "/proc/self",
            "/proc/self/fd",
        ] {
            if !fs.nodes.contains_key(path) {
                fs.create(path, DIR | 0o755)?;
            }
        }
        for name in [
            "stat",
            "loadavg",
            "meminfo",
            "uptime",
            "self/stat",
            "self/cmdline",
            "self/smaps",
        ] {
            fs.create(&format!("/proc/{name}"), REG | 0o444)?;
        }
        for name in ["tty", "null", "zero", "random", "urandom"] {
            fs.create(&format!("/dev/{name}"), TTY | 0o666)?;
        }
        if !alpine {
            let image = fs.add("/bin/busybox", REG | 0o755, guest)?;
            image.binary.set(true);
            for app in include_str!("applets.txt")
                .split_whitespace()
                .filter(|s| *s != "busybox")
            {
                fs.add(&format!("/bin/{app}"), LINK | 0o777, b"busybox")?;
            }
        }
        let welcome = if alpine {
            r#"printf '\033[1;33mTrames\033[0m  \033[90m/  Alpine Linux %s  /  %s\033[0m\n' "$(cat /etc/alpine-release)" "$(uname -m)"
printf 'Local Alpine shell. Try \033[36mcat /etc/os-release\033[0m or \033[36mldd /sbin/apk\033[0m.\n\n'
"#
        } else {
            r#"printf '\033[1;33mTrames\033[0m  \033[90m/  BusyBox 1.37.0  /  %s\033[0m\n' "$(uname -m)"
printf 'Welcome to your local shell. Try \033[36mls\033[0m or \033[36m./demo.sh\033[0m.\n\n'
"#
        };
        let initial_files = [
            ("/etc/passwd","root:x:0:0:root:/root:/bin/sh\n"),
            ("/etc/group","root:x:0:\n"),
            ("/etc/ashrc",welcome),
            ("/etc/hostname","trames\n"),
            ("/proc/mounts","trames / tmpfs rw 0 0\nproc /proc proc ro 0 0\n"),
            ("/proc/cpuinfo","processor\t: 0\nmodel name\t: Trames AArch64 interpreter\nFeatures\t: fp asimd\nCPU architecture: 8\n"),
            ("/proc/version","Linux version 6.6.0-trames (Trames WebAssembly)\n"),
            ("/home/demo/hello.txt","Hello from Trames!\nThis file lives in browser memory.\n"),
            ("/home/demo/colors.txt","blue\ngreen\nblue\nred\ngreen\nblue\n"),
            ("/home/demo/demo.sh","#!/bin/sh\necho \"Hello from $(uname -m)\"\nsort ~/colors.txt | uniq -c\n"),
        ];
        for (path, contents) in initial_files {
            if !fs.nodes.contains_key(path) {
                let mode = if path.ends_with(".sh") { 0o755 } else { 0o644 };
                fs.add(path, REG | mode, contents.as_bytes())?;
            }
        }
        Ok(fs)
    }
    pub fn add(&mut self, path: &str, mode: u32, bytes: &[u8]) -> Result<Rc<Node>> {
        let n = self.create(path, mode)?;
        if let Err(e) = n.resize(bytes.len() as u64) {
            self.nodes.remove(path);
            return Err(e);
        }
        n.data.borrow_mut().copy_from_slice(bytes);
        Ok(n)
    }
    fn unpack(&mut self, bytes: &[u8]) -> Result<()> {
        use std::io::Read;
        let mut tar = tar::Archive::new(bytes);
        for item in tar.entries().map_err(|_| 8)? {
            let mut entry = item.map_err(|_| 8)?;
            let name = String::from_utf8(entry.path_bytes().into_owned()).map_err(|_| 8)?;
            let path = name.strip_prefix("./").ok_or(8)?.trim_end_matches('/');
            if path.is_empty() {
                continue;
            }
            if path
                .split('/')
                .any(|s| matches!(s, "" | ".." | ".") || s.len() > 255)
                || path.len() > 4094
            {
                return Err(8);
            }
            let path = format!("/{path}");
            let mode = entry.header().mode().map_err(|_| 8)? & 0o7777;
            let stamp = entry.header().mtime().map_err(|_| 8)?;
            let kind = entry.header().entry_type();
            let node = if kind.is_dir() {
                self.create(&path, DIR | mode)?
            } else if kind.is_symlink() {
                let target = entry.link_name_bytes().ok_or(8)?;
                self.add(&path, LINK | mode, &target)?
            } else if kind.is_file() && entry.size() <= MAX_BYTES as u64 {
                let n = self.create(&path, REG | mode)?;
                n.resize(entry.size())?;
                entry.read_exact(&mut n.data.borrow_mut()).map_err(|_| 8)?;
                n.binary.set(n.data.borrow().starts_with(b"\x7fELF"));
                n
            } else {
                return Err(8);
            };
            node.modified.set(stamp.saturating_mul(1000));
        }
        Ok(())
    }
    pub fn get(&self, path: &str) -> Result<Rc<Node>> {
        self.nodes.get(path).cloned().ok_or(NOENT)
    }
    pub fn dir(&self, path: &str) -> Result<()> {
        if self.get(path)?.dir() {
            Ok(())
        } else {
            Err(NOTDIR)
        }
    }
    pub fn create(&mut self, path: &str, mode: u32) -> Result<Rc<Node>> {
        if self.nodes.contains_key(path) {
            return Err(EXIST);
        }
        if path != "/" {
            self.dir(parent(path))?
        }
        if self.nodes.len() >= MAX_NODES {
            return Err(28);
        }
        let node = Rc::new(Node {
            version: Cell::new(0),
            binary: Cell::new(false),
            ino: self.next,
            mode: Cell::new(mode),
            data: RefCell::new(Vec::new()),
            modified: Cell::new(crate::now()),
            disk: if path.starts_with("/proc/") {
                self.proc_disk.clone()
            } else {
                self.disk.clone()
            },
        });
        node.changed();
        self.next += 1;
        self.nodes.insert(path.to_string(), node.clone());
        Ok(node)
    }
    pub fn mutable(&self, n: &Rc<Node>) -> Result<()> {
        if n.binary.get() {
            return Err(26);
        }
        Ok(())
    }
    pub fn unlink(&mut self, path: &str, is_dir: bool) -> Result<u64> {
        let node = self.get(path)?;
        if node.dir() != is_dir {
            return Err(if is_dir { NOTDIR } else { ISDIR });
        }
        if matches!(path, "/" | HOME | "/home" | "/proc") || path.starts_with("/proc/") {
            return Err(16);
        }
        if is_dir && self.nodes.keys().any(|s| parent(s) == path) {
            return Err(39);
        }
        self.nodes.remove(path);
        self.disk.changed();
        Ok(0)
    }
    pub fn rename(&mut self, from: &str, to: &str) -> Result<u64> {
        let node = self.get(from)?;
        if from == to {
            return Ok(0);
        }
        if [from, to].iter().any(|s| {
            s.starts_with("/proc/") || s.starts_with("/dev/") || matches!(*s, "/proc" | "/dev")
        }) {
            return Err(16);
        }
        if matches!(from, HOME | "/home") || matches!(to, HOME | "/home") {
            return Err(16);
        }
        if from == "/" || to == "/" || to.starts_with(&format!("{from}/")) {
            return Err(EINVAL);
        }
        self.dir(parent(to))?;
        let prefix = format!("{from}/");
        let moves: Vec<_> = self
            .nodes
            .keys()
            .filter(|s| s.as_str() == from || s.starts_with(&prefix))
            .map(|s| (s.clone(), format!("{to}{}", &s[from.len()..])))
            .collect();
        if moves.iter().any(|(_, p)| p.len() >= 4096) {
            return Err(36);
        }
        if self.nodes.contains_key(to) {
            self.unlink(to, node.dir())?;
        }
        self.disk.changed();
        for (old, new) in moves {
            let node = self.nodes.remove(&old).unwrap();
            self.nodes.insert(new, node);
        }
        Ok(0)
    }
    pub fn open(&mut self, path: String, flags: u64, mode: u32) -> Result<Fd> {
        let how = OpenHow::legacy(flags as u32, mode).map_err(|_| EINVAL)?;
        let flags = how.flags() as u64;
        let create = flags & 64 != 0;
        if path.starts_with("/proc/") && (create || flags & 515 != 0) {
            return Err(30);
        }
        let n = match self.get(&path) {
            Ok(_) if create && flags & 128 != 0 => return Err(EXIST),
            Ok(n) => n,
            Err(NOENT) if create => self.create(&path, REG | (mode & 0o777))?,
            Err(e) => return Err(e),
        };
        if n.link() {
            return Err(40);
        }
        if flags & 0x4000 != 0 && !n.dir() {
            return Err(NOTDIR);
        }
        if flags & 3 != 0 || flags & 512 != 0 {
            if n.dir() {
                return Err(ISDIR);
            }
            self.mutable(&n)?;
            if flags & 512 != 0 {
                n.resize(0)?;
            }
        }
        Ok(Fd::new(path, n, flags, None))
    }
    pub fn entries(&self, fd: &Fd, cap: usize) -> Result<Vec<u8>> {
        if !fd.file.node.dir() {
            return Err(NOTDIR);
        }
        let base = &fd.file.path;
        let mut items = vec![
            (".", fd.file.node.as_ref()),
            ("..", self.nodes.get(parent(base)).ok_or(NOENT)?.as_ref()),
        ];
        for (name, node) in &self.nodes {
            if name != "/" && parent(name) == base {
                items.push((name.rsplit('/').next().unwrap(), node))
            }
        }
        let mut out = vec![];
        for (i, (name, n)) in items.into_iter().enumerate().skip(fd.file.pos.get()) {
            let len = (20 + name.len()).next_multiple_of(8);
            if out.len() + len > cap {
                if out.is_empty() {
                    return Err(EINVAL);
                }
                break;
            }
            let next = i + 1;
            let end = out.len() + len;
            out.extend(n.ino.to_le_bytes());
            out.extend((next as u64).to_le_bytes());
            out.extend((len as u16).to_le_bytes());
            out.push((n.mode.get() >> 12) as u8);
            out.extend(name.as_bytes());
            out.resize(end, 0);
            fd.file.pos.set(next);
        }
        Ok(out)
    }
}

#[derive(Clone)]
pub struct Fd {
    pub file: Rc<Open>,
    pub cloexec: CloseOnExec,
}
pub struct Open {
    pub path: String,
    pub node: Rc<Node>,
    pub flags: Cell<u64>,
    pub pos: Cell<usize>,
    pipe: Option<Rc<RefCell<PipeData>>>,
}
impl FileSlot for Fd {
    fn flag(&self) -> &CloseOnExec {
        &self.cloexec
    }
    fn copy_with(&self, cloexec: CloseOnExec) -> Self {
        Self {
            file: self.file.clone(),
            cloexec,
        }
    }
}
impl Drop for Open {
    fn drop(&mut self) {
        if let Some(pipe) = &self.pipe {
            let read = self.flags.get() & 3 == 0;
            pipe.borrow_mut().close(read, !read);
        }
    }
}
impl Fd {
    fn pipe_err(&self, err: trames_kernel_files::Errno) -> i32 {
        if err.0 == 11 && self.file.flags.get() & 2048 == 0 {
            BLOCK
        } else {
            err.0 as i32
        }
    }
    fn new(path: String, node: Rc<Node>, flags: u64, pipe: Option<Rc<RefCell<PipeData>>>) -> Self {
        Self {
            file: Rc::new(Open {
                path,
                node,
                flags: Cell::new(flags & !CLOEXEC),
                pos: Cell::new(0),
                pipe,
            }),
            cloexec: (flags & CLOEXEC != 0).into(),
        }
    }
    pub fn pipe(flags: u64) -> (Self, Self) {
        let mut data = PipeData::new();
        data.open(0, false).unwrap();
        data.open(1, false).unwrap();
        let pipe = Rc::new(RefCell::new(data));
        let node = Rc::new(Node {
            version: Cell::new(0),
            binary: Cell::new(false),
            ino: 0,
            mode: Cell::new(0o10600),
            data: RefCell::new(vec![]),
            modified: Cell::new(0),
            disk: Rc::default(),
        });
        (
            Self::new(String::new(), node.clone(), flags, Some(pipe.clone())),
            Self::new(String::new(), node, flags | 1, Some(pipe)),
        )
    }
    pub fn tty(&self) -> bool {
        self.file.path == "/dev/tty"
    }
    pub fn ready(&self, input: bool) -> i16 {
        let f = &self.file;
        if let Some(pipe) = &f.pipe {
            let read = f.flags.get() & 3 == 0;
            return pipe.borrow().poll(read, !read, 0, u16::MAX) as i16;
        }
        if self.tty() && !input {
            4
        } else {
            5
        }
    }
    pub fn read(&self, out: &mut [u8]) -> Result<usize> {
        let f = &self.file;
        if f.flags.get() & 3 == 1 {
            return Err(BADFD);
        }
        if f.node.dir() {
            return Err(ISDIR);
        }
        if let Some(pipe) = &f.pipe {
            let bytes = pipe
                .borrow_mut()
                .read(out.len())
                .map_err(|e| self.pipe_err(e))?;
            out[..bytes.len()].copy_from_slice(&bytes);
            return Ok(bytes.len());
        }
        match f.path.as_str() {
            "/dev/null" => return Ok(0),
            "/dev/zero" => {
                out.fill(0);
                return Ok(out.len());
            }
            "/dev/random" | "/dev/urandom" => {
                return if trames_interpreter::wasm::random(out) {
                    Ok(out.len())
                } else {
                    Err(5)
                }
            }
            _ => {}
        }
        let data = f.node.data.borrow();
        let pos = f.pos.get();
        let n = out.len().min(data.len().saturating_sub(pos));
        if n > 0 {
            out[..n].copy_from_slice(&data[pos..pos + n]);
            f.pos.set(pos + n)
        }
        Ok(n)
    }
    pub fn write(&self, bytes: &[u8]) -> Result<usize> {
        let f = &self.file;
        if f.flags.get() & 3 == 0 {
            return Err(BADFD);
        }
        if let Some(pipe) = &f.pipe {
            return pipe.borrow_mut().write(bytes).map_err(|e| self.pipe_err(e));
        }
        if f.node.mode.get() & KIND == TTY {
            return Ok(bytes.len());
        }
        let old = f.node.data.borrow().len();
        let pos = if f.flags.get() & 1024 != 0 {
            old
        } else {
            f.pos.get()
        };
        let end = pos.checked_add(bytes.len()).ok_or(27)?;
        if end > old {
            f.node.resize(end as u64)?;
        }
        f.node.data.borrow_mut()[pos..end].copy_from_slice(bytes);
        f.node.changed();
        f.pos.set(end);
        Ok(bytes.len())
    }
    pub fn seek(&self, offset: i64, whence: u64) -> Result<u64> {
        let f = &self.file;
        if f.pipe.is_some() || self.tty() {
            return Err(29);
        }
        let base = match whence {
            0 => 0,
            1 => f.pos.get(),
            2 => f.node.data.borrow().len(),
            _ => return Err(EINVAL),
        };
        let pos = (base as i64).checked_add(offset).ok_or(EINVAL)?;
        if !(0..=i32::MAX as i64).contains(&pos) {
            return Err(EINVAL);
        }
        f.pos.set(pos as usize);
        Ok(pos as u64)
    }
}
