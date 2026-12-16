// SPDX-License-Identifier: GPL-3.0-or-later
//! AF_UNIX, loopback TCP and Netlink in the single-vCPU launch namespace. Pending connections own
//! their server endpoint. Names, peers and readiness waits never own an OFD.
use super::{event::Notify, *};
use crate::{irq, schedule, time};
use alloc::{collections::VecDeque, rc::Weak, sync::Arc, vec, vec::Vec};
use core::{cell::Cell, time::Duration};
use trames_kernel::{
    files::status::O_NONBLOCK,
    net::{
        self,
        channel::{self, Channel, DatagramBudget, DatagramCharge, SenderWake},
    },
};

mod address;
mod batch;
mod control;
mod message;
mod route;
pub(super) mod tcp;
pub(super) use address::{Bind, Binding};
use message::Message;

use channel::DEFAULT_BUFFER;
// Count descriptors in transit by real uid, including references held
// by blocked sends. Cloning a bundle for PEEK never charges twice.
struct Bundle {
    fds: Vec<Rc<Description>>,
    flight: Rc<Cell<usize>>,
}
impl Drop for Bundle {
    fn drop(&mut self) {
        self.flight.set(self.flight.get() - self.fds.len())
    }
}
type Rights = Rc<Bundle>;
enum Origin {
    Local(DatagramCharge<Wake>),
    Netlink([u8; 12]),
}
impl AsRef<[u8]> for Origin {
    fn as_ref(&self) -> &[u8] {
        match self {
            Self::Local(x) => x.as_ref(),
            Self::Netlink(x) => x,
        }
    }
}
type Data = Channel<Rights, Origin>;
struct Wake(Rc<Notify>);
impl SenderWake for Wake {
    fn publish(&self) {
        self.0.wake()
    }
}
#[derive(Default)]
pub(super) struct Namespace {
    next: u64,
    auto: channel::Autobind,
    tcp: tcp::Ports,
    flights: RefCell<alloc::collections::BTreeMap<u32, Weak<Cell<usize>>>>,
    pub(super) sequence: u64,
    names: trames_kernel::registry::Registry<channel::UnixKey, Weak<Socket>>,
    ports: Vec<Weak<Socket>>,
}

struct Listener {
    pending: VecDeque<Rc<Socket>>,
    backlog: usize,
    identity: [u32; 3],
}
#[derive(Clone)]
struct Peer {
    socket: Weak<Socket>,
    name: Rc<RefCell<Vec<u8>>>,
    identity: [u32; 3],
}
impl Peer {
    fn new(remote: &Rc<Socket>, identity: [u32; 3]) -> Self {
        Self {
            socket: Rc::downgrade(remote),
            name: remote.name.clone(),
            identity,
        }
    }
}

struct Link {
    data: Rc<RefCell<Data>>,
    side: usize,
    peer: Option<Peer>,
    addressed: bool,
}
pub(super) struct Socket {
    id: u64,
    kind: u32,
    // Both Linux Netlink socket types use the datagram transport.
    route: Option<alloc::boxed::Box<route::Endpoint>>,
    tcp: Option<tcp::Endpoint>,
    pub(super) attributes: metadata::Local,
    name: Rc<RefCell<Vec<u8>>>,
    registration: RefCell<Option<alloc::boxed::Box<address::Registration>>>,
    binding: Cell<bool>,
    listener: RefCell<Option<Listener>>,
    pending_accept: Cell<bool>,
    link: RefCell<Link>,
    pub(super) notify: Rc<Notify>,
    budget: Arc<DatagramBudget<Wake>>,
    // A different sender may own the packet that frees this queue.
    space_epoch: Cell<u64>,
    options: control::Options,
    // Mirror only weak edges for cycle checks on SCM_RIGHTS.
    incoming: RefCell<Vec<Weak<Bundle>>>,
}

