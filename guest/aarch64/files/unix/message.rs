// SPDX-License-Identifier: GPL-3.0-or-later
//! Import descriptors, iovecs and control records once. All later user
//! copies run after restoring the issuing address space.
use super::*;
use crate::files::{vectors::Buffers, wait::Send};
use net::{NetError, MSG_DONTWAIT, MSG_PEEK, MSG_TRUNC, MSG_WAITALL};

struct Header {
    at: u64,
    name: u64,
    size: u32,
    control: u64,
    capacity: u64,
}
impl Header {
    fn import(at: u64) -> Result<(Self, Buffers), u32> {
        let mut raw = [0; 56];
        memory::read(at, &mut raw)?;
        let word = |idx: usize| u64::from_le_bytes(raw[idx..idx + 8].try_into().unwrap());
        if word(24) > 1024 {
            return Err(90);
        }
        Ok((
            Self {
                at,
                name: word(0),
                size: word(8) as u32,
                control: word(32),
                capacity: word(40),
            },
            Buffers::import(true, word(16), word(24))?,
        ))
    }
    fn import_control(&self, files: &Files) -> Result<(Option<Rights>, bool), u32> {
        if self.capacity > 65536 {
            return Err(105);
        }
        let mut explicit = false;
        let fds = net::local_input(
            self.capacity,
            |offset, bytes| {
                memory::read(self.control.checked_add(offset).ok_or(NetError(14))?, bytes)
                    .map_err(NetError)
            },
            |ids| {
                if ids != credentials() {
                    return Err(NetError(1));
                }
                explicit = true;
                Ok(())
            },
        )
        .map_err(|e| e.0)?;
        if fds.is_empty() {
            return Ok((None, explicit));
        }
        let mut rights = Vec::new();
        for fd in fds {
            rights.push(files.slot(fd)?.open.clone())
        }
        Ok((
            Some(Rc::new(Bundle {
                fds: rights,
                _ticket: files.unix.bundles.reserve().map_err(|_| 109u32)?,
            })),
            explicit,
        ))
    }
    fn export(
        &self,
        files: &mut Files,
        msg: &channel::Received<Rights>,
        flags: u32,
        name: &[u8],
    ) -> Result<(), u32> {
        let cred = (msg.options[0] != 0 && msg.has_sender)
            .then(|| msg.credentials.unwrap_or([0, 65534, 65534]));
        let stamp = msg.timestamp.filter(|_| msg.options[1] != 0).map(|mut ts| {
            if matches!(msg.options[1], 29 | 63) {
                ts[1] /= 1000;
            }
            (msg.options[1], ts)
        });
        let mut scratch = [0; net::LOCAL_CONTROL_INLINE];
        let mut installed = Vec::new();
        let (data, lost) =
            net::local_control(&mut scratch, self.capacity as usize, cred, stamp, |slots| {
                let Some(rights) = msg.rights.as_ref() else {
                    return (Vec::new(), false);
                };
                let mut iter = rights.fds.iter().take(slots).map(|o| Slot {
                    open: o.clone(),
                    flag: (flags & 0x40000000 != 0).into(),
                });
                installed = files.table.receive(&mut iter, process::nofile());
                (installed.clone(), installed.len() < rights.fds.len())
            });
        let out_flags = (flags & 0x40000000)
            | if msg.truncated { MSG_TRUNC } else { 0 }
            | if lost { 8 } else { 0 };
        let result = (|| {
            if self.name != 0 {
                memory::store(self.name, &name[..name.len().min(self.size as usize)])?;
                memory::store(self.at + 8, &(name.len() as u32).to_le_bytes())?;
            }
            memory::store(self.control, &data)?;
            memory::store(self.at + 40, &(data.len() as u64).to_le_bytes())?;
            memory::store(self.at + 48, &out_flags.to_le_bytes())
        })();
        if result.is_err() {
            for fd in installed {
                files.table.remove(&fd);
            }
        }
        result
    }
}

fn credentials() -> [u32; 3] {
    let [uid, _, gid, _] = process::ids();
    [schedule::current().tgid, uid, gid]
}

