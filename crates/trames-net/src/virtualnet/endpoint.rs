// SPDX-License-Identifier: GPL-3.0-or-later
//! Host end of a point-to-point Ethernet grant. One VM owns one private
//! fabric node. No guest fd, pointer or socket registry crosses the link.
use super::*;
use crate::ethernet::{Frame, Mac};
use core::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::net::TcpStream;
use trames_platform::fd::{AsFd, BorrowedFd};
use trames_shared::io::{self, Read, Write};

const ROUTER: Mac = [2, 0x54, 0x72, 0x61, 0, 1];
const FRAME: usize = packet::MTU + 14;

struct DeviceQueue {
    network: Network,
    // Only queue zero can receive a publication before Guest TX.
    started: AtomicBool,
    // This is a wait-set hint. Ring indices and fabric custody publish
    // the actual data. A refill always wakes the monitor separately.
    paused: AtomicBool,
}

impl DeviceQueue {
    fn start(&self) {
        if !self.started.load(Relaxed) {
            self.started.store(true, Relaxed);
        }
    }
}

enum Output {
    Peer(Frame),
    Udp {
        protocol: u16,
        bytes: Vec<u8>,
        size: u16,
    },
    Ip {
        protocol: u16,
        bytes: Vec<u8>,
        mss: u16,
    },
}

/// Native egress and DNS for an explicitly granted Ethernet device. Keep
/// this object private to the device owner. Dropping it finishes the original
/// namespace, including outstanding connects, native flows and DNS tickets.
pub struct EthernetGateway {
    network: Network,
    pair: u16,
    pairs: u16,
    queues: Arc<[DeviceQueue]>,
    pending: VecDeque<Output>,
    mac: Mac,
    serial: u32,
    private_gso: bool,
    private_udp: bool,
    // The hardware endpoint owns its actual IP stack. Peer frames
    // bypass the empty host interface, just like NAT replies.
    #[cfg(unix)]
    peers: Option<Box<wire::Wire>>,
}

impl EthernetGateway {
    pub fn new(id: u8, mode: NetworkMode) -> Result<Self> {
        if !matches!(mode, NetworkMode::Outbound | NetworkMode::Full) {
            return Err(NetError(13));
        }
        let fabric = Fabric::new()?;
        let network = fabric.environment(id, mode)?;
        fabric
            .0
            .borrow_mut()
            .nodes
            .get_mut(&network.0.key)
            .unwrap()
            .packet_endpoint = true;
        Ok(Self {
            network,
            pair: 0,
            pairs: 1,
            queues: Arc::default(),
            pending: VecDeque::new(),
            mac: [2, 0x54, 0x72, 0x61, 0, id],
            serial: 0,
            private_gso: false,
            private_udp: false,
            #[cfg(unix)]
            peers: None,
        })
    }

    /// Split a fresh private NIC grant, after host mappings and port
    /// publications, before the first guest instruction. The first
    /// result observes all queues with `wait_device` or `interest`. Use
    /// one unique data handle per RX/TX pair. Its fabric, TCP sockets,
    /// deadlines and native readiness can advance on a different CPU.
    /// Queue zero retains the publications, DNS and reassembly state.
    pub fn split_private(mut self, pairs: u16) -> Result<(Self, Vec<Self>)> {
        if !(1..=crate::virtio::MAX_PAIRS).contains(&pairs)
            || !self.queues.is_empty()
            || self.private_gso
            || self.private_udp
        {
            return Err(NetError(22));
        }
        #[cfg(unix)]
        if self.peers.is_some() {
            return Err(NetError(22));
        }
        let mappings = self.network.0.fabric.0.borrow().gateway.mappings.clone();
        self.pairs = pairs;
        let mut queues = Vec::with_capacity(usize::from(pairs));
        queues.push(self);
        for pair in 1..pairs {
            let first = &queues[0];
            let mut extra = Self::new(first.mac[5], first.network.0.mode)?;
            extra
                .network
                .0
                .fabric
                .0
                .borrow_mut()
                .gateway
                .mappings
                .clone_from(&mappings);
            extra.pair = pair;
            extra.pairs = pairs;
            queues.push(extra);
        }
        let group: Arc<[_]> = queues
            .iter()
            .map(|owner| DeviceQueue {
                network: owner.network.clone(),
                started: AtomicBool::new(owner.pair == 0),
                paused: AtomicBool::new(false),
            })
            .collect();
        for owner in &mut queues {
            owner.queues = group.clone();
        }
        let first = &queues[0];
        let observer = Self {
            network: first.network.clone(),
            queues: group,
            pending: VecDeque::new(),
            pair: 0,
            pairs,
            mac: first.mac,
            serial: 0,
            private_gso: false,
            private_udp: false,
            #[cfg(unix)]
            peers: None,
        };
        Ok((observer, queues))
    }

