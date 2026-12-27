// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux AArch64 subset for BusyBox and Alpine. No syscall passes
//! through to a host path, process, network stack or command interpreter.
use crate::{fs::*, now, ticks, Result, Session, Task, BLOCK, EINVAL, MAX_TASKS};
use std::rc::Rc;
const FD_LIMIT: i32 = 256;
const CHUNK: usize = 65536;
const ENOSYS: i32 = 38;

impl Task {
    fn file(&self, fd: u64) -> Result<Fd> {
        self.files.get(&(fd as u32)).cloned().ok_or(BADFD)
    }
    fn install(&mut self, fd: Fd, min: i32) -> Result<u64> {
        if !(0..FD_LIMIT).contains(&min) {
            return Err(EINVAL);
        }
        let free = self
            .files
            .available(min as u32, FD_LIMIT as u32)
            .ok_or(24)?;
        self.files.insert(free, fd);
        Ok(free as u64)
    }
    fn path(&self, fs: &Fs, dir: u64, addr: u64, follow: bool) -> Result<String> {
        let name = self.mem.cstr(addr)?;
        if name.starts_with('/') || dir as i32 == CWD as i32 {
            return fs.walk(&self.cwd, &name, follow);
        }
        let f = self.file(dir)?;
        if !f.file.node.dir() {
            return Err(NOTDIR);
        }
        fs.walk(&f.file.path, &name, follow)
    }
    fn timeout(&mut self, ptr: u64) -> Result<bool> {
        if self.deadline.is_none() {
            let sec = self.mem.word(ptr)?;
            let ns = self.mem.word(ptr + 8)?;
            if ns >= 1_000_000_000 || (sec as i64) < 0 {
                return Err(EINVAL);
            }
            self.deadline = Some(
                ticks()
                    .saturating_add(sec.saturating_mul(1_000_000_000))
                    .saturating_add(ns),
            );
        }
        Ok(ticks() >= self.deadline.unwrap())
    }
    fn fcntl(&mut self, id: u64, cmd: u64, arg: u64) -> Result<u64> {
        let fd = self.file(id)?;
        match cmd {
            0 | 1030 => {
                if arg >= FD_LIMIT as u64 {
                    return Err(EINVAL);
                }
                self.files
                    .duplicate(id as u32, arg as u32, FD_LIMIT as u32, cmd == 1030)
                    .map(u64::from)
                    .map_err(|e| e as i32)
            }
            1 => Ok(fd.cloexec.get() as u64),
            2 => {
                fd.cloexec.set(arg & 1 != 0);
                Ok(0)
            }
            3 => Ok(fd.file.flags.get()),
            4 => {
                fd.file
                    .flags
                    .set((fd.file.flags.get() & !3072) | (arg & 3072));
                Ok(0)
            }
            _ => Err(EINVAL),
        }
    }
}

