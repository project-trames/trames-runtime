// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use alloc::borrow::Cow;
use trames_tcpip_core::{device::PacketMeta, iface::TcpIngress};
#[path = "icmp_gateway.rs"]
mod icmp_gateway;
use trames_shared::collections::{HashMap, HashSet};
use trames_tcpip_core::wire::{
    ip::IpHeader,
    transport::{self, Tcp, ACK, RST, SYN},
};
const UDP_IDLE: Duration = Duration::from_secs(60);
const GATEWAY_BUFFER: usize = 256 * 1024;
// A first short reply should not initialize a quarter MiB on every
// connection. Grow the per-flow read offer after full native reads.
const INITIAL_READ: usize = 16 * 1024;
const TCP_IDLE_TRIM: Duration = Duration::from_secs(30);
fn gateway_tcp_socket(#[cfg(test)] buffer: usize) -> tcp::Socket {
    #[cfg(not(test))]
    let buffer = GATEWAY_BUFFER;
    tcp_socket_with_buffers(buffer, buffer)
}
#[cfg(test)]
#[path = "gateway_capacity_tests.rs"]
mod capacity_tests;
#[cfg(test)]
#[path = "gateway_loopback.rs"]
mod loopback;
#[cfg(test)]
#[path = "gateway_wan_benchmark.rs"]
mod wan_benchmark;
fn set_tcp_class(socket: &native::Socket, class: u8) -> Result<()> {
    let (level, name) = if socket.get_option(1, 39)? == 2 {
        (0, 1)
    } else {
        (41, 67)
    };
    socket.set_option(level, name, class.into())
}
pub(super) struct TcpFlow {
    node: u64,
    tuple: Tuple,
    native: Arc<native::Socket>,
    traffic_class: u8,
    handle: Option<SocketHandle>,
    syn: Option<Vec<u8>>,
    owner: Weak<SocketMeta>,
    ready: u16,
    #[cfg(test)]
    io_attempts: usize,
    native_eof: bool,
    write_shutdown: bool,
    read_size: usize,
    last: Instant,
}

impl TcpFlow {
    #[cfg(not(target_os = "none"))]
    pub(super) fn native(&self) -> Arc<native::Socket> {
        self.native.clone()
    }

    pub(super) fn interests(&self, t: &tcp::Socket) -> u16 {
        (if !self.native_eof && t.may_send() && t.send_queue() < t.send_capacity() {
            1
        } else {
            0
        }) | if t.can_recv() { 4 } else { 0 }
    }

    // The whole flow, including the only reader of this socket, travels
    // with the two transports during a private data turn.
    pub(super) fn service_one(&mut self, t: &mut tcp::Socket) {
        let events = self.interests(t);
        if events != 0 {
            self.ready = native::ready_many(&[(&self.native, events)])[0];
            // EOF, urgent data and abort all make the pair ineligible.
            // Normal polling then owns FIN/RST and flow removal.
            self.relay(t);
        }
    }

    // The ordinary gateway and a single connection use identical urgent
    // data, short write, error and half-close handling.
    fn relay(&mut self, t: &mut tcp::Socket) -> bool {
        if t.can_recv() && self.ready & (4 | 8 | 16 | 32) != 0 {
            let mark = t.urgent_offset();
            let limit = match mark {
                Some(0) => 1,
                Some(n) => n,
                None => GATEWAY_BUFFER,
            };
            // The native stream already handles short writes. Offer the
            // first contiguous run and keep any wrapped suffix in place
            // for the next writable turn, including across an urgent mark.
            let (data, _) = t.peek_slices(GATEWAY_BUFFER.min(limit));
            #[cfg(test)]
            {
                self.io_attempts += 1;
            }
            match self
                .native
                .send(data, if mark == Some(0) { MSG_OOB } else { 0 }, None)
            {
                Ok(n) => {
                    let _ = t.discard_received(n);
                    self.last = Instant::now();
                }
                Err(NetError(11)) => self.ready &= !4,
                Err(_) => {
                    t.abort();
                    return false;
                }
            }
        }
        if !t.may_recv() && !self.write_shutdown {
            let _ = self.native.shutdown(1);
            self.write_shutdown = true;
        }
        let room = t.send_capacity() - t.send_queue();
        if !self.native_eof && t.may_send() && room > 0 && self.ready & (1 | 8 | 16 | 32) != 0 {
            // The native endpoint reads urgent bytes inline. A normal read
            // before a pending mark stops at it; relay the marked byte alone.
            // This flow is the only reader. Consume POLLIN exactly once:
            // reusing it in a later packet round could sample SIOCATMARK
            // on an empty buffer, then receive a fresh urgent byte inline.
            // The next fabric turn samples the remaining data or EOF.
            self.ready &= !1;
            let at_mark = match self.native.at_mark() {
                Ok(mark) => mark,
                #[cfg(windows)]
                Err(NetError(95)) => {
                    // The native provider cannot expose a reliable urgent
                    // position. Abort rather than mark or omit normal bytes.
                    t.abort();
                    return false;
                }
                Err(_) => false,
            };
            let count = if at_mark { 1 } else { room.min(self.read_size) };
            #[cfg(test)]
            {
                self.io_attempts += 1;
            }
            // The reservation is invisible to TCP on a would-block
            // return, EOF, or rejected host input. Do not advance the
            // send sequence until an ordinary protocol turn.
            let received = t
                .send_with(count, |out| {
                    let result = self.native.receive_gateway(out);
                    (
                        result.as_ref().copied().unwrap_or(0),
                        result.map(|n| (n, out.len())),
                    )
                })
                .unwrap_or(Err(NetError(11)));
            match received {
                Ok((0, _)) => {
                    self.native_eof = true;
                    t.close();
                }
                Ok((n, offered)) => {
                    if at_mark {
                        t.mark_last_sent_urgent();
                    } else if offered == self.read_size {
                        // A window or ring boundary can shorten the offer
                        // independently of how much the host had to send.
                        if n == offered {
                            self.read_size = (self.read_size * 2).min(GATEWAY_BUFFER);
                        } else if n < offered / 4 {
                            self.read_size = (self.read_size / 2).max(INITIAL_READ);
                        }
                    }
                    self.last = Instant::now();
                }
                Err(NetError(11)) => {}
                Err(_) => {
                    t.abort();
                    return false;
                }
            }
        }
        true
    }
}

struct UdpFlow {
    node: u64,
    tuple: Tuple,
    native: Arc<native::Socket>,
    owner: Weak<SocketMeta>,
    pending: Option<Vec<u8>>,
    ready: u16,
    #[cfg(test)]
    io_attempts: usize,
    last: Instant,
}
struct DnsTcp {
    node: u64,
    tuple: Tuple,
    handle: SocketHandle,
    input: Vec<u8>,
    output: Vec<u8>,
    token: Option<u64>,
    last: Instant,
}
#[derive(Clone)]
enum ReplyTo {
    Udp {
        node: u64,
        handle: SocketHandle,
        peer: SocketAddr,
    },
    Tcp {
        handle: SocketHandle,
    },
}
struct PendingDns {
    ticket: dns::Ticket,
    _answer: Arc<dns::Answer>,
    to: ReplyTo,
    expires: Instant,
}
#[derive(Clone)]
struct RoutedFlow {
    node: u64,
    original: crate::conntrack::Key,
    view: crate::netdev::View,
    input: u32,
    last: Instant,
}
#[path = "gateway_ports.rs"]
mod ports;
use ports::{GatewayPorts, Peer};

