// SPDX-License-Identifier: GPL-3.0-or-later
//! Import descriptors, iovecs and control records once. All later user
//! copies run after restoring the issuing address space.
use super::*;
use crate::files::{vectors::Buffers, wait::Send};
use net::{NetError, MSG_DONTWAIT, MSG_PEEK, MSG_TRUNC, MSG_WAITALL};

struct Header {
    pktinfo: bool,
    at: u64,
    iov: u64,
    count: u64,
    name: u64,
    size: u32,
    control: u64,
    capacity: u64,
}
// Account for independent flags and table nodes before publishing
// SCM_RIGHTS. The uninstalled suffix is reported with MSG_CTRUNC.
fn rights_capacity(slots: usize) -> usize {
    slots.min(crate::arena::metadata_room().saturating_sub(8192) / 128)
}
impl Header {
    fn import(at: u64) -> Result<Self, u32> {
        let mut raw = [0; 56];
        memory::read(at, &mut raw)?;
        let word = |idx: usize| u64::from_le_bytes(raw[idx..idx + 8].try_into().unwrap());
        if word(24) > 1024 {
            return Err(90);
        }
        Ok(Self {
            pktinfo: false,
            at,
            iov: word(16),
            count: word(24),
            name: word(0),
            size: word(8) as u32,
            control: word(32),
            capacity: word(40),
        })
    }
    fn import_control(
        &self,
        files: &Files,
        pages: &mut Pages,
    ) -> Result<(Option<Rights>, bool), u32> {
        if self.capacity > 65536 {
            return Err(105);
        }
        let mut explicit = false;
        let fds = net::local_input(
            self.capacity,
            |offset, bytes| {
                let at = self.control.checked_add(offset).ok_or(NetError(14))?;
                pages
                    .range(files, at, bytes.len(), false)
                    .map_err(NetError)?;
                memory::read(at, bytes).map_err(NetError)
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
        let mut flights = files.unix.flights.borrow_mut();
        let uid = process::ids()[0];
        let flight = flights
            .get(&uid)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| {
                flights.retain(|_, weak| weak.strong_count() != 0);
                let count = Rc::new(Cell::new(0));
                flights.insert(uid, Rc::downgrade(&count));
                count
            });
        if flight.get() > process::nofile() as usize
            && !process::sys_admin()
            && !process::has_cap(trames_kernel::credentials::capabilities::SYS_RESOURCE)
        {
            return Err(109);
        }
        flight.set(flight.get() + rights.len());
        Ok((
            Some(Rc::new(Bundle {
                fds: rights,
                flight,
            })),
            explicit,
        ))
    }
    fn control<'a>(
        &self,
        scratch: &'a mut [u8; net::LOCAL_CONTROL_INLINE],
        msg: &channel::Received<Rights>,
        install: impl FnOnce(usize) -> (Vec<u32>, bool),
    ) -> (alloc::borrow::Cow<'a, [u8]>, bool) {
        let cred = (msg.options[0] != 0 && msg.has_sender)
            .then(|| msg.credentials.unwrap_or([0, 65534, 65534]));
        if self.pktinfo {
            let mask = net::netlink::decode(&msg.source).map_or(0, |(_, mask)| mask);
            let group = if mask == 0 {
                0
            } else {
                mask.trailing_zeros() + 1
            };
            let cap = scratch.len().min(self.capacity as usize);
            let (n, lost) = net::netlink_control(&mut scratch[..cap], Some(group), cred);
            return (alloc::borrow::Cow::Borrowed(&scratch[..n]), lost);
        }
        let stamp = msg.timestamp.filter(|_| msg.options[1] != 0).map(|mut ts| {
            if matches!(msg.options[1], 29 | 63) {
                ts[1] /= 1000;
            }
            (msg.options[1], ts)
        });
        net::local_control(scratch, self.capacity as usize, cred, stamp, install)
    }