    /// Enable the private device only after it acknowledged the offer.
    /// Never use this mode on the standalone framed Ethernet stream.
    pub fn enable_private_tcp_gso(&mut self) {
        self.network
            .0
            .fabric
            .0
            .borrow_mut()
            .gateway
            .node
            .port
            .offload = Some(gso::Device::Gateway(self.mac[5]));
        self.private_gso = true;
    }

    /// Configure every private owner at boot, before its first descriptor.
    /// The driver confirmed support with the UDP boot image capability.
    pub fn enable_private_udp_gso(&mut self) {
        self.private_udp = true;
    }

    /// Dispatch explicit private tags on a monitor-owned immutable snapshot.
    /// Invalid device metadata returns false. Frame and routing policy
    /// failures are packet drops, just as on ordinary Ethernet ingress.
    pub fn ingress_snapshot(&mut self, frame: &[u8], header: &[u8]) -> bool {
        if header.get(1) != Some(&crate::virtio::udp::USO) {
            return self.ingress_tcp_snapshot(frame, header);
        }
        if Frame::check_link(frame, false).is_err() {
            return true;
        }
        if !self.private_udp {
            return false;
        }
        let (eth, ip) = frame.split_first_chunk::<14>().unwrap();
        let Some((group, size)) = crate::virtio::udp::parse(eth, ip, header) else {
            return false;
        };
        let mut inner = self.network.0.fabric.0.borrow_mut();
        let protocol = u16::from_be_bytes([eth[12], eth[13]]);
        if eth[6..12] != self.mac
            || eth[..6] != ROUTER
            || !self.accept_ip(&mut inner, self.network.0.key, protocol, ip, size)
        {
            inner.stats.dropped += group.payloads().len() as u64;
        }
        true
    }

    /// Accept only an explicitly tagged aggregate. An invalid virtio
    /// header is a device error. Normal IP rejection remains a packet drop.
    pub fn ingress_tcp_batch(&mut self, frame: &Frame, header: &[u8]) -> bool {
        self.tagged_tcp(&frame.0, header)
    }

    /// Same checks as `ingress_tcp_batch` on a monitor-owned, immutable
    /// snapshot. The monitor must copy the complete guest descriptor
    /// before calling. No bytes are retained by reference. As for ordinary
    /// monitor input, discard a bad Ethernet frame before interpreting
    /// device metadata. Only a device error returns `false`.
    pub fn ingress_tcp_snapshot(&mut self, frame: &[u8], header: &[u8]) -> bool {
        if Frame::check_link(frame, false).is_err() {
            return true;
        }
        self.tagged_tcp(frame, header)
    }

    fn tagged_tcp(&mut self, frame: &[u8], header: &[u8]) -> bool {
        let Some((eth, ip)) = frame.split_first_chunk::<14>() else {
            return false;
        };
        let Some(batch) = crate::virtio::TcpBatch::parse(ip) else {
            return false;
        };
        if !self.private_gso
            || eth[12..] != batch.protocol.to_be_bytes()
            || batch.header() != header
        {
            return false;
        }
        let key = self.network.0.key;
        let mut inner = self.network.0.fabric.0.borrow_mut();
        if eth[6..12] != self.mac
            || eth[..6] != ROUTER
            || !self.accept_ip(&mut inner, key, batch.protocol, ip, batch.mss)
        {
            inner.stats.dropped += 1;
        }
        true
    }

