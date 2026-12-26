// SPDX-License-Identifier: GPL-3.0-or-later
//! DNS-only endpoint for native networking. Ordinary traffic never enters an IP fabric.
use crate::{dns, NetError, NetworkMode, Received, MSG_PEEK};
use alloc::sync::Arc;
use core::{
    net::Ipv4Addr, net::SocketAddr, sync::atomic::AtomicU64, sync::atomic::Ordering::Relaxed,
    time::Duration,
};
use trames_shared::prelude::*;
use trames_shared::time::Instant;
use trames_shared::{
    queue::{Record, Records},
    state::Slot,
};

pub(crate) const ADDRESS: SocketAddr =
    SocketAddr::new(core::net::IpAddr::V4(Ipv4Addr::new(127, 0, 0, 53)), 53);
pub(crate) const ROUTABLE_ADDRESS: SocketAddr =
    SocketAddr::new(core::net::IpAddr::V4(Ipv4Addr::new(169, 254, 0, 53)), 53);
pub(crate) fn system_address(address: SocketAddr) -> bool {
    address == ADDRESS || address == ROUTABLE_ADDRESS
}
type Result<T> = core::result::Result<T, NetError>;
struct Pending {
    ticket: dns::Ticket,
    deadline: Instant,
}
pub(crate) struct Service {
    mode: NetworkMode,
    resolver: dns::Resolver,
}
impl Service {
    pub fn new(mode: NetworkMode) -> Arc<Self> {
        Arc::new(Self {
            mode,
            resolver: dns::Resolver::new(),
        })
    }
    fn question(&self, packet: &[u8], stream: bool) -> core::result::Result<dns::Question, u8> {
        let question = dns::parse(packet, stream)?;
        // localhost must not leak to an upstream public resolver.
        if question.name == "localhost" && !matches!(question.kind, 1 | 28) {
            return Err(0);
        }
        if self.mode == NetworkMode::Loopback && question.name != "localhost" {
            return Err(5);
        }
        Ok(question)
    }
    fn submit(
        &self,
        endpoint: &Arc<Endpoint>,
        question: dns::Question,
        packet: &[u8],
        admission: Admission<'_>,
        after: &mut Dispatch<'_>,
    ) {
        let Some((ticket, submit)) = self.resolver.prepare(question) else {
            admission.reply(after, dns::answer(packet, &[], 2, 512));
            return;
        };
        // No endpoint lock spans submission or worker creation. Completion
        // and expiration compete for the very same node, not a recycled ID.
        let node = Record::new(Pending {
            ticket,
            deadline: Instant::now() + Duration::from_secs(5),
        });
        let target = Arc::downgrade(endpoint);
        let pending = Arc::downgrade(&node);
        endpoint.state.with(|s| {
            if s.outstanding.is_empty() {
                // A waiter that sampled an idle endpoint has no deadline.
                after.changed |= core::mem::take(&mut s.waiting_idle);
            }
            s.outstanding.push(node.clone());
        });
        admission.queued();
        match submit(Box::new(move |_, response| {
            if let (Some(e), Some(node)) = (target.upgrade(), pending.upgrade()) {
                e.deliver(&node, response);
            }
        })) {
            Ok(kick) => after.kicks.extend(kick),
            Err(()) => {
                if endpoint.retire(&node) {
                    endpoint.enqueue(dns::answer(packet, &[], 2, 512));
                    after.changed = true;
                }
            }
        }
    }
}
struct Input {
    // One active parser takes the decoder. Producers append owned pieces
    // and the reader returns or parks the decoder under the same gate.
    decoder: Option<(Vec<u8>, usize)>,
    pieces: Records<Vec<u8>>,
    bytes: usize,
    limit: usize,
    failed: bool,
}
impl Default for Input {
    fn default() -> Self {
        Self {
            decoder: Some((Vec::new(), 0)),
            pieces: Records::default(),
            bytes: 0,
            limit: dns::MAX_FRAME,
            failed: false,
        }
    }
}
#[derive(Default)]
struct State {
    input: Input,
    outstanding: Records<Pending>,
    replies: Records<Vec<u8>>,
    offset: usize,
    capacity: usize,
    buffered: usize,
    pending: usize,
    waiting_idle: bool,
    read_closed: bool,
    write_closed: bool,
}
impl State {
    // A pending query charges a maximum reply. Use actual bytes on
    // completion. Allow one last indivisible message across the threshold.
    fn writable(&self, stream: bool) -> bool {
        let reserve = if stream {
            dns::MAX_FRAME
        } else {
            dns::reply_limit(false)
        };
        self.buffered
            .saturating_add(self.pending.saturating_mul(reserve))
            < self.capacity
    }
}
pub(crate) struct Endpoint {
    service: Arc<Service>,
    stream: bool,
    // Only resident queue links, counters, references and ownership moves.
    // No provider call, parsing, payload copy, allocation, wake or final
    // release of a packet or ticket runs under this gate.
    state: Slot<State>,
    epoch: AtomicU64,
    write_epoch: AtomicU64,
    ready: Arc<crate::LinkSignal>,
}
/// Wake and kick only after releasing ownership of the stream decoder.
struct Dispatch<'a> {
    endpoint: &'a Endpoint,
    changed: bool,
    kicks: Vec<dns::Kick>,
}
impl Drop for Dispatch<'_> {
    fn drop(&mut self) {
        if self.changed {
            self.endpoint.notify();
        }
        for kick in self.kicks.drain(..) {
            kick();
        }
    }
}
struct Admission<'a> {
    endpoint: &'a Endpoint,
    pending: bool,
}
impl Admission<'_> {
    fn queued(mut self) {
        self.pending = false;
    }
    fn reply(mut self, after: &mut Dispatch<'_>, packet: Vec<u8>) {
        self.pending = false;
        self.endpoint.enqueue(packet);
        after.changed = true;
    }
}
impl Drop for Admission<'_> {
    fn drop(&mut self) {
        if self.pending {
            self.endpoint.state.with(|s| s.pending -= 1);
        }
    }
}
impl Endpoint {
    #[cfg(test)]
    pub fn new(service: Arc<Service>, stream: bool) -> Arc<Self> {
        Self::with_capacity(service, stream, 64 * 1024)
    }
    pub fn with_capacity(service: Arc<Service>, stream: bool, capacity: usize) -> Arc<Self> {
        Arc::new(Self {
            service,
            stream,
            state: Slot::new(State {
                capacity: capacity.max(1),
                ..State::default()
            }),
            epoch: AtomicU64::new(0),
            write_epoch: AtomicU64::new(0),
            ready: Arc::default(),
        })
    }
    pub fn set_capacity(&self, capacity: usize) {
        let wake = self.state.with(|s| {
            let before = s.writable(self.stream);
            s.capacity = capacity.max(1);
            !before && s.writable(self.stream)
        });
        if wake {
            self.write_epoch.fetch_add(1, Relaxed);
            self.notify();
        }
    }
    pub fn set_send_capacity(&self, bytes: usize) {
        // A split maximum-length frame must always be able to finish.
        // Pipelined frames use the socket's actual send buffer.
        let wake = self.state.with(|s| {
            let blocked = s.input.bytes >= s.input.limit;
            s.input.limit = bytes.max(dns::MAX_FRAME);
            blocked && s.input.bytes < s.input.limit
        });
        if wake {
            self.write_epoch.fetch_add(1, Relaxed);
            self.notify();
        }
    }
    pub fn stream_readable_bytes(self: &Arc<Self>) -> usize {
        self.pump();
        self.state.with(|s| s.buffered)
    }
    pub fn wait_deadline(&self) -> Option<Instant> {
        self.state.with(|s| {
            let first = s.outstanding.front().map(|n| n.target.deadline);
            s.waiting_idle = first.is_none();
            first
        })
    }
    pub fn next_datagram_len(self: &Arc<Self>) -> Option<usize> {
        self.pump();
        self.state.with(|s| {
            if s.read_closed {
                return None;
            }
            s.replies.front().map(|p| p.target.len() - s.offset)
        })
    }
    pub fn waiter(&self) -> Arc<crate::LinkSignal> {
        self.ready.clone()
    }
    fn drain_notification(&self) {
        #[cfg(not(target_os = "none"))]
        self.ready.drain();
    }
    pub fn epoch(&self) -> u64 {
        self.epoch.load(Relaxed)
    }
    pub fn write_epoch(&self) -> u64 {
        self.write_epoch.load(Relaxed)
    }
    fn notify(&self) {
        self.ready.wake();
    }
    fn reserve(&self, s: &mut State) -> Result<Admission<'_>> {
        if !self.stream && s.write_closed {
            return Err(NetError(32));
        }
        if !s.writable(self.stream) {
            return Err(NetError(11));
        }
        s.pending += 1;
        Ok(Admission {
            endpoint: self,
            pending: true,
        })
    }
    fn retire(&self, node: &Arc<Record<Pending>>) -> bool {
        self.state.with(|s| s.outstanding.unlink(node))
    }
    fn deliver(&self, node: &Arc<Record<Pending>>, response: dns::Response) {
        if self.retire(node) {
            self.complete(
                response.answer(node.target.ticket.packet(), dns::reply_limit(self.stream)),
            );
        }
    }
    fn complete(&self, packet: Vec<u8>) {
        self.enqueue(packet);
        self.notify();
    }
    fn enqueue(&self, mut packet: Vec<u8>) {
        if self.stream {
            packet = dns::frame(&packet).expect("bounded DNS response");
        }
        let reply = Record::new(packet);
        let rejected = self.state.with(|s| {
            let blocked = !s.writable(self.stream);
            s.pending -= 1;
            if s.read_closed {
                self.write_epoch.fetch_add(1, Relaxed);
                return Some(reply);
            }
            s.buffered += reply.target.len();
            s.replies.push(reply);
            if blocked && s.writable(self.stream) {
                self.write_epoch.fetch_add(1, Relaxed);
            }
            self.epoch.fetch_add(1, Relaxed);
            None
        });
        drop(rejected);
    }
    fn dispatch(&self) -> Dispatch<'_> {
        Dispatch {
            endpoint: self,
            changed: false,
            kicks: Vec::new(),
        }
    }
    fn expire(&self, now: Instant) {
        loop {
            let expired = self.state.with(|s| {
                let first = s.outstanding.front()?;
                if first.target.deadline > now {
                    return None;
                }
                s.outstanding.pop()
            });
            let Some(node) = expired else { break };
            self.complete(dns::answer(
                node.target.ticket.packet(),
                &[],
                2,
                dns::reply_limit(self.stream),
            ));
        }
    }
    fn pump(self: &Arc<Self>) {
        if self.state.with(|s| !s.outstanding.is_empty()) {
            self.expire(Instant::now());
        }
        if !self.stream {
            return;
        }
        let mut after = self.dispatch();
        let Some((mut bytes, mut cursor)) = self.state.with(|s| {
            if s.input.bytes == 0 || s.input.failed {
                return None;
            }
            s.input.decoder.take()
        }) else {
            return;
        };
        loop {
            match dns::stream_message(&bytes[cursor..]) {
                Ok(Some(packet)) => {
                    let size = packet.len() + 2;
                    let reserved = self.state.with(|s| {
                        // The same transaction that checks reply credit also
                        // yields the decoder. A racing reader cannot miss it.
                        let Ok(admission) = self.reserve(s) else {
                            s.input.decoder = Some((core::mem::take(&mut bytes), cursor));
                            return None;
                        };
                        if s.input.bytes >= s.input.limit && s.input.bytes - size < s.input.limit {
                            self.write_epoch.fetch_add(1, Relaxed);
                            after.changed = true;
                        }
                        s.input.bytes -= size;
                        Some(admission)
                    });
                    let Some(admission) = reserved else {
                        return;
                    };
                    let packet = &bytes[cursor + 2..cursor + size];
                    match self.service.question(packet, true) {
                        Ok(question) => self
                            .service
                            .submit(self, question, packet, admission, &mut after),
                        Err(code) => {
                            admission.reply(&mut after, dns::answer(packet, &[], code, 512))
                        }
                    }
                    cursor += size;
                }
                Ok(None) => {
                    bytes.drain(..cursor);
                    cursor = 0;
                    let piece = self.state.with(|s| {
                        if let Some(part) = s.input.pieces.pop() {
                            return Some(part);
                        }
                        // No producer can append between checking the queue
                        // and returning the decoder. Discard only an incomplete
                        // suffix at EOF, after all complete frames were accepted.
                        if s.write_closed && !bytes.is_empty() {
                            s.input.bytes = 0;
                            bytes.clear();
                            after.changed = true;
                        }
                        s.input.decoder = Some((core::mem::take(&mut bytes), 0));
                        None
                    });
                    let Some(piece) = piece else {
                        return;
                    };
                    if bytes.is_empty() {
                        bytes = Arc::try_unwrap(piece)
                            .ok()
                            .expect("private input piece")
                            .target;
                    } else {
                        bytes.extend_from_slice(&piece.target);
                    }
                }
                Err(_) => {
                    let abandoned = self.state.with(|s| {
                        s.input.failed = true;
                        s.input.bytes = 0;
                        core::mem::take(&mut s.input.pieces)
                    });
                    drop(abandoned);
                    self.epoch.fetch_add(1, Relaxed);
                    self.write_epoch.fetch_add(1, Relaxed);
                    after.changed = true;
                    return;
                }
            }
        }
    }
    pub fn send(self: &Arc<Self>, bytes: &[u8]) -> Result<usize> {
        self.pump();
        if !self.stream {
            self.state.with(|s| {
                if s.write_closed {
                    return Err(NetError(32));
                }
                if bytes.len() > u16::MAX as usize - 20 - 8 {
                    return Err(NetError(90));
                }
                if !s.writable(false) {
                    return Err(NetError(11));
                }
                Ok(())
            })?;
            match self.service.question(bytes, false) {
                Ok(question) => {
                    let admission = self.state.with(|s| self.reserve(s))?;
                    self.service
                        .submit(self, question, bytes, admission, &mut self.dispatch());
                }
                Err(code) => {
                    // Admit immediate replies at their actual size. Other
                    // producers never see a speculative full-size charge.
                    let mut reply = Some(Record::new(dns::answer(bytes, &[], code, 512)));
                    self.state.with(|s| {
                        if s.write_closed {
                            return Err(NetError(32));
                        }
                        if !s.writable(false) {
                            return Err(NetError(11));
                        }
                        if !s.read_closed {
                            let record = reply.take().unwrap();
                            s.buffered += record.target.len();
                            s.replies.push(record);
                            self.epoch.fetch_add(1, Relaxed);
                        }
                        Ok(())
                    })?;
                    self.notify();
                }
            }
            return Ok(bytes.len());
        }
        let room = |s: &mut State| {
            if s.write_closed {
                return Err(NetError(32));
            }
            if s.input.failed {
                return Err(NetError(71));
            }
            let size = bytes.len().min(s.input.limit.saturating_sub(s.input.bytes));
            if size == 0 && !bytes.is_empty() {
                return Err(NetError(11));
            }
            Ok(size)
        };
        let size = self.state.with(room)?;
        if size == 0 {
            return Ok(0);
        }
        let mut piece = Some(Record::new(bytes[..size].to_vec()));
        let size = self.state.with(|s| {
            let size = room(s)?.min(size);
            let mut part = piece.take().unwrap();
            Arc::get_mut(&mut part).unwrap().target.truncate(size);
            s.input.pieces.push(part);
            s.input.bytes += size;
            Ok(size)
        })?;
        self.pump();
        Ok(size)
    }
    pub fn recv(self: &Arc<Self>, count: usize, flags: u32) -> Result<Received> {
        self.pump();
        self.drain_notification();
        let read = self.state.with(|s| {
            if s.input.failed {
                return Err(NetError(71));
            }
            if s.read_closed || self.stream && count == 0 {
                return Ok(None);
            }
            let blocked = !s.writable(self.stream);
            let Some(front) = s.replies.front() else {
                return if self.stream && s.write_closed && s.pending == 0 && s.input.bytes == 0 {
                    Ok(None)
                } else {
                    Err(NetError(11))
                };
            };
            let start = s.offset;
            let remaining = front.target.len() - start;
            let size = count.min(remaining);
            let released = flags & MSG_PEEK == 0 && (!self.stream || size == remaining);
            let record = if released {
                s.buffered -= remaining;
                s.offset = 0;
                s.replies.pop().unwrap()
            } else {
                if flags & MSG_PEEK == 0 {
                    s.offset += size;
                    s.buffered -= size;
                }
                front.clone()
            };
            Ok(Some((
                record,
                start,
                size,
                released,
                blocked && s.writable(self.stream),
            )))
        })?;
        let mut result = Received {
            stream_minimum: 0,
            packet_address: None,
            netlink_address: None,
            credentials: None,
            ip: Default::default(),
            packet_info: None,
            data: Vec::new(),
            address: None,
            length: 0,
            truncated: false,
        };
        if let Some((record, start, size, released, writable_changed)) = read {
            result.length = if self.stream {
                size
            } else {
                record.target.len()
            };
            result.truncated = result.length > size;
            result.address = (!self.stream).then_some(ADDRESS);
            result.data = match Arc::try_unwrap(record) {
                Ok(mut item) => {
                    item.target.truncate(start + size);
                    item.target.drain(..start);
                    item.target
                }
                Err(item) => item.target[start..start + size].to_vec(),
            };
            if writable_changed {
                self.write_epoch.fetch_add(1, Relaxed);
                self.notify();
            }
            if released || writable_changed {
                self.pump();
            }
        }
        Ok(result)
    }
    pub fn poll(self: &Arc<Self>, events: u16) -> u16 {
        self.pump();
        self.drain_notification();
        self.state.with(|s| {
            if s.input.failed {
                return 8 | 16;
            }
            let eof = s.read_closed
                || self.stream && s.write_closed && s.pending == 0 && s.input.bytes == 0;
            let readable = !s.replies.is_empty() || eof;
            let writable = !s.write_closed
                && if self.stream {
                    s.input.bytes < s.input.limit
                } else {
                    s.writable(false)
                };
            (if readable { events & 1 } else { 0 }) | (if writable { events & 4 } else { 0 })
        })
    }
    pub fn shutdown(&self, how: u32) -> Result<()> {
        if how > 2 {
            return Err(NetError(22));
        }
        let retired = self.state.with(|s| {
            if how != 0 {
                s.write_closed = true;
            }
            if how == 1 {
                return None;
            }
            s.read_closed = true;
            s.offset = 0;
            s.buffered = 0;
            Some(core::mem::take(&mut s.replies))
        });
        drop(retired);
        self.epoch.fetch_add(1, Relaxed);
        self.write_epoch.fetch_add(1, Relaxed);
        self.notify();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // libc/NSS may synthesize localhost families not present in /etc/hosts;
    // musl follows its actual configuration. Compare the wire reply with the
    // original family-specific native resolver rather than requiring IPv6.
    #[cfg(unix)]
    fn localhost_rcode(kind: u16) -> u8 {
        use nix::libc;
        let mut hints: libc::addrinfo = unsafe { core::mem::zeroed() };
        hints.ai_family = if kind == 1 {
            libc::AF_INET
        } else {
            libc::AF_INET6
        };
        hints.ai_socktype = libc::SOCK_STREAM;
        let mut result = core::ptr::null_mut();
        let code = unsafe {
            libc::getaddrinfo(
                c"localhost".as_ptr(),
                core::ptr::null(),
                &hints,
                &mut result,
            )
        };
        if code == 0 && !result.is_null() {
            unsafe { libc::freeaddrinfo(result) }
        }
        match code {
            0 => 0,
            // A configured name with no address for this family is a
            // successful DNS response with an empty answer (musl included).
            #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
            libc::EAI_NODATA => 0,
            #[cfg(target_os = "linux")]
            -9 => 0, // EAI_ADDRFAMILY
            #[cfg(any(target_vendor = "apple", target_os = "android"))]
            1 => 0, // EAI_ADDRFAMILY
            libc::EAI_NONAME => 3,
            _ => 2,
        }
    }
    #[cfg(windows)]
    fn localhost_rcode(kind: u16) -> u8 {
        match trames_platform::dns::resolve_host("localhost", kind == 28) {
            Ok(_) => 0,
            Err(error)
                if error.raw_os_error()
                    == Some(windows_sys::Win32::Networking::WinSock::WSAHOST_NOT_FOUND) =>
            {
                3
            }
            Err(_) => 2,
        }
    }
    fn standalone(endpoint: &Endpoint) -> trames_platform::fd::OwnedFd {
        use trames_platform::fd::AsFd;
        let signal = endpoint.waiter();
        let fd = signal
            .receiver()
            .unwrap()
            .as_fd()
            .try_clone_to_owned()
            .unwrap();
        signal.drain();
        fd
    }
    #[test]
    fn completion_notifies_the_original_endpoint_without_a_guest_tick() {
        for stream in [false, true] {
            let endpoint = Endpoint::new(Service::new(NetworkMode::Loopback), stream);
            let packet = query(101, b"localhost", 1);
            let bytes = if stream {
                [&(packet.len() as u16).to_be_bytes()[..], &packet].concat()
            } else {
                packet
            };
            let waiter = standalone(&endpoint);
            endpoint.send(&bytes).unwrap();
            // Wait for the real delivery after clearing the initial resample.
            assert_eq!(crate::test_wait::readable(&waiter, 2000), 1);
            assert!(endpoint.state.with(|s| !s.replies.is_empty()));
            assert_eq!(endpoint.poll(1), 1);
            assert!(!endpoint.recv(512, 0).unwrap().data.is_empty());
            assert_eq!(endpoint.poll(1), 0);
            assert_eq!(crate::test_wait::readable(&waiter, 0), 0);
        }
    }
    #[test]
    fn shutdown_framing_errors_and_released_reply_slots_notify_native_waiters() {
        let service = Service::new(NetworkMode::Loopback);
        for stream in [false, true] {
            let endpoint = Endpoint::new(service.clone(), stream);
            let waiter = standalone(&endpoint);
            assert_eq!(crate::test_wait::readable(&waiter, 0), 0);
            endpoint.shutdown(0).unwrap();
            assert_eq!(crate::test_wait::readable(&waiter, 1000), 1);
            assert_eq!(endpoint.poll(1), 1);
        }
        let stream = Endpoint::new(service.clone(), true);
        let waiter = standalone(&stream);
        stream.send(&[0, 11]).unwrap();
        assert_eq!(crate::test_wait::readable(&waiter, 1000), 1);
        assert_eq!(stream.poll(1), 24);

        let udp = Endpoint::new(service, false);
        udp.set_capacity(12 * 8);
        for _ in 0..8 {
            udp.send(b"xx").unwrap();
        }
        assert_eq!(udp.poll(4), 0);
        let epoch = udp.write_epoch();
        let waiter = standalone(&udp);
        assert_eq!(crate::test_wait::readable(&waiter, 0), 0);
        udp.recv(512, 0).unwrap();
        assert_eq!(crate::test_wait::readable(&waiter, 1000), 1);
        assert_eq!(udp.poll(4), 4);
        assert_ne!(udp.write_epoch(), epoch);
    }
    #[test]
    fn dns_local_completion_reenters_only_after_unlock_and_needs_no_native_observer() {
        struct Wake(Arc<Endpoint>);
        impl trames_shared::IoWake for Wake {
            fn wake_io(&self, _: &Arc<trames_shared::IoSignal>) {
                assert!(self.0.state.with(|s| s.input.decoder.is_some()));
                assert_ne!(self.0.poll(1), 0);
            }
        }
        for stream in [false, true] {
            let endpoint = Endpoint::new(Service::new(NetworkMode::Loopback), stream);
            let target: Arc<dyn trames_shared::IoWake> = Arc::new(Wake(endpoint.clone()));
            let signal = trames_shared::IoSignal::new(1, Arc::downgrade(&target));
            let _observer = endpoint.ready.ready.subscribe(&signal);
            let q = query(2, b"example.org", 1);
            let bytes = if stream { dns::frame(&q).unwrap() } else { q };
            endpoint.send(&bytes).unwrap();
            assert!(signal.ready());
            assert!(endpoint.ready.mirror.get().is_none());
            signal.reset();
            endpoint.shutdown(0).unwrap();
            assert!(signal.ready());
        }
    }
    #[test]
    fn concurrent_datagram_admission_respects_the_receive_budget_and_releases_bytes() {
        fn shared<T: Send + Sync>() {}
        shared::<Service>();
        shared::<Endpoint>();
        let e = Endpoint::new(Service::new(NetworkMode::Loopback), false);
        e.set_capacity(12 * 8);
        let start = std::sync::Barrier::new(33);
        std::thread::scope(|scope| {
            let jobs: Vec<_> = (0..32)
                .map(|_| {
                    let (e, start) = (&e, &start);
                    scope.spawn(move || {
                        start.wait();
                        e.send(b"xx")
                    })
                })
                .collect();
            start.wait();
            let mut accepted = 0;
            for job in jobs {
                match job.join().unwrap() {
                    Ok(2) => accepted += 1,
                    Err(NetError(11)) => {}
                    result => panic!("{result:?}"),
                }
            }
            assert_eq!(accepted, 8);
        });
        assert_eq!(e.state.with(|s| s.pending), 0);
        assert_eq!(e.epoch(), 8u64);
        for _ in 0..8 {
            assert_eq!(e.recv(512, 0).unwrap().data[3] & 15, 1);
        }
        e.send(b"again").unwrap();
        assert_eq!(e.recv(512, 0).unwrap().data[3] & 15, 1);
        e.shutdown(1).unwrap();
        assert!(matches!(e.send(&vec![0; 4097]), Err(NetError(32))));
    }
    #[test]
    fn concurrent_stream_writers_and_reader_preserve_every_dns_frame_once() {
        let e = Endpoint::new(Service::new(NetworkMode::Loopback), true);
        let start = std::sync::Barrier::new(5);
        std::thread::scope(|scope| {
            for worker in 0..4 {
                let (e, start) = (&e, &start);
                scope.spawn(move || {
                    start.wait();
                    for index in 0..16 {
                        let q = query(worker * 16 + index, b"localhost", 65);
                        let frame = [&(q.len() as u16).to_be_bytes()[..], &q].concat();
                        assert_eq!(e.send(&frame), Ok(frame.len()));
                    }
                });
            }
            start.wait();
            let mut bytes = Vec::new();
            let mut ids = alloc::collections::BTreeSet::new();
            let deadline = Instant::now() + Duration::from_secs(5);
            while ids.len() < 64 {
                match e.recv(7, 0) {
                    Ok(r) => bytes.extend(r.data),
                    Err(NetError(11)) => std::thread::yield_now(),
                    Err(error) => panic!("{error:?}"),
                }
                while bytes.len() >= 2 {
                    let size = u16::from_be_bytes([bytes[0], bytes[1]]) as usize;
                    if bytes.len() < size + 2 {
                        break;
                    }
                    assert!(size >= 12);
                    let id = u16::from_be_bytes([bytes[2], bytes[3]]);
                    assert!(ids.insert(id), "duplicate DNS frame {id}");
                    assert_eq!(bytes[5] & 15, 0);
                    bytes.drain(..size + 2);
                }
                assert!(Instant::now() < deadline, "lost frame or lock cycle");
            }
            assert!(bytes.is_empty());
            assert_eq!(ids, (0..64).collect());
        });
        e.shutdown(1).unwrap();
        assert!(e.recv(512, 0).unwrap().data.is_empty());
        assert_eq!(e.epoch(), 65, "64 replies and the final EOF transition");
    }
    #[test]
    fn namespace_accepts_independent_queries_and_cancels_abandoned_tickets() {
        let queue = Arc::<dns::Queue>::default();
        let service = Arc::new(Service {
            mode: NetworkMode::Full,
            resolver: dns::Resolver::resident(queue.clone()),
        });
        let endpoints: Vec<_> = (0..64)
            .map(|id| {
                let e = Endpoint::new(service.clone(), false);
                let q = query(id, b"localhost", 1);
                assert_eq!(e.send(&q), Ok(q.len()));
                e
            })
            .collect();
        let in_flight = queue.pop().unwrap();
        assert_eq!(&in_flight.question().packet[..2], &0u16.to_be_bytes());
        drop(endpoints);
        assert!(queue.pop().is_none());
        in_flight.complete(dns::Response::Addresses(Vec::new(), 0));
    }
    #[test]
    fn dns_expiration_and_completion_retire_exactly_one_original_request() {
        let queue = Arc::<dns::Queue>::default();
        let service = Arc::new(Service {
            mode: NetworkMode::Full,
            resolver: dns::Resolver::resident(queue.clone()),
        });
        for stream in [false, true] {
            let e = Endpoint::new(service.clone(), stream);
            let waiter = standalone(&e);
            for id in 0..32u16 {
                let packet = query(id, b"localhost", 1);
                let bytes = if stream {
                    dns::frame(&packet).unwrap()
                } else {
                    packet
                };
                assert!(e.wait_deadline().is_none());
                assert_eq!(e.send(&bytes), Ok(bytes.len()));
                let at = e.wait_deadline().unwrap();
                assert_eq!(crate::test_wait::readable(&waiter, 0), 1);
                assert_eq!(e.poll(1), 0);
                let job = queue.pop().unwrap();
                let complete = || job.complete(dns::Response::Addresses(Vec::new(), 0));
                match id {
                    0 => {
                        e.expire(at);
                        complete();
                    }
                    1 => {
                        complete();
                        e.expire(at);
                    }
                    _ => {
                        let gate = std::sync::Barrier::new(2);
                        std::thread::scope(|workers| {
                            workers.spawn(|| {
                                gate.wait();
                                complete();
                            });
                            gate.wait();
                            e.expire(at);
                        });
                    }
                }
                assert!(e.wait_deadline().is_none());
                assert_eq!(e.state.with(|s| s.pending), 0);
                let peek = e.recv(512, MSG_PEEK).unwrap().data;
                let data = if stream { &peek[2..] } else { &peek[..] };
                assert_eq!(data[..2], id.to_be_bytes());
                match id {
                    0 => assert_eq!(data[3] & 15, 2),
                    1 => assert_eq!(data[3] & 15, 0),
                    _ => assert!(matches!(data[3] & 15, 0 | 2)),
                }
                if stream {
                    assert_eq!(e.recv(1, 0).unwrap().data, peek[..1]);
                    assert_eq!(e.recv(512, MSG_PEEK).unwrap().data, peek[1..]);
                    assert_eq!(e.recv(512, 0).unwrap().data, peek[1..]);
                } else {
                    assert_eq!(e.recv(512, 0).unwrap().data, peek);
                }
                assert!(matches!(e.recv(512, 0), Err(NetError(11))));
            }
        }
    }
    #[test]
    fn dns_receive_budget_tracks_resize_peek_and_out_of_order_completion() {
        let queue = Arc::<dns::Queue>::default();
        let service = Arc::new(Service {
            mode: NetworkMode::Full,
            resolver: dns::Resolver::resident(queue.clone()),
        });
        let e = Endpoint::with_capacity(service, false, 512);
        let q = query(9, b"localhost", 1);
        e.send(&q).unwrap();
        assert_eq!(e.send(&q), Err(NetError(11)));
        e.set_capacity(512 * 32);
        for id in 10..41 {
            e.send(&query(id, b"localhost", 1)).unwrap();
        }
        let mut jobs = Vec::new();
        while let Some(job) = queue.pop() {
            jobs.push(job);
        }
        assert_eq!(jobs.len(), 32);
        e.set_capacity(1);
        for job in jobs.into_iter().rev() {
            job.complete(dns::Response::Addresses(Vec::new(), 0));
        }
        for id in (9u16..41).rev() {
            assert_eq!(e.poll(4), 0);
            let peek = e.recv(512, MSG_PEEK).unwrap();
            assert_eq!(&peek.data[..2], &id.to_be_bytes());
            assert_eq!(e.recv(512, 0).unwrap().data, peek.data);
        }
        assert_eq!(e.poll(4), 4);
        assert_eq!(e.state.with(|s| s.buffered), 0);
    }
    #[test]
    fn stream_pipeline_survives_send_buffer_shrink_and_partial_read() {
        let e = Endpoint::with_capacity(Service::new(NetworkMode::Loopback), true, 1);
        let mut packet = query(7, b"localhost", 65);
        packet.resize(dns::MAX_MESSAGE, 0);
        let frame = dns::frame(&packet).unwrap();
        e.send(&frame).unwrap();
        e.set_send_capacity(2 * frame.len());
        let pair = [frame.as_slice(), frame.as_slice()].concat();
        assert_eq!(e.send(&pair), Ok(pair.len()));
        assert_eq!(e.poll(4), 0);
        e.set_send_capacity(1);
        assert_eq!(e.send(&frame), Err(NetError(11)));
        e.shutdown(1).unwrap();
        for _ in 0..3 {
            let len = e.stream_readable_bytes();
            assert!(len > 2);
            assert_eq!(e.recv(1, 0).unwrap().data.len(), 1);
            assert_eq!(e.stream_readable_bytes(), len - 1);
            assert_eq!(e.recv(len, 0).unwrap().data.len(), len - 1);
        }
        assert_eq!(e.stream_readable_bytes(), 0);
        assert!(e.recv(1, 0).unwrap().data.is_empty());
    }
    #[test]
    fn stream_backpressure_preserves_buffered_frames_until_replies_drain() {
        let queue = Arc::<dns::Queue>::default();
        let service = Arc::new(Service {
            mode: NetworkMode::Full,
            resolver: dns::Resolver::resident(queue.clone()),
        });
        let e = Endpoint::with_capacity(service, true, 1);
        for id in 0..2 {
            let frame = dns::frame(&query(id, b"localhost", 1)).unwrap();
            assert_eq!(e.send(&frame), Ok(frame.len()));
        }
        e.shutdown(1).unwrap();
        for id in 0u16..2 {
            let request = queue.pop().unwrap();
            assert!(queue.pop().is_none());
            assert_eq!(&request.question().packet[..2], &id.to_be_bytes());
            assert!(matches!(e.recv(512, 0), Err(NetError(11))));
            request.complete(dns::Response::Addresses(Vec::new(), 0));
            assert_eq!(&e.recv(512, 0).unwrap().data[2..4], &id.to_be_bytes());
        }
        assert!(e.recv(512, 0).unwrap().data.is_empty());
    }
    #[test]
    fn shared_resolver_dispatches_concurrent_endpoints() {
        let native = [localhost_rcode(1), localhost_rcode(28)];
        let service = Service::new(NetworkMode::Full);
        std::thread::scope(|scope| {
            for worker in 0..8u16 {
                let e = Endpoint::new(service.clone(), false);
                scope.spawn(move || {
                    for index in 0..8 {
                        let q = query(
                            worker * 8 + index,
                            b"localhost",
                            if worker % 2 == 0 { 1 } else { 28 },
                        );
                        assert_eq!(e.send(&q).unwrap(), q.len());
                        ready(&e);
                        let answer = e.recv(512, 0).unwrap().data;
                        assert_eq!(&answer[..2], &q[..2]);
                        assert_eq!(answer[3] & 15, native[(worker % 2) as usize]);
                    }
                });
            }
        });

        std::thread::spawn(move || drop(service)).join().unwrap();
    }
    fn query(id: u16, name: &[u8], kind: u16) -> Vec<u8> {
        let mut q = vec![0; 12];
        q[..2].copy_from_slice(&id.to_be_bytes());
        q[2] = 1;
        q[5] = 1;
        for label in name.split(|b| *b == b'.') {
            q.push(label.len() as u8);
            q.extend(label);
        }
        q.push(0);
        q.extend(kind.to_be_bytes());
        q.extend([0, 1]);
        q
    }
    fn ready(e: &Arc<Endpoint>) {
        let end = Instant::now() + Duration::from_secs(3);
        while e.poll(1) & 1 == 0 {
            assert!(Instant::now() < end, "host localhost resolver timed out");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    #[test]
    fn dns_only_udp_preserves_ids_datagrams_peek_and_truncation() {
        let native = [localhost_rcode(1), localhost_rcode(28)];
        let e = Endpoint::new(Service::new(NetworkMode::Full), false);
        for (id, kind) in [(0x1234, 1), (0x5678, 28)] {
            let q = query(id, b"localhost", kind);
            assert_eq!(e.send(&q).unwrap(), q.len());
        }
        for _ in 0..2 {
            ready(&e);
            let peek = e.recv(2, MSG_PEEK).unwrap();
            assert!(peek.truncated && peek.length > 12);
            let answer = e.recv(4096, 0).unwrap();
            assert_eq!(peek.data, answer.data[..2]);
            assert_eq!(answer.address, Some(ADDRESS));
            let id = u16::from_be_bytes(answer.data[..2].try_into().unwrap());
            let family = match id {
                0x1234 => 0,
                0x5678 => 1,
                _ => panic!("unexpected DNS id"),
            };
            assert_eq!(answer.data[3] & 15, native[family]);
        }
        assert!(matches!(e.recv(1, 0), Err(NetError(11))));
    }
    #[test]
    fn dns_stream_handles_maximum_body_and_discards_only_incomplete_eof_tail() {
        let e = Endpoint::new(Service::new(NetworkMode::Loopback), true);
        let mut q = query(17, b"localhost", 65);
        let question_len = q.len();
        q.resize(dns::MAX_MESSAGE, 0);
        let framed = dns::frame(&q).unwrap();
        assert_eq!(e.send(&framed[..2]), Ok(2));
        assert_eq!(e.poll(1), 0);
        assert_eq!(e.send(&framed[2..]), Ok(q.len()));
        assert_eq!(e.send(&[0, 23, 1]), Ok(3));
        e.shutdown(1).unwrap();
        let reply = e.recv(dns::MAX_FRAME, 0).unwrap().data;
        let packet = dns::stream_message(&reply).unwrap().unwrap();
        assert_eq!(&packet[12..], &q[12..question_len]);
        assert_eq!(packet[3] & 15, 0);
        assert!(e.recv(1, 0).unwrap().data.is_empty());
        let udp = Endpoint::new(e.service.clone(), false);
        assert_eq!(udp.send(&q[..65507]), Ok(65507));
        assert_eq!(udp.send(&q[..65508]), Err(NetError(90)));
    }
    #[test]
    fn dns_tcp_reassembles_split_frames_and_half_close_preserves_reply() {
        let e = Endpoint::new(Service::new(NetworkMode::Full), true);
        let q = query(17, b"localhost", 1);
        let size = (q.len() as u16).to_be_bytes();
        assert_eq!(e.send(&size[..1]).unwrap(), 1);
        assert_eq!(e.poll(1), 0);
        assert_eq!(e.send(&[&size[1..], &q[..3]].concat()).unwrap(), 4);
        assert_eq!(e.send(&q[3..]).unwrap(), q.len() - 3);
        e.shutdown(1).unwrap();
        ready(&e);
        let prefix = e.recv(2, 0).unwrap().data;
        let size = u16::from_be_bytes(prefix.try_into().unwrap()) as usize;
        let packet = e.recv(size, 0).unwrap().data;
        assert_eq!(packet.len(), size);
        assert_eq!(&packet[..2], &17u16.to_be_bytes());
        assert!(e.recv(16, 0).unwrap().data.is_empty());
        assert!(matches!(e.send(&q), Err(NetError(32))));
    }
    #[test]
    fn malformed_queries_and_backpressure_are_bounded_and_loopback_cannot_resolve_external() {
        let e = Endpoint::new(Service::new(NetworkMode::Loopback), false);
        let q = query(1, b"external.invalid", 1);
        e.send(&q).unwrap();
        assert_eq!(e.recv(512, 0).unwrap().data[3] & 15, 5);
        e.set_capacity(12 * 8);
        for _ in 0..8 {
            assert_eq!(e.send(b"xx").unwrap(), 2);
        }
        assert!(matches!(e.send(b"xx"), Err(NetError(11))));
        for _ in 0..8 {
            assert_eq!(e.recv(512, 0).unwrap().data[3] & 15, 1);
        }
        let tcp = Endpoint::new(e.service.clone(), true);
        assert_eq!(tcp.send(&[0, 11]).unwrap(), 2);
        assert_eq!(tcp.poll(1), 24);
        assert!(matches!(tcp.recv(32, 0), Err(NetError(71))));
    }
}