struct Published {
    native: Arc<native::Socket>,
    guest: SocketAddr,
    kind: u32,
    peers: HashMap<SocketAddr, Peer>,
}
type NameResolver = Box<dyn Fn(&str) -> Option<u8> + Send + Sync>;
pub(super) struct Gateway {
    pub discovery: Option<NameResolver>,
    pub node: Box<Node>,
    published: Vec<Published>,
    ports: GatewayPorts,
    pub mappings: BTreeMap<IpAddr, IpAddr>,
    routed: HashMap<crate::conntrack::Key, RoutedFlow>,
    native: native::Network,
    tcp: flows::Flows<TcpFlow>,
    udp: flows::Flows<UdpFlow>,
    published_native: native::Network,
    pub rejected: u64,
    #[cfg(test)]
    pub(super) benchmark_tcp_buffer: usize,
    udp_handles: HashMap<SocketAddr, SocketHandle>,
    // Lazy, per gateway owner. Never allocate a 64 KiB buffer per flow.
    udp_scratch: Vec<u8>,
    dns_udp: Vec<SocketHandle>,
    dns_bytes: BTreeMap<SocketHandle, usize>,
    dns_tcp: Vec<DnsTcp>,
    resolver: dns::Resolver,
    pending_dns: BTreeMap<u64, PendingDns>,
    dns_results: Arc<dns::Results>,
    pub(super) dns_kicks: Vec<dns::Kick>,
    icmp: Vec<icmp_gateway::Flow>,
}
impl Gateway {
    pub fn new() -> Result<Self> {
        let mut node = make_node(1, trames_tcpip_core::time::Instant::ZERO)?;
        let mut dns_udp = Vec::new();
        for address in [
            SocketAddr::new(v4(1).into(), 53),
            SocketAddr::new(v6(1).into(), 53),
            crate::direct_dns::ROUTABLE_ADDRESS,
        ] {
            let mut u = udp_socket();
            u.bind(address).unwrap();
            dns_udp.push(node.sockets.add(u));
        }
        Ok(Self {
            discovery: None,
            published: Vec::new(),
            ports: GatewayPorts::default(),
            node,
            mappings: BTreeMap::new(),
            routed: HashMap::default(),
            native: native::Network::new(NetworkMode::Outbound),
            published_native: native::Network::new(NetworkMode::Full),
            rejected: 0,
            #[cfg(test)]
            benchmark_tcp_buffer: GATEWAY_BUFFER,
            tcp: flows::Flows::default(),
            udp: flows::Flows::default(),
            udp_handles: HashMap::default(),
            udp_scratch: Vec::new(),
            dns_udp,
            dns_bytes: BTreeMap::new(),
            dns_tcp: Vec::new(),
            resolver: dns::Resolver::new(),
            pending_dns: BTreeMap::new(),
            dns_results: Arc::default(),
            dns_kicks: Vec::new(),
            icmp: Vec::new(),
        })
    }
    pub fn route_flow(
        &mut self,
        wire: crate::conntrack::Key,
        original: crate::conntrack::Key,
        node: u64,
        view: crate::netdev::View,
        input: u32,
    ) -> bool {
        if !self.routed.contains_key(&wire) && self.routed.try_reserve(1).is_err() {
            self.rejected += 1;
            return false;
        }
        self.routed.insert(
            wire,
            RoutedFlow {
                node,
                original,
                view,
                input,
                last: Instant::now(),
            },
        );
        true
    }
    pub fn reply_route(&mut self, packet: &[u8]) -> Option<(crate::netdev::View, u32)> {
        let key = crate::conntrack::key(packet)?.reverse();
        let flow = self.routed.get_mut(&key)?;
        flow.last = Instant::now();
        Some((flow.view.clone(), flow.input))
    }
    #[cfg(not(target_os = "none"))]
    pub(super) fn peer_handle(
        &self,
        node: u64,
        tuple: Tuple,
        owner: &Arc<SocketMeta>,
    ) -> Option<SocketHandle> {
        let f = &self.tcp[self.tcp.find(node, tuple)?];
        (f.owner.as_ptr() == Arc::as_ptr(owner)).then_some(f.handle)?
    }

    // The only other users of this table are full fabric turns. They
    // restore every pair before taking snapshots or recycling slots.
    pub(super) fn take_peer(
        &mut self,
        node: u64,
        tuple: Tuple,
        owner: &Weak<SocketMeta>,
        handle: SocketHandle,
    ) -> Option<TcpFlow> {
        let index = self.tcp.find(node, tuple)?;
        let f = &self.tcp[index];
        let key = crate::conntrack::Key { protocol: 6, tuple };
        let route = self.routed.get(&key)?;
        let meta = owner.upgrade()?;
        let ns = meta.state.borrow();
        let class = ns.udp_options[usize::from(tuple.destination.is_ipv6())]
            .fields
            .traffic_class
            .unwrap_or(0)
            & !3;
        if !f.owner.ptr_eq(owner)
            || f.handle != Some(handle)
            || f.syn.is_some()
            || f.native_eof
            || f.write_shutdown
            || f.traffic_class != class
            || route.node != node
            || route.original != key
            || route.input != 2
            || !self.node.port.rx.is_empty()
            || !self.node.port.tx.is_empty()
        {
            return None;
        }
        Some(self.tcp.remove(index))
    }

    pub(super) fn return_peer(&mut self, f: TcpFlow, traffic: bool) {
        if traffic {
            let key = crate::conntrack::Key {
                protocol: 6,
                tuple: f.tuple,
            };
            self.routed.get_mut(&key).expect("paired route").last = Instant::now();
        }
        self.tcp.insert(f.node, f.tuple, f);
    }