fn identity() -> [u32; 3] {
    let [_, uid, _, gid] = process::ids();
    [schedule::current().tgid, uid, gid]
}
pub(super) fn flags(raw: u32) -> Result<u32, u32> {
    if raw & !(O_CLOEXEC | O_NONBLOCK) != 0 {
        return Err(22);
    }
    Ok(raw | 2)
}
impl Namespace {
    fn allocate(&mut self, kind: u32, family: u32, protocol: u32) -> Result<Rc<Socket>, u32> {
        if crate::arena::metadata_room() < 8192 {
            return Err(12);
        }
        let route =
            (family == 16).then(|| alloc::boxed::Box::new(route::Endpoint::new(kind, protocol)));
        let tcp = matches!(family, 2 | 10).then(|| tcp::Endpoint::new(family));
        let kind = if route.is_some() { 2 } else { kind };
        self.next += 1;
        let notify = Rc::new(Notify::default());
        let mut channel = Data::new(kind, false, DEFAULT_BUFFER);
        if kind == 2 && route.is_none() {
            channel.set_datagram_backlog(sysctl::datagram_backlog());
        }
        let socket = Rc::new(Socket {
            id: self.next,
            kind,
            tcp,
            attributes: metadata::Local::new(0o140777),
            name: Rc::new(RefCell::new(if route.is_some() {
                net::netlink::address(0)
            } else if matches!(family, 2 | 10) {
                net::encode_address(net::inet::wildcard(family))
            } else {
                vec![1, 0]
            })),
            registration: Default::default(),
            binding: Cell::new(false),
            listener: Default::default(),
            pending_accept: Cell::new(false),
            link: RefCell::new(Link {
                data: Rc::new(RefCell::new(channel)),
                side: 0,
                peer: None,
                addressed: kind == 2 && route.is_none(),
            }),
            space_epoch: Cell::new(0),
            route,
            budget: Arc::new(DatagramBudget::new(DEFAULT_BUFFER, Wake(notify.clone()))),
            notify,
            options: Default::default(),
            incoming: Default::default(),
        });
        if family == 16 {
            self.ports.retain(|w| w.strong_count() != 0);
            self.ports.try_reserve(1).map_err(|_| 12u32)?;
            self.ports.push(Rc::downgrade(&socket));
        }
        Ok(socket)
    }
}
impl Socket {
    fn pair(a: &Rc<Self>, b: &Rc<Self>, server: [u32; 3]) {
        let data = Rc::new(RefCell::new(Data::new(a.kind, true, DEFAULT_BUFFER)));
        for (side, (socket, remote, ids)) in
            [(a, b, server), (b, a, identity())].into_iter().enumerate()
        {
            let options = socket.with_data(|d, s| d.options(s));
            data.borrow_mut().inherit_options(side, options);
            *socket.link.borrow_mut() = Link {
                data: data.clone(),
                side,
                peer: Some(Peer::new(remote, ids)),
                addressed: false,
            };
            socket.notify.wake();
        }
    }
    pub(super) fn connect_ring(
        self: &Rc<Self>,
        files: &mut Files,
        bytes: &[u8],
        cwd: usize,
        resuming: &mut bool,
        wait: &mut Option<Rc<Notify>>,
    ) -> ResultCode {
        if self.tcp.is_some() {
            self.connect_tcp(files, bytes, false, resuming)
        } else {
            self.connect_at(files, bytes, wait, cwd)
        }
    }
    fn with_data<T>(&self, f: impl FnOnce(&mut Data, usize) -> T) -> T {
        let link = self.link.borrow();
        let result = f(&mut link.data.borrow_mut(), link.side);
        result
    }
    fn other(&self) -> Option<Rc<Socket>> {
        self.link.borrow().peer.as_ref()?.socket.upgrade()
    }
    pub(super) fn peer_name(&self) -> Result<Vec<u8>, u32> {
        if let Some(ep) = &self.route {
            return Ok(ep.peer_address());
        }
        Ok(self
            .link
            .borrow()
            .peer
            .as_ref()
            .ok_or(107u32)?
            .name
            .borrow()
            .clone())
    }
    fn changed(&self) {
        self.notify.wake();
        if let Some(peer) = self.other() {
            peer.notify.wake();
            peer.forward_progress();
        }
    }
    fn full_for(&self, sender: &Socket) -> bool {
        if core::ptr::eq(self, sender)
            || self
                .other()
                .is_some_and(|peer| core::ptr::eq(peer.as_ref(), sender))
        {
            return false;
        }
        self.with_data(|data, side| data.datagram_full(side))
    }
    pub(super) fn peer_notify(&self) -> Option<Rc<Notify>> {
        if !self.link.borrow().addressed {
            return None;
        }
        self.other().map(|s| s.notify.clone())
    }
    pub(super) fn events(&self, mask: u16) -> (u16, [u64; 2]) {
        if let Some(l) = self.listener.borrow().as_ref() {
            return (
                if l.pending.is_empty() { 0 } else { mask & 0x41 },
                [self.notify.epoch(), 0],
            );
        }
        let link = self.link.borrow();
        if link.peer.is_none() && self.kind != 2 {
            if let Some(ip) = &self.tcp {
                return (ip.disconnected(mask), [self.notify.epoch(); 2]);
            }
            return ((mask & 0x104) | 16, [0; 2]);
        }
        let budget = link.addressed.then(|| self.budget.snapshot());
        let (mut bits, mut epoch) =
            link.data
                .borrow()
                .poll(link.side, super::event::request(mask), budget);
        if self.tcp.as_ref().is_some_and(|ip| ip.read_shutdown.get()) {
            bits |= super::event::request(mask) & 0x2001;
            epoch[0] = epoch[0].wrapping_add(self.notify.epoch());
        }
        if link.addressed {
            if let Some(peer) = self.other() {
                epoch[1] = epoch[1].wrapping_add(peer.space_epoch.get());
                if bits & 4 != 0 && peer.full_for(self) {
                    bits &= !4;
                }
            }
        }
        (super::event::normal(bits, mask), epoch)
    }
    pub(super) fn stat(&self) -> [u8; 128] {
        let mut out = stream_stat(0);
        out[..8].copy_from_slice(&8u64.to_le_bytes());
        out[8..16].copy_from_slice(&self.id.to_le_bytes());
        self.attributes.fill(&mut out);
        out
    }
    pub(super) fn ioctl(&self, cmd: u32, at: u64) -> ResultCode {
        if self.listener.borrow().is_some() {
            return Err(22);
        }
        let count = self.with_data(|data, s| match cmd {
            0x541b => Ok(data.readable_bytes(s)),
            0x5411 => Ok(data.outgoing_bytes(s)),
            _ => Err(25u32),
        })?;
        memory::store(at, &(count as u32).to_le_bytes())?;
        Ok(0)
    }
}
impl Drop for Socket {
    fn drop(&mut self) {
        if let Some(ip) = &self.tcp {
            ip.cancel();
        }
        let reset = self.pending_accept.get()
            || self.tcp.as_ref().is_some_and(|ip| {
                ip.forward_attached() || self.options.linger.get() == Some(Duration::ZERO)
            });
        let queue = self.with_data(|d, s| d.close(s, reset));
        drop(queue);
        self.changed();
    }
}
impl Description {
    pub(super) fn socket(&self) -> Result<&Rc<Socket>, u32> {
        match &self.object {
            Object::Socket(s) => Ok(s),
            _ => Err(88),
        }
    }
}

