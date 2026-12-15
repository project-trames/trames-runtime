// SPDX-License-Identifier: GPL-3.0-or-later
//! Abstract names and live endpoints are local to this Guest. The store
//! persists only a socket inode. Resolve the current path before looking
//! up its generation, never match live sockets by the spelling of a path.
use super::*;

pub(super) fn input(at: u64, len: u32) -> Result<Vec<u8>, u32> {
    if !(2..=128).contains(&len) {
        return Err(22);
    }
    let mut bytes = vec![0; len as usize];
    memory::read(at, &mut bytes)?;
    Ok(bytes)
}
pub(super) fn output(at: u64, len: u64, bytes: &[u8]) -> ResultCode {
    let mut n = [0; 4];
    memory::read(len, &mut n)?;
    let max = i32::from_le_bytes(n);
    if max < 0 {
        return Err(22);
    }
    memory::store(at, &bytes[..bytes.len().min(max as usize)])?;
    memory::store(len, &(bytes.len() as u32).to_le_bytes())?;
    Ok(0)
}

pub(in crate::files) struct Binding {
    socket: Rc<Socket>,
    name: Vec<u8>,
    id: usize,
}
impl Binding {
    pub(in crate::files) fn complete(
        self,
        files: &mut Files,
        result: Result<usize, u32>,
    ) -> ResultCode {
        self.socket.binding.set(false);
        result.map_err(|e| if e == 17 { 98 } else { e })?;
        self.socket.inode.set(Some(files.root.number(self.id)));
        self.socket.publish(files, self.name);
        Ok(0)
    }
}

impl Namespace {
    fn lookup(&self, kind: u32, name: &[u8]) -> Option<Rc<Socket>> {
        self.names
            .iter()
            .filter_map(Weak::upgrade)
            .find(|s| s.kind == kind && *s.name.borrow() == name)
    }
    fn automatic(&mut self, kind: u32) -> Vec<u8> {
        loop {
            self.auto = (self.auto + 1) & 0xfffff;
            let mut name = vec![1, 0, 0, 0, 0, 0, 0, 0];
            for i in 0..5 {
                name[7 - i] = b"0123456789abcdef"[((self.auto >> (i * 4)) & 15) as usize]
            }
            if self.lookup(kind, &name).is_none() {
                return name;
            }
        }
    }
}
pub(in crate::files) enum Bind {
    Busy,
    Ready,
    Store(Binding),
}