    /// Connect this virtual NIC to an explicitly granted Trames segment.
    /// The endpoint keeps its existing router, publication and egress policy.
    #[cfg(unix)]
    pub fn attach_named(&mut self, directory: &std::path::Path, name: Option<&str>) -> Result<()> {
        if self.peers.is_some() || !self.queues.is_empty() {
            return Err(NetError(16));
        }
        let mut inner = self.network.0.fabric.0.borrow_mut();
        self.peers = Some(inner.open_wire(directory, self.mac[5], name)?);
        Ok(())
    }

    /// Give this private fabric an explicit host loopback alias. Direct
    /// loopback destinations in frames remain invalid in every mode.
    pub fn host_services(&mut self) -> Result<()> {
        if !self.queues.is_empty() {
            return Err(NetError(22));
        }
        if self.network.0.mode != NetworkMode::Full {
            return Err(NetError(13));
        }
        let fabric = &self.network.0.fabric;
        fabric.map_host_ip(HOST_V4, Ipv4Addr::LOCALHOST.into())?;
        fabric.map_host_ip(HOST_V6, Ipv6Addr::LOCALHOST.into())
    }
    pub fn info(&self) -> NetworkInfo {
        self.network.info()
    }
    pub fn stats(&self) -> NetworkStats {
        self.network.0.fabric.stats()
    }
    /// Only the host can request an inbound mapping, to this endpoint.
    pub fn publish(&mut self, host: SocketAddr, guest_port: u16, kind: u32) -> Result<SocketAddr> {
        if self.pair != 0 {
            return Err(NetError(22));
        }
        if self.network.0.mode != NetworkMode::Full {
            return Err(NetError(13));
        }
        if guest_port == 0 {
            return Err(NetError(22));
        }
        let ip = if host.is_ipv4() {
            self.info().ipv4.into()
        } else {
            self.info().ipv6.into()
        };
        self.network
            .0
            .fabric
            .publish_bound(host, SocketAddr::new(ip, guest_port), kind)
    }
    pub fn unpublish(&mut self, host: SocketAddr, kind: u32) -> Result<()> {
        if self.pair != 0 {
            return Err(NetError(22));
        }
        self.network.0.fabric.unpublish(host, kind)
    }

    /// Accept a complete device frame. Keep immediate ARP and neighbor
    /// replies in order behind any outstanding RX completion. One turn
    /// can supply at most 256 descriptors on the legacy ring.
    pub fn ingress_device(&mut self, frame: &Frame) {
        if let Some(reply) = self.ingress(frame) {
            if self.pending.len() < 256 {
                self.pending.push_back(Output::Peer(reply));
            } else {
                self.network.0.fabric.0.borrow_mut().stats.dropped += 1;
            }
        }
    }

    /// Accept one frame and return a local ARP/NDP answer if needed.
    /// Native send and receive progress is batched by poll().
    pub fn ingress(&mut self, frame: &Frame) -> Option<Frame> {
        let key = self.network.0.key;
        let mut inner = self.network.0.fabric.0.borrow_mut();
        if !(14..=FRAME).contains(&frame.0.len())
            || frame.source() != self.mac
            || frame.outer_protocol() == 0x8100
            || self.pair != 0 && !matches!(frame.outer_protocol(), 0x0800 | 0x86dd)
        {
            inner.stats.dropped += 1;
            return None;
        }
        if let Some(reply) = (self.pair == 0)
            .then(|| crate::netdev::ethernet_gateway(frame, ROUTER, v4(1), v6(1)))
            .flatten()
        {
            return Some(reply);
        }
        #[cfg(unix)]
        if let Some(peers) = self
            .peers
            .as_mut()
            .filter(|_| frame.destination() != ROUTER)
        {
            let dest = frame.destination();
            if frame.multicast() {
                inner.stats.dropped += peers.send(None, frame.clone()) as u64;
            } else if dest[..5] == ROUTER[..5] && (2..=254).contains(&dest[5]) && dest != self.mac {
                inner.stats.dropped += peers.send(Some(dest[5]), frame.clone()) as u64;
            } else {
                inner.stats.dropped += 1;
            }
            return None;
        }
        if frame.destination() != ROUTER
            || !self.accept_ip(&mut inner, key, frame.protocol(), frame.payload(), 0)
        {
            inner.stats.dropped += 1;
        }
        None
    }

