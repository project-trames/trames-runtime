// SPDX-License-Identifier: GPL-3.0-or-later
//! Connected IP streams within one isolated network namespace. Both
//! endpoints are local, so the common channel carries bytes directly.
//! Only a granted listener may also have a byte-stream peer in forward.rs.
pub(in crate::files) mod forward;
use super::*;
use core::net::SocketAddr;
use net::inet::{self, Binding};

#[derive(Default)]
pub(super) struct Ports {
    sockets: Vec<Weak<Socket>>,
    cursor: u16,
    clients: [Option<Rc<Socket>>; forward::LANES],
}

#[derive(Clone, Copy, Default, PartialEq)]
enum State {
    #[default]
    Idle,
    Connecting,
    Connected,
    Failed(u32),
}

pub(super) struct Endpoint {
    pub family: u32,
    owner: u32,
    forward: Cell<Option<forward::Lane>>,
    local: Cell<Option<SocketAddr>>,
    state: Cell<State>,
    remote: Cell<Option<SocketAddr>>,
    // SHUT_RD affects local reads, not the peer's write half.
    pub read_shutdown: Cell<bool>,
    pending: RefCell<VecDeque<(Weak<Socket>, SocketAddr)>>,
    only: Cell<bool>,
    // TCP_NODELAY, TCP_KEEPIDLE, TCP_KEEPINTVL, TCP_KEEPCNT.
    settings: Cell<[u32; 4]>,
}

impl Endpoint {
    pub(super) fn forward_attached(&self) -> bool {
        self.forward.get().is_some()
    }
    pub fn new(family: u32) -> Self {
        Self {
            family,
            owner: identity()[1],
            forward: Cell::new(None),
            local: Cell::new(None),
            state: Cell::new(State::Idle),
            remote: Cell::new(None),
            read_shutdown: Cell::new(false),
            pending: Default::default(),
            only: Cell::new(false),
            settings: Cell::new([0, 7200, 75, 9]),
        }
    }
    fn address(&self, bytes: &[u8], bind: bool) -> Result<SocketAddr, u32> {
        let addr = net::decode_address(bytes).map_err(|e| e.0)?;
        if addr.is_ipv4() != (self.family == 2) {
            return Err(97);
        }
        let ip = addr.ip().to_canonical();
        if ip.is_ipv4() && self.only.get() {
            return Err(if bind { 22 } else { 101 });
        }
        if !ip.is_loopback() && !ip.is_unspecified() {
            return Err(if bind { 99 } else { 101 });
        }
        Ok(SocketAddr::new(ip, addr.port()))
    }
    fn binding(&self) -> Option<Binding> {
        Some(Binding {
            local: self.local.get()?,
            v6_only: self.only.get(),
        })
    }
    pub fn option(&self, level: u32, key: u32, write: Option<u32>) -> Result<u32, u32> {
        if (level, key) == (41, 26) && self.family == 10 {
            if let Some(v) = write {
                if self.local.get().is_some() {
                    return Err(22);
                }
                self.only.set(v != 0);
            }
            return Ok(self.only.get().into());
        }
        if level != 6 {
            return Err(92);
        }
        let (i, max) = match key {
            1 => (0, 0),
            4 => (1, 32767),
            5 => (2, 32767),
            6 => (3, 127),
            _ => return Err(92),
        };
        let mut settings = self.settings.get();
        if let Some(v) = write {
            if i != 0 && !(1..=max).contains(&v) {
                return Err(22);
            }
            settings[i] = if i == 0 { u32::from(v != 0) } else { v };
            self.settings.set(settings)
        }
        Ok(settings[i])
    }
    pub fn take_error(&self) -> u32 {
        if let State::Failed(e) = self.state.get() {
            self.state.set(State::Failed(0));
            e
        } else {
            0
        }
    }
    pub fn disconnected(&self, mask: u16) -> u16 {
        match self.state.get() {
            State::Connecting => 0,
            State::Failed(e) => (mask & 0x2145) | 16 | if e != 0 { 8 } else { 0 },
            _ => (mask & 0x104) | 16,
        }
    }
    pub fn io_error(&self, read: bool) -> u32 {
        match self.state.get() {
            State::Connecting => 11,
            State::Failed(e) if e != 0 => self.take_error(),
            _ if read => 107,
            _ => 32,
        }
    }
    pub fn cancel(&self) {
        for (weak, _) in self.pending.borrow_mut().drain(..) {
            if let Some(client) = weak.upgrade() {
                client.fail(111);
            }
        }
    }
}

