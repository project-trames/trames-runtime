// SPDX-License-Identifier: GPL-3.0-or-later
//! Binary abstract names are scoped to this Guest. Never ask the
//! provider to resolve a UNIX path or open a local host connection.
use super::*;

pub(super) fn input(at: u64, len: u32) -> Result<Vec<u8>, u32> {
    if !(2..=110).contains(&len) {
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
impl Files {
    pub(super) fn destination(&self, kind: u32, bytes: &[u8]) -> Result<Rc<Socket>, u32> {
        let (name, abstract_name) = channel::address(bytes).map_err(|e| e.0)?;
        if !abstract_name {
            let id =
                self.root
                    .resolve(self.cwd, &name[2..name.len() - 1], true, process::access)?;
            process::access(self.root.node(id).inode(), 2)?;
            return Err(111);
        }
        self.unix.lookup(kind, &name).ok_or(111)
    }
}
impl Socket {
    pub(super) fn bind(self: &Rc<Self>, files: &mut Files, bytes: &[u8]) -> ResultCode {
        if self.name.borrow().len() != 2 {
            return Err(22);
        }
        files.unix.names.retain(|w| w.strong_count() != 0);
        let name = if bytes == [1, 0] {
            files.unix.automatic(self.kind)
        } else {
            let (name, abstract_name) = channel::address(bytes).map_err(|e| e.0)?;
            if !abstract_name {
                let path = &name[2..name.len() - 1];
                match files.root.resolve(files.cwd, path, false, process::access) {
                    Ok(_) => return Err(98),
                    Err(2) => (),
                    Err(e) => return Err(e),
                }
                let parent = match path.iter().rposition(|&c| c == b'/') {
                    Some(i) => files
                        .root
                        .resolve(files.cwd, &path[..=i], true, process::access)?,
                    None => files.cwd,
                };
                process::access(files.root.node(parent).inode(), 3)?;
                // The v4 grant currently creates regular files only.
                return Err(if files.root.writable_dir(parent) {
                    95
                } else {
                    30
                });
            }
            if files.unix.lookup(self.kind, &name).is_some() {
                return Err(98);
            }
            name
        };
        *self.name.borrow_mut() = name;
        files.unix.names.push(Rc::downgrade(self));
        Ok(0)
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
        l.backlog = backlog.min(128) as usize;
        self.notify.wake();
        Ok(0)
    }
    pub(super) fn connect(
        self: &Rc<Self>,
        files: &mut Files,
        bytes: &[u8],
        wait: &mut Option<Rc<Notify>>,
    ) -> ResultCode {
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
        let remote = files.destination(self.kind, bytes)?;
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
        let accepted = files.unix.allocate(self.kind)?;
        *accepted.name.borrow_mut() = remote.name.borrow().clone();
        accepted.inherit(&remote);
        Self::pair(self, &accepted, l.identity);
        accepted.pending_accept.set(true);
        l.pending.push_back(accepted);
        remote.notify.wake();
        Ok(0)
    }
    pub(super) fn accept(&self, files: &mut Files, status: u32, at: u64, len: u64) -> ResultCode {
        if self.kind == 2 {
            return Err(95);
        }
        let fd = files.table.available(0, process::nofile()).ok_or(24u32)?;
        let mut owner = self.listener.borrow_mut();
        let l = owner.as_mut().ok_or(22u32)?;
        let next = l.pending.pop_front().ok_or(11u32)?;
        self.notify.wake();
        if at != 0 {
            output(at, len, &next.peer_name()?)?;
        }
        next.pending_accept.set(false);
        files
            .table
            .insert(fd, Slot::new(Object::Socket(next), status));
        Ok(fd.into())
    }
}