    fn accept_ip(
        &self,
        inner: &mut Inner,
        key: u64,
        protocol: u16,
        data: &[u8],
        size: u16,
    ) -> bool {
        let Some(h) = packet::header(data) else {
            return false;
        };
        // Derive ownership from the original wire tuple before any
        // address translation or creation of a native socket.
        let expected = crate::virtio::route(self.pairs, &h, self.private_udp).0;
        if self.pair != expected {
            return false;
        }
        let src = h.tuple.source.ip();
        let dst = h.tuple.destination.ip();
        let info = self.info();
        if !match protocol {
            0x0800 => src == IpAddr::V4(info.ipv4),
            0x86dd => src == IpAddr::V6(info.ipv6),
            _ => false,
        } {
            return false;
        }
        // A frame cannot name a host loopback service, another fabric
        // node, or an IPv4 destination hidden inside a mapped IPv6 address.
        if !gateway_ip(dst)
            && (private_ip(dst)
                || dst.is_loopback()
                || matches!(dst, IpAddr::V6(v) if v.to_ipv4_mapped().is_some() || v.is_unicast_link_local())
                || matches!(dst, IpAddr::V4(v) if v.is_link_local())
                || self
                    .network
                    .0
                    .mode
                    .destination(h.tuple.destination)
                    .is_err())
        {
            return false;
        }
        if let Some(device) = self.queues.get(usize::from(self.pair)) {
            device.start();
        }
        // A validated batch has no IP fragments. Retain the explicit
        // descriptor tag, never promote an ordinary reassembled datagram.
        if size != 0 {
            let now = inner.now();
            return inner.gateway.ingress_record(
                key,
                alloc::borrow::Cow::Borrowed(data),
                &h,
                &inner.nodes,
                now,
                size,
            );
        }
        let input = &mut inner.nodes.get_mut(&key).unwrap().gateway_rx;
        if !input.receive_packet(data.to_vec()) {
            return false;
        }
        let Some((ip, _)) = input.rx.pop_front() else {
            return true;
        };
        let Some(header) = packet::header(&ip) else {
            return false;
        };
        if h.fragmented {
            let owner = crate::virtio::route(self.pairs, &header, self.private_udp).0;
            if owner != 0 {
                // The only cross-queue handoff is from queue zero to
                // the completed datagram's owner. Never take the reverse
                // lock order or admit partial fragments on a data queue.
                let queue = &self.queues[usize::from(owner)];
                queue.start();
                let target = &queue.network;
                let mut state = target.0.fabric.0.borrow_mut();
                let now = state.now();
                let state = &mut *state;
                return state
                    .gateway
                    .ingress(target.0.key, ip, &header, &state.nodes, now);
            }
        }
        let now = inner.now();
        inner.gateway.ingress(key, ip, &header, &inner.nodes, now)
    }

    /// Advance the existing gateway and return complete Ethernet frames.
    /// Application callbacks run outside the fabric transaction.
    pub fn poll(&mut self) -> Vec<Frame> {
        let destination = self.mac;
        let mut out = Vec::new();
        self.drain_output(|packet| match packet {
            Output::Peer(frame) => out.push(frame),
            Output::Ip {
                protocol, bytes, ..
            } => out.push(Frame::build(ROUTER, destination, protocol, &bytes)),
            Output::Udp {
                protocol,
                bytes,
                size,
            } => {
                if let Ok(run) = trames_tcpip_core::device::UdpSegments::parse(&bytes, size) {
                    out.extend(
                        run.packets()
                            .map(|p| Frame::build(ROUTER, destination, protocol, &p)),
                    );
                }
            }
        });
        out
    }

    /// Deliver the Ethernet header, payload and optional private virtio
    /// header separately. A monitor can copy directly into a posted slot.
    /// Ordering, grants and fragmentation match `poll`.
    pub fn poll_slices(&mut self, mut receive: impl FnMut(&[u8; 14], &[u8], Option<[u8; 10]>)) {
        self.poll_device(|eth, body, header| {
            receive(eth, body, header);
            true
        });
    }