impl Ports {
    fn available(&self, socket: &Socket, bind: Binding, ephemeral: bool) -> bool {
        self.sockets.iter().filter_map(Weak::upgrade).all(|other| {
            if core::ptr::eq(socket, other.as_ref())
                || !other.ip().binding().is_some_and(|b| b.overlaps(bind))
            {
                return true;
            }
            if ephemeral {
                return false;
            }
            let shared = |key| socket.options.enabled(key) && other.options.enabled(key);
            shared(15) && socket.ip().owner == other.ip().owner
                || shared(2) && other.listener.borrow().is_none()
        })
    }
    fn in_use(&self, src: SocketAddr, dest: SocketAddr) -> bool {
        self.sockets.iter().filter_map(Weak::upgrade).any(|s| {
            let ep = s.ip();
            ep.local.get() == Some(src) && ep.remote.get() == Some(dest)
        })
    }
    fn listener(&self, dest: SocketAddr, source: SocketAddr) -> Option<Rc<Socket>> {
        // Prefer a specific listener over a wildcard. Spread reuseport
        // connections across equivalent listeners by client port.
        let mut best = None;
        let mut specific = false;
        let mut count = 0;
        for s in self.sockets.iter().filter_map(Weak::upgrade) {
            let Some(b) = s.ip().binding() else { continue };
            if b.local.port() != dest.port()
                || !b.covers(dest.ip())
                || s.listener.borrow().is_none()
            {
                continue;
            }
            let exact = !b.local.ip().is_unspecified();
            if specific && !exact {
                continue;
            }
            if exact && !specific {
                count = 0;
                specific = true;
            }
            count += 1;
            if best.is_none() || source.port() % count == 0 {
                best = Some(s);
            }
        }
        best
    }
}