    pub fn pending_handles(&self) -> usize {
        self.tcp.iter().filter(|f| f.handle.is_none()).count()
    }
    pub fn flow_count(&self) -> usize {
        self.tcp.len() + self.udp.len() + self.icmp.len()
    }
    pub(super) fn has_native_sources(&self) -> bool {
        !self.published.is_empty() || self.flow_count() != 0
    }
    fn owner(
        &self,
        nodes: &BTreeMap<u64, Box<Node>>,
        key: u64,
        tuple: Tuple,
        kind: u32,
    ) -> Weak<SocketMeta> {
        let protocol = if kind == 1 { 6 } else { 17 };
        let tuple = self
            .routed
            .get(&crate::conntrack::Key { protocol, tuple })
            .map_or(tuple, |r| r.original.tuple);
        nodes
            .get(&key)
            .and_then(|n| {
                n.registry.iter().filter_map(Weak::upgrade).find(|s| {
                    if s.kind != kind {
                        return false;
                    }
                    let state = s.state.borrow();
                    state.bound.is_some_and(|a| {
                        a.port() == tuple.source.port()
                            && (a.ip().is_unspecified() || a.ip() == tuple.source.ip())
                    }) && (kind == 2 || state.peer == Some(tuple.destination))
                })
            })
            .map(|s| Arc::downgrade(&s))
            .unwrap_or_default()
    }
    pub fn ingress(
        &mut self,
        key: u64,
        p: Vec<u8>,
        h: &packet::Header,
        nodes: &BTreeMap<u64, Box<Node>>,
        now: trames_tcpip_core::time::Instant,
    ) -> bool {
        self.ingress_record(key, Cow::Owned(p), h, nodes, now, 0)
    }
    pub(super) fn ingress_record(
        &mut self,
        key: u64,
        p: Cow<'_, [u8]>,
        h: &packet::Header,
        nodes: &BTreeMap<u64, Box<Node>>,
        now: trames_tcpip_core::time::Instant,
        size: u16,
    ) -> bool {
        let Some(ns) = nodes.get(&key).and_then(|n| n.owner.upgrade()) else {
            return false;
        };
        if ns.finished.get() || !matches!(ns.mode, NetworkMode::Outbound | NetworkMode::Full) {
            return false;
        }
        let tuple = h.tuple;
        let dest = tuple.destination;

        let local_gateway = gateway_ip(dest.ip());
        let udp_size = if h.protocol == 17 { size } else { 0 };
        let mss = if h.protocol == 6 { size } else { 0 };
        if local_gateway && udp_size != 0 {
            return false;
        }
        // Managed IP links use this gateway's existing DNS service even though
        // their policy route is recorded for reply delivery. Routed container
        // destinations otherwise keep their normal native forwarding meaning.
        if local_gateway
            && (matches!(h.protocol, 1 | 58)
                || ns.managed_uplink && dest.port() == 53
                // A published UDP reply may also have a managed route.
                // Deliver it to its existing binding before outbound NAT.
                || h.protocol == 17 && self.ports.bound(dest)
                || !crate::conntrack::key(&p).is_some_and(|k| self.routed.contains_key(&k)))
        {
            if mss != 0 {
                return self.node.port.receive_batch(p.into_owned(), 0, mss);
            }
            let before = self.node.port.rx.len();
            if !self.node.port.receive_packet(p.into_owned()) {
                return false;
            }
            // Examine only a newly queued complete segment, after any IP
            // fragment reassembly. An ordinary ACK never allocates a socket.
            if h.protocol == 6
                && (dest.port() == 53 || !h.first)
                && self.node.port.rx.len() > before
            {
                let segment = &self.node.port.rx.back().unwrap().0;
                if let Some(header) = packet::header(segment) {
                    let tuple = header.tuple;
                    if tuple.destination.port() == 53
                        && gateway_ip(tuple.destination.ip())
                        && Tcp::parse(&segment[header.offset..]).is_ok_and(|tcp| {
                            tcp.has(SYN)
                                && !tcp.has(ACK)
                                && !tcp.has(RST)
                                && transport::valid_checksum(
                                    tuple.source.ip(),
                                    tuple.destination.ip(),
                                    6,
                                    &segment[header.offset..],
                                )
                        })
                    {
                        self.listen_dns(key, tuple);
                    }
                }
            }
            return true;
        }
        if h.protocol == 6 && h.first {
            let traffic_class = if dest.is_ipv4() {
                p[1]
            } else {
                p[0] << 4 | p[1] >> 4
            } & !3;
            let Ok(t) = Tcp::parse(&p[h.offset..]) else {
                return false;
            };
            let record = if mss != 0 {
                let meta = PacketMeta {
                    tcp_segment_size: mss,
                    ..Default::default()
                };
                let Ok(record) = TcpIngress::parse(&p, meta) else {
                    return false;
                };
                Some(record)
            } else {
                if !transport::valid_checksum(tuple.source.ip(), dest.ip(), 6, &p[h.offset..]) {
                    return false;
                }
                None
            };
            if self.tcp.find(key, tuple).is_none() && t.has(SYN) && !t.has(ACK) {
                if !self.tcp.try_reserve_one() {
                    self.rejected += 1;
                    return false;
                }
                let owner = self.owner(nodes, key, tuple, 1);
                if !nodes.get(&key).is_some_and(|n| n.owns_flow(&owner)) {
                    return false;
                }
                let actual = SocketAddr::new(
                    self.mappings.get(&dest.ip()).copied().unwrap_or(dest.ip()),
                    dest.port(),
                );
                let family = if actual.is_ipv4() { 2 } else { 10 };
                let Ok(native) = self.native.socket(family, 1, 6) else {
                    return false;
                };
                if native.set_option(1, 10, 1).is_err() {
                    return false;
                }
                if set_tcp_class(&native, traffic_class).is_err() {
                    return false;
                }
                match native.connect(actual) {
                    Ok(()) | Err(NetError(115)) => {}
                    Err(e) => {
                        if let Some(s) = owner.upgrade() {
                            let mut state = s.state.borrow_mut();
                            state.error = Some(e.0);
                            state.connection = Connection::Failed(e.0);
                        }
                        self.reset(&p, h);
                        return true;
                    }
                }
                self.tcp.insert(
                    key,
                    tuple,
                    TcpFlow {
                        node: key,
                        tuple,
                        native,
                        traffic_class,
                        handle: None,
                        syn: Some(p.into_owned()),
                        owner,
                        #[cfg(test)]
                        io_attempts: 0,
                        // A read needs an actual level sample before checking
                        // the urgent mark. Connect completion may be tried now.
                        ready: 4,
                        native_eof: false,
                        write_shutdown: false,
                        read_size: INITIAL_READ,
                        last: Instant::now(),
                    },
                );
                return true;
            }
            if let Some(index) = self.tcp.find(key, tuple) {
                let f = &mut self.tcp[index];
                if f.traffic_class != traffic_class {
                    if set_tcp_class(&f.native, traffic_class).is_err() {
                        return false;
                    }
                    f.traffic_class = traffic_class;
                }
                if f.handle.is_none() {
                    return true;
                }
                // A private NIC supplies a complete, checked record. Keep
                // prior wire input ahead of it, including FIN or a new SYN.
                if let Some(record) = record {
                    if self.node.port.rx.is_empty()
                        && self.node.port.tx.len() < packet::QUEUE
                        && self
                            .node
                            .iface
                            .receive_tcp(now, &mut self.node.sockets, record)
                    {
                        return true;
                    }
                }
            }
            if mss != 0 {
                return self.node.port.receive_batch(p.into_owned(), 0, mss);
            }
            self.node.port.receive_packet(p.into_owned())
        } else if h.protocol == 17 {
            if h.first && !self.udp_handles.contains_key(&dest) {
                if self.udp_handles.try_reserve(1).is_err() {
                    self.rejected += 1;
                    return false;
                }
                let mut u = udp_socket();
                if u.bind(dest).is_err() {
                    return false;
                }
                // Only the terminating gateway consumes this internal
                // queue. Native sends below retain datagram boundaries.
                u.set_gro(true);
                self.udp_handles.insert(dest, self.node.sockets.add(u));
            }
            let accepted = if udp_size == 0 {
                self.node.port.receive_packet(p.into_owned())
            } else if self.node.port.rx.len() < packet::QUEUE {
                self.node.port.rx.push_back((
                    p.into_owned(),
                    PacketMeta {
                        udp_segment_size: udp_size,
                        ..Default::default()
                    },
                ));
                true
            } else {
                false
            };
            self.node
                .iface
                .poll(now, &mut self.node.port, &mut self.node.sockets);
            accepted
        } else if matches!(h.protocol, 1 | 58) {
            self.icmp_ingress(key, &p, h, nodes)
        } else {
            false
        }
    }
    fn reset(&mut self, p: &[u8], h: &packet::Header) {
        let Ok(t) = Tcp::parse(&p[h.offset..]) else {
            return;
        };
        let tuple = h.tuple;
        let Some(rst) = t.reset() else { return };
        let ip = IpHeader::new(tuple.destination.ip(), tuple.source.ip(), 6);
        let mut bytes = vec![0; ip.size() + rst.header_len()];
        if ip.emit(&mut bytes, rst.header_len()).is_err()
            || rst
                .emit(ip.source, ip.destination, &mut bytes[ip.size()..])
                .is_err()
        {
            return;
        }
        self.node.port.tx.push_back(packet::Outgoing {
            bytes,
            route: None,
            mark: 0,
            segmentation: None,
        });
    }
    pub fn publish(
        &mut self,
        host: SocketAddr,
        guest: SocketAddr,
        kind: u32,
    ) -> Result<SocketAddr> {
        if ![1, 2].contains(&kind) || host.is_ipv4() != guest.is_ipv4() {
            return Err(NetError(22));
        }
        // This endpoint is explicitly authorized by the host embedder. Its
        // requested bind address follows host policy; ordinary guest egress
        // continues using the separate outbound-only network above.
        let native = self.published_native.socket(
            if host.is_ipv4() { 2 } else { 10 },
            kind,
            if kind == 1 { 6 } else { 17 },
        )?;
        // Each publication names a single address family and a same-family
        // Guest endpoint. An IPv6 wildcard must not claim the IPv4 port.
        if host.is_ipv6() {
            native.set_option(41, 26, 1)?; // IPPROTO_IPV6, IPV6_V6ONLY
        }
        // Unix permits a restart after accepted connections entered TIME_WAIT.
        // Winsock SO_REUSEADDR also admits a second live listener, breaking
        // ownership of the published endpoint and rollback on bind failure.
        #[cfg(not(windows))]
        if kind == 1 {
            native.set_option(1, 2, 1)?;
        }
        native.bind(host)?;
        if kind == 1 {
            native.listen(self.ports.settings.listen_backlog(u32::MAX))?;
        }
        let bound = if host.port() == 0 {
            native.local_addr()?
        } else {
            host
        };
        self.published.try_reserve(1).map_err(|_| NetError(105))?;
        self.published.push(Published {
            native,
            guest,
            kind,
            peers: HashMap::default(),
        });
        Ok(bound)
    }
    pub fn unpublish(&mut self, host: SocketAddr, kind: u32) -> Result<()> {
        let index = self
            .published
            .iter()
            .position(|p| p.kind == kind && p.native.local_addr() == Ok(host))
            .ok_or(NetError(2))?;
        let port = self.published.remove(index);
        for peer in port.peers.into_values() {
            self.ports.release(&mut self.node.sockets, &peer);
        }
        Ok(())
    }
    fn service_published(&mut self, nodes: &BTreeMap<u64, Box<Node>>) {
        for port in &mut self.published {
            let Some((&key, node)) = nodes.iter().find(|(_, n)| {
                port.guest.ip() == IpAddr::V4(v4(n.id)) || port.guest.ip() == IpAddr::V6(v6(n.id))
            }) else {
                continue;
            };
            for _ in 0..8 {
                if port.kind == 1 {
                    if !self.tcp.try_reserve_one() {
                        self.rejected += 1;
                        break;
                    }
                    let (native, _) = match port.native.accept() {
                        Ok(pair) => pair,
                        Err(_) => break,
                    };
                    if native.set_option(1, 10, 1).is_err() {
                        continue;
                    }
                    let Ok(local) = self.ports.select(port.guest, |local| {
                        self.tcp
                            .find(
                                key,
                                Tuple {
                                    source: port.guest,
                                    destination: local,
                                },
                            )
                            .is_none()
                    }) else {
                        self.rejected += 1;
                        break;
                    };
                    let mut t = gateway_tcp_socket(
                        #[cfg(test)]
                        self.benchmark_tcp_buffer,
                    );
                    if t.connect(self.node.iface.context(), port.guest, local)
                        .is_err()
                    {
                        continue;
                    }
                    let handle = self.node.sockets.add(t);
                    let owner = node
                        .registry
                        .iter()
                        .filter_map(Weak::upgrade)
                        .find(|s| {
                            let state = s.state.borrow();
                            s.kind == 1
                                && state.connection == Connection::Listening
                                && state.bound.is_some_and(|a| {
                                    a.port() == port.guest.port()
                                        && (a.ip().is_unspecified() || a.ip() == port.guest.ip())
                                })
                        })
                        .map(|s| Arc::downgrade(&s))
                        .unwrap_or_default();
                    let tuple = Tuple {
                        source: port.guest,
                        destination: local,
                    };
                    self.tcp.insert(
                        key,
                        tuple,
                        TcpFlow {
                            node: key,
                            tuple,
                            native,
                            traffic_class: 0,
                            handle: Some(handle),
                            syn: None,
                            owner,
                            #[cfg(test)]
                            io_attempts: 0,
                            ready: 4,
                            native_eof: false,
                            write_shutdown: false,
                            read_size: INITIAL_READ,
                            last: Instant::now(),
                        },
                    );
                } else {
                    let received = match port.native.recv(65535, 0) {
                        Ok(r) => r,
                        Err(_) => break,
                    };
                    let Some(peer) = received.address else {
                        continue;
                    };
                    let Ok(handle) = port.peer(
                        key,
                        peer,
                        &mut self.ports,
                        &mut self.node.sockets,
                        &self.udp_handles,
                    ) else {
                        self.rejected += 1;
                        continue;
                    };
                    let _ = self
                        .node
                        .sockets
                        .get_mut::<udp::Socket>(handle)
                        .send_slice(&received.data, port.guest);
                }
            }
            for (&peer, binding) in &mut port.peers {
                let u = self.node.sockets.get_mut::<udp::Socket>(binding.handle);
                for _ in 0..8 {
                    match u.recv() {
                        Ok((data, meta)) => {
                            if meta.endpoint == port.guest {
                                binding.last = Instant::now();
                                let _ = port.native.send(&data, 0, Some(peer));
                            }
                        }
                        Err(_) => break,
                    }
                }
            }
        }
    }
    pub fn sample_native(&mut self) {
        let sockets: Vec<_> = self
            .tcp
            .iter()
            .map(|f| (&f.native, 5))
            .chain(self.udp.iter().map(|f| (&f.native, 5)))
            .collect();
        let ready = native::ready_many(&sockets);
        let mut ready = ready.into_iter();
        for (_, f) in self.tcp.entries_mut() {
            f.ready = ready.next().unwrap();
        }
        for (_, f) in self.udp.entries_mut() {
            f.ready = ready.next().unwrap();
        }
    }
    pub fn service(
        &mut self,
        now: trames_tcpip_core::time::Instant,
        nodes: &BTreeMap<u64, Box<Node>>,
        egress: bool,
    ) {
        self.routed.retain(|_, r| {
            nodes.contains_key(&r.node) && r.last.elapsed() < Duration::from_secs(600)
        });
        // Native lifetime and readiness decisions below must see this turn's
        // ingress. A reset, a FIN, or a single published UDP reply may be
        // the last event on an otherwise idle link.
        if !self.node.port.rx.is_empty() {
            self.node
                .iface
                .poll(now, &mut self.node.port, &mut self.node.sockets);
        }
        self.reap_peers(None);
        self.service_published(nodes);
        self.icmp_service(nodes);
        let mut gone = Vec::new();
        let mut failures = Vec::new();
        for (index, flow) in self.tcp.entries_mut() {
            // A live guest socket may be idle or hold a closed receive window
            // while unpacking a large response. Its lifetime belongs to the
            // socket/protocol, not a gateway activity timer. Bound only orphans.
            if nodes.get(&flow.node).is_none_or(|n| {
                !n.owns_flow(&flow.owner) && flow.last.elapsed() > Duration::from_secs(30)
            }) {
                gone.push(index);
                continue;
            }
            if flow.handle.is_none() {
                if flow.ready & (4 | 8 | 16 | 32) == 0 {
                    continue;
                }
                #[cfg(test)]
                {
                    flow.io_attempts += 1;
                }
                match flow.native.connect_complete() {
                    Ok(false) => {
                        flow.ready &= !4;
                        continue;
                    }
                    Err(e) => {
                        if let Some(s) = flow.owner.upgrade() {
                            let mut state = s.state.borrow_mut();
                            state.error = Some(e.0);
                            state.connection = Connection::Failed(e.0);
                        }
                        if let Some(p) = flow.syn.take() {
                            failures.push(p);
                        }
                        gone.push(index);
                        continue;
                    }
                    Ok(true) => {}
                }
                let mut t = gateway_tcp_socket(
                    #[cfg(test)]
                    self.benchmark_tcp_buffer,
                );
                if t.listen(flow.tuple.destination).is_err() {
                    gone.push(index);
                    continue;
                }
                let handle = self.node.sockets.add(t);
                flow.handle = Some(handle);
                if let Some(p) = flow.syn.take() {
                    self.node.port.receive_packet(p);
                    self.node
                        .iface
                        .poll(now, &mut self.node.port, &mut self.node.sockets);
                }
            }
            let t = self
                .node
                .sockets
                .get_mut::<tcp::Socket>(flow.handle.unwrap());
            if matches!(
                t.state(),
                tcp::State::Listen | tcp::State::SynReceived | tcp::State::SynSent
            ) {
                continue;
            }
            if t.state() == tcp::State::Closed {
                gone.push(index);
                continue;
            }
            if t.trim_idle_buffers(now, TCP_IDLE_TRIM) != 0 {
                flow.read_size = INITIAL_READ;
            }
            if !flow.relay(t) {
                gone.push(index);
            }
        }
        // Flush an abort's RST before freeing its state.
        self.node
            .iface
            .poll(now, &mut self.node.port, &mut self.node.sockets);
        for index in gone.into_iter().rev() {
            let f = self.tcp.remove(index);
            let _ = f.native.shutdown(2);
            if let Some(h) = f.handle {
                self.node.sockets.remove(h);
            }
        }
        for p in failures {
            if let Some(h) = packet::header(&p) {
                self.reset(&p, &h);
            }
        }
        let handles: Vec<_> = self.udp_handles.iter().map(|(a, h)| (*a, *h)).collect();
        for (destination, h) in handles {
            // Yield by logical datagrams, completing at most one
            // extra record atomically. flow_deadline schedules the rest.
            let mut budget = 32usize;
            while budget != 0 {
                let Ok((data, meta)) = self.node.sockets.get_mut::<udp::Socket>(h).recv() else {
                    break;
                };
                let size = usize::from(meta.meta.udp_segment_size);
                let count = if size == 0 {
                    1
                } else {
                    data.len().div_ceil(size)
                };
                budget = budget.saturating_sub(count);
                let source = meta.endpoint;
                let tuple = Tuple {
                    source,
                    destination,
                };
                let node = self
                    .routed
                    .get(&crate::conntrack::Key {
                        protocol: 17,
                        tuple,
                    })
                    .map(|r| r.node)
                    .or_else(|| {
                        nodes
                            .iter()
                            .find(|(_, n)| {
                                source.ip() == IpAddr::V4(v4(n.id))
                                    || source.ip() == IpAddr::V6(v6(n.id))
                            })
                            .map(|(&key, _)| key)
                    });
                let Some(node) = node else {
                    continue;
                };
                let position = if let Some(index) = self.udp.find(node, tuple) {
                    index
                } else {
                    if !self.udp.try_reserve_one() {
                        self.rejected += 1;
                        continue;
                    }
                    let owner = self.owner(nodes, node, tuple, 2);
                    if !nodes.get(&node).is_some_and(|n| n.owns_flow(&owner)) {
                        continue;
                    }
                    let actual = SocketAddr::new(
                        self.mappings
                            .get(&destination.ip())
                            .copied()
                            .unwrap_or(destination.ip()),
                        destination.port(),
                    );
                    let Ok(native) =
                        self.native
                            .socket(if actual.is_ipv4() { 2 } else { 10 }, 2, 17)
                    else {
                        continue;
                    };
                    if native.connect(actual).is_err() {
                        continue;
                    }
                    self.udp.insert(
                        node,
                        tuple,
                        UdpFlow {
                            node,
                            tuple,
                            native,
                            owner,
                            pending: None,
                            #[cfg(test)]
                            io_attempts: 0,
                            ready: 5,
                            last: Instant::now(),
                        },
                    )
                };
                let flow = &mut self.udp[position];
                if flow.pending.is_some() {
                    continue;
                }
                for index in 0..count {
                    let payload = if size == 0 {
                        &data[..] // including an empty datagram
                    } else {
                        &data[index * size..data.len().min((index + 1) * size)]
                    };
                    #[cfg(test)]
                    {
                        flow.io_attempts += 1;
                    }
                    match flow.native.send(payload, 0, None) {
                        Ok(_) => flow.last = Instant::now(),
                        Err(NetError(11)) => {
                            // Match the plain path's single pending
                            // datagram per nonblocking native socket.
                            flow.pending = Some(payload.to_vec());
                            break;
                        }
                        Err(_) => {}
                    }
                }
            }
        }
        self.udp.retain_mut(|f| {
            if !nodes.get(&f.node).is_some_and(|n| n.owns_flow(&f.owner))
                || f.last.elapsed() >= UDP_IDLE
            {
                return false;
            }
            if f.pending.is_some() && f.ready & (4 | 8 | 16 | 32) != 0 {
                let data = f.pending.take().unwrap();
                #[cfg(test)]
                {
                    f.io_attempts += 1;
                }
                match f.native.send(&data, 0, None) {
                    Ok(_) => f.last = Instant::now(),
                    Err(NetError(11)) => {
                        f.pending = Some(data);
                        f.ready &= !4;
                    }
                    Err(_) => return false,
                }
            }
            let Some(&h) = self.udp_handles.get(&f.tuple.destination) else {
                return false;
            };
            let u = self.node.sockets.get_mut::<udp::Socket>(h);
            if u.can_send() && f.ready & (1 | 8 | 16 | 32) != 0 {
                self.udp_scratch.resize(65536, 0);
                for _ in 0..16 {
                    if !u.can_send() {
                        break;
                    }
                    #[cfg(test)]
                    {
                        f.io_attempts += 1;
                    }
                    match f.native.receive_gateway_udp(&mut self.udp_scratch) {
                        Ok(n) => {
                            if u.send_slice(&self.udp_scratch[..n], f.tuple.source)
                                .is_err()
                            {
                                break;
                            }
                            f.last = Instant::now();
                        }
                        Err(NetError(11)) => {
                            f.ready &= !1;
                            break;
                        }
                        Err(_) => return false,
                    }
                }
            }
            true
        });
        let destinations: trames_shared::collections::HashSet<_> =
            self.udp.iter().map(|f| f.tuple.destination).collect();
        let unused: Vec<_> = self
            .udp_handles
            .keys()
            .filter(|a| {
                !destinations.contains(*a)
                    && !self
                        .node
                        .sockets
                        .get::<udp::Socket>(self.udp_handles[*a])
                        .can_recv()
                    && self
                        .node
                        .sockets
                        .get::<udp::Socket>(self.udp_handles[*a])
                        .send_queue()
                        == 0
            })
            .copied()
            .collect();
        // The first fragment selected the destination socket. Keep that
        // selection until reassembly completes or its existing timer fires.
        if self.node.fragment_deadline().is_none() {
            for a in unused {
                let h = self.udp_handles.remove(&a).unwrap();
                self.node.sockets.remove(h);
            }
        }
        self.dns_service(nodes, egress);
    }
    // Native sockets are nonblocking. After the Guest has sent FIN,
    // the relay can still own bytes that its TCP stack acknowledged.
    // Do not accept new connections or read new host data at teardown.
    #[cfg(not(target_os = "none"))]
    pub(super) fn drain_writes(&mut self, blocked: &mut Vec<(Arc<native::Socket>, u16)>) -> usize {
        let mut remaining = 0usize;
        for (_, flow) in self.tcp.entries_mut() {
            let Some(h) = flow.handle else { continue };
            let t = self.node.sockets.get_mut::<tcp::Socket>(h);
            if t.can_recv()
                && matches!(
                    t.state(),
                    tcp::State::CloseWait
                        | tcp::State::LastAck
                        | tcp::State::Closing
                        | tcp::State::TimeWait
                )
            {
                flow.ready = 4;
                if flow.relay(t) && t.can_recv() {
                    remaining = remaining.saturating_add(t.recv_queue());
                    blocked.push((flow.native.clone(), 4));
                }
            }
        }
        remaining
    }

