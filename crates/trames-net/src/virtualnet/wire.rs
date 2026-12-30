// SPDX-License-Identifier: GPL-3.0-or-later
//! Private framed streams. Real backpressure and stable event readiness, no pump thread.
use super::{packet, ExternalLink, LinkWait, NetError};
use crate::ethernet::Frame;
use alloc::{collections::BTreeMap, collections::VecDeque, sync::Arc};
use std::{path::Path, path::PathBuf};
use trames_platform::fd::AsFd;
#[cfg(unix)]
use trames_platform::fd::BorrowedFd;
use trames_platform::local_net::{UnixListener, UnixStream};
use trames_shared::io;
use trames_shared::prelude::*;
use trames_shared::time::Instant;
use trames_shared::{io::IoSlice, io::Read};
#[cfg(unix)]
use trames_shared::{HostEvents, HostSubscription};
use trames_shared::{HostFd, IoSignal, IoWake};
mod queues;
use super::queue_link::mac;
pub(super) use queues::Channel;
use queues::Queues;
impl ExternalLink for Wire {
    fn local_id(&self) -> u8 {
        self.id
    }
    fn send(&mut self, peer: Option<u8>, frame: Frame) -> usize {
        if let Some(peer) = peer {
            return usize::from(!self.enqueue(peer, frame));
        }
        let Ok(entries) = std::fs::read_dir(self.path.parent().unwrap()) else {
            return 0;
        };
        let mut dropped = 0;
        for entry in entries.flatten() {
            if let Some(peer) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.strip_prefix('p'))
                .and_then(|n| n.parse::<u8>().ok())
                .filter(|p| *p != self.id && (2..=254).contains(p))
            {
                dropped += usize::from(!self.enqueue(peer, frame.clone()));
            }
        }
        dropped
    }
    fn receive(&mut self, limit: usize, out: &mut Vec<(u8, Frame)>) {
        self.receive_into(limit, out);
    }
    fn flush(&mut self) -> usize {
        Wire::flush(self)
    }
    fn has_pending(&self) -> bool {
        self.runnable()
    }
    fn waiter(&self) -> LinkWait {
        LinkWait::Wire(self.wait.clone())
    }
    fn close(&mut self) {
        self.close();
    }
}