impl Socket {
    fn ip(&self) -> &Endpoint {
        self.tcp.as_ref().unwrap()
    }
    fn local(&self, addr: SocketAddr) {
        self.ip().local.set(Some(addr));
        *self.name.borrow_mut() = net::encode_address(inet::presented(self.ip().family, addr));
    }
    fn reserve(self: &Rc<Self>, ports: &mut Ports, mut addr: SocketAddr) -> Result<(), u32> {
        let ep = self.ip();
        if ep.local.get().is_some() {
            return Err(22);
        }
        ports.sockets.retain(|w| w.strong_count() != 0);
        let ephemeral = addr.port() == 0;
        for _ in 32768..=60999 {
            if ephemeral {
                ports.cursor = if (32768..60999).contains(&ports.cursor) {
                    ports.cursor + 1
                } else {
                    32768
                };
                addr.set_port(ports.cursor)
            }
            let b = Binding {
                local: addr,
                v6_only: ep.only.get(),
            };
            if ports.available(self, b, ephemeral) {
                self.local(addr);
                ports.sockets.push(Rc::downgrade(self));
                return Ok(());
            }
            if !ephemeral {
                break;
            }
        }
        Err(98)
    }
    pub(super) fn bind_tcp(self: &Rc<Self>, files: &mut Files, bytes: &[u8]) -> ResultCode {
        self.reserve(&mut files.unix.tcp, self.ip().address(bytes, true)?)?;
        Ok(0)
    }
    pub(super) fn listen_tcp(self: &Rc<Self>, files: &mut Files, backlog: u32) -> ResultCode {
        let ep = self.ip();
        if ep.state.get() != State::Idle {
            return Err(22);
        }
        let ports = &mut files.unix.tcp;
        if ep.local.get().is_none() {
            self.reserve(ports, inet::wildcard(ep.family))?;
        }
        if !ports.available(self, ep.binding().unwrap(), false) {
            return Err(98);
        }
        self.listen(backlog)?;
        self.promote(files);
        forward::listening(ep.binding().unwrap());
        Ok(0)
    }
    fn fail(&self, code: u32) {
        self.ip().remote.set(None);
        self.ip().state.set(State::Failed(code));
        self.notify.wake();
    }
    fn establish(
        self: &Rc<Self>,
        files: &mut Files,
        client: &Rc<Socket>,
        dest: SocketAddr,
    ) -> Result<(), u32> {
        let server = files.unix.allocate(1, self.ip().family, 6)?;
        server.inherit(self);
        server.ip().only.set(self.ip().only.get());
        server.ip().settings.set(self.ip().settings.get());
        server.local(dest);
        files.unix.tcp.sockets.retain(|w| w.strong_count() != 0);
        files.unix.tcp.sockets.push(Rc::downgrade(&server));
        let owner = self.listener.borrow();
        let l = owner.as_ref().unwrap();
        Self::pair(client, &server, l.identity);
        // A mapped address has a different representation at each end.
        for (socket, peer) in [(client, &server), (&server, client)] {
            let ip = socket.ip();
            ip.remote.set(peer.ip().local.get());
            let addr = inet::presented(ip.family, ip.remote.get().unwrap());
            socket.link.borrow_mut().peer.as_mut().unwrap().name =
                Rc::new(RefCell::new(net::encode_address(addr)));
            ip.state.set(State::Connected);
        }
        server.pending_accept.set(true);
        assert!(l.pending.push(server));
        drop(owner);
        self.notify.wake();
        Ok(())
    }
    fn room(&self) -> bool {
        self.listener
            .borrow()
            .as_ref()
            .is_some_and(|l| l.pending.room())
    }
    pub(super) fn promote(self: &Rc<Self>, files: &mut Files) {
        let Some(ep) = &self.tcp else { return };
        while self.room() {
            let Some((weak, dest)) = ep.pending.borrow_mut().pop_front() else {
                break;
            };
            if let Some(client) = weak.upgrade() {
                if let Err(e) = self.establish(files, &client, dest) {
                    client.fail(e);
                }
            }
        }
    }
    pub(super) fn connect_tcp(
        self: &Rc<Self>,
        files: &mut Files,
        bytes: &[u8],
        nonblock: bool,
        resuming: &mut bool,
    ) -> ResultCode {
        let ep = self.ip();
        if self.listener.borrow().is_some() {
            return Err(106);
        }
        match ep.state.get() {
            State::Connected => return if *resuming { Ok(0) } else { Err(106) },
            State::Connecting => return Err(if *resuming { 11 } else { 114 }),
            State::Failed(e) => {
                ep.state.set(State::Idle);
                return Err(if e == 0 { 103 } else { e });
            }
            State::Idle => (),
        }
        let dest = inet::destination(ep.address(bytes, false)?);
        let mut src = ep.local.get().unwrap_or(inet::wildcard(ep.family));
        if src.ip().is_unspecified() {
            if src.is_ipv4() && dest.is_ipv6() {
                return Err(97);
            }
            src.set_ip(if dest.is_ipv4() {
                core::net::Ipv4Addr::LOCALHOST.into()
            } else {
                core::net::Ipv6Addr::LOCALHOST.into()
            });
        }
        if src.is_ipv4() != dest.is_ipv4() {
            return Err(if dest.is_ipv4() { 101 } else { 97 });
        }
        if ep.local.get().is_none() {
            self.reserve(&mut files.unix.tcp, src)?;
        } else {
            self.local(src);
        }
        let src = ep.local.get().unwrap();
        // REUSEADDR and REUSEPORT allow sharing a local port, never
        // two simultaneous connections with the same four-tuple.
        if files.unix.tcp.in_use(src, dest) {
            return Err(99);
        }
        let Some(listener) = files.unix.tcp.listener(dest, src) else {
            if nonblock {
                self.fail(111);
                return Err(115);
            }
            return Err(111);
        };
        if listener.room() {
            listener.establish(files, self, dest)?;
        } else {
            let mut pending = listener.ip().pending.borrow_mut();
            pending.retain(|(w, _)| w.strong_count() != 0);
            pending.push_back((Rc::downgrade(self), dest));
            ep.remote.set(Some(dest));
            ep.state.set(State::Connecting);
            *resuming = true;
        }
        if nonblock {
            Err(115)
        } else if *resuming {
            Err(11)
        } else {
            Ok(0)
        }
    }
}