impl Files {
    fn prepare_socket(
        &mut self,
        family: u32,
        raw: u32,
        protocol: u32,
        pair: bool,
    ) -> Result<(Rc<Socket>, u32), u32> {
        let mut kind = net::admission::kind(family, raw).map_err(|e| e.0)?;
        let status = flags(raw & !15)?;
        match family {
            1 => kind = net::admission::unix(raw, protocol).map_err(|e| e.0)?,
            2 | 10 => {
                let request =
                    net::admission::Internet::new(family, kind, protocol).map_err(|e| e.0)?;
                // This launch transport carries only streams until the
                // namespace driver owns the full original network stack.
                if !pair && request.transport != net::admission::Transport::Tcp {
                    return Err(93);
                }
            }
            16 => {
                net::admission::netlink(kind, protocol).map_err(|e| e.0)?;
                if !pair && protocol == 12 {
                    return Err(93);
                }
            }
            _ => return Err(97),
        }
        if family != 1 && pair {
            return Err(95);
        }
        crate::files::sysctl::admit(if pair { 2 } else { 1 })?;
        let first = self.unix.allocate(kind, family, protocol)?;
        Ok((first, status))
    }
    pub(super) fn socket_slot(
        &mut self,
        family: u32,
        raw: u32,
        protocol: u32,
    ) -> Result<Slot, u32> {
        let (socket, status) = self.prepare_socket(family, raw, protocol, false)?;
        Ok(Slot::new(Object::Socket(socket), status))
    }
    pub(super) fn socket_create(&mut self, n: u32, a: [u64; 6]) -> ResultCode {
        let (family, raw, protocol) = (a[0] as u32, a[1] as u32, a[2] as u32);
        if n == 198 {
            let slot = self.socket_slot(family, raw, protocol)?;
            return self.install_slot(slot);
        }
        let (first, status) = self.prepare_socket(family, raw, protocol, true)?;
        let second = self.unix.allocate(first.kind, 1, 0)?;
        let ticket = self.table.reserve::<2>(process::nofile())?;
        let [r, w] = ticket.numbers();
        if let Err(e) = memory::store(a[3], &(u64::from(r) | (u64::from(w) << 32)).to_le_bytes()) {
            self.table.cancel(ticket);
            return Err(e);
        }
        Socket::pair(&first, &second, identity());
        self.table.publish(
            ticket,
            [first, second].map(|s| Slot::new(Object::Socket(s), status)),
        );
        Ok(0)
    }
}