    /// Drain the offered prefix in order. Returning false means the
    /// monitor armed a refill doorbell and could not consume this record.
    /// Retain at most one bounded fabric turn and stop watching this
    /// queue's native sockets until RX space returns. No packet is copied
    /// into a second buffer while waiting for descriptors.
    pub fn poll_device(
        &mut self,
        mut receive: impl FnMut(&[u8; 14], &[u8], Option<[u8; 10]>) -> bool,
    ) {
        let device = self.queues.get(usize::from(self.pair));
        if device.is_some_and(|q| !q.started.load(Relaxed)) {
            return;
        }
        let destination = self.mac;
        let mut deliver = |packet: &Output| match packet {
            Output::Peer(frame) => {
                let (eth, payload) = frame.0.split_first_chunk::<14>().unwrap();
                receive(eth, payload, None)
            }
            Output::Udp {
                protocol,
                bytes,
                size,
            } => receive(
                &crate::ethernet::header(ROUTER, destination, *protocol),
                bytes,
                Some(crate::virtio::udp::header(*protocol, *size)),
            ),
            Output::Ip {
                protocol,
                bytes,
                mss,
            } => {
                let header = if *mss == 0 {
                    None
                } else {
                    let Some(batch) =
                        crate::virtio::TcpBatch::parse(bytes).filter(|b| b.mss == *mss)
                    else {
                        return true;
                    };
                    Some(batch.header())
                };
                receive(
                    &crate::ethernet::header(ROUTER, destination, *protocol),
                    bytes,
                    header,
                )
            }
        };
        while let Some(front) = self.pending.front() {
            if !deliver(front) {
                if let Some(queue) = device {
                    queue.paused.store(true, Relaxed);
                }
                return;
            }
            self.pending.pop_front();
        }
        let mut pending = core::mem::take(&mut self.pending);
        self.drain_output(|packet| {
            if !pending.is_empty() || !deliver(&packet) {
                pending.push_back(packet);
            }
        });
        self.pending = pending;
        if let Some(queue) = self.queues.get(usize::from(self.pair)) {
            queue.paused.store(!self.pending.is_empty(), Relaxed);
        }
    }

    fn active_networks(&self) -> impl Iterator<Item = &Network> {
        self.queues
            .is_empty()
            .then_some(&self.network)
            .into_iter()
            .chain(
                self.queues
                    .iter()
                    .filter(|q| q.started.load(Relaxed) && !q.paused.load(Relaxed))
                    .map(|q| &q.network),
            )
    }

    fn drain_output(&mut self, mut emit: impl FnMut(Output)) {
        // The caller may switch from posted RX slots to full frames.
        // poll_device already delivered this prefix when it gets here.
        if !self.pending.is_empty() {
            self.pending.drain(..).for_each(&mut emit);
            if let Some(queue) = self.queues.get(usize::from(self.pair)) {
                queue.paused.store(false, Relaxed);
            }
        }
        #[cfg(unix)]
        let mut peers_out = Vec::new();
        #[cfg(unix)]
        if let Some(peers) = &mut self.peers {
            // Acknowledge the nested poller before rearming individual
            // interests. Each turn is bounded even on a busy segment.
            peers.wait.drain();
            let mut frames = Vec::new();
            peers.receive_into(64, &mut frames);
            let mut dropped = peers.flush();
            for (id, frame) in frames {
                if (14..=FRAME).contains(&frame.0.len())
                    && frame.source() == [2, 0x54, 0x72, 0x61, 0, id]
                    && frame.outer_protocol() != 0x8100
                    && (frame.multicast() || frame.destination() == self.mac)
                {
                    peers_out.push(frame);
                } else {
                    dropped += 1;
                }
            }
            if dropped > 0 {
                self.network.0.fabric.0.borrow_mut().stats.dropped += dropped as u64;
            }
        }
        let mut packets = {
            let mut inner = self.network.0.fabric.0.borrow_mut();
            inner.tick();
            let node = inner.nodes.get_mut(&self.network.0.key).unwrap();
            core::mem::take(&mut node.port.rx)
        };
        #[cfg(unix)]
        for frame in peers_out {
            emit(Output::Peer(frame));
        }
        while let Some((ip, meta)) = packets.pop_front() {
            let protocol = if ip[0] >> 4 == 4 { 0x0800 } else { 0x86dd };
            if meta.tcp_segment_size != 0 && self.private_gso {
                emit(Output::Ip {
                    protocol,
                    bytes: ip,
                    mss: meta.tcp_segment_size,
                });
                continue;
            }
            if self.private_udp && ip.len() <= packet::MTU {
                if let Some((bytes, size, count)) = coalesce_reply(&ip, meta, &mut packets) {
                    self.serial = self.serial.wrapping_add(count as u32);
                    emit(Output::Udp {
                        protocol,
                        bytes,
                        size,
                    });
                    continue;
                }
            }
            self.serial = self.serial.wrapping_add(1);
            if ip.len() <= packet::MTU {
                emit(Output::Ip {
                    protocol,
                    bytes: ip,
                    mss: 0,
                });
            } else if let Some(parts) = packet::fragment_link(ip, packet::MTU, self.serial) {
                for part in parts {
                    emit(Output::Ip {
                        protocol,
                        bytes: part,
                        mss: 0,
                    });
                }
            }
        }
    }