    pub fn waiters(&self) -> Vec<(Arc<native::Socket>, u16)> {
        let mut waiters: Vec<_> = self
            .published
            .iter()
            .map(|p| (p.native.clone(), 1))
            .collect();
        waiters.extend(
            self.icmp
                .iter()
                .map(|f| (f.native.clone(), if f.pending.is_some() { 5 } else { 1 })),
        );
        for f in self.tcp.iter() {
            let events = if let Some(h) = f.handle {
                let t = self.node.sockets.get::<tcp::Socket>(h);
                f.interests(t)
            } else {
                4
            };
            if events != 0 {
                waiters.push((f.native.clone(), events));
            }
        }
        for f in self.udp.iter() {
            let mut events = if f.pending.is_some() { 4 } else { 0 };
            if self
                .udp_handles
                .get(&f.tuple.destination)
                .is_some_and(|h| self.node.sockets.get::<udp::Socket>(*h).can_send())
            {
                events |= 1;
            }
            if events != 0 {
                waiters.push((f.native.clone(), events));
            }
        }
        waiters
    }
    pub fn close_node(&mut self, key: u64) {
        self.reap_peers(Some(key));
        self.routed.retain(|_, r| r.node != key);
        self.tcp.retain_mut(|f| {
            if f.node == key {
                let _ = f.native.shutdown(2);
                if let Some(h) = f.handle {
                    self.node.sockets.remove(h);
                }
                false
            } else {
                true
            }
        });
        self.udp.retain_mut(|f| f.node != key);
        self.icmp.retain(|f| f.node != key);
        self.reap_dns(Some(key));
        self.pending_dns.retain(|_, p| {
            if let ReplyTo::Udp { node, handle, .. } = p.to {
                if node == key {
                    *self.dns_bytes.get_mut(&handle).unwrap() -=
                        p.ticket.packet().len().max(dns::reply_limit(false));
                    return false;
                }
            }
            true
        });
    }
    // One passive transport slot consumes one SYN. Keep the socket only
    // while that connection exists, including its handshake and shutdown.
    fn listen_dns(&mut self, node: u64, tuple: Tuple) {
        if self.dns_tcp.iter().any(|s| {
            s.tuple == tuple
                && self.node.sockets.get::<tcp::Socket>(s.handle).state() != tcp::State::Closed
        }) {
            return;
        }
        let mut t = tcp_socket();
        t.listen(tuple.destination).expect("gateway DNS address");
        self.dns_tcp.push(DnsTcp {
            node,
            tuple,
            handle: self.node.sockets.add(t),
            input: Vec::new(),
            output: Vec::new(),
            token: None,
            last: Instant::now(),
        });
    }
    fn reap_dns(&mut self, removed: Option<u64>) {
        if self.dns_tcp.is_empty() {
            return;
        }
        let now = Instant::now();
        self.dns_tcp.retain(|session| {
            let t = self.node.sockets.get_mut::<tcp::Socket>(session.handle);
            if removed != Some(session.node)
                && t.state() != tcp::State::Closed
                && now.saturating_duration_since(session.last) < Duration::from_secs(30)
            {
                return true;
            }
            if let Some(token) = session.token {
                self.pending_dns.remove(&token);
            }
            self.node.sockets.remove(session.handle);
            false
        });
    }
    pub(super) fn dns_session_deadline(&self) -> Option<Instant> {
        let mut deadline = None;
        if self
            .dns_udp
            .iter()
            .any(|h| self.node.sockets.get::<udp::Socket>(*h).can_recv())
        {
            return Some(Instant::now());
        }
        for s in &self.dns_tcp {
            let socket = self.node.sockets.get::<tcp::Socket>(s.handle);
            let runnable = if s.token.is_some() {
                false
            } else if !s.output.is_empty() {
                socket.can_send()
            } else {
                socket.can_recv()
                    || !matches!(dns::stream_message(&s.input), Ok(None))
                    || socket.state() == tcp::State::CloseWait
            };
            if runnable {
                return Some(Instant::now());
            }
            let expiry = s.last + Duration::from_secs(30);
            deadline = Some(deadline.map_or(expiry, |d: Instant| d.min(expiry)));
        }
        deadline
    }
    pub(super) fn dns_active(&self) -> bool {
        !self.pending_dns.is_empty()
    }
    pub(super) fn dns_wait(&self) -> Option<(Arc<LinkSignal>, Instant)> {
        // Token order is insertion order. All gateway requests use the same TTL.
        self.pending_dns
            .first_key_value()
            .map(|(_, p)| (self.dns_results.ready.clone(), p.expires))
    }
    fn dns_reply(&mut self, to: &ReplyTo, data: Vec<u8>) {
        match *to {
            ReplyTo::Udp { handle, peer, .. } => {
                let _ = self
                    .node
                    .sockets
                    .get_mut::<udp::Socket>(handle)
                    .send_slice(&data, peer);
            }
            ReplyTo::Tcp { handle } => {
                if let Some(s) = self.dns_tcp.iter_mut().find(|s| s.handle == handle) {
                    s.token = None;
                    s.output = dns::frame(&data).expect("bounded DNS response");
                }
            }
        }
    }
    fn dns_query(
        &mut self,
        packet: Vec<u8>,
        to: ReplyTo,
        nodes: &BTreeMap<u64, Box<Node>>,
        egress: bool,
    ) {
        let stream = matches!(to, ReplyTo::Tcp { .. });
        let limit = dns::reply_limit(stream);
        let q = match dns::parse(&packet, stream) {
            Ok(q) => q,
            Err(code) => {
                self.dns_reply(&to, dns::answer(&packet, &[], code, limit));
                return;
            }
        };
        let local = if q.name == "gateway.trames" {
            Some(vec![v4(1).into(), v6(1).into()])
        } else if q.name == "host.trames" {
            Some(
                [HOST_V4, HOST_V6]
                    .into_iter()
                    .filter(|ip| self.mappings.get(ip).is_some_and(IpAddr::is_loopback))
                    .collect(),
            )
        } else if q.name == "localhost" {
            Some(vec![Ipv4Addr::LOCALHOST.into(), Ipv6Addr::LOCALHOST.into()])
        } else if let Some(id) = q
            .name
            .strip_prefix("env")
            .and_then(|n| n.strip_suffix(".trames"))
            .and_then(|n| n.parse::<u8>().ok())
        {
            Some(
                if nodes.values().any(|n| n.id == id)
                    || self
                        .discovery
                        .as_ref()
                        .is_some_and(|resolve| resolve(&q.name) == Some(id))
                {
                    vec![v4(id).into(), v6(id).into()]
                } else {
                    Vec::new()
                },
            )
        } else if q.name.ends_with(".trames") || !q.name.contains('.') {
            // Resolve live, network-scoped short names before the host search
            // domains. An unknown short name retains the native DNS fallback.
            self.discovery
                .as_ref()
                .and_then(|resolve| resolve(&q.name))
                .map(|id| vec![v4(id).into(), v6(id).into()])
                .or_else(|| q.name.ends_with(".trames").then(Vec::new))
        } else {
            None
        };
        if let Some(ips) = local {
            self.dns_reply(
                &to,
                dns::answer(&packet, &ips, if ips.is_empty() { 3 } else { 0 }, limit),
            );
            return;
        }
        if !egress {
            self.dns_reply(&to, dns::answer(&packet, &[], 5, limit));
            return;
        }
        // The service has consumed the datagram, but the resolver still
        // retains the question. Charge its socket until reply or cancellation.
        let charge = packet.len().max(limit);
        if let ReplyTo::Udp { handle, .. } = to {
            let used = self.dns_bytes.get(&handle).copied().unwrap_or_default();
            let budget = self
                .node
                .sockets
                .get::<udp::Socket>(handle)
                .payload_recv_capacity();
            if used != 0 && used.saturating_add(charge) > budget {
                self.dns_reply(&to, dns::answer(&packet, &[], 2, limit));
                return;
            }
        }
        let (answer, complete) = self.dns_results.prepare();
        if let Some((ticket, kick)) = self.resolver.query_notify(q, complete) {
            let token = ticket.id();
            if let Some(kick) = kick {
                self.dns_kicks.push(kick);
            }
            if let ReplyTo::Tcp { handle } = to {
                if let Some(s) = self.dns_tcp.iter_mut().find(|s| s.handle == handle) {
                    s.token = Some(token);
                }
            }
            if let ReplyTo::Udp { handle, .. } = to {
                *self.dns_bytes.entry(handle).or_default() += charge;
            }
            self.pending_dns.insert(
                token,
                PendingDns {
                    ticket,
                    _answer: answer,
                    to,
                    expires: Instant::now() + Duration::from_secs(10),
                },
            );
        } else {
            self.dns_reply(&to, dns::answer(&packet, &[], 2, limit));
        }
    }
    fn dns_service(&mut self, nodes: &BTreeMap<u64, Box<Node>>, egress: bool) {
        let mut queries = Vec::new();
        for &h in &self.dns_udp {
            for _ in 0..16 {
                let u = self.node.sockets.get_mut::<udp::Socket>(h);
                let Ok((data, meta)) = u.recv() else {
                    break;
                };
                let source = meta.endpoint;
                let destination = SocketAddr::new(meta.local_address.unwrap(), 53);
                let routed_node = self
                    .routed
                    .get(&crate::conntrack::Key {
                        protocol: 17,
                        tuple: Tuple {
                            source,
                            destination,
                        },
                    })
                    .map(|flow| flow.node);
                if let Some(node) = routed_node.or_else(|| {
                    nodes.iter().find_map(|(&key, n)| {
                        (source.ip() == IpAddr::V4(v4(n.id)) || source.ip() == IpAddr::V6(v6(n.id)))
                            .then_some(key)
                    })
                }) {
                    queries.push((
                        data.to_vec(),
                        ReplyTo::Udp {
                            node,
                            handle: h,
                            peer: meta.endpoint,
                        },
                    ));
                }
            }
        }
        self.reap_dns(None);
        for session in &mut self.dns_tcp {
            let t = self.node.sockets.get_mut::<tcp::Socket>(session.handle);
            if session.output.is_empty() && session.token.is_none() && t.can_recv() {
                let room = dns::MAX_FRAME - session.input.len();
                if room == 0 {
                    t.abort();
                    continue;
                }
                let start = session.input.len();
                session.input.resize(start + room.min(t.recv_queue()), 0);
                let n = t.recv_slice(&mut session.input[start..]).unwrap_or(0);
                session.input.truncate(start + n);
                if n != 0 {
                    session.last = Instant::now();
                }
            }
            if session.input.len() >= 2 && session.token.is_none() && session.output.is_empty() {
                let message = match dns::stream_message(&session.input) {
                    Ok(packet) => packet,
                    Err(_) => {
                        t.abort();
                        continue;
                    }
                };
                if let Some(packet) = message {
                    let q = packet.to_vec();
                    session.input.drain(..q.len() + 2);
                    queries.push((
                        q,
                        ReplyTo::Tcp {
                            handle: session.handle,
                        },
                    ));
                    // Dispatch below installs either a reply or a resolver token.
                    // A FIN in the same segment must not close the send half first.
                    continue;
                }
            }
            if !session.output.is_empty() {
                if t.can_send() {
                    if let Ok(n) = t.send_slice(&session.output) {
                        session.output.drain(..n);
                        session.last = Instant::now();
                    }
                }
                // Recheck buffered requests after this reply drains. A partial
                // final frame can be discarded only after all complete frames.
                continue;
            }
            if matches!(
                t.state(),
                tcp::State::CloseWait
                    | tcp::State::LastAck
                    | tcp::State::Closing
                    | tcp::State::TimeWait
            ) && session.token.is_none()
                && !t.can_recv()
            {
                t.close();
            }
        }
        for (q, to) in queries {
            self.dns_query(q, to, nodes, egress);
        }
        #[cfg(not(target_os = "none"))]
        self.dns_results.ready.drain();
        while let Some((token, response)) = self.dns_results.pop() {
            self.finish_dns(token, response);
        }
        if self.pending_dns.is_empty() {
            return;
        }
        let now = Instant::now();
        while let Some((&token, p)) = self.pending_dns.first_key_value() {
            if p.expires > now {
                break;
            }
            self.finish_dns(token, dns::Response::Addresses(Vec::new(), 2));
        }
    }
    fn finish_dns(&mut self, token: u64, response: dns::Response) {
        let Some(p) = self.pending_dns.remove(&token) else {
            return;
        };
        if let ReplyTo::Udp { handle, .. } = p.to {
            *self.dns_bytes.get_mut(&handle).unwrap() -=
                p.ticket.packet().len().max(dns::reply_limit(false));
        }
        if let ReplyTo::Tcp { handle } = p.to {
            if !self
                .dns_tcp
                .iter()
                .any(|s| s.handle == handle && s.token == Some(token))
            {
                return;
            }
        }
        let limit = dns::reply_limit(matches!(p.to, ReplyTo::Tcp { .. }));
        self.dns_reply(&p.to, response.answer(p.ticket.packet(), limit));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use trames_shared::io::Write;

    fn dns_packet(id: u16) -> Vec<u8> {
        let mut bytes = vec![0, 0, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        bytes[..2].copy_from_slice(&id.to_be_bytes());
        bytes.extend_from_slice(b"\x04test\x07invalid\0\0\x01\0\x01");
        bytes
    }
    #[test]
    fn resident_dns_completion_wakes_original_gateway_without_native_waits() {
        use trames_shared::{HostProtocols, IoSignal, IoWake};
        #[derive(Default)]
        struct Task(HostProtocols);
        impl IoWake for Task {
            fn wake_io(&self, signal: &Arc<IoSignal>) {
                assert!(self.0.wake(signal));
            }
        }
        let fabric = Fabric::new().unwrap();
        let queue = dns::guest_queue().clone();
        fabric.0.borrow_mut().gateway.resolver = dns::Resolver::resident(queue.clone());
        let net = crate::Network::virtual_network(&fabric, 2, NetworkMode::Outbound).unwrap();
        let s = net.socket(2, 2, 0).unwrap();
        s.connect("10.0.0.1:53".parse().unwrap()).unwrap();
        let task = Arc::<Task>::default();
        let target: Arc<dyn IoWake> = task.clone();
        task.0.register(net.protocol(), Arc::downgrade(&target));
        let progress = || {
            task.0
                .progress(&|| panic!("DNS opened native event hub"))
                .unwrap()
        };
        progress();
        let q = dns_packet(4321);
        s.send(&q, 0, None).unwrap();
        progress();
        progress();
        let job = queue.pop().expect("resolver dispatched");
        assert_eq!(job.question().packet, q);
        assert!(task.0.deadline().unwrap() <= Instant::now() + Duration::from_secs(10));
        assert!(!task.0.due());
        job.complete(dns::Response::Addresses(
            vec![Ipv4Addr::new(192, 0, 2, 4).into()],
            0,
        ));
        assert!(task.0.due());
        progress();
        assert!(fabric.dns_wait().is_none());
        let reply = s.recv(512, 0).unwrap().data;
        assert_eq!(&reply[..2], &q[..2]);
        assert_eq!(&reply[reply.len() - 4..], &[192, 0, 2, 4]);
        assert!(queue.pop().is_none());
    }
    #[test]
    fn dns_udp_budget_follows_payload_capacity_and_is_reclaimed_on_node_exit() {
        let queue = Arc::<dns::Queue>::default();
        let mut gateway = Gateway::new().unwrap();
        gateway.resolver = dns::Resolver::resident(queue.clone());
        let handle = gateway.dns_udp[0];
        let capacity = gateway
            .node
            .sockets
            .get::<udp::Socket>(handle)
            .payload_recv_capacity()
            / dns::reply_limit(false);
        let to = ReplyTo::Udp {
            handle,
            node: 7,
            peer: "10.0.0.2:44321".parse().unwrap(),
        };
        for id in 0..=capacity {
            gateway.dns_query(dns_packet(id as u16), to.clone(), &BTreeMap::new(), true);
        }
        assert!(capacity > 8);
        assert_eq!(gateway.pending_dns.len(), capacity);
        gateway.close_node(7);
        assert!(queue.pop().is_none());
        assert_eq!(gateway.dns_bytes[&handle], 0);
        assert!(!gateway.dns_active());
    }
    #[test]
    fn dns_tcp_handles_follow_live_connections_past_the_old_listener_pool() {
        let fabric = Fabric::new().unwrap();
        let net = crate::Network::virtual_network(&fabric, 2, NetworkMode::Outbound).unwrap();
        let before = fabric.0.borrow().gateway.node.sockets.iter().count();
        assert!(fabric.0.borrow().gateway.dns_tcp.is_empty());
        let mut clients = Vec::new();
        for id in 0u16..40 {
            let s = net.socket(2, 1, 0).unwrap();
            let destination = match id % 2 {
                0 => "10.0.0.1:53",
                _ => "169.254.0.53:53",
            };
            assert_eq!(s.connect(destination.parse().unwrap()), Err(NetError(115)));
            until(&s, || {
                if s.connect_complete()? {
                    Ok(())
                } else {
                    Err(NetError(11))
                }
            });
            let mut q = dns_packet(id);
            q.truncate(12);
            q.extend_from_slice(b"\x07gateway\x06trames\0\0\x01\0\x01");
            let frame = dns::frame(&q).unwrap();
            assert_eq!(until(&s, || s.send(&frame, 0, None)), frame.len());
            let reply = until(&s, || s.recv(512, 0)).data;
            let reply = dns::stream_message(&reply).unwrap().unwrap();
            assert_eq!(&reply[..2], &q[..2]);
            assert_eq!(&reply[reply.len() - 4..], &[10, 0, 0, 1]);
            clients.push(s);
        }
        let mut inner = fabric.0.borrow_mut();
        let gateway = &mut inner.gateway;
        assert_eq!(gateway.dns_tcp.len(), clients.len());
        let node = gateway.dns_tcp[0].node;
        gateway.close_node(node);
        assert!(gateway.dns_tcp.is_empty());
        assert_eq!(gateway.node.sockets.iter().count(), before);
    }
    #[test]
    fn dns_timeout_and_reused_tcp_handle_reject_delayed_completions() {
        let queue = Arc::<dns::Queue>::default();
        let mut g = Gateway::new().unwrap();
        g.resolver = dns::Resolver::resident(queue.clone());
        g.listen_dns(
            2,
            Tuple {
                source: "10.0.0.2:40001".parse().unwrap(),
                destination: "10.0.0.1:53".parse().unwrap(),
            },
        );
        let handle = g.dns_tcp[0].handle;
        let ask = |g: &mut Gateway, id| {
            g.dns_query(
                dns_packet(id),
                ReplyTo::Tcp { handle },
                &BTreeMap::new(),
                true,
            );
            queue.pop().unwrap()
        };
        let old = ask(&mut g, 1);
        g.pending_dns.first_entry().unwrap().get_mut().expires = Instant::now();
        g.dns_service(&BTreeMap::new(), true);
        assert!(g.pending_dns.is_empty());
        assert_eq!(g.dns_tcp[0].output[5] & 15, 2);
        g.dns_tcp[0].output.clear();
        let fresh = ask(&mut g, 2);
        old.complete(dns::Response::Addresses(vec![], 0));
        assert!(g.dns_results.pop().is_none());
        fresh.complete(dns::Response::Wire(vec![0; 2]));
        g.dns_service(&BTreeMap::new(), true);
        assert_eq!(&g.dns_tcp[0].output[2..4], &2u16.to_be_bytes());
        assert_eq!(g.dns_tcp[0].output[5] & 15, 2);
        g.dns_tcp[0].output.clear();
        drop(ask(&mut g, 3));
        g.dns_service(&BTreeMap::new(), true);
        assert_eq!(&g.dns_tcp[0].output[2..4], &3u16.to_be_bytes());
        assert_eq!(g.dns_tcp[0].output[5] & 15, 2);
    }

    pub(super) fn until<T>(
        socket: &Arc<crate::Socket>,
        mut operation: impl FnMut() -> Result<T>,
    ) -> T {
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            match operation() {
                Ok(value) => return value,
                Err(NetError(11)) => {}
                Err(error) => panic!("{error}"),
            }
            assert!(Instant::now() < end, "gateway test timed out");
            crate::wait(&[(socket.clone(), 1 | 4)], Duration::from_millis(2)).unwrap();
        }
    }
    #[cfg(windows)]
    #[test]
    fn native_gateway_rejects_unrepresentable_urgent_positions_without_marking_normal_bytes() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let fabric = Fabric::new().unwrap();
        fabric
            .map_host_ip("198.18.0.1".parse().unwrap(), "127.0.0.1".parse().unwrap())
            .unwrap();
        let network = crate::Network::virtual_network(&fabric, 2, NetworkMode::Outbound).unwrap();
        let client = network.socket(2, 1, 0).unwrap();
        assert_eq!(
            client.connect(SocketAddr::new(
                "198.18.0.1".parse().unwrap(),
                listener.local_addr().unwrap().port()
            )),
            Err(NetError(115))
        );
        until(&client, || {
            if client.connect_complete()? {
                Ok(())
            } else {
                Err(NetError(11))
            }
        });
        let (mut host, _) = listener.accept().unwrap();
        host.write_all(b"pre").unwrap();
        socket2::SockRef::from(&host)
            .send_out_of_band(b"!")
            .unwrap();
        host.write_all(b"normal").unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let native = fabric.0.borrow().gateway.tcp[0].native.clone();
        while native.poll(2).unwrap() != 2 {
            assert!(
                Instant::now() < deadline,
                "native provider did not observe an urgent byte"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        loop {
            match client.recv(128, 0) {
                Err(NetError(11)) => {
                    assert!(Instant::now() < deadline);
                    crate::wait(&[(client.clone(), 1)], Duration::from_millis(10)).unwrap();
                }
                Err(NetError(104 | 107)) => break,
                result => panic!(
                    "unsupported native urgent position must reset the stream: {:?}",
                    result.map(|received| received.data)
                ),
            }
        }
    }

    #[test]
    fn tcp_qos_reaches_native_gateway_before_connect_and_after_update() {
        use trames_shared::io::Read;
        for (family, virtual_ip, host_ip, level, name) in [
            (2, "198.18.0.1", "127.0.0.1", 0, 1),
            (10, "2001:db8::1", "::1", 41, 67),
        ] {
            let listener =
                std::net::TcpListener::bind(SocketAddr::new(host_ip.parse().unwrap(), 0)).unwrap();
            let fabric = Fabric::new().unwrap();
            fabric
                .map_host_ip(virtual_ip.parse().unwrap(), host_ip.parse().unwrap())
                .unwrap();
            let network =
                crate::Network::virtual_network(&fabric, 2, NetworkMode::Outbound).unwrap();
            let client = network.socket(family, 1, 0).unwrap();
            client.set_option(level, name, 187).unwrap();
            assert_eq!(
                client.connect(SocketAddr::new(
                    virtual_ip.parse().unwrap(),
                    listener.local_addr().unwrap().port()
                )),
                Err(NetError(115))
            );
            until(&client, || {
                if client.connect_complete()? {
                    Ok(())
                } else {
                    Err(NetError(11))
                }
            });
            let (mut host, _) = listener.accept().unwrap();
            host.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            assert_eq!(
                fabric.0.borrow().gateway.tcp[0]
                    .native
                    .get_option(level, name),
                Ok(184)
            );
            client.set_option(level, name, 0x4b).unwrap();
            assert_eq!(until(&client, || client.send(b"qos", 0, None)), 3);
            fabric.tick();
            let mut bytes = [0; 3];
            host.read_exact(&mut bytes).unwrap();
            assert_eq!(&bytes, b"qos");
            assert_eq!(
                fabric.0.borrow().gateway.tcp[0]
                    .native
                    .get_option(level, name),
                Ok(0x48)
            );
        }
    }
    #[test]
    fn a_short_gateway_read_consumes_the_native_readiness_sample() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let ip = "198.18.0.1".parse().unwrap();
        let fabric = Fabric::new().unwrap();
        fabric
            .map_host_ip(ip, "127.0.0.1".parse().unwrap())
            .unwrap();
        let network = crate::Network::virtual_network(&fabric, 2, NetworkMode::Outbound).unwrap();
        let client = network.socket(2, 1, 0).unwrap();
        assert_eq!(
            client.connect(SocketAddr::new(ip, listener.local_addr().unwrap().port())),
            Err(NetError(115))
        );
        until(&client, || {
            client.connect_complete()?.then_some(()).ok_or(NetError(11))
        });
        let (mut host, _) = listener.accept().unwrap();
        let attempts = || fabric.0.borrow().gateway.tcp[0].io_attempts;
        let before = attempts();
        host.write_all(b"a").unwrap();
        assert_eq!(until(&client, || client.recv(1, 0)).data, b"a");
        // Another read with an empty host queue could miss a newly arriving
        // urgent mark between SIOCATMARK and the nonblocking receive.
        assert_eq!(attempts(), before + 1);
        host.write_all(b"b").unwrap();
        assert_eq!(until(&client, || client.recv(1, 0)).data, b"b");
        assert_eq!(attempts(), before + 2);
        until(&client, || {
            let mut inner = fabric.0.borrow_mut();
            inner.tick();
            let gateway = &inner.gateway;
            let handle = gateway.tcp[0].handle.unwrap();
            let t = gateway.node.sockets.get::<tcp::Socket>(handle);
            assert_eq!(t.send_capacity(), GATEWAY_BUFFER);
            assert!((1..=INITIAL_READ * 2).contains(&t.buffer_allocation(false)));
            (t.send_queue() == 0).then_some(()).ok_or(NetError(11))
        });
        {
            // Advance only this fabric's protocol clock. Trimming owns no
            // wakeup and the connection remains usable on the next turn.
            let mut inner = fabric.0.borrow_mut();
            inner.started -= TCP_IDLE_TRIM + Duration::from_secs(1);
            inner.tick();
            let gateway = &inner.gateway;
            let handle = gateway.tcp[0].handle.unwrap();
            let t = gateway.node.sockets.get::<tcp::Socket>(handle);
            assert_eq!(t.buffer_allocation(false), 0);
            assert_eq!(t.send_capacity(), GATEWAY_BUFFER);
        }
        host.write_all(b"resume").unwrap();
        assert_eq!(until(&client, || client.recv(6, 0)).data, b"resume");
    }

    #[test]
    fn live_tcp_backpressure_survives_idle_sweep_and_orphan_is_reaped() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let payload: Vec<_> = (0..3 * GATEWAY_BUFFER + 17)
            .map(|i| (i % 251) as u8)
            .collect();
        let (release, released) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let bytes = &payload;
            scope.spawn(move || {
                let (mut peer, _) = listener.accept().unwrap();
                peer.set_write_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                peer.write_all(bytes).unwrap();
                if released.recv_timeout(Duration::from_secs(5)).is_ok() {
                    peer.write_all(b"tail").unwrap();
                }
            });
            let fabric = Fabric::new().unwrap();
            fabric
                .map_host_ip("198.18.0.1".parse().unwrap(), "127.0.0.1".parse().unwrap())
                .unwrap();
            let network =
                crate::Network::virtual_network(&fabric, 2, NetworkMode::Outbound).unwrap();
            let client = network.socket(2, 1, 0).unwrap();
            assert_eq!(
                client.connect(SocketAddr::new("198.18.0.1".parse().unwrap(), port)),
                Err(NetError(115))
            );
            until(&client, || {
                if client.connect_complete()? {
                    Ok(())
                } else {
                    Err(NetError(11))
                }
            });
            // Do not consume guest bytes until both receive and gateway send
            // buffers are full. This exercises real TCP zero-window pressure.
            until(&client, || {
                let mut inner = fabric.0.borrow_mut();
                inner.tick();
                let flow = &inner.gateway.tcp[0];
                let tcp = inner
                    .gateway
                    .node
                    .sockets
                    .get::<tcp::Socket>(flow.handle.unwrap());
                if tcp.send_queue() == tcp.send_capacity() {
                    assert!(tcp.buffer_allocation(false) >= tcp.send_queue());
                    Ok(())
                } else {
                    Err(NetError(11))
                }
            });
            {
                let mut inner = fabric.0.borrow_mut();
                assert_eq!(inner.gateway.tcp.len(), 1);
                assert!(inner.gateway.tcp[0].owner.strong_count() > 0);
                // Age only the sweep clock, without sleeping or changing the
                // protocol clock/sequence state of either real endpoint.
                inner.gateway.tcp[0].last -= Duration::from_secs(121);
                inner.tick();
                assert_eq!(
                    inner.gateway.tcp.len(),
                    1,
                    "live TCP flow expired under backpressure"
                );
            }
            release.send(()).unwrap();
            let mut received = Vec::new();
            loop {
                let chunk = until(&client, || client.recv(BUFFER, 0));
                if chunk.data.is_empty() {
                    break;
                }
                received.extend_from_slice(&chunk.data);
            }
            assert_eq!(&received[..payload.len()], &payload);
            assert_eq!(&received[payload.len()..], b"tail");
            drop(client);
            let mut inner = fabric.0.borrow_mut();
            for (_, flow) in inner.gateway.tcp.entries_mut() {
                flow.last -= Duration::from_secs(31);
            }
            inner.tick();
            assert!(inner.gateway.tcp.is_empty(), "orphaned TCP flow leaked");
        });
    }
}