impl Session {
    fn transfer(
        &mut self,
        t: &mut Task,
        id: u64,
        ptr: u64,
        count: u64,
        write: bool,
    ) -> Result<u64> {
        let fd = t.file(id)?;
        let len = count.min(CHUNK as u64) as usize;
        if len == 0 {
            return Ok(0);
        }
        let mut buf = vec![0; len];
        if write {
            t.mem.read(ptr, &mut buf)?;
            if fd.tty() {
                self.tty.write(&buf);
                return Ok(len as u64);
            }
            match fd.write(&buf) {
                Err(32) if t.pid != 1 => {
                    t.status = Some(13);
                    Err(32)
                }
                other => other.map(|n| n as u64),
            }
        } else {
            let n = if fd.tty() {
                self.tty.read(&mut buf)?
            } else {
                fd.read(&mut buf)?
            };
            t.mem.write(ptr, &buf[..n])?;
            Ok(n as u64)
        }
    }
    fn vector_io(&mut self, t: &mut Task, id: u64, vec: u64, n: u64, write: bool) -> Result<u64> {
        if n > 1024 {
            return Err(EINVAL);
        }
        let mut done = 0;
        for i in 0..n {
            let base = t.mem.word(vec + i * 16)?;
            let len = t.mem.word(vec + i * 16 + 8)?;
            match self.transfer(t, id, base, len, write) {
                Ok(got) => {
                    done += got;
                    if got < len || done >= CHUNK as u64 {
                        break;
                    }
                }
                Err(_) if done != 0 => break,
                Err(e) => return Err(e),
            }
        }
        Ok(done)
    }
    fn poll(&mut self, t: &mut Task, fds: u64, n: u64, timeout: u64) -> Result<u64> {
        if n > FD_LIMIT as u64 {
            return Err(EINVAL);
        }
        let mut ready = 0;
        for i in 0..n {
            let p = fds + 8 * i;
            let id = t.mem.u32(p)? as i32;
            let events = i16::from_le_bytes(t.mem.read_array(p + 4)?);
            let found = if id < 0 {
                0
            } else {
                t.file(id as u64).map_or(32, |fd| {
                    fd.ready(self.tty.line.readable()) & (events | 0x38)
                })
            };
            t.mem.write(p + 6, &found.to_le_bytes())?;
            if found != 0 {
                ready += 1;
            }
        }
        if ready > 0 || timeout != 0 && t.timeout(timeout)? {
            Ok(ready)
        } else {
            Err(BLOCK)
        }
    }
    fn fork(&mut self, t: &Task, flags: u64) -> Result<u64> {
        if flags & !0x4100 != 17 || (flags & 0x100 != 0 && flags & 0x4000 == 0) {
            return Err(ENOSYS);
        }
        if self.tasks.len() + 1 + self.zombies.len() >= MAX_TASKS {
            return Err(11);
        }
        let mut child = Task {
            cpu: t.cpu.clone(),
            mem: t.mem.clone(),
            pid: self.next,
            parent: t.pid,
            group: t.group,
            exe: t.exe.clone(),
            cmdline: t.cmdline.clone(),
            cpu_ns: 0,
            start_ticks: self.accounting.elapsed() / crate::NS_PER_TICK,
            cwd: t.cwd.clone(),
            files: t.files.fork(),
            pending: None,
            deadline: None,
            status: None,
            mask: t.mask,
            actions: t.actions.clone(),
            umask: t.umask,
        };
        self.next += 1;
        child.cpu.set_x(0, 0);
        child.cpu.clear_exclusive();
        let id = child.pid;
        self.fs.add_pid(id);
        self.tasks.push_back(child);
        Ok(id as u64)
    }
    fn exec(&self, t: &mut Task, path: u64, args: u64, vars: u64) -> Result<u64> {
        let path = t.path(&self.fs, CWD, path, true)?;
        let file = self.fs.get(&path)?;
        if file.mode.get() & 0o111 == 0 || file.dir() {
            return Err(13);
        }
        let mut args = t.mem.strings(args)?;
        let env = t.mem.strings(vars)?;
        let mut exe = path.clone();
        if !file.binary.get() {
            let bytes = file.data.borrow();
            let line = bytes.split(|b| *b == 10).next().unwrap_or_default();
            if !matches!(line, b"#!/bin/sh" | b"#!/bin/ash") {
                return Err(8);
            }
            exe = "/bin/busybox".to_string();
            args.splice(..1.min(args.len()), ["/bin/sh".to_string(), path.clone()]);
        }
        if args.is_empty() {
            args.push(path)
        }
        let mut mem = if !file.binary.get() || Rc::ptr_eq(&file, &self.busybox) {
            self.template.clone()
        } else {
            Self::load(&self.fs, &file, self.template.budget())?
        };
        let cpu = mem.start(&args, &env)?;
        drop(t.files.take_exec());
        t.actions
            .retain(|_, action| action[..8] == 1u64.to_le_bytes());
        t.cmdline = Rc::new(
            args.iter()
                .flat_map(|s| s.bytes().chain([0]))
                .take(4096)
                .collect(),
        );
        t.exe = exe;
        t.mem = mem;
        t.cpu = cpu;
        Ok(0)
    }
    fn wait(
        &mut self,
        t: &mut Task,
        id: i32,
        status: u64,
        options: u64,
        rusage: u64,
    ) -> Result<u64> {
        let matches = |parent, pid, group| {
            parent == t.pid
                && match id {
                    -1 => true,
                    0 => group == t.group,
                    n if n > 0 => pid == n as u32,
                    n => group == n.unsigned_abs(),
                }
        };
        if let Some(i) = self
            .zombies
            .iter()
            .position(|&(parent, pid, group, _)| matches(parent, pid, group))
        {
            let (_, pid, _, code) = self.zombies[i];
            if status != 0 {
                t.mem.write(status, &code.to_le_bytes())?
            }
            if rusage != 0 {
                t.mem.write(rusage, &[0; 144])?
            }
            self.zombies.remove(i);
            return Ok(pid as u64);
        }
        if !self.tasks.iter().any(|p| matches(p.parent, p.pid, p.group)) {
            return Err(10);
        }
        if options & 1 != 0 {
            Ok(0)
        } else {
            Err(BLOCK)
        }
    }
    fn signal(&mut self, t: &mut Task, id: i32, sig: u64) -> Result<u64> {
        if sig > 64 {
            return Err(EINVAL);
        }
        let group = t.group;
        let mut found = false;
        for p in self.tasks.iter_mut().chain(std::iter::once(t)) {
            let matches = match id {
                0 => p.group == group,
                -1 => p.pid != 1,
                n if n < 0 => p.group == n.unsigned_abs(),
                n => p.pid == n as u32,
            };
            if matches {
                found = true;
                if p.pid != 1 && matches!(sig, 1..=15) {
                    p.status = Some(sig as u32);
                }
            }
        }
        if found {
            Ok(0)
        } else {
            Err(3)
        }
    }