    /// After joining the vCPUs, finish accepted writes on streams with
    /// a Guest FIN. All pairs share one time budget. Returns the number
    /// of buffered bytes still blocked at the deadline or on wait failure.
    pub fn finish_device(&self, budget: Duration) -> usize {
        let until = Instant::now().checked_add(budget);
        let mut blocked = Vec::new();
        loop {
            blocked.clear();
            let mut remaining = 0usize;
            for q in self.queues.iter().filter(|q| q.started.load(Relaxed)) {
                let mut inner = q.network.0.fabric.0.borrow_mut();
                remaining = remaining.saturating_add(inner.gateway.drain_writes(&mut blocked));
            }
            if blocked.is_empty() {
                return 0;
            }
            let Some(left) = until.and_then(|end| end.checked_duration_since(Instant::now()))
            else {
                return remaining;
            };
            if left < Duration::from_millis(1)
                || native::wait_with_fds(&blocked, &[], left).is_err()
            {
                return remaining;
            }
        }
    }

    /// Register the gateway alongside other devices on the owner's wait.
    /// The owner services every queue after a wake, including timer expiry.
    pub fn interest(&self, wait: &mut trames_shared::HostWait) -> io::Result<()> {
        #[cfg(unix)]
        if let Some(peers) = &self.peers {
            wait.watch(peers.wait.as_fd(), false)?;
            if peers.runnable() {
                wait.wake().notify();
            }
        }
        for network in self.active_networks() {
            let mut inner = network.0.fabric.0.borrow_mut();
            if let Some(delay) = Fabric::protocol_delay(&mut inner) {
                if let Some(at) = Instant::now().checked_add(delay) {
                    wait.until(at);
                }
            }
            if let Some((signal, expiry)) = inner.gateway.dns_wait() {
                wait.until(expiry);
                wait.watch(signal.receiver()?.as_fd(), false)?;
            }
            for (socket, events) in inner.gateway.waiters() {
                socket.gateway_interest(wait, events)?;
            }
        }
        Ok(())
    }

    /// Wait on the device, native flows, resolver and protocol timers in
    /// a single OS wait. No periodic traffic or guest-side host wait.
    /// Returns true on shutdown descriptor readiness or hangup.
    pub fn wait(
        &self,
        link: BorrowedFd<'_>,
        writing: bool,
        shutdown: Option<BorrowedFd<'_>>,
    ) -> io::Result<bool> {
        self.wait_for(Some((link, writing)), &[], shutdown)
    }