impl Files {
    pub(in crate::files) fn bind(&mut self, a: [u64; 6]) -> Result<Option<u64>, u32> {
        let s = self.slot(a[0] as u32)?.open.socket()?.clone();
        let name = input(a[1], a[2] as u32)?;
        match self.bind_name(&s, &name, self.cwd)? {
            Bind::Busy => return Ok(None),
            Bind::Ready => (),
            Bind::Store(binding) => self.resume = Some(Resume::Bind(binding)),
        }
        Ok(Some(0))
    }
    pub(in crate::files) fn bind_name(
        &mut self,
        s: &Rc<Socket>,
        name: &[u8],
        cwd: usize,
    ) -> Result<Bind, u32> {
        if s.tcp.is_some() {
            return s.bind_tcp(self, name).map(|_| Bind::Ready);
        }
        if s.route.is_some() {
            return s.bind_route(self, name).map(|_| Bind::Ready);
        }
        // Only pathname binds need the volume. Classify the same snapshot
        // that bind consumes, so user memory cannot change the decision.
        if self.root.pending() && name.get(2).is_some_and(|&b| b != 0) {
            return Ok(Bind::Busy);
        }
        s.bind_at(self, name, cwd)
    }
    pub(super) fn destination(&self, kind: u32, bytes: &[u8]) -> Result<Rc<Socket>, u32> {
        self.destination_at(kind, bytes, self.cwd)
    }
    fn destination_at(&self, kind: u32, bytes: &[u8], cwd: usize) -> Result<Rc<Socket>, u32> {
        let (name, abstract_name) = channel::address(bytes).map_err(|e| e.0)?;
        if !abstract_name {
            let id = self.resolve(cwd, &name[2..name.len() - 1], true)?;
            process::access(self.root.node(id).inode(), 2)?;
            let number = self.root.number(id);
            let socket = self
                .unix
                .names
                .iter()
                .filter_map(Weak::upgrade)
                .find(|s| s.inode.get() == Some(number))
                .ok_or(111u32)?;
            return if socket.kind == kind {
                Ok(socket)
            } else {
                Err(91)
            };
        }
        self.unix.lookup(kind, &name).ok_or(111)
    }
}
impl Socket {
    pub(super) fn bind(self: &Rc<Self>, files: &mut Files, bytes: &[u8]) -> ResultCode {
        // Only automatic (unnamed) binds originate from send/connect.
        debug_assert_eq!(bytes, &[1, 0]);
        self.bind_at(files, bytes, files.cwd).map(|_| 0)
    }
    fn bind_at(self: &Rc<Self>, files: &mut Files, bytes: &[u8], cwd: usize) -> Result<Bind, u32> {
        if self.binding.get() || self.name.borrow().len() != 2 {
            return Err(22);
        }
        files.unix.names.retain(|w| w.strong_count() != 0);
        let name = if bytes == [1, 0] {
            files.unix.automatic(self.kind)
        } else {
            let (name, abstract_name) = channel::address(bytes).map_err(|e| e.0)?;
            if !abstract_name {
                let path = &name[2..name.len() - 1];
                match files.resolve(cwd, path, false) {
                    Ok(_) => return Err(98),
                    Err(2) => (),
                    Err(e) => return Err(e),
                }
                let id = files.create_leaf(cwd, path, 0o777, SOCK)?;
                if files.root.ram(id).is_some() {
                    self.inode.set(Some(files.root.number(id)));
                    self.publish(files, name);
                    return Ok(Bind::Ready);
                }
                self.binding.set(true);
                return Ok(Bind::Store(Binding {
                    socket: self.clone(),
                    name,
                    id,
                }));
            }
            if files.unix.lookup(self.kind, &name).is_some() {
                return Err(98);
            }
            name
        };
        self.publish(files, name);
        Ok(Bind::Ready)
    }
    fn publish(self: &Rc<Self>, files: &mut Files, name: Vec<u8>) {
        *self.name.borrow_mut() = name;
        files.unix.names.push(Rc::downgrade(self));
    }
    pub(super) fn listen(&self, backlog: u32) -> ResultCode {
        if self.kind == 2 {
            return Err(95);
        }
        if self.link.borrow().peer.is_some() || self.name.borrow().len() == 2 {
            return Err(22);
        }
        let mut state = self.listener.borrow_mut();
        let l = state.get_or_insert_with(|| Listener {
            pending: VecDeque::new(),
            backlog: 0,
            identity: identity(),
        });
        l.backlog = sysctl::listen_backlog(backlog) as usize;
        self.notify.wake();
        Ok(0)
    }
    pub(super) fn connect(
        self: &Rc<Self>,
        files: &mut Files,
        bytes: &[u8],
        wait: &mut Option<Rc<Notify>>,
    ) -> ResultCode {
        self.connect_at(files, bytes, wait, files.cwd)
    }
    pub(in crate::files) fn connect_at(
        self: &Rc<Self>,
        files: &mut Files,
        bytes: &[u8],
        wait: &mut Option<Rc<Notify>>,
        cwd: usize,
    ) -> ResultCode {
        if self.route.is_some() {
            return self.connect_route(files, bytes);
        }
        if self.kind == 2 && bytes[..2] == [0, 0] && self.link.borrow().addressed {
            self.link.borrow_mut().peer = None;
            return Ok(0);
        }
        if self.listener.borrow().is_some() {
            return Err(22);
        }
        if self.kind != 2 && self.link.borrow().peer.is_some() {
            return Err(106);
        }
        let remote = files.destination_at(self.kind, bytes, cwd)?;
        if self.options.passcred.get() && self.name.borrow().len() == 2 {
            self.bind(files, &[1, 0])?;
        }
        if self.kind == 2 {
            let mut link = self.link.borrow_mut();
            if !link.addressed {
                return Err(106);
            }
            link.peer = Some(Peer::new(&remote, [0, u32::MAX, u32::MAX]));
            return Ok(0);
        }
        let mut owner = remote.listener.borrow_mut();
        let l = owner.as_mut().ok_or(111u32)?;
        if l.pending.len() > l.backlog {
            *wait = Some(remote.notify.clone());
            return Err(11);
        }
        let accepted = files.unix.allocate(self.kind, 1, 0)?;
        *accepted.name.borrow_mut() = remote.name.borrow().clone();
        accepted.inherit(&remote);
        Self::pair(self, &accepted, l.identity);
        accepted.pending_accept.set(true);
        l.pending.push_back(accepted);
        remote.notify.wake();
        Ok(0)
    }
    pub(super) fn accept(
        self: &Rc<Self>,
        files: &mut Files,
        status: u32,
        at: u64,
        len: u64,
    ) -> ResultCode {
        if self.kind == 2 {
            return Err(95);
        }
        crate::files::sysctl::admit(1)?;
        let fd = files.table.available(0, process::nofile()).ok_or(24u32)?;
        let next = self.dequeue(files)?;
        if at != 0 {
            output(at, len, &next.peer_name()?)?;
        }
        files.table.insert(fd, next.accepted(status));
        Ok(fd.into())
    }
    pub(in crate::files) fn dequeue(self: &Rc<Self>, files: &mut Files) -> Result<Rc<Socket>, u32> {
        if self.kind == 2 || self.route.is_some() {
            return Err(95);
        }
        let mut owner = self.listener.borrow_mut();
        let l = owner.as_mut().ok_or(22u32)?;
        let next = l.pending.pop_front().ok_or(11u32)?;
        drop(owner);
        self.promote(files);
        self.notify.wake();
        Ok(next)
    }
    pub(in crate::files) fn accepted(self: Rc<Self>, status: u32) -> Slot {
        self.pending_accept.set(false);
        Slot::new(Object::Socket(self), status)
    }
}