    pub fn syscall(&mut self, t: &mut Task, n: u32, [a, b, c, d, e, f]: [u64; 6]) -> Result<u64> {
        match n {
            17 => {
                let s = format!("{}\0", t.cwd);
                if s.len() as u64 > b {
                    return Err(34);
                }
                t.mem.write(a, s.as_bytes())?;
                Ok(s.len() as u64)
            }
            23 => t.fcntl(a, 0, 0),
            24 => {
                if a == b || c & !CLOEXEC != 0 {
                    return Err(EINVAL);
                }
                if b >= FD_LIMIT as u64 {
                    return Err(BADFD);
                }
                t.files
                    .duplicate_to(a as u32, b as u32, c & CLOEXEC != 0)
                    .map_err(|e| e as i32)?;
                Ok(b)
            }
            25 => t.fcntl(a, b, c),
            29 => {
                if !t.file(a)?.tty() {
                    return Err(25);
                }
                self.tty.ioctl(&mut t.mem, b, c)
            }
            34 => {
                let path = t.path(&self.fs, a, b, false)?;
                if path.starts_with("/proc/") {
                    return Err(30);
                }
                self.fs
                    .create(&path, DIR | ((c as u32) & !t.umask & 0o777))?;
                Ok(0)
            }
            36 => {
                let target = t.mem.cstr(a)?;
                if target.is_empty() {
                    return Err(NOENT);
                }
                let path = t.path(&self.fs, b, c, false)?;
                if path.starts_with("/proc/") {
                    return Err(30);
                }
                self.fs.add(&path, LINK | 0o777, target.as_bytes())?;
                Ok(0)
            }
            35 => self
                .fs
                .unlink(&t.path(&self.fs, a, b, false)?, c & 512 != 0),
            38 | 276 => {
                if n == 276 && e != 0 {
                    return Err(EINVAL);
                }
                self.fs.rename(
                    &t.path(&self.fs, a, b, false)?,
                    &t.path(&self.fs, c, d, false)?,
                )
            }
            43 | 44 => {
                if n == 43 {
                    self.fs.get(&t.path(&self.fs, CWD, a, true)?)?;
                } else {
                    t.file(a)?;
                }
                t.mem.write(b, &self.fs.statfs())?;
                Ok(0)
            }
            45 | 46 => {
                let (node, len) = if n == 45 {
                    (self.fs.get(&t.path(&self.fs, CWD, a, true)?)?, b)
                } else {
                    let fd = t.file(a)?;
                    if fd.file.flags.get() & 3 == 0 {
                        return Err(EINVAL);
                    }
                    (fd.file.node.clone(), b)
                };
                self.fs.mutable(&node)?;
                node.resize(len)?;
                Ok(0)
            }
            48 | 439 => {
                let node = self.fs.get(&t.path(&self.fs, a, b, true)?)?;
                if c & 1 != 0 && node.mode.get() & 0o111 == 0 {
                    return Err(13);
                }
                Ok(0)
            }
            49 | 50 => {
                let path = if n == 49 {
                    t.path(&self.fs, CWD, a, true)?
                } else {
                    t.file(a)?.file.path.clone()
                };
                self.fs.dir(&path)?;
                t.cwd = path;
                Ok(0)
            }
            52 | 53 => {
                let (node, mode) = if n == 52 {
                    (t.file(a)?.file.node.clone(), b)
                } else {
                    (self.fs.get(&t.path(&self.fs, a, b, true)?)?, c)
                };
                self.fs.mutable(&node)?;
                node.mode
                    .set((node.mode.get() & !0o777) | (mode as u32 & 0o777));
                node.changed();
                Ok(0)
            }
            56 => {
                let path = t.path(&self.fs, a, b, c & 0x8000 == 0 && c & 192 != 192)?;
                if path.starts_with("/proc/") {
                    self.refresh_proc(&path, t)?;
                }
                if t.files.available(0, FD_LIMIT as u32).is_none() {
                    return Err(24);
                }
                let fd = self.fs.open(path, c, d as u32 & !t.umask)?;
                t.install(fd, 0)
            }
            57 => {
                t.files.remove(&(a as u32)).ok_or(BADFD)?;
                Ok(0)
            }
            59 => {
                if b & !(CLOEXEC | 2048) != 0 {
                    return Err(EINVAL);
                }
                let ticket = t
                    .files
                    .reserve::<2>(FD_LIMIT as u32)
                    .map_err(|e| e as i32)?;
                let [r, w] = ticket.numbers();
                if let Err(err) = t.mem.put(a, r as u64 | ((w as u64) << 32)) {
                    t.files.cancel(ticket);
                    return Err(err);
                }
                let (read, write) = Fd::pipe(b);
                t.files.publish(ticket, [read, write]);
                Ok(0)
            }
            61 => {
                let out = self.fs.entries(&t.file(a)?, c.min(CHUNK as u64) as usize)?;
                t.mem.write(b, &out)?;
                Ok(out.len() as u64)
            }
            62 => t.file(a)?.seek(b as i64, c),
            63 | 64 => self.transfer(t, a, b, c, n == 64),
            65 | 66 => self.vector_io(t, a, b, c, n == 66),
            73 => self.poll(t, a, b, c),
            78 => {
                let path = t.path(&self.fs, a, b, false)?;
                let target = if path == "/proc/self/exe" {
                    t.exe.clone()
                } else if let Some(id) = path.strip_prefix("/proc/self/fd/") {
                    t.file(id.parse().map_err(|_| NOENT)?)?.file.path.clone()
                } else {
                    let link = self.fs.get(&path)?;
                    if !link.link() {
                        return Err(EINVAL);
                    }
                    let text = String::from_utf8(link.data.borrow().clone()).map_err(|_| EINVAL)?;
                    text
                };
                let len = target.len().min(d as usize);
                t.mem.write(c, &target.as_bytes()[..len])?;
                Ok(len as u64)
            }
            79 | 80 => {
                let (node, ptr) = if n == 80 {
                    (t.file(a)?.file.node.clone(), b)
                } else if d & 4096 != 0 && t.mem.cstr(b)?.is_empty() {
                    (t.file(a)?.file.node.clone(), c)
                } else {
                    (self.fs.get(&t.path(&self.fs, a, b, d & 256 == 0)?)?, c)
                };
                t.mem.write(ptr, &node.stat())?;
                Ok(0)
            }
            81 => Ok(0),
            82 | 83 => {
                t.file(a)?;
                Ok(0)
            }
            88 => {
                let node = if b == 0 {
                    t.file(a)?.file.node.clone()
                } else {
                    self.fs.get(&t.path(&self.fs, a, b, true)?)?
                };
                self.fs.mutable(&node)?;
                node.changed();
                Ok(0)
            }
            93 | 94 => {
                t.status = Some((a as u32 & 255) << 8);
                Ok(0)
            }
            96 | 172 | 178 => Ok(t.pid as u64),
            101 | 115 => {
                if n == 115 && b != 0 {
                    return Err(EINVAL);
                }
                if t.timeout(if n == 101 { a } else { c })? {
                    Ok(0)
                } else {
                    Err(BLOCK)
                }
            }
            113 | 169 => {
                let time = if n == 169 || a == 0 {
                    now() * 1_000_000
                } else {
                    ticks()
                };
                let ptr = if n == 169 { a } else { b };
                if ptr != 0 {
                    t.mem.put(ptr, time / 1_000_000_000)?;
                    t.mem.put(
                        ptr + 8,
                        (time % 1_000_000_000) / if n == 169 { 1000 } else { 1 },
                    )?
                }
                Ok(0)
            }
            123 => {
                if b < 8 || b & 7 != 0 {
                    return Err(EINVAL);
                }
                if a != 0 && a != t.pid as u64 && !self.tasks.iter().any(|p| p.pid as u64 == a) {
                    return Err(3);
                }
                t.mem.put(c, 1)?;
                Ok(8)
            }
            124 => Ok(0),
            129 | 130 => self.signal(t, a as i32, b),
            131 => self.signal(t, b as i32, c),
            134 => {
                if !(1..=64).contains(&a) || a == 9 || a == 19 {
                    return Err(EINVAL);
                }
                let old = t.actions.get(&a).copied().unwrap_or([0; 32]);
                if b != 0 {
                    t.actions.insert(a, t.mem.read_array(b)?);
                }
                if c != 0 {
                    t.mem.write(c, &old)?
                }
                Ok(0)
            }
            135 => {
                let old = t.mask;
                if b != 0 {
                    let value = t.mem.word(b)?;
                    t.mask = match a {
                        0 => old | value,
                        1 => old & !value,
                        2 => value,
                        _ => return Err(EINVAL),
                    }
                }
                if c != 0 {
                    t.mem.put(c, old)?
                }
                Ok(0)
            }
            153 => {
                if a != 0 {
                    t.mem.write(a, &[0; 32])?
                }
                Ok(ticks() / 10_000_000)
            }
            154 | 155 => {
                let p = if a == 0 || a == t.pid as u64 {
                    t
                } else {
                    self.tasks.iter_mut().find(|p| p.pid == a as u32).ok_or(3)?
                };
                if n == 155 {
                    return Ok(p.group as u64);
                }
                p.group = if b == 0 { p.pid } else { b as u32 };
                Ok(0)
            }
            156 => Ok(1),
            158 => {
                if a != 0 {
                    t.mem.write(b, &0u32.to_le_bytes())?
                }
                Ok(1)
            }
            160 => {
                let mut buf = [0u8; 390];
                for (i, s) in [
                    "Linux",
                    "trames",
                    "6.6.0-trames",
                    "#1 WebAssembly",
                    "aarch64",
                    "(none)",
                ]
                .iter()
                .enumerate()
                {
                    buf[65 * i..65 * i + s.len()].copy_from_slice(s.as_bytes());
                }
                t.mem.write(a, &buf)?;
                Ok(0)
            }
            163 | 261 => {
                let (resource, ptr) = if n == 163 {
                    (a, b)
                } else {
                    if c != 0 {
                        return Err(1);
                    }
                    (b, d)
                };
                let val = match resource {
                    3 => 2 << 20,
                    6 => MAX_TASKS as u64,
                    7 => FD_LIMIT as u64,
                    _ => u64::MAX,
                };
                if ptr != 0 {
                    t.mem.put(ptr, val)?;
                    t.mem.put(ptr + 8, val)?
                }
                Ok(0)
            }
            166 => {
                let old = t.umask;
                t.umask = a as u32 & 0o777;
                Ok(old as u64)
            }
            173 => Ok(t.parent as u64),
            174..=177 => Ok(0),
            179 => {
                t.mem.write(a, &[0; 112])?;
                t.mem.put(a, self.accounting.elapsed() / 1_000_000_000)?;
                for (i, load) in self.accounting.load.values().into_iter().enumerate() {
                    t.mem.put(a + 8 + i as u64 * 8, load)?;
                }
                t.mem.put(a + 32, crate::memory::RAM_BYTES)?;
                t.mem.put(a + 40, self.template.budget().available())?;
                t.mem
                    .write(a + 80, &((self.tasks.len() + 1) as u16).to_le_bytes())?;
                t.mem.write(a + 104, &1u32.to_le_bytes())?;
                Ok(0)
            }
            198 => Err(97),
            214 => Ok(t.mem.brk(a)),
            215 => t.mem.unmap(a, b),
            220 => self.fork(t, a),
            221 => self.exec(t, a, b, c),
            222 => {
                if d & 0x20 != 0 {
                    return t.mem.mmap(a, b, c, d, None);
                }
                let fd = t.file(e)?;
                if f & 4095 != 0 {
                    return Err(EINVAL);
                }
                if c & 4 != 0 && !fd.file.node.binary.get() {
                    return Err(13);
                }
                let data = fd.file.node.data.borrow();
                let offset = usize::try_from(f).map_err(|_| EINVAL)?;
                t.mem
                    .mmap(a, b, c, d, Some(data.get(offset..).ok_or(EINVAL)?))
            }
            226 => t.mem.protect(a, b, c),
            260 => self.wait(t, a as i32, b, c, d),
            278 => {
                let mut bytes = vec![0; b.min(CHUNK as u64) as usize];
                if !trames_interpreter::wasm::random(&mut bytes) {
                    return Err(5);
                }
                t.mem.write(a, &bytes)?;
                Ok(bytes.len() as u64)
            }
            _ => Err(ENOSYS),
        }
    }
}