    /// The monitor owns the Ethernet queues. Its doorbell, CPU exit and
    /// optional console share one native wait with DNS and network flows.
    pub fn wait_device(
        &self,
        events: &[BorrowedFd<'_>],
        shutdown: Option<BorrowedFd<'_>>,
    ) -> io::Result<bool> {
        self.wait_for(None, events, shutdown)
    }

    fn wait_for(
        &self,
        link: Option<(BorrowedFd<'_>, bool)>,
        events: &[BorrowedFd<'_>],
        shutdown: Option<BorrowedFd<'_>>,
    ) -> io::Result<bool> {
        let mut native = Vec::new();
        let mut dns = None;
        let mut timeout = Duration::MAX;
        // Only the primary receives DNS. Snapshot every runnable owner
        // before entering the combined OS wait without any fabric borrows.
        for network in self.active_networks() {
            let mut inner = network.0.fabric.0.borrow_mut();
            if let Some(delay) = Fabric::protocol_delay(&mut inner) {
                timeout = timeout.min(delay);
            }
            dns = dns.or_else(|| inner.gateway.dns_wait());
            native.extend(inner.gateway.waiters());
        }
        let mut extra = events.to_vec();
        #[cfg(unix)]
        if let Some(peers) = &self.peers {
            extra.push(peers.wait.as_fd());
            if peers.runnable() {
                timeout = Duration::ZERO;
            }
        }
        if let Some((signal, expiry)) = &dns {
            timeout = timeout.min(expiry.saturating_duration_since(Instant::now()));
            extra.push(signal.receiver()?.as_fd());
        }
        // poll(2) uses a signed millisecond timeout. Round sub-ms waits up.
        let millis = timeout.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128);
        native::wait_with_link(
            &native,
            &extra,
            link,
            shutdown,
            Duration::from_millis(millis as u64),
        )
        .map_err(io::Error::other)
    }

    /// Serve a host-supplied connected stream using QEMU Ethernet framing.
    /// The caller owns peer authentication. This consumes the grant so that
    /// connection teardown cannot leak a flow into a subsequent session.
    pub fn serve(mut self, mut stream: TcpStream) -> io::Result<NetworkStats> {
        stream.set_nonblocking(true)?;
        stream.set_nodelay(true)?;
        let mut input = Vec::new();
        let mut output = Vec::new();
        let mut sent = 0;
        let mut buf = vec![0; 65536];
        loop {
            match stream.read(&mut buf) {
                Ok(0) if input.is_empty() => return Ok(self.stats()),
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => input.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
            let mut used = 0;
            let mut replies = Vec::new();
            while input.len() - used >= 4 {
                let len = u32::from_be_bytes(input[used..used + 4].try_into().unwrap()) as usize;
                if !(14..=FRAME).contains(&len) {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                let end = used + 4 + len;
                if end > input.len() {
                    break;
                }
                if let Ok(frame) = Frame::new(&input[used + 4..end]) {
                    if let Some(reply) = self.ingress(&frame) {
                        replies.push(reply);
                    }
                }
                used = end;
            }
            input.drain(..used);
            replies.extend(self.poll());
            // One in-flight output batch. A blocked device must not prevent
            // reading its traffic or grow a second, unbounded packet queue.
            if sent != output.len() {
                flush(&mut stream, &output, &mut sent)?;
            }
            if sent == output.len() {
                output.clear();
                sent = 0;
                for frame in replies {
                    output.extend_from_slice(&(frame.0.len() as u32).to_be_bytes());
                    output.extend_from_slice(&frame.0);
                }
            } else if !replies.is_empty() {
                self.network.0.fabric.0.borrow_mut().stats.dropped += replies.len() as u64;
            }
            flush(&mut stream, &output, &mut sent)?;
            self.wait(stream.as_fd(), sent < output.len(), None)?;
        }
    }
}

fn flush(stream: &mut TcpStream, output: &[u8], sent: &mut usize) -> io::Result<()> {
    while *sent < output.len() {
        match stream.write(&output[*sent..]) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => *sent += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
mod tap;
// Replies have already traversed the gateway. Only merge adjacent,
// ordinary packets in this turn. A metadata change, fragment or oversized
// datagram keeps its original position and normal delivery semantics.
fn coalesce_reply(
    first: &[u8],
    meta: trames_tcpip_core::device::PacketMeta,
    packets: &mut VecDeque<trames_tcpip_core::device::Packet>,
) -> Option<(Vec<u8>, u16, usize)> {
    use trames_tcpip_core::device::UdpBurst;
    let (second, next) = packets.front()?;
    if meta != *next
        || meta.udp_segment_size != 0
        || meta.omit_udp_checksum
        || second.len() > packet::MTU
        || !crate::virtio::route(1, &packet::header(first)?, true).1
    {
        return None;
    }
    let mut burst = UdpBurst::from_pair(first, second, crate::virtio::GSO_IP)?;
    packets.pop_front();
    while let Some((bytes, tag)) = packets.front() {
        if meta != *tag || bytes.len() > packet::MTU || !burst.try_push(bytes) {
            break;
        }
        packets.pop_front();
    }
    let count = burst.segments();
    let (bytes, size) = burst.finish();
    Some((bytes, size, count))
}

#[cfg(test)]
mod tests;