pub(super) struct Message {
    pub flags: u32,
    pub done: usize,
    n: u32,
    read: bool,
    buffers: Buffers,
    staged: Vec<u8>,
    pub(super) send: Option<Send>,
    addr: Option<Vec<u8>>,
    output: Option<(u64, u64)>,
    header: Option<Header>,
    rights: Option<Rights>,
    explicit: bool,
}
impl Message {
    pub(super) fn new(files: &Files, socket: &Socket, n: u32, a: [u64; 6]) -> Result<Self, u32> {
        let read = matches!(n, 63 | 65 | 207 | 212);
        let flags = match n {
            206 | 207 => a[3] as u32,
            211 | 212 => a[2] as u32,
            _ => 0,
        };
        let mut header = None;
        let mut addr = None;
        let mut output = None;
        let mut rights = None;
        let mut explicit = false;
        let mut send = None;
        let buffers = match n {
            211 | 212 => {
                let (h, b) = Header::import(a[1])?;
                if !read {
                    (rights, explicit) = h.import_control(files)?;
                    if h.name != 0 && h.size != 0 {
                        addr = Some(address::input(h.name, h.size)?);
                    }
                }
                header = Some(h);
                b
            }
            71 => {
                send = Some(Send::new(files, a)?);
                Buffers::import(false, 0, 0)?
            }
            _ => {
                if n == 206 && a[4] != 0 && a[5] != 0 {
                    addr = Some(address::input(a[4], a[5] as u32)?)
                }
                if n == 207 && a[4] != 0 {
                    output = Some((a[4], a[5]))
                }
                Buffers::import(matches!(n, 65 | 66), a[1], a[2])?
            }
        };
        if read {
            channel::check_receive(socket.kind, buffers.remaining.min(CAP), flags, CAP)
                .map_err(|e| e.0)?;
        } else {
            channel::check_send_flags(flags).map_err(|e| e.0)?;
        }
        Ok(Self {
            flags,
            done: 0,
            n,
            read,
            buffers,
            staged: Vec::new(),
            send,
            addr,
            output,
            header,
            rights,
            explicit,
        })
    }

    pub(super) fn progress(
        &mut self,
        files: &mut Files,
        socket: &Rc<Socket>,
        immediate: bool,
        wait: &mut Option<Rc<Notify>>,
    ) -> ResultCode {
        if self.read {
            return self.receive(files, socket, immediate);
        }
        if self.addr.is_some() && socket.kind != 2 {
            return Err(106);
        }
        if socket.options.passcred.get()
            && socket.name.borrow().len() == 2
            && socket.link.borrow().addressed
        {
            socket.bind(files, &[1, 0])?;
        }
        let addressed = socket.link.borrow().addressed;
        let target = if let Some(name) = &self.addr {
            if !addressed {
                return Err(106);
            }
            files.destination(2, name)?
        } else {
            socket.other().ok_or(if addressed {
                if socket.link.borrow().peer.is_some() {
                    111u32
                } else {
                    107
                }
            } else {
                32
            })?
        };
        if addressed {
            if !target.link.borrow().addressed
                || target.other().is_some_and(|p| !Rc::ptr_eq(&p, socket))
            {
                return Err(1);
            }
            *wait = Some(target.notify.clone());
        }
        if let Some(rights) = &self.rights {
            target.check_cycle(rights)?
        }
        let send = |bytes: &[u8], rights: Option<&Rights>, explicit: bool| -> ResultCode {
            let clock = || time::timestamp();
            let n = if addressed {
                socket
                    .with_data(|d, s| {
                        assert_eq!(s, 0);
                        d.check_datagram_send(bytes.len())
                    })
                    .map_err(|e| e.0)?;
                let source = socket.budget.source(socket.name.borrow().clone());
                target.with_data(|d, _| {
                    d.send::<true, true>(
                        1,
                        bytes,
                        rights,
                        Some(credentials()),
                        explicit,
                        clock,
                        |n| source.charge::<Rights>(n),
                    )
                })
            } else {
                socket.with_data(|d, s| {
                    d.send::<false, false>(
                        s,
                        bytes,
                        rights,
                        Some(credentials()),
                        explicit,
                        clock,
                        |_| unreachable!(),
                    )
                })
            }
            .map_err(|e| e.0)?;
            if let Some(r) = rights.filter(|_| n != 0 || socket.kind != 1) {
                target.incoming.borrow_mut().push(Rc::downgrade(r));
            }
            target.notify.wake();
            Ok(n as u64)
        };
        if let Some(file) = &self.send {
            return file.progress(&files.root, |bytes| send(bytes, None, false));
        }
        if socket.kind != 1 && self.buffers.remaining > CAP {
            return Err(90);
        }
        loop {
            if self.staged.is_empty() {
                let max = if socket.kind == 1 {
                    socket.with_data(|d, s| {
                        d.buffer_size(s, false).saturating_sub(d.outgoing_bytes(s))
                    })
                } else {
                    CAP
                };
                if max == 0 && self.buffers.remaining != 0 {
                    socket.with_data(|d, s| d.send_check(s)).map_err(|e| e.0)?;
                    return Err(11);
                }
                self.staged.resize(max.min(self.buffers.remaining), 0);
                self.buffers.copy(true, &mut self.staged)?;
            }
            let n = send(&self.staged, self.rights.as_ref(), self.explicit)? as usize;
            self.done += n;
            self.rights = None;
            self.explicit = false;
            self.staged.drain(..n);
            if immediate
                || socket.kind != 1
                || n == 0
                || self.buffers.remaining == 0 && self.staged.is_empty()
            {
                return Ok(self.done as u64);
            }
        }
    }