    // Plan with the same control encoder as export. A cold destination
    // must not reserve file numbers while another task can fill the table.
    fn prepare(
        &self,
        files: &Files,
        pages: &mut Pages,
        msg: &channel::Received<Rights>,
        name: usize,
    ) -> Result<(), u32> {
        if self.name != 0 {
            pages.range(files, self.name, name.min(self.size as usize), true)?;
            pages.range(files, self.at + 8, 4, true)?;
        }
        if self.capacity != 0 {
            let mut scratch = [0; net::LOCAL_CONTROL_INLINE];
            let (data, _) = self.control(&mut scratch, msg, |slots| {
                let count = msg
                    .rights
                    .as_ref()
                    .map_or(0, |r| r.fds.len().min(rights_capacity(slots)));
                let mut next = 0;
                let mut fds = Vec::new();
                for _ in 0..count {
                    let Some(fd) = files.table.available(next, process::nofile()) else {
                        break;
                    };
                    fds.push(fd);
                    next = fd + 1;
                }
                (fds, false)
            });
            pages.range(files, self.control, data.len(), true)?;
        }
        pages.range(files, self.at + 40, 12, true)
    }
    fn export(
        &self,
        files: &mut Files,
        msg: &channel::Received<Rights>,
        flags: u32,
        name: &[u8],
    ) -> Result<(), u32> {
        let mut scratch = [0; net::LOCAL_CONTROL_INLINE];
        let mut installed = Vec::new();
        let (data, lost) = self.control(&mut scratch, msg, |slots| {
            let Some(rights) = msg.rights.as_ref() else {
                return (Vec::new(), false);
            };
            let mut iter = rights
                .fds
                .iter()
                .take(rights_capacity(slots))
                .map(|o| Slot {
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

// An imported header and vector list are snapshots. A control or payload
// wait may resume after another thread has rewritten the original msghdr.
#[derive(Default)]
pub(super) struct Import {
    header: Option<Header>,
    buffers: Option<Buffers>,
    addr: Option<Vec<u8>>,
}
impl Import {
    pub(super) fn operation(
        &mut self,
        files: &Files,
        socket: &Socket,
        n: u32,
        a: [u64; 6],
        pages: &mut Pages,
    ) -> Result<Operation, u32> {
        match n {
            211 | 212 => {
                return self
                    .load(files, socket, n, a[1], a[2] as u32, pages)
                    .map(Operation::Message)
            }
            243 | 269 => {
                if n == 243 && a[4] != 0 {
                    pages.range(files, a[4], 16, false)?;
                }
                return batch::Batch::new(socket, n, a).map(Operation::Batch);
            }
            65 | 66 if a[2] <= 1024 => pages.range(files, a[1], a[2] as usize * 16, false)?,
            206 if a[4] != 0 && (2..=128).contains(&(a[5] as u32)) => {
                pages.range(files, a[4], a[5] as u32 as usize, false)?
            }
            _ => {}
        }
        Message::new(files, socket, n, a).map(Operation::Message)
    }

    pub(super) fn load(
        &mut self,
        files: &Files,
        socket: &Socket,
        n: u32,
        at: u64,
        flags: u32,
        pages: &mut Pages,
    ) -> Result<Message, u32> {
        if self.header.is_none() {
            pages.range(files, at, 56, false)?;
            self.header = Some(Header::import(at)?);
        }
        let h = self.header.as_ref().unwrap();
        if self.buffers.is_none() {
            pages.range(files, h.iov, h.count as usize * 16, false)?;
            self.buffers = Some(Buffers::import(true, h.iov, h.count)?);
        }
        let (rights, explicit) = if n == 211 {
            if self.addr.is_none() && h.name != 0 && h.size != 0 {
                if (2..=128).contains(&h.size) {
                    pages.range(files, h.name, h.size as usize, false)?;
                }
                self.addr = Some(address::input(h.name, h.size)?);
            }
            h.import_control(files, pages)?
        } else {
            (None, false)
        };
        let mut msg = Message::from_buffers(socket, n, flags, self.buffers.take().unwrap())?;
        msg.header = self.header.take();
        msg.addr = self.addr.take();
        msg.rights = rights;
        msg.explicit = explicit;
        Ok(msg)
    }
}

pub(super) struct Message {
    pub flags: u32,
    pub done: usize,
    n: u32,
    read: bool,
    pub(super) buffers: Buffers,
    pub(super) send: Option<Send>,
    addr: Option<Vec<u8>>,
    output: Option<(u64, u64)>,
    header: Option<Header>,
    rights: Option<Rights>,
    explicit: bool,
}
impl Message {
    pub(super) fn new(files: &Files, socket: &Socket, n: u32, a: [u64; 6]) -> Result<Self, u32> {
        let flags = if matches!(n, 206 | 207) {
            a[3] as u32
        } else {
            0
        };
        let send = if n == 71 {
            Some(Send::new(files, a)?)
        } else {
            None
        };
        let buffers = if n == 71 {
            Buffers::import(false, 0, 0)?
        } else {
            Buffers::import(matches!(n, 65 | 66), a[1], a[2])?
        };
        let mut msg = Self::from_buffers(socket, n, flags, buffers)?;
        msg.send = send;
        if n == 206 && a[4] != 0 && a[5] != 0 {
            msg.addr = Some(address::input(a[4], a[5] as u32)?);
        }
        if n == 207 && a[4] != 0 {
            msg.output = Some((a[4], a[5]));
        }
        Ok(msg)
    }
    pub(super) fn from_buffers(
        socket: &Socket,
        n: u32,
        flags: u32,
        buffers: Buffers,
    ) -> Result<Self, u32> {
        let read = matches!(n, 63 | 65 | 207 | 212);
        if read {
            channel::check_receive(socket.kind, buffers.remaining, flags, usize::MAX)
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
            send: None,
            addr: None,
            output: None,
            header: None,
            rights: None,
            explicit: false,
        })
    }

    pub(super) fn progress(
        &mut self,
        files: &mut Files,
        socket: &Rc<Socket>,
        immediate: bool,
        wait: &mut Option<Rc<Notify>>,
        pages: &mut Pages,
    ) -> ResultCode {
        if self.read {
            if let Some(header) = &mut self.header {
                header.pktinfo = socket.route.as_ref().is_some_and(|ep| ep.enabled(3))
            }
            return self.receive(files, socket, immediate, pages);
        }
        if let Some(ip) = &socket.tcp {
            if socket.link.borrow().peer.is_none() {
                return Err(ip.io_error(false));
            }
            // A connected TCP stream ignores the sendto destination and
            // cannot transport local file descriptions or credentials.
            self.addr = None;
            self.rights = None;
            self.explicit = false;
        }
        if socket.route.is_some() {
            if self.rights.is_some() || self.send.is_some() {
                return Err(95);
            }
            let n = self.buffers.remaining;
            if n == 0 {
                return Err(61);
            }
            if n > socket
                .with_data(|d, s| d.buffer_size(s, false))
                .saturating_sub(32)
            {
                return Err(90);
            }
            if n > crate::arena::metadata_room().saturating_sub(8192) / 2 {
                return Err(105);
            }
            pages.require(self.buffers.pending(&files.root, n, false))?;
            let mut bytes = Vec::new();
            bytes.try_reserve_exact(n).map_err(|_| 105u32)?;
            bytes.resize(n, 0);
            self.buffers.peek(&mut bytes)?;
            return socket.route_request(files, self.addr.as_deref(), bytes, wait, credentials());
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
        let dest = Destination {
            socket,
            target: &target,
            addressed,
        };
        if let Some(file) = &self.send {
            return file.progress(&files.root, |bytes| {
                dest.send(bytes.len(), None, false, |n| Ok(&bytes[..n]))
            });
        }
        let mut staged = Vec::new();
        loop {
            let buffers = &mut self.buffers;
            let bytes = &mut staged;
            let pages = &mut *pages;
            let root = &files.root;
            let n = dest.send(
                buffers.remaining,
                self.rights.as_ref(),
                self.explicit,
                move |n| {
                    pages
                        .require(buffers.pending(root, n, false))
                        .map_err(NetError)?;
                    if n > crate::arena::metadata_room().saturating_sub(8192) / 2 {
                        return Err(NetError(105));
                    }
                    bytes.try_reserve_exact(n).map_err(|_| NetError(105))?;
                    bytes.resize(n, 0);
                    buffers.peek(bytes).map_err(NetError)?;
                    Ok(bytes.as_slice())
                },
            )? as usize;
            self.buffers.advance(n);
            self.done += n;
            self.rights = None;
            self.explicit = false;
            if immediate || socket.kind != 1 || n == 0 || self.buffers.remaining == 0 {
                return Ok(self.done as u64);
            }
        }
    }

    fn receive(
        &mut self,
        files: &mut Files,
        socket: &Socket,
        immediate: bool,
        pages: &mut Pages,
    ) -> ResultCode {
        let stream = socket.kind == 1;
        if socket.kind != 2 && socket.link.borrow().peer.is_none() {
            if let Some(ip) = &socket.tcp {
                return Err(ip.io_error(true));
            }
            return Err(if stream { 22 } else { 107 });
        }
        if socket.route.is_some() {
            let error = socket.with_data(|d, s| d.take_error(s));
            if error != 0 {
                return Err(error);
            }
        }
        let flags = self.flags | if immediate { MSG_DONTWAIT } else { 0 };
        // Drain at most one sender budget per attempt. WAITALL cannot
        // wait for more bytes than the peer is allowed to queue.
        let cap = if stream {
            socket.with_data(|d, s| d.buffer_size(1 - s, false).max(d.readable_bytes(s)))
        } else {
            socket.with_data(|d, s| d.readable_bytes(s))
        };
        let count = self.buffers.remaining.min(cap);
        let addressed = socket.link.borrow().addressed || socket.route.is_some();
        let peer = if addressed || socket.tcp.is_some() {
            Vec::new()
        } else {
            socket.peer_name()?
        };
        let mut admitted: Result<(), u32> = Ok(());
        let accept = |msg: &channel::Received<Rights>| {
            admitted = (|| {
                if memory::has_cold() {
                    pages.require(self.buffers.pending(&files.root, msg.data.len(), true))?;
                    let len = if addressed {
                        msg.source.len()
                    } else {
                        peer.len()
                    };
                    let len = if len == 2 { 0 } else { len };
                    if let Some((at, size)) = self.output {
                        pages.range(files, size, 4, false)?;
                        let mut raw = [0; 4];
                        memory::read(size, &mut raw)?;
                        let max = i32::from_le_bytes(raw);
                        if max > 0 {
                            pages.range(files, at, len.min(max as usize), true)?;
                        }
                        pages.range(files, size, 4, true)?;
                    }
                    if let Some(h) = &self.header {
                        h.prepare(files, pages, msg, len)?;
                    }
                }
                if stream && !msg.data.is_empty() {
                    self.buffers.check_write(msg.data.len())?;
                }
                Ok(())
            })();
            admitted.is_ok()
        };
        let (result, charge) = socket.with_data(|d, s| {
            if addressed {
                let full = d.datagram_full(s);
                let result = d.receive_if::<true>(s, count, flags, true, self.n >= 207, accept);
                if full && !d.datagram_full(s) {
                    socket
                        .space_epoch
                        .set(socket.space_epoch.get().wrapping_add(1));
                }
                result
            } else {
                d.receive_if::<false>(s, count, flags, true, self.n >= 207, accept)
            }
        });
        drop(charge);
        admitted?;
        if matches!(result, Some(Err(NetError(11))))
            && socket.tcp.as_ref().is_some_and(|ip| ip.read_shutdown.get())
        {
            return Ok(self.done as u64);
        }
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
            msg.source.as_slice()
        } else {
            peer.as_slice()
        };
        let name = if name.len() == 2 { &[][..] } else { name };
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

struct Destination<'a> {
    socket: &'a Socket,
    target: &'a Socket,
    addressed: bool,
}
impl Destination<'_> {
    fn send<'a>(
        &self,
        length: usize,
        rights: Option<&Rights>,
        explicit: bool,
        supply: impl FnOnce(usize) -> Result<&'a [u8], NetError>,
    ) -> ResultCode {
        let Self {
            socket,
            target,
            addressed,
        } = *self;
        let clock = || time::timestamp();
        let n = if addressed {
            socket
                .with_data(|d, s| {
                    assert_eq!(s, 0);
                    d.check_datagram_send(length)
                })
                .map_err(|e| e.0)?;
            let (used, limit, _) = socket.budget.snapshot();
            if used >= limit || target.full_for(socket) {
                return Err(11);
            }
            let source = socket.budget.source(socket.name.borrow().clone());
            target.with_data(|d, _| {
                d.send_with::<true, true>(
                    1,
                    length,
                    rights,
                    Some(credentials()),
                    explicit,
                    clock,
                    |n| source.charge::<Rights>(n).map(Origin::Local),
                    supply,
                )
            })
        } else {
            socket.with_data(|d, s| {
                d.send_with::<false, false>(
                    s,
                    length,
                    rights,
                    Some(credentials()),
                    explicit,
                    clock,
                    |_| unreachable!(),
                    supply,
                )
            })
        }
        .map_err(|e| e.0)?;
        if let Some(r) = rights.filter(|_| n != 0 || socket.kind != 1) {
            target.incoming.borrow_mut().push(Rc::downgrade(r));
        }
        target.notify.wake();
        target.forward_progress();
        Ok(n as u64)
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
                        for pending in &l.pending.children() {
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