// A pending frame takes precedence over readiness, timeouts and EAGAIN.
// Only Files::drive may park, after all channel and table borrows end.
#[derive(Default)]
struct Pages(Option<memory::FileFrame>);
impl Pages {
    fn require(&mut self, source: Option<memory::FileFrame>) -> Result<(), u32> {
        if source.is_some() {
            self.0 = source;
            return Err(11);
        }
        Ok(())
    }
    fn range(&mut self, files: &Files, at: u64, n: usize, write: bool) -> Result<(), u32> {
        if n != 0 && memory::has_cold() {
            self.require(vectors::pending_range(&files.root, at, n, write))?;
        }
        Ok(())
    }
}

enum Operation {
    Control(u32, [u64; 6]),
    Connect(Vec<u8>, bool),
    Accept(u32, u64, u64),
    Import(message::Import, u32, [u64; 6]),
    Message(Message),
    Batch(batch::Batch),
}
pub(super) struct Request {
    open: Rc<Description>,
    op: Operation,
    pages: Pages,
    deadline: Option<u64>,
    other: Option<Rc<Notify>>,
}
impl Request {
    pub(super) fn bytes(
        open: &Rc<Description>,
        read: bool,
        buffers: vectors::Buffers,
    ) -> Result<Self, u32> {
        Self::ring_message(open, if read { 63 } else { 64 }, net::MSG_DONTWAIT, buffers)
    }
    pub(super) fn ring_message(
        open: &Rc<Description>,
        n: u32,
        flags: u32,
        buffers: vectors::Buffers,
    ) -> Result<Self, u32> {
        let msg = Message::from_buffers(open.socket()?, n, flags, buffers)?;
        Ok(Self {
            open: open.clone(),
            op: Operation::Message(msg),
            pages: Pages::default(),
            deadline: None,
            other: None,
        })
    }
    pub(super) fn ring_other(&self) -> Option<&Rc<Notify>> {
        self.other.as_ref()
    }
    pub(super) fn ring_partial(&self) -> bool {
        matches!(&self.op,Operation::Message(msg) if msg.done != 0)
    }
    // The ring owns interruption, cancellation and subscription. Never add
    // or remove an ordinary syscall waiter from a ring request.
    pub(super) fn ring_attempt(&mut self, files: &mut Files) -> ResultCode {
        let socket = self.open.socket()?;
        let Operation::Message(msg) = &mut self.op else {
            unreachable!()
        };
        self.other = None;
        let immediate = msg.flags & (net::MSG_WAITALL | net::MSG_DONTWAIT) != net::MSG_WAITALL;
        let result = msg.progress(files, socket, immediate, &mut self.other, &mut self.pages);
        if result == Err(32)
            && msg.done == 0
            && msg.flags & net::MSG_NOSIGNAL == 0
            && socket.kind != 2
        {
            process::broken_pipe();
        }
        match result {
            Err(11) if self.pages.0.is_some() || !immediate => Err(11),
            Err(_) if msg.done != 0 => Ok(msg.done as u64),
            r => r,
        }
    }
    pub(super) fn take_page(&mut self) -> Option<memory::FileFrame> {
        self.pages.0.take()
    }
    pub(super) fn defer_error(&mut self, error: u32) -> bool {
        if let Operation::Batch(batch) = &mut self.op {
            batch.fail(error);
            return true;
        }
        false
    }
    // Storage errors cannot undo bytes or records already transferred.
    pub(super) fn query_error(&self, error: u32) -> ResultCode {
        match &self.op {
            Operation::Batch(batch) if batch.completed() != 0 => Ok(batch.completed()),
            Operation::Message(msg) if msg.done != 0 => Ok(msg.done as u64),
            _ => Err(error),
        }
    }
    pub(super) fn input_file(&self) -> Option<&wait::Send> {
        if let Operation::Message(msg) = &self.op {
            msg.send.as_ref()
        } else {
            None
        }
    }
    pub(super) fn new(files: &Files, n: u32, a: [u64; 6]) -> Result<Self, u32> {
        let open = files.slot(a[0] as u32)?.open.clone();
        let socket = open.socket()?;
        let receive = matches!(n, 63 | 65 | 202 | 207 | 212 | 242 | 243);
        let op = match n {
            202 | 242 if socket.route.is_some() => return Err(95),
            202 | 242 => {
                Operation::Accept(flags(if n == 242 { a[3] as u32 } else { 0 })?, a[1], a[2])
            }
            203 => Operation::Connect(address::input(a[1], a[2] as u32)?, false),
            65 | 66 | 206 | 211 | 212 | 243 | 269 => {
                Operation::Import(message::Import::default(), n, a)
            }
            63 | 64 | 71 | 207 => Operation::Message(Message::new(files, socket, n, a)?),
            _ => Operation::Control(n, a),
        };
        let timeout = socket.options.timeouts[usize::from(receive)].get();
        let deadline = timeout
            .map(|d| time::deadline(trames_kernel::futex::Timeout::Relative(d)))
            .transpose()?;
        Ok(Self {
            open,
            op,
            pages: Pages::default(),
            deadline,
            other: None,
        })
    }
    pub(super) fn restartable(&self) -> bool {
        self.deadline.is_none()
    }
    pub(super) fn progress(&mut self, files: &mut Files, waiter: usize) -> Option<ResultCode> {
        let socket = self.open.socket().unwrap();
        socket.notify.remove(waiter);
        if let Some(other) = self.other.take() {
            other.remove(waiter)
        }
        if let Operation::Import(import, n, a) = &mut self.op {
            match import.operation(files, socket, *n, *a, &mut self.pages) {
                Ok(op) => self.op = op,
                Err(_) if self.pages.0.is_some() => return None,
                Err(e) => return Some(Err(e)),
            }
        }
        let mut nonblock = self.open.flags.get() & O_NONBLOCK != 0;
        let mut done = 0;
        let mut signal = false;
        let expired = self.deadline.is_some_and(|at| irq::ticks() >= at);
        let interrupted = process::interruptible();
        let result = match &mut self.op {
            Operation::Import(..) => unreachable!(),
            Operation::Control(n, a) => return Some(socket.control(files, *n, *a)),
            Operation::Accept(status, at, len) => socket.accept(files, *status, *at, *len),
            Operation::Connect(addr, resuming) => {
                if socket.tcp.is_some() {
                    socket.connect_tcp(files, addr, nonblock, resuming)
                } else {
                    socket.connect(files, addr, &mut self.other)
                }
            }
            Operation::Batch(batch) => {
                nonblock |= batch.flags() & net::MSG_DONTWAIT != 0;
                batch.progress(
                    files,
                    socket,
                    nonblock || expired || interrupted,
                    &mut self.other,
                    &mut self.deadline,
                    &mut self.pages,
                )
            }
            Operation::Message(msg) => {
                nonblock |= msg.flags & net::MSG_DONTWAIT != 0;
                signal = msg.flags & net::MSG_NOSIGNAL == 0 && socket.kind != 2;
                let r = msg.progress(
                    files,
                    socket,
                    nonblock || expired || interrupted,
                    &mut self.other,
                    &mut self.pages,
                );
                done = msg.done;
                r
            }
        };
        if self.pages.0.is_some() || files.root.query_needed() {
            return None;
        }
        if result == Err(11) && !nonblock && !expired && !interrupted {
            socket.notify.add(waiter);
            if let Some(other) = &self.other {
                other.add(waiter)
            }
            if let Some(at) = self.deadline {
                schedule::alarm(at, None)
            }
            return None;
        }
        if result == Err(32) && signal && done == 0 {
            process::broken_pipe()
        }
        Some(match result {
            Err(11)
                if expired && socket.tcp.is_some() && matches!(self.op, Operation::Connect(..)) =>
            {
                Err(115)
            }
            Err(_) if done != 0 => Ok(done as u64),
            Err(11) if interrupted && !nonblock && !expired => Err(4),
            r => r,
        })
    }
}