impl super::Fabric {
    /// Attach a host-authorized private Trames network. The product owns its
    /// directory/lease; bind is exclusive and never replaces a live endpoint.
    pub fn attach(&self, directory: &std::path::Path, id: u8, nat: bool) -> super::Result<()> {
        self.attach_named(directory, id, nat, None)
    }
    /// Host-owned DNS identity. Leases belong to the endpoint, including crash cleanup.
    pub fn attach_named(
        &self,
        directory: &std::path::Path,
        id: u8,
        nat: bool,
        name: Option<&str>,
    ) -> super::Result<()> {
        let width = std::thread::available_parallelism()
            .map_or(1, |n| n.get().min(u16::MAX as usize) as u16);
        self.attach_with_queues(directory, id, nat, name, width)
    }
    /// Limit the number of TCP queues per peer. Zero keeps the single
    /// original Wire stream. Both endpoints must advertise support and
    /// the smaller width wins. Streams open on first use.
    pub fn attach_with_queues(
        &self,
        directory: &std::path::Path,
        id: u8,
        nat: bool,
        name: Option<&str>,
        width: u16,
    ) -> super::Result<()> {
        if !(2..=254).contains(&id) {
            return Err(NetError(22));
        }
        let mut inner = self.0.borrow_mut();
        if inner.external.is_some() {
            return Err(NetError(16));
        }
        let mut link = inner.open_wire(directory, id, name)?;
        if width != 0 {
            link.queues = Queues::advertise(directory, id, width);
        }
        inner.external = Some(super::link::External {
            link: super::link::Uplink::Wire(link),
            nat,
            deferred: Default::default(),
        });
        inner.uplink_changed();
        Ok(())
    }
}
impl super::Inner {
    pub(super) fn open_wire(
        &mut self,
        directory: &Path,
        id: u8,
        name: Option<&str>,
    ) -> super::Result<Box<Wire>> {
        let path = directory.join(format!("p{id}"));
        let wire = Wire::bind_named(path, id, name).map_err(|e| {
            NetError(match e.kind() {
                io::ErrorKind::AddrInUse => 98,
                io::ErrorKind::InvalidInput => 22,
                _ => e.raw_os_error().unwrap_or(5) as u32,
            })
        })?;
        let directory = directory.to_owned();
        self.gateway.discovery = Some(Box::new(move |name| {
            super::discovery::resolve(&directory, name)
        }));
        Ok(Box::new(wire))
    }
}
const MAX_FRAME: usize = 65597;
const QUEUE_BYTES: usize = 2 * crate::MAX_TRANSFER;
const HELLO: [u8; 4] = *b"TL2\x01";
const QUEUE_HELLO: [u8; 4] = *b"TL2\x02";
fn connecting(error: &io::Error) -> bool {
    #[cfg(unix)]
    return error.raw_os_error() == Some(nix::libc::EINPROGRESS);
    #[cfg(windows)]
    matches!(
        error.raw_os_error(),
        Some(
            windows_sys::Win32::Networking::WinSock::WSAEWOULDBLOCK
                | windows_sys::Win32::Networking::WinSock::WSAEINPROGRESS
        )
    )
}
struct NoWake;
impl IoWake for NoWake {
    fn wake_io(&self, _: &Arc<IoSignal>) {}
}
/// One stable readable poller for a link, including blocked writers. Holds no guest state.
#[cfg(unix)]
pub struct WireWait {
    events: Arc<HostEvents>,
    fd: HostFd,
    _target: Arc<dyn IoWake>,
}
#[cfg(unix)]
impl AsFd for WireWait {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}
#[cfg(unix)]
impl WireWait {
    pub fn new() -> io::Result<Arc<Self>> {
        let events = HostEvents::new()?;
        let fd = events.event_fd()?;
        Ok(Arc::new(Self {
            events,
            fd,
            _target: Arc::new(NoWake),
        }))
    }
    pub(crate) fn drain(&self) {
        let _ = self.events.wait(Some(Instant::now()));
    }
    pub fn wake(&self) {
        self.events.arm();
        self.events.wake();
    }
    fn subscribe(&self, fd: HostFd, write: bool) -> io::Result<Interest> {
        let signal = IoSignal::new(0, Arc::downgrade(&self._target));
        let lease = self.events.subscribe(fd, write, &signal)?;
        Ok(Interest { signal, lease })
    }
    pub fn sources(self: &Arc<Self>) -> Vec<Arc<WireSource>> {
        vec![self.clone()]
    }
}
#[cfg(unix)]
pub type WireSource = WireWait;
#[cfg(unix)]
struct Interest {
    signal: Arc<IoSignal>,
    lease: HostSubscription,
}
#[cfg(unix)]
impl Interest {
    fn rearm(&self) -> io::Result<()> {
        self.lease.rearm()
    }
}
#[cfg(windows)]
#[path = "wire_windows.rs"]
mod windows;
#[cfg(windows)]
use windows::{Interest, WaitFd};
#[cfg(windows)]
pub use windows::{WireSource, WireWait};
#[cfg(unix)]
type WaitFd = HostFd;
#[cfg(unix)]
fn stream_fd(s: &Arc<UnixStream>) -> io::Result<HostFd> {
    Ok(HostFd::retained(s.as_fd().try_clone_to_owned()?, s.clone()))
}
#[cfg(windows)]
fn stream_fd(s: &Arc<UnixStream>) -> io::Result<WaitFd> {
    Ok(WaitFd {
        fd: HostFd::retained(s.as_fd().try_clone_to_owned()?, s.clone()),
        observer: s.event_observer()?,
    })
}
fn listener_fd(s: &Arc<UnixListener>) -> io::Result<WaitFd> {
    let fd = HostFd::retained(s.as_fd().try_clone_to_owned()?, s.clone());
    #[cfg(unix)]
    return Ok(fd);
    #[cfg(windows)]
    Ok(WaitFd {
        fd,
        observer: s.event_observer()?,
    })
}
// Both variants write the same TL2 record with at most two iovecs.
// A private TCP queue already owns a complete IP packet. Prefix it in
// place in the record descriptor and retain its allocation across EAGAIN.
enum Record {
    Ethernet([u8; 4], Arc<[u8]>),
    Ip([u8; 18], Vec<u8>),
}
struct Message {
    record: Record,
    offset: usize,
}
impl Message {
    fn new(frame: Frame) -> Self {
        Self {
            record: Record::Ethernet((frame.0.len() as u32).to_le_bytes(), frame.0),
            offset: 0,
        }
    }
    fn ip(local: u8, peer: u8, packet: Vec<u8>) -> Self {
        let mut header = [0; 18];
        let protocol: u16 = if packet[0] >> 4 == 4 { 0x0800 } else { 0x86dd };
        header[..4].copy_from_slice(&((packet.len() + 14) as u32).to_le_bytes());
        header[4..10].copy_from_slice(&mac(peer));
        header[10..16].copy_from_slice(&mac(local));
        header[16..].copy_from_slice(&protocol.to_be_bytes());
        Self {
            record: Record::Ip(header, packet),
            offset: 0,
        }
    }
    fn parts(&self) -> (&[u8], &[u8]) {
        match &self.record {
            Record::Ethernet(header, frame) => (header, frame),
            Record::Ip(header, packet) => (header, packet),
        }
    }
    fn len(&self) -> usize {
        let (prefix, payload) = self.parts();
        prefix.len() + payload.len()
    }
    fn remaining(&self) -> (&[u8], &[u8]) {
        let (prefix, payload) = self.parts();
        if self.offset < prefix.len() {
            (&prefix[self.offset..], payload)
        } else {
            (&[], &payload[self.offset - prefix.len()..])
        }
    }
}
struct Writable {
    interest: Interest,
    since: Instant,
}
#[derive(Clone, Copy, Default)]
struct Stalls {
    count: u64,
    nanos: u64,
}
impl Stalls {
    fn merge(&mut self, other: Self) {
        self.count = self.count.saturating_add(other.count);
        self.nanos = self.nanos.saturating_add(other.nanos);
    }
}
struct Outbound {
    stream: Arc<UnixStream>,
    hello: [u8; 8],
    hello_offset: usize,
    queue: VecDeque<Message>,
    bytes: usize,
    blocked: Option<Writable>,
    stalls: Stalls,
}
impl Outbound {
    fn connect(path: &Path, id: u8) -> io::Result<Self> {
        let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
        socket.set_nonblocking(true)?;
        socket.set_send_buffer_size(crate::MAX_BUFFER)?;
        #[cfg(target_vendor = "apple")]
        socket.set_nosigpipe(true)?;
        match socket.connect(&socket2::SockAddr::unix(path)?) {
            Ok(()) => (),
            Err(e) if connecting(&e) => (),
            Err(e) => return Err(e),
        }
        let mut hello = [0; 8];
        hello[..4].copy_from_slice(&HELLO);
        hello[4] = id;
        Ok(Self {
            stream: Arc::new(socket.into()),
            hello,
            hello_offset: 0,
            queue: VecDeque::new(),
            bytes: 0,
            blocked: None,
            stalls: Stalls::default(),
        })
    }
    fn enqueue(&mut self, frame: Frame) -> bool {
        self.push(Message::new(frame))
    }
    fn packet_slots(&self) -> usize {
        // Charge partial writes in full, including the Ethernet header
        // and the four-byte record length.
        (QUEUE_BYTES - self.bytes) / (packet::MTU + 14 + 4)
    }
    fn push(&mut self, m: Message) -> bool {
        if self.bytes + m.len() > QUEUE_BYTES {
            return false;
        }
        self.bytes += m.len();
        self.queue.push_back(m);
        true
    }
    fn pending(&self) -> bool {
        self.hello_offset < 8 || !self.queue.is_empty()
    }
    fn peer_closed(&self) -> bool {
        // Wire streams are unidirectional. A closed reader can leave a
        // successful first write on Winsock. Probe the unused direction
        // only on a peer disconnect, never on the ordinary send path.
        let mut byte = [core::mem::MaybeUninit::uninit()];
        match socket2::SockRef::from(&*self.stream).peek(&mut byte) {
            Ok(n) => n == 0,
            Err(e) => matches!(
                e.kind(),
                io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::BrokenPipe
            ),
        }
    }
    fn writable(&self) -> bool {
        self.blocked
            .as_ref()
            .is_none_or(|b| b.interest.signal.ready())
    }
    fn flush(&mut self, wait: &WireWait) -> io::Result<()> {
        if !self.writable() {
            return Ok(());
        }
        if let Some(blocked) = self.blocked.take() {
            self.stalls.merge(Stalls {
                count: 1,
                nanos: blocked.since.elapsed().as_nanos().min(u64::MAX as u128) as u64,
            });
        }
        for _ in 0..64 {
            if !self.pending() {
                return Ok(());
            }
            let mut vectors: [IoSlice<'_>; 32] = core::array::from_fn(|_| IoSlice::new(&[]));
            let mut count = 0;
            if self.hello_offset < 8 {
                vectors[count] = IoSlice::new(&self.hello[self.hello_offset..]);
                count += 1;
            }
            for m in self.queue.iter().take(15) {
                let (prefix, payload) = m.remaining();
                if !prefix.is_empty() {
                    vectors[count] = IoSlice::new(prefix);
                    count += 1;
                }
                vectors[count] = IoSlice::new(payload);
                count += 1;
            }
            #[cfg(any(target_vendor = "apple", windows))]
            let flags = 0;
            #[cfg(all(unix, not(target_vendor = "apple")))]
            let flags = nix::libc::MSG_NOSIGNAL;
            let sent = socket2::SockRef::from(&*self.stream)
                .send_vectored_with_flags(&vectors[..count], flags);
            match sent {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(mut n) => {
                    let h = n.min(8 - self.hello_offset);
                    self.hello_offset += h;
                    n -= h;
                    while n != 0 {
                        let m = self.queue.front_mut().unwrap();
                        let used = n.min(m.len() - m.offset);
                        m.offset += used;
                        n -= used;
                        if m.offset == m.len() {
                            self.bytes -= m.len();
                            self.queue.pop_front();
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    self.blocked = Some(Writable {
                        since: Instant::now(),
                        interest: wait.subscribe(stream_fd(&self.stream)?, true)?,
                    });
                    return Ok(());
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}
struct Inbound {
    stream: Arc<UnixStream>,
    read: Interest,
    buffer: Vec<u8>,
    start: usize,
    peer: Option<u8>,
    queue: Option<u16>,
}
impl Inbound {
    fn new(stream: UnixStream, wait: &WireWait) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        socket2::SockRef::from(&stream).set_recv_buffer_size(crate::MAX_BUFFER)?;
        let stream = Arc::new(stream);
        let read = wait.subscribe(stream_fd(&stream)?, false)?;
        read.signal.notify(); // Newly accepted bytes may already precede registration.
        Ok(Self {
            stream,
            read,
            buffer: vec![],
            start: 0,
            peer: None,
            queue: None,
        })
    }
    fn buffered(&self) -> bool {
        let bytes = &self.buffer[self.start..];
        if self.peer.is_none() {
            bytes.len() >= 8
        } else {
            bytes.len() >= 4
                && bytes.len() >= 4 + u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize
        }
    }
    // Consume only complete records. A control frame returns the whole
    // suffix to the regular link in order, even across multiple reads.
    fn records(
        peer: u8,
        bytes: &[u8],
        left: &mut usize,
        out: &mut Vec<(u8, Frame)>,
        accept: &mut impl FnMut(u8, &[u8]) -> bool,
    ) -> io::Result<usize> {
        let mut used = 0;
        while *left != 0 && bytes.len() - used >= 4 {
            let header = &bytes[used..used + 4];
            let n = u32::from_le_bytes(header.try_into().unwrap()) as usize;
            if !(14..=MAX_FRAME).contains(&n) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let Some(packet) = bytes[used + 4..].get(..n) else {
                break;
            };
            if !out.is_empty() || !accept(peer, packet) {
                let frame =
                    Frame::new(packet).map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
                out.push((peer, frame));
            }
            *left -= 1;
            used += 4 + n;
        }
        Ok(used)
    }
    fn receive(
        &mut self,
        local: u8,
        width: u16,
        limit: usize,
        out: &mut Vec<(u8, Frame)>,
        scratch: &mut [u8],
        mut accept: impl FnMut(u8, &[u8]) -> bool,
    ) -> io::Result<()> {
        if out.len() >= limit {
            return Ok(());
        }
        let notified = self.read.signal.ready();
        if notified {
            self.read.signal.reset();
        }
        let mut reads = 0;
        let mut left = limit - out.len();
        while left != 0 {
            let bytes = &self.buffer[self.start..];
            if self.peer.is_none() && bytes.len() >= 8 {
                if !(2..=254).contains(&bytes[4]) || bytes[4] == local {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                if bytes[..4] == QUEUE_HELLO {
                    let index = u16::from_le_bytes([bytes[5], bytes[6]]);
                    if bytes[7] != 0 || index >= width {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    self.queue = Some(index);
                } else if bytes[..4] != HELLO || bytes[5..8] != [0; 3] {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                self.peer = Some(bytes[4]);
                self.start += 8;
                continue;
            }
            if let Some(peer) = self.peer {
                self.start += Self::records(peer, bytes, &mut left, out, &mut accept)?;
                if left == 0 {
                    break;
                }
            }
            if reads == 8 {
                break;
            }
            match (&*self.stream).read(scratch) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => {
                    reads += 1;
                    // Borrow a negotiated queue's read directly. Retain
                    // partial records and anything past this turn's limit.
                    let mut used = 0;
                    if let Some(peer) = self
                        .peer
                        .filter(|_| self.start == self.buffer.len() && self.queue.is_some())
                    {
                        used = Self::records(peer, &scratch[..n], &mut left, out, &mut accept)?;
                        if used == n && n < scratch.len() && out.is_empty() {
                            // No partial header or payload. Leave further
                            // arrivals to the next turn and rearm below.
                            break;
                        }
                    }
                    self.buffer.extend_from_slice(&scratch[used..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
            }
        }
        if self.start != 0 {
            self.buffer.drain(..self.start);
            self.start = 0;
        }
        if notified {
            self.read.rearm()
        } else {
            Ok(())
        }
    }
}
pub(super) struct Wire {
    _discovery: super::discovery::Discovery,
    listener: Arc<UnixListener>,
    accept: Interest,
    pub wait: Arc<WireWait>,
    pub path: PathBuf,
    pub id: u8,
    incoming: VecDeque<Inbound>,
    accept_paused: bool,
    // Only the current read borrows this space. Incomplete headers and
    // frames remain in the respective Inbound, never in the shared scratch.
    read_scratch: Vec<u8>,
    outgoing: BTreeMap<u8, Outbound>,
    queues: Option<Queues>,
    retired_drops: usize,
    returned: VecDeque<(u8, Frame)>,
}
impl Wire {
    #[cfg(test)]
    pub fn bind(path: PathBuf, id: u8) -> io::Result<Self> {
        Self::bind_named(path, id, None)
    }
    pub fn bind_named(path: PathBuf, id: u8, name: Option<&str>) -> io::Result<Self> {
        let listener = Arc::new(UnixListener::bind(&path)?);
        let result = (|| {
            let discovery = super::discovery::Discovery::bind(path.parent().unwrap(), id, name)?;
            listener.set_nonblocking(true)?;
            let wait = WireWait::new()?;
            let accept = wait.subscribe(listener_fd(&listener)?, false)?;
            Ok(Self {
                _discovery: discovery,
                listener,
                accept,
                wait,
                path: path.clone(),
                id,
                incoming: VecDeque::new(),
                accept_paused: false,
                read_scratch: vec![],
                outgoing: BTreeMap::new(),
                queues: None,
                retired_drops: 0,
                returned: VecDeque::new(),
            })
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(path);
        }
        result
    }
    pub fn enqueue(&mut self, peer: u8, frame: Frame) -> bool {
        if peer == self.id || !(2..=254).contains(&peer) {
            return false;
        }
        if let Some(queues) = &mut self.queues {
            if let Some(tx) = queues.transmitter(&self.path, self.id, peer, &frame) {
                return tx.enqueue(frame);
            }
        }
        if !self.outgoing.contains_key(&peer) {
            let path = self.path.parent().unwrap().join(format!("p{peer}"));
            let Ok(tx) = Outbound::connect(&path, self.id) else {
                return false;
            };
            self.outgoing.insert(peer, tx);
        }
        self.outgoing.get_mut(&peer).unwrap().enqueue(frame)
    }
    fn disconnected(&mut self, peer: u8) {
        // One inbound EOF need not end the reverse path. Another stream
        // may still be serving this peer or already belong to its successor.
        if self.outgoing.get(&peer).is_some_and(Outbound::peer_closed) {
            let tx = self.outgoing.remove(&peer).unwrap();
            self.retired_drops += tx.queue.len();
        }
        if let Some(q) = &mut self.queues {
            self.retired_drops += q.disconnected(peer);
        }
    }
    pub fn flush(&mut self) -> usize {
        let mut dropped = core::mem::take(&mut self.retired_drops);
        if let Some(q) = &mut self.queues {
            dropped += q.flush(&self.wait);
        }
        let mut sampled = false;
        self.outgoing.retain(|peer, tx| {
            // One fabric turn can emit several port batches between
            // receive calls. If another batch might overflow a blocked
            // ordinary stream, collect any pending writable edge once
            // for the whole link. Never wait for a slow peer here.
            if !sampled && tx.packet_slots() < packet::QUEUE && !tx.writable() {
                self.wait.drain();
                sampled = true;
            }
            match tx.flush(&self.wait) {
                Ok(()) => true,
                Err(_) => {
                    if let Some(q) = &mut self.queues {
                        q.forget(*peer);
                    }
                    dropped += tx.queue.len();
                    false
                }
            }
        });
        dropped
    }
    pub(super) fn receive_into(&mut self, limit: usize, out: &mut Vec<(u8, Frame)>) {
        let n = limit.saturating_sub(out.len()).min(self.returned.len());
        out.extend(self.returned.drain(..n));
        #[cfg(windows)]
        self.wait.drain();
        // Active callers already attempt nonblocking socket I/O. Consult the
        // poller only for an actually blocked writer; ordinary receives do not
        // need a second readiness syscall before their deciding read.
        #[cfg(unix)]
        if self.transmitters().any(|tx| !tx.writable()) {
            self.wait.drain();
        }
        let notified = self.accept.signal.ready();
        if notified {
            self.accept.signal.reset();
        }
        let width = self.queues.as_ref().map_or(0, |q| q.width);
        // Reserve the original peer budget for ordinary streams and
        // incomplete hellos. Only a parsed queue hello adds a queue slot.
        let capacity = 254 + 253 * usize::from(width);
        let mut ordinary = self.incoming.iter().filter(|rx| rx.queue.is_none()).count();
        while ordinary < 254 && self.incoming.len() < capacity {
            match self.listener.accept() {
                Ok((s, _)) => {
                    if let Ok(rx) = Inbound::new(s, &self.wait) {
                        self.incoming.push_back(rx);
                        ordinary += 1;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        // Read requires initialized memory, including for a would-block
        // return. Initialize it once per active wire, not for each probe.
        if !self.incoming.is_empty() && self.read_scratch.is_empty() {
            self.read_scratch.resize(65536, 0);
        }
        // Resume at the following stream if a busy peer consumed this
        // turn's budget. No other stream can starve behind its next batch.
        for _ in 0..self.incoming.len() {
            if out.len() >= limit {
                break;
            }
            let mut rx = self.incoming.pop_front().unwrap();
            let unclassified = rx.queue.is_none();
            let keep = rx
                .receive(
                    self.id,
                    width,
                    limit,
                    out,
                    &mut self.read_scratch,
                    |_, _| false,
                )
                .is_ok();
            if unclassified && (!keep || rx.queue.is_some()) {
                ordinary -= 1;
            }
            if keep {
                self.incoming.push_back(rx);
            } else if let Some(peer) = rx.peer {
                self.disconnected(peer);
            }
        }
        if notified || self.accept_paused {
            self.accept_paused = ordinary >= 254 || self.incoming.len() >= capacity;
            if !self.accept_paused {
                let _ = self.accept.rearm();
            }
        }
    }
    #[cfg(test)]
    pub fn receive(&mut self, limit: usize) -> Vec<(u8, Frame)> {
        let mut out = Vec::new();
        self.receive_into(limit, &mut out);
        out
    }
    pub(super) fn close(&mut self) {
        self.incoming.clear();
        self.outgoing.clear();
        self.queues = None;
        self.returned.clear();
        let _ = std::fs::remove_file(&self.path);
    }
    pub fn runnable(&self) -> bool {
        !self.returned.is_empty()
            || (!self.accept_paused && self.accept.signal.ready())
            || self
                .incoming
                .iter()
                .any(|rx| rx.buffered() || rx.read.signal.ready())
            || self.transmitters().any(|tx| tx.pending() && tx.writable())
    }
}
impl Drop for Wire {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::time::Duration;
    #[test]
    fn ordinary_writer_sees_restored_credit_before_the_next_port_batch() {
        let dir = std::env::temp_dir().join(format!("tn-wire-credit-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let mut a = Wire::bind(dir.join("p2"), 2).unwrap();
        let mut b = Wire::bind(dir.join("p3"), 3).unwrap();
        let frame = Frame::build(mac(2), mac(3), 0x88b5, &[0x5a; packet::MTU]);
        let record = frame.0.len() + 4;
        let capacity = QUEUE_BYTES / record;
        for _ in 0..capacity {
            assert!(a.enqueue(3, frame.clone()));
        }
        assert_eq!(a.flush(), 0);
        assert!(!a.outgoing[&3].writable());
        // Fill the remaining slots. A reader can relieve the pressure
        // between two port batches within one fabric turn.
        let remaining = a.outgoing[&3].packet_slots();
        for _ in 0..remaining {
            assert!(a.enqueue(3, frame.clone()));
        }
        assert!(!a.enqueue(3, frame.clone()));
        let until = Instant::now() + Duration::from_secs(3);
        let mut received = 0;
        loop {
            received += b.receive(capacity).len();
            assert_eq!(a.flush(), 0);
            if a.enqueue(3, frame.clone()) {
                break;
            }
            assert!(
                Instant::now() < until,
                "stale write interest across port batches"
            );
            std::thread::yield_now();
        }
        let total = capacity + remaining + 1;
        let until = Instant::now() + Duration::from_secs(3);
        while received < total {
            received += b.receive(capacity).len();
            a.wait.drain();
            assert_eq!(a.flush(), 0);
            assert!(Instant::now() < until);
        }
        assert_eq!(received, total);
        assert_eq!(a.outgoing[&3].bytes, 0);
        drop((a, b));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn owned_ip_records_match_ethernet_at_every_partial_write_offset() {
        for (version, protocol, len) in [(4, 0x0800, 40), (6, 0x86dd, 1500)] {
            let mut packet: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            packet[0] = version << 4;
            let frame = Frame::build(mac(2), mac(3), protocol, &packet);
            let mut expected = (frame.0.len() as u32).to_le_bytes().to_vec();
            expected.extend_from_slice(&frame.0);
            for mut message in [Message::new(frame), Message::ip(2, 3, packet)] {
                for offset in 0..=expected.len() {
                    message.offset = offset;
                    assert_eq!(message.len(), expected.len());
                    let (prefix, payload) = message.remaining();
                    assert!(prefix.iter().chain(payload).eq(&expected[offset..]));
                }
            }
        }
    }
    #[test]
    fn blocked_stream_preserves_order_frames_and_actual_writable_wakeup() {
        let dir = std::env::temp_dir().join(format!("tn-wire-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let mut a = Wire::bind(dir.join("p2"), 2).unwrap();
        let mut b = Wire::bind(dir.join("p3"), 3).unwrap();
        for n in 0u32..800 {
            let mut data = vec![0x5a; 1400];
            data[..4].copy_from_slice(&n.to_le_bytes());
            assert!(a.enqueue(
                3,
                Frame::build([2, 1, 2, 3, 4, 5], [2, 6, 7, 8, 9, 10], 0x88b5, &data)
            ));
        }
        assert_eq!(a.flush(), 0);
        assert!(
            a.outgoing[&3].blocked.is_some(),
            "test must actually hit backpressure"
        );
        // All queued source bytes remain owned, rather than being silently dropped.
        let mut received = 0u32;
        let end = Instant::now() + Duration::from_secs(3);
        while received < 800 {
            for (peer, frame) in b.receive(64) {
                assert_eq!(peer, 2);
                assert_eq!(frame.protocol(), 0x88b5);
                assert_eq!(
                    u32::from_le_bytes(frame.payload()[..4].try_into().unwrap()),
                    received
                );
                received += 1;
            }
            a.wait.drain();
            assert_eq!(a.flush(), 0);
            assert!(Instant::now() < end, "wire did not wake the blocked sender");
        }
        assert!(a.outgoing[&3].queue.is_empty());
        assert!(!a.runnable());
        drop((a, b));
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn partial_records_stay_with_their_peer_when_the_read_buffer_is_reused() {
        use trames_shared::io::Write;
        let dir = std::env::temp_dir().join(format!("tn-wire-short-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let mut wire = Wire::bind(dir.join("p3"), 3).unwrap();
        let record = |id: u8, n| {
            let frame = Frame::build(
                [2, 1, 2, 3, 4, id],
                [2, 6, 7, 8, 9, 3],
                0x88b5,
                &vec![id; n],
            );
            let mut bytes = HELLO.to_vec();
            bytes.extend_from_slice(&[id, 0, 0, 0]);
            bytes.extend_from_slice(&(frame.0.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&frame.0);
            bytes
        };
        let mut a = UnixStream::connect(dir.join("p3")).unwrap();
        let mut b = UnixStream::connect(dir.join("p3")).unwrap();
        let first = record(2, 43);
        let second = record(4, 1400);
        // Leave one payload and another peer's length field incomplete.
        let (a_head, a_tail) = first.split_at(29);
        let (b_head, b_tail) = second.split_at(10);
        a.write_all(a_head).unwrap();
        b.write_all(b_head).unwrap();
        let end = Instant::now() + Duration::from_secs(3);
        let buffered = |wire: &Wire, id, head: &[u8]| {
            wire.incoming
                .iter()
                .any(|p| p.peer == Some(id) && p.buffer == head[8..])
        };
        while !buffered(&wire, 2, a_head) || !buffered(&wire, 4, b_head) {
            assert!(Instant::now() < end);
            assert!(wire.receive(1).is_empty());
        }
        let mut receive = |id, expected: &[u8]| loop {
            assert!(Instant::now() < end);
            if let Some((peer, frame)) = wire.receive(1).pop() {
                assert_eq!(id, peer);
                assert_eq!(frame.payload(), expected);
                break;
            }
        };
        b.write_all(b_tail).unwrap();
        receive(4, &[4; 1400]);
        a.write_all(a_tail).unwrap();
        receive(2, &[2; 43]);
        drop((a, b, wire));
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn malformed_peer_frame_is_rejected_without_allocating_its_claimed_length() {
        use trames_shared::io::Write;
        let dir = std::env::temp_dir().join(format!("tn-bad-wire-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let mut b = Wire::bind(dir.join("p3"), 3).unwrap();
        let mut client = UnixStream::connect(dir.join("p3")).unwrap();
        client
            .write_all(&[b'T', b'L', b'2', 1, 2, 0, 0, 0, 255, 255, 255, 255])
            .unwrap();
        assert!(b.receive(64).is_empty());
        assert!(b.incoming.is_empty());
        assert!(!b.runnable());
        drop((client, b));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
