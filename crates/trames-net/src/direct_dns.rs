// SPDX-License-Identifier: GPL-3.0-or-later
//! DNS-only endpoint for native networking. Ordinary traffic never enters an IP fabric.
use crate::{dns, NetError, NetworkMode, Received, MSG_PEEK};
use alloc::{collections::BTreeMap, collections::VecDeque, sync::Arc};
use core::{
    net::Ipv4Addr, net::SocketAddr, sync::atomic::AtomicU64, sync::atomic::Ordering::Relaxed,
    time::Duration,
};
use std::sync::Mutex;
use trames_shared::prelude::*;
use trames_shared::time::Instant;

pub(crate) const ADDRESS: SocketAddr =
    SocketAddr::new(core::net::IpAddr::V4(Ipv4Addr::new(127, 0, 0, 53)), 53);
pub(crate) const ROUTABLE_ADDRESS: SocketAddr =
    SocketAddr::new(core::net::IpAddr::V4(Ipv4Addr::new(169, 254, 0, 53)), 53);
pub(crate) fn system_address(address: SocketAddr) -> bool {
    address == ADDRESS || address == ROUTABLE_ADDRESS
}
const BUFFER: usize = dns::MAX_FRAME;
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
    fn submit(
        self: &Arc<Self>,
        endpoint: &Arc<Endpoint>,
        packet: &[u8],
        after: &mut Dispatch<'_>,
    ) -> Result<()> {
        // Reserve the original per-endpoint bound in the same transaction as
        // all other pending/reply changes. Parallel malformed/local requests
        // must not each pass an independent check and overflow the queue.
        let admission = endpoint.reserve()?;
        let question = match dns::parse(packet, endpoint.stream) {
            Ok(q) => q,
            Err(code) => {
                admission.reply(after, dns::answer(packet, &[], code, 512));
                return Ok(());
            }
        };
        // localhost must not leak to an upstream public resolver.
        if question.name == "localhost" && !matches!(question.kind, 1 | 28) {
            admission.reply(after, dns::answer(packet, &[], 0, 512));
            return Ok(());
        }
        if self.mode == NetworkMode::Loopback && question.name != "localhost" {
            admission.reply(after, dns::answer(packet, &[], 5, 512));
            return Ok(());
        }
        let target = Arc::downgrade(endpoint);
        // Only this endpoint serializes registration with an early result.
        // There is no namespace lock or scan of unrelated pending queries.
        let mut outstanding = endpoint.outstanding.lock().unwrap();
        if let Some((ticket, kick)) = self.resolver.query_notify(
            question,
            Box::new(move |token, response| {
                if let Some(e) = target.upgrade() {
                    e.deliver(token, response);
                }
            }),
        ) {
            outstanding.insert(
                ticket.id(),
                Pending {
                    ticket,
                    deadline: Instant::now() + Duration::from_secs(5),
                },
            );
            admission.queued();
            drop(outstanding);
            after.kicks.extend(kick);
        } else {
            drop(outstanding);
            admission.reply(after, dns::answer(packet, &[], 2, 512));
        }
        Ok(())
    }
}
#[derive(Default)]
struct Input {
    bytes: Vec<u8>,
    failed: bool,
}
#[derive(Default)]
struct State {
    replies: VecDeque<Vec<u8>>,
    capacity: usize,
    buffered: usize,
    pending: usize,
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
    // Only this stream's input/framing transaction spans submit. Completion
    // never takes input. Remove a ticket before publishing its reply and
    // release the outstanding guard before locking endpoint state.
    outstanding: Mutex<BTreeMap<u64, Pending>>,
    input: Mutex<Input>,
    state: Mutex<State>,
    epoch: AtomicU64,
    write_epoch: AtomicU64,
    ready: Arc<crate::LinkSignal>,
}
/// Both a local wake and the resident resolver kick may reenter the
/// endpoint. Declare this before the framing guard, so every early return
/// releases the guard before dispatching callbacks.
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
            self.endpoint.state.lock().unwrap().pending -= 1;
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
            outstanding: Mutex::default(),
            input: Mutex::default(),
            state: Mutex::new(State {
                capacity: capacity.max(1),
                ..State::default()
            }),
            epoch: AtomicU64::new(0),
            write_epoch: AtomicU64::new(0),
            ready: Arc::default(),
        })
    }
    pub fn set_capacity(&self, capacity: usize) {
        let mut s = self.state.lock().unwrap();
        let before = s.writable(self.stream);
        s.capacity = capacity.max(1);
        if !before && s.writable(self.stream) {
            self.write_epoch.fetch_add(1, Relaxed);
            drop(s);
            self.notify();
        }
    }
    pub fn next_datagram_len(&self) -> Option<usize> {
        let state = self.state.lock().unwrap();
        if state.read_closed {
            return None;
        }
        state.replies.front().map(Vec::len)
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
    fn reserve(&self) -> Result<Admission<'_>> {
        let mut s = self.state.lock().unwrap();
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
    fn deliver(&self, token: u64, response: dns::Response) {
        let pending = self.outstanding.lock().unwrap().remove(&token);
        if let Some(p) = pending {
            self.complete(response.answer(p.ticket.packet(), dns::reply_limit(self.stream)));
        }
    }
    fn complete(&self, packet: Vec<u8>) {
        self.enqueue(packet);
        self.notify();
    }
    fn enqueue(&self, mut packet: Vec<u8>) {
        let mut s = self.state.lock().unwrap();
        let blocked = !s.writable(self.stream);
        s.pending -= 1;
        if s.read_closed {
            self.write_epoch.fetch_add(1, Relaxed);
            return;
        }
        if self.stream {
            packet = dns::frame(&packet).expect("bounded DNS response");
        }
        s.buffered += packet.len();
        s.replies.push_back(packet);
        if blocked && s.writable(self.stream) {
            self.write_epoch.fetch_add(1, Relaxed);
        }
        self.epoch.fetch_add(1, Relaxed);
    }
    fn dispatch(&self) -> Dispatch<'_> {
        Dispatch {
            endpoint: self,
            changed: false,
            kicks: Vec::new(),
        }
    }
    fn pump(self: &Arc<Self>) {
        loop {
            let expired = {
                let mut outstanding = self.outstanding.lock().unwrap();
                if outstanding
                    .first_key_value()
                    .is_some_and(|(_, p)| p.deadline <= Instant::now())
                {
                    outstanding.pop_first()
                } else {
                    None
                }
            };
            let Some((_, p)) = expired else { break };
            self.complete(dns::answer(
                p.ticket.packet(),
                &[],
                2,
                dns::reply_limit(self.stream),
            ));
        }
        if !self.stream {
            return;
        }
        let mut after = self.dispatch();
        let mut input = self.input.lock().unwrap();
        loop {
            if input.failed {
                return;
            }
            let packet = match dns::stream_message(&input.bytes) {
                Ok(Some(packet)) => packet,
                Ok(None) => {
                    // A half-close cannot supply the missing suffix. Queued
                    // replies and complete blocked frames still drain first.
                    if !input.bytes.is_empty() && self.state.lock().unwrap().write_closed {
                        input.bytes.clear();
                    }
                    return;
                }
                Err(_) => {
                    input.failed = true;
                    input.bytes.clear();
                    self.epoch.fetch_add(1, Relaxed);
                    self.write_epoch.fetch_add(1, Relaxed);
                    after.changed = true;
                    return;
                }
            };
            let size = packet.len();
            if self.service.submit(self, packet, &mut after).is_err() {
                return;
            }
            let full = input.bytes.len() == BUFFER;
            input.bytes.drain(..size + 2);
            if full {
                self.write_epoch.fetch_add(1, Relaxed);
                after.changed = true;
            }
        }
    }
    pub fn send(self: &Arc<Self>, bytes: &[u8]) -> Result<usize> {
        self.pump();
        if !self.stream {
            if self.state.lock().unwrap().write_closed {
                return Err(NetError(32));
            }
            if bytes.len() > u16::MAX as usize - 20 - 8 {
                return Err(NetError(90));
            }
            self.service.submit(self, bytes, &mut self.dispatch())?;
            return Ok(bytes.len());
        }
        let mut input = self.input.lock().unwrap();
        let s = self.state.lock().unwrap();
        if s.write_closed {
            return Err(NetError(32));
        }
        if input.failed {
            return Err(NetError(71));
        }
        let size = bytes.len().min(BUFFER - input.bytes.len());
        if size == 0 && !bytes.is_empty() {
            return Err(NetError(11));
        }
        input.bytes.extend_from_slice(&bytes[..size]);
        drop(s);
        drop(input);
        self.pump();
        Ok(size)
    }
    pub fn recv(self: &Arc<Self>, count: usize, flags: u32) -> Result<Received> {
        self.pump();
        let input = self.stream.then(|| self.input.lock().unwrap());
        let mut s = self.state.lock().unwrap();
        self.drain_notification();
        if input.as_ref().is_some_and(|i| i.failed) {
            return Err(NetError(71));
        }
        let empty = || Received {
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
        if s.read_closed || self.stream && count == 0 {
            return Ok(empty());
        }
        let blocked = !s.writable(self.stream);
        let Some(front) = s.replies.front_mut() else {
            return if self.stream
                && s.write_closed
                && s.pending == 0
                && input.as_ref().is_none_or(|i| i.bytes.is_empty())
            {
                Ok(empty())
            } else {
                Err(NetError(11))
            };
        };
        let size = count.min(front.len());
        let length = if self.stream { size } else { front.len() };
        let data = front[..size].to_vec();
        let mut released = false;
        if flags & MSG_PEEK == 0 {
            if self.stream && size != front.len() {
                front.drain(..size);
                s.buffered -= size;
            } else {
                let removed = s.replies.pop_front().unwrap();
                s.buffered -= removed.len();
                released = true;
            }
        }
        let writable_changed = blocked && s.writable(self.stream);
        drop(s);
        drop(input);
        if released || writable_changed {
            if writable_changed {
                self.write_epoch.fetch_add(1, Relaxed);
                self.notify();
            }
            self.pump();
        }
        Ok(Received {
            stream_minimum: 0,
            packet_address: None,
            netlink_address: None,
            credentials: None,
            ip: Default::default(),
            packet_info: None,
            data,
            address: (!self.stream).then_some(ADDRESS),
            length,
            truncated: !self.stream && length > size,
        })
    }
    pub fn poll(self: &Arc<Self>, events: u16) -> u16 {
        self.pump();
        let input = self.stream.then(|| self.input.lock().unwrap());
        let s = self.state.lock().unwrap();
        self.drain_notification();
        if input.as_ref().is_some_and(|i| i.failed) {
            return 8 | 16;
        }
        let eof = s.read_closed
            || self.stream
                && s.write_closed
                && s.pending == 0
                && input.as_ref().is_none_or(|i| i.bytes.is_empty());
        let readable = !s.replies.is_empty() || eof;
        let writable = !s.write_closed
            && if self.stream {
                input.as_ref().unwrap().bytes.len() < BUFFER
            } else {
                s.writable(self.stream)
            };
        (if readable { events & 1 } else { 0 }) | (if writable { events & 4 } else { 0 })
    }
    pub fn shutdown(&self, how: u32) -> Result<()> {
        if how > 2 {
            return Err(NetError(22));
        }
        let mut s = self.state.lock().unwrap();
        if how != 1 {
            s.read_closed = true;
            s.replies.clear();
            s.buffered = 0;
        }
        if how != 0 {
            s.write_closed = true;
        }
        self.epoch.fetch_add(1, Relaxed);
        self.write_epoch.fetch_add(1, Relaxed);
        drop(s);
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
        if code == 0 {
            0
        } else if code == libc::EAI_NONAME {
            3
        } else {
            2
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
            assert!(!endpoint.state.lock().unwrap().replies.is_empty());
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
                assert!(self.0.input.try_lock().is_ok());
                assert!(self.0.state.try_lock().is_ok());
                assert!(self.0.outstanding.try_lock().is_ok());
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
        assert_eq!(e.state.lock().unwrap().pending, 0);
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
        assert_eq!(e.state.lock().unwrap().buffered, 0);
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