    fn receive(&mut self, files: &mut Files, socket: &Socket, immediate: bool) -> ResultCode {
        let stream = socket.kind == 1;
        if socket.kind != 2 && socket.link.borrow().peer.is_none() {
            return Err(if stream { 22 } else { 107 });
        }
        let flags = self.flags | if immediate { MSG_DONTWAIT } else { 0 };
        // Drain at most one sender budget per attempt. WAITALL cannot
        // wait for more bytes than the peer is allowed to queue.
        let cap = if stream {
            socket.with_data(|d, s| d.buffer_size(1 - s, false).max(d.readable_bytes(s)))
        } else {
            CAP
        };
        let count = self.buffers.remaining.min(cap);
        if stream && count != 0 {
            let available = socket.with_data(|d, s| d.readable_bytes(s));
            self.buffers.check_write(count.min(available))?;
        }
        let addressed = socket.link.borrow().addressed;
        let (result, charge) = socket.with_data(|d, s| {
            if addressed {
                d.receive::<true>(s, count, flags, true, self.n >= 207)
            } else {
                d.receive::<false>(s, count, flags, true, self.n >= 207)
            }
        });
        drop(charge);
        let mut msg = result.unwrap().map_err(|e| e.0)?;
        if flags & MSG_PEEK == 0 && msg.has_sender {
            socket.changed()
        }
        self.buffers.copy(false, &mut msg.data)?;
        self.done += if flags & MSG_TRUNC != 0 {
            msg.length
        } else {
            msg.data.len()
        };
        let name = if addressed {
            core::mem::take(&mut msg.source)
        } else {
            socket.peer_name()?
        };
        let name = if name.len() == 2 { &[][..] } else { &name };
        if let Some((at, len)) = self.output {
            address::output(at, len, name)?;
        }
        if let Some(h) = &self.header {
            h.export(files, &msg, flags, name)?;
        }
        if stream
            && flags & (MSG_WAITALL | MSG_PEEK | MSG_DONTWAIT) == MSG_WAITALL
            && self.buffers.remaining > 0
            && msg.data.len() == count
            && count != 0
            && msg.rights.is_none()
            && msg.credentials.is_none()
            && msg.timestamp.is_none()
        {
            return Err(11);
        }
        Ok(self.done as u64)
    }
}

impl Socket {
    // A queued file may itself own a socket. Do not build a reference
    // cycle in a profile without a UNIX garbage collector.
    fn check_cycle(self: &Rc<Self>, rights: &Rights) -> Result<(), u32> {
        self.incoming.borrow_mut().retain(|w| w.strong_count() != 0);
        let mut seen = Vec::new();
        let mut todo = vec![rights.clone()];
        while let Some(fds) = todo.pop() {
            for open in &fds.fds {
                if let Object::Socket(s) = &open.object {
                    if Rc::ptr_eq(s, self) {
                        return Err(95);
                    }
                    if seen.contains(&s.id) {
                        continue;
                    }
                    seen.push(s.id);
                    todo.extend(s.incoming.borrow().iter().filter_map(Weak::upgrade));
                    if let Some(l) = s.listener.borrow().as_ref() {
                        for pending in &l.pending {
                            if Rc::ptr_eq(pending, self) {
                                return Err(95);
                            }
                            todo.extend(pending.incoming.borrow().iter().filter_map(Weak::upgrade))
                        }
                    }
                }
            }
        }
        Ok(())
    }
}
