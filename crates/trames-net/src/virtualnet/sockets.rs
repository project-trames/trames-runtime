// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use trames_kernel_net::inet;

// CORK is a socket option, MORE applies to the last successful nonempty
// write only. The transport carries the combined value and the 200 ms
// flush deadline even when ownership moves into or out of a local pair.
fn enqueue_tcp(s: &mut tcp::Socket, bytes: &[u8], flags: u32, cork: bool) -> Result<usize> {
    let count = s.send_slice(bytes).map_err(|_| NetError(32))?;
    if count != 0 {
        s.set_cork(cork || flags & MSG_MORE != 0);
        if flags & MSG_OOB != 0 {
            s.mark_last_sent_urgent();
        }
    } else if !bytes.is_empty() {
        return Err(NetError(11));
    }
    Ok(count)
}

// Allocate only when an application splits a datagram across writes.
// Its first fragment selects the entire datagram's peer and ancillary data.
pub(super) struct PendingUdp {
    destination: SocketAddr,
    control: crate::DatagramControl,
    data: Vec<u8>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PortUse {
    Ephemeral,
    Connect(SocketAddr, trames_tcpip_core::time::Instant),
    Bind,
    Listen,
}

enum PortSlot {
    Free,
    Recycle(usize, u32),
}

pub(super) fn addresses_overlap(a: SocketAddr, a_dual: bool, b: SocketAddr, b_dual: bool) -> bool {
    inet::Binding {
        local: a,
        v6_only: !a_dual,
    }
    .overlaps(inet::Binding {
        local: b,
        v6_only: !b_dual,
    })
}

/// Options which affect a stream read. A local connection keeps the snapshot
/// only until the next control-plane operation on either socket.
#[derive(Clone, Copy)]
pub(super) struct TcpRead {
    read_closed: bool,
    receive_inq: bool,
    receive_low_water: i32,
    oob_inline: bool,
    timestamp_option: u32,
}
impl From<&State> for TcpRead {
    fn from(s: &State) -> Self {
        Self {
            read_closed: s.read_closed,
            receive_inq: s.receive_inq,
            receive_low_water: s.receive_low_water,
            oob_inline: s.oob_inline,
            timestamp_option: s.timestamp_option,
        }
    }
}
impl TcpRead {
    #[cfg(not(target_os = "none"))]
    pub(super) fn relay_read_ready(self, s: &tcp::Socket) -> Option<bool> {
        // Leave buffer-dependent thresholds and waiter registration to
        // poll_state. An eligible pair has no outstanding urgent mark.
        (self.receive_low_water == 1).then(|| s.can_recv())
    }

    pub(super) fn receive(
        self,
        s: &mut tcp::Socket,
        count: usize,
        flags: u32,
        wait_all: bool,
    ) -> Result<Received> {
        let mark = s.urgent_offset();
        let peek = flags & MSG_PEEK != 0;
        if flags & MSG_OOB != 0 {
            if self.oob_inline || mark.is_none() || s.urgent_consumed() {
                return Err(NetError(22));
            }
            let byte = s.urgent_byte(peek).ok_or(NetError(11))?;
            let length = count.min(1);
            return Ok(Received {
                stream_minimum: 0,
                packet_address: None,
                netlink_address: None,
                credentials: None,
                ip: Default::default(),
                packet_info: None,
                data: if length != 0 && flags & MSG_TRUNC == 0 {
                    vec![byte]
                } else {
                    Vec::new()
                },
                address: None,
                length,
                truncated: false,
            });
        }
        // A normal read stops before the mark. Starting at it includes
        // the byte inline or skips it, without advancing a peeking reader.
        let skip = mark == Some(0) && !self.oob_inline && s.can_recv();
        if skip && !peek && count != 0 {
            s.discard_received(1).map_err(|_| NetError(11))?;
        }
        let skip_peek = skip && peek;
        let readable = s.recv_queue().saturating_sub(usize::from(skip_peek));
        if count == 0 || readable == 0 {
            if count != 0 {
                if let Some(failure) = s.take_failure() {
                    return Err(NetError(tcp_errno(failure)));
                }
                if s.may_recv() && !self.read_closed {
                    return Err(NetError(11));
                }
            }
            return Ok(Received {
                stream_minimum: 0,
                packet_address: None,
                netlink_address: None,
                credentials: None,
                ip: crate::ReceivedIp {
                    tcp_inq: self.receive_inq.then(|| s.receive_queue_hint()),
                    ..Default::default()
                },
                packet_info: None,
                data: Vec::new(),
                address: None,
                length: 0,
                truncated: false,
            });
        }
        let available = count
            .min(readable)
            .min(mark.filter(|offset| *offset != 0).unwrap_or(usize::MAX));
        let timestamp = if self.timestamp_option != 0 {
            s.receive_timestamp(available)
                .map(|ns| (self.timestamp_option, ns))
        } else {
            None
        };
        let (bytes, size) = if flags & MSG_TRUNC != 0 {
            let size = if flags & MSG_PEEK == 0 {
                s.discard_received(available).map_err(|_| NetError(11))?
            } else {
                available
            };
            (Vec::new(), size)
        } else if !peek {
            let bytes = s.recv_owned(available);
            let size = bytes.len();
            (bytes, size)
        } else {
            let mut bytes = vec![0; available];
            let size = if skip_peek {
                Ok(s.peek_after_urgent(&mut bytes))
            } else {
                s.peek_slice(&mut bytes)
            }
            .map_err(|_| NetError(11))?;
            bytes.truncate(size);
            (bytes, size)
        };
        let stream_minimum = if mark == Some(available)
            || self.read_closed
            || !matches!(
                s.state(),
                tcp::State::Established | tcp::State::FinWait1 | tcp::State::FinWait2
            ) {
            0
        } else {
            self.receive_low_water as usize
        };
        if flags & (MSG_PEEK | MSG_DONTWAIT) == MSG_PEEK && stream_minimum != 0 {
            let target = if wait_all {
                count
            } else {
                count.min(stream_minimum)
            };
            if size < target {
                s.wait_for_readable_bytes(target);
            }
        }
        let tcp_inq = self.receive_inq.then(|| s.receive_queue_hint());
        Ok(Received {
            stream_minimum,
            packet_address: None,
            netlink_address: None,
            credentials: None,
            ip: crate::ReceivedIp {
                tcp_inq,
                timestamp,
                ..Default::default()
            },
            packet_info: None,
            data: bytes,
            address: None,
            length: size,
            truncated: false,
        })
    }
}

impl Socket {
    pub fn subscribe_tcp_ready(
        &self,
        signal: &Arc<trames_shared::IoSignal>,
    ) -> Option<trames_shared::IoSubscription> {
        let mut fabric = match self.network.0.fabric.0.borrow_on(signal) {
            Ok(fabric) => fabric,
            Err(wait) => return Some(wait),
        };
        let node = fabric.nodes.get_mut(&self.network.0.key)?;
        let mut state = self.state.borrow_mut();
        let source = match state.connection {
            Connection::Listening => {
                if state.open_ready.is_none() {
                    let source = Arc::<trames_shared::Readiness>::default();
                    for &h in &state.handles {
                        node.sockets.get_mut::<tcp::Socket>(h).observe_io(Some(h));
                        node.tcp_waiters.insert(h, source.clone());
                    }
                    state.open_ready = Some(source);
                }
                state.open_ready.as_ref().unwrap()
            }
            Connection::Connecting => state.open_ready.get_or_insert_with(Default::default),
            Connection::Connected => {
                let h = *state.handles.first()?;
                node.tcp_waiters.entry(h).or_insert_with(|| {
                    node.sockets.get_mut::<tcp::Socket>(h).observe_io(Some(h));
                    Arc::default()
                })
            }
            _ => return None,
        };
        let source = source.clone();
        drop(state);
        drop(fabric);
        Some(source.subscribe(signal))
    }
    pub fn subscribe_udp_readable(
        &self,
        signal: &Arc<trames_shared::IoSignal>,
    ) -> Option<trames_shared::IoSubscription> {
        if self.kind != 2 {
            return None;
        }
        let mut fabric = match self.network.0.fabric.0.borrow_on(signal) {
            Ok(fabric) => fabric,
            Err(wait) => return Some(wait),
        };
        let node = fabric.nodes.get_mut(&self.network.0.key)?;
        let mut state = self.state.borrow_mut();
        if let Some(source) = state.udp_readable.clone() {
            drop(state);
            drop(fabric);
            return Some(source.subscribe(signal));
        }
        let source = state
            .udp_readable
            .get_or_insert_with(Default::default)
            .clone();
        let token = state.udp_bind_order;
        if token != 0 {
            node.udp_readers.insert(token, source.clone());
            for &handle in &state.handles {
                node.sockets
                    .get_mut::<udp::Socket>(handle)
                    .observe_readable(token);
            }
        }
        drop(state);
        drop(fabric);
        Some(source.subscribe(signal))
    }

    pub fn set_owner_uid(&self, uid: u32) {
        self.uid.set(uid);
    }
    fn route_source(&self, view: &crate::netdev::View, ip: IpAddr) -> Result<IpAddr> {
        view.source_for(ip, self.route_context())
    }
    fn route_context(&self) -> crate::netdev::RouteContext {
        let device = self.route_device.get();
        crate::netdev::RouteContext {
            mark: self.mark.get(),
            uid: self.uid.get(),
            device: (device != 0).then_some(device),
        }
    }
    pub fn info(&self) -> crate::SocketInfo {
        let fabric = self.network.0.fabric.0.borrow();
        let state = self.state.borrow();
        let mut code = if state.peer.is_some() { 1 } else { 7 };
        let (mut tx, mut rx) = (0, 0);
        if let Some(n) = fabric.nodes.get(&self.network.0.key) {
            for h in &state.handles {
                let (a, b) = match self.kind {
                    1 => {
                        let s = n.sockets.get::<tcp::Socket>(*h);
                        code = if state.connection == Connection::Listening {
                            10
                        } else {
                            match s.state() {
                                tcp::State::Established => 1,
                                tcp::State::SynSent => 2,
                                tcp::State::SynReceived => 3,
                                tcp::State::FinWait1 => 4,
                                tcp::State::FinWait2 => 5,
                                tcp::State::TimeWait => 6,
                                tcp::State::Closed => 7,
                                tcp::State::CloseWait => 8,
                                tcp::State::LastAck => 9,
                                tcp::State::Listen => 10,
                                tcp::State::Closing => 11,
                            }
                        };
                        (s.send_queue(), s.recv_queue())
                    }
                    2 => {
                        let s = n.sockets.get::<udp::Socket>(*h);
                        (s.send_queue(), s.recv_queue())
                    }
                    3 => {
                        let s = n.sockets.get::<icmp::Socket>(*h);
                        (s.send_queue(), s.recv_queue())
                    }
                    _ => {
                        let s = n.sockets.get::<raw::Socket>(*h);
                        (s.send_queue(), s.recv_queue())
                    }
                };
                tx += a;
                rx += b;
            }
        }
        crate::SocketInfo {
            namespace_id: 0, // Filled by the public socket wrapper.
            family: self.family,
            kind: if self.kind == 4 {
                3
            } else if self.kind == 3 {
                2
            } else {
                self.kind
            },
            protocol: self.protocol.into(),
            state: code,
            local: state.bound.map(|a| self.presented(a)),
            peer: state.peer.map(|a| self.presented(a)),
            tx_queue: Some(tx),
            rx_queue: Some(rx),
        }
    }
    pub fn fabric(&self) -> Fabric {
        self.network.0.fabric.clone()
    }
    pub fn poll_epoch(&self) -> [u64; 2] {
        self.epoch(&self.network.0.fabric.0.borrow())
    }
    fn epoch(&self, i: &Inner) -> [u64; 2] {
        i.nodes.get(&self.network.0.key).map_or([0; 2], |n| {
            let rx = n
                .links
                .iter()
                .fold(0u64, |s, l| s.wrapping_add(l.rx_packets));
            let tx = n
                .links
                .iter()
                .fold(0u64, |s, l| s.wrapping_add(l.tx_packets));
            [rx, rx.wrapping_add(tx)]
        })
    }
    pub fn address_size(&self) -> usize {
        if self.family == 2 {
            16
        } else {
            28
        }
    }
    fn normalize(&self, a: SocketAddr) -> Result<SocketAddr> {
        if a.is_ipv4() != (self.family == 2) {
            return Err(NetError(97));
        }
        if let SocketAddr::V6(v) = a {
            if v.scope_id() != 0
                && !(v.ip().is_multicast() && self.kind == 2)
                && !(v.ip().is_unicast_link_local() && self.route_device.get() == v.scope_id())
            {
                return Err(NetError(95));
            }
            if let Some(v4) = v.ip().to_ipv4_mapped() {
                if self.state.borrow().v6_only {
                    return Err(NetError(101));
                }
                return Ok(SocketAddr::new(v4.into(), v.port()));
            }
        }
        Ok(a)
    }
    fn udp_destination_address(&self, address: SocketAddr) -> Result<SocketAddr> {
        self.normalize(if self.family == 10 && address.is_ipv4() {
            self.presented(address)
        } else {
            address
        })
    }
    fn presented(&self, a: SocketAddr) -> SocketAddr {
        inet::presented(self.family, a)
    }
    fn wildcard(&self) -> SocketAddr {
        inet::wildcard(self.family)
    }
    fn own(&self, a: IpAddr) -> bool {
        if let Some(v) = self.network.0.routing.get() {
            return a.is_unspecified() || v.own(a);
        }
        a.is_unspecified()
            || (!self.network.is_isolated()
                && (a == IpAddr::V4(self.network.0.info.ipv4)
                    || a == IpAddr::V6(self.network.0.info.ipv6)))
            || self.network.0.loopback_up.get() && a.is_loopback()
    }
    fn destination(&self, a: SocketAddr) -> Result<()> {
        if a.port() == 0 && !matches!(self.kind, 3 | 4) {
            return Err(NetError(22));
        }
        self.destination_ip(a.ip())
    }
    pub(super) fn udp_too_big(&self, destination: SocketAddr, mtu: u32) -> NetError {
        let mut fabric = self.network.0.fabric.0.borrow_mut();
        let state = self.state.borrow();
        if state.udp_errors.as_ref().unwrap().too_big(destination, mtu) {
            if let Some(source) = &state.udp_readable {
                fabric.notifications.push(source.clone());
            }
        }
        NetError(90)
    }
    fn destination_ip(&self, v: IpAddr) -> Result<()> {
        self.destination_route::<false>(v).map(|_| ())
    }
    fn path_mtu(&self, destination: IpAddr) -> Result<u32> {
        self.destination_route::<true>(destination)
    }
    /// Validate the route once. Only MTU-aware operations read the selected link.
    fn destination_route<const WITH_MTU: bool>(&self, v: IpAddr) -> Result<u32> {
        if self.network.0.routing.get().is_none()
            && self.network.is_isolated()
            && (!v.is_loopback() || !self.network.0.loopback_up.get())
        {
            return Err(NetError(101));
        }
        if v.is_unspecified()
            || v.is_multicast()
            || matches!(v,IpAddr::V4(a) if a.is_broadcast() || a.octets()[0]>=240)
        {
            return Err(NetError(13));
        }
        if let Some(view) = self.network.0.routing.get() {
            let graph = view.graph.read().unwrap();
            // Resolve the namespace route before applying the egress policy.
            // An empty namespace has no route, even to a down loopback link.
            let (_, index, _) = graph.source_for(view.namespace, v, self.route_context())?;
            if self.network.0.mode == NetworkMode::Loopback && !graph.own(view.namespace, v) {
                return Err(NetError(13));
            }
            return if WITH_MTU {
                graph.link_mtu(view.namespace, index)
            } else {
                Ok(0)
            };
        }
        if self.network.0.mode == NetworkMode::Loopback && !self.own(v) {
            return Err(NetError(13));
        }
        if private_ip(v) && v != IpAddr::V4(v4(1)) && v != IpAddr::V6(v6(1)) {
            let i = self.network.0.fabric.0.borrow();
            if i.external.is_none()
                && !i
                    .nodes
                    .values()
                    .any(|n| v == IpAddr::V4(v4(n.id)) || v == IpAddr::V6(v6(n.id)))
            {
                return Err(NetError(113));
            }
        }
        Ok(if v.is_loopback() {
            65536
        } else {
            self.network.0.info.mtu
        })
    }
    fn addresses(&self, bound: SocketAddr) -> Vec<SocketAddr> {
        let state = self.state.borrow();
        if !bound.ip().is_unspecified() {
            return vec![bound];
        }
        if let Some(view) = self.network.0.routing.get() {
            let ips = view.addresses(false);
            return ips
                .into_iter()
                .filter(|a| {
                    a.ip.is_ipv4() == (self.family == 2) || (self.family == 10 && !state.v6_only)
                })
                .map(|a| SocketAddr::new(a.ip, bound.port()))
                .collect();
        }
        let info = self.network.0.info;
        let mut ips = if self.family == 2 {
            vec![IpAddr::V4(info.ipv4), Ipv4Addr::LOCALHOST.into()]
        } else {
            vec![IpAddr::V6(info.ipv6), Ipv6Addr::LOCALHOST.into()]
        };
        if self.family == 10 && !state.v6_only {
            ips.extend([IpAddr::V4(info.ipv4), Ipv4Addr::LOCALHOST.into()]);
        }
        // Wildcard bindings belong to the namespace, even while lo is down.
        // Keep their loopback handles ready for a later LinkSetUp; packet
        // delivery is gated by the live interface state in the fabric.
        ips.retain(|a| !self.network.is_isolated() || a.is_loopback());
        ips.into_iter()
            .map(|ip| SocketAddr::new(ip, bound.port()))
            .collect()
    }
    fn port_free(&self, address: SocketAddr, usage: PortUse) -> bool {
        let i = self.network.0.fabric.0.borrow();
        let Some(n) = i.nodes.get(&self.network.0.key) else {
            return false;
        };
        self.port_slot(n, address, usage).is_some()
    }
    fn port_slot(&self, n: &Node, address: SocketAddr, usage: PortUse) -> Option<PortSlot> {
        let own = self.state.borrow();
        let dual = self.family == 10 && !own.v6_only;
        let reuse_bind = self.kind == 1
            && usage == PortUse::Bind
            && own.reuse_port
            && n.tcp_binds
                .get(&address.port())
                .and_then(|bucket| bucket.reuse.as_ref())
                .is_some_and(|owner| owner.admits(self.uid.get(), address, dual));
        let mut udp_owner = None;
        let free = n
            .registry
            .iter()
            .take(if self.kind == 3 { 0 } else { usize::MAX })
            .chain(
                n.icmp_identifiers
                    .get(&address.port())
                    .into_iter()
                    .flatten()
                    .take(if self.kind == 3 { usize::MAX } else { 0 }),
            )
            .filter_map(Weak::upgrade)
            .filter(|s| !core::ptr::eq(s.as_ref(), self.meta.as_ref()) && s.kind == self.kind)
            .all(|s| {
                let other = s.state.borrow();
                let Some(bound) = other.bound else {
                    return true;
                };
                if !addresses_overlap(address, dual, bound, s.family == 10 && !other.v6_only)
                    || own.device.zip(other.device).is_some_and(|(a, b)| a != b)
                {
                    return true;
                }
                if reuse_bind && other.tcp_bind_port != 0 {
                    return true;
                }
                if usage == PortUse::Listen && other.connection != Connection::Listening {
                    return true;
                }
                if let PortUse::Connect(peer, _) = usage {
                    // An implicit active open reserves its four-tuple. An
                    // explicitly bound port or listener still owns its bind.
                    return other.requested_bind.is_none()
                        && other.peer.is_some_and(|remote| remote != peer);
                }
                if usage == PortUse::Ephemeral {
                    return false;
                }
                let reusable_port =
                    own.reuse_port && other.reuse_port && self.uid.get() == s.uid.get();
                if usage == PortUse::Bind
                    && own.reuse
                    && other.reuse
                    && (self.kind == 2 || other.connection != Connection::Listening)
                {
                    return true;
                }
                if self.kind == 2 && own.reuse_port {
                    // Linux UDP walks the port chain newest binding first. The
                    // first overlap not admitted by REUSEADDR decides REUSEPORT.
                    if udp_owner.is_none_or(|(order, _)| other.udp_bind_order > order) {
                        udp_owner = Some((other.udp_bind_order, reusable_port));
                    }
                    return true;
                }
                reusable_port
            });
        if !free || self.kind != 1 || usage == PortUse::Listen {
            return (free && udp_owner.is_none_or(|(_, reusable)| reusable))
                .then_some(PortSlot::Free);
        }
        let mut slot = PortSlot::Free;
        for (index, entry) in n.detached.iter().enumerate() {
            if usage == PortUse::Bind && own.reuse && entry.reuse_addr
                || own.device.zip(entry.device).is_some_and(|(a, b)| a != b)
            {
                continue;
            }
            let socket = n.sockets.get::<tcp::Socket>(entry.handle);
            if socket.state() == tcp::State::Closed
                || socket
                    .local_endpoint()
                    .is_none_or(|ep| !addresses_overlap(address, dual, ep, false))
            {
                continue;
            }
            if let PortUse::Connect(peer, now) = usage {
                if socket.remote_endpoint() != Some(peer) {
                    continue;
                }
                if address.ip().is_loopback() && peer.ip().is_loopback() {
                    slot = PortSlot::Recycle(index, socket.loopback_reuse_sequence(now)?);
                    continue;
                }
            }
            return None;
        }
        Some(slot)
    }
    fn choose_port(
        &self,
        n: &Node,
        ip: IpAddr,
        usage: PortUse,
        pairs: Option<u16>,
    ) -> Result<(u16, PortSlot)> {
        // Ping identifiers use their full nonzero 16-bit space, independently
        // of the TCP/UDP ip_local_port_range sysctl.
        let range = if self.kind == 3 {
            [1, u16::MAX]
        } else {
            self.network.port_range()
        };
        let cursor = &self.network.0.ephemeral_port;
        // Consecutive ports already stripe a burst to one peer. For a new
        // peer, start at a port that continues the previous queue rotation.
        // A hint only changes search order. Every port remains eligible and
        // undergoes the same bind, four-tuple and TIME_WAIT checks.
        let preferred = match (usage, pairs, n.next_tcp_pair) {
            (PortUse::Connect(peer, _), Some(width), Some(next)) => {
                let [low, high] = range;
                let first = cursor.get();
                if (low..=high).contains(&first) {
                    (first..=high)
                        .chain(low..first)
                        // The stripe starts over at a 256-port boundary.
                        // Allow a second stripe if the first is split.
                        .take(2 * usize::from(width))
                        .find(|&port| {
                            let tuple = Tuple {
                                source: SocketAddr::new(ip, port),
                                destination: peer,
                            };
                            crate::virtio::tcp_pair(width, tuple) == next
                        })
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some(slot) = choose_ephemeral(cursor, range, preferred, |p| {
            self.port_slot(n, SocketAddr::new(ip, p), usage)
        })? {
            return Ok(slot);
        }
        Err(NetError(if matches!(usage, PortUse::Connect(..)) {
            99
        } else {
            98
        }))
    }
    // Port ownership lives on the fabric node. Keep that object's custody
    // from conflict detection through publishing handles and socket metadata.
    // A separate bind lock would invert the order for an admitted caller.
    pub fn bind(&self, a: SocketAddr) -> Result<()> {
        let _binding = self.network.0.fabric.0.transaction();
        if let SocketAddr::V6(mut scoped) = a {
            let multicast_scope = self.family == 10
                && self.kind == 2
                && scoped.ip().is_multicast()
                && matches!(scoped.ip().octets()[1] & 15, 1 | 2);
            if scoped.ip().is_unicast_link_local() || multicast_scope {
                let previous = self.state.borrow().device;
                let index = if scoped.scope_id() != 0 {
                    scoped.scope_id()
                } else {
                    previous.ok_or(NetError(22))?
                };
                let view = self.network.0.routing.get().ok_or(NetError(19))?;
                let device = view.graph.read().unwrap().device(view.namespace, index)?;
                if !multicast_scope
                    && !self.ipv6_nonlocal_bind()
                    && !device
                        .addresses
                        .iter()
                        .any(|address| address.ip == *scoped.ip())
                {
                    return Err(NetError(99));
                }
                scoped.set_scope_id(index);
                self.state.borrow_mut().device = Some(index);
                self.route_device.set(index);
                let result = self.bind_locked(scoped.into(), true);
                if result.is_err() {
                    self.state.borrow_mut().device = previous;
                    self.route_device.set(previous.unwrap_or(0));
                }
                return result;
            }
        }
        self.bind_locked(a, true)
    }
    fn ipv6_nonlocal_bind(&self) -> bool {
        self.network
            .0
            .routing
            .get()
            .is_some_and(|view| view.ip_settings.get(crate::IpSysctl::Ipv6NonlocalBind) != 0)
    }
    pub(super) fn ensure_bound(&self) -> Result<()> {
        let _binding = self.network.0.fabric.0.transaction();
        if self.state.borrow().bound.is_some() {
            return Ok(());
        }
        let requested = self
            .state
            .borrow()
            .requested_bind
            .unwrap_or_else(|| self.wildcard());
        self.bind_locked(self.presented(requested), false)
            .map_err(|error| {
                if self.kind == 3 && error == NetError(98) {
                    NetError(11)
                } else {
                    error
                }
            })
    }
    pub(super) fn open_raw(&self) -> Result<()> {
        let mut i = self.network.0.fabric.0.borrow_mut();
        let n = i.nodes.get_mut(&self.network.0.key).ok_or(NetError(100))?;
        let mut socket = raw::Socket::new(self.family == 10, self.protocol, 16, BUFFER);
        socket.set_mark(self.mark.get());
        socket.set_allow_oversized_receive(true);
        socket.observe_errors(Arc::new(raw_errors::Receiver(Arc::downgrade(&self.meta))));
        self.state.borrow_mut().handles = vec![n.sockets.add(socket)];
        Ok(())
    }
    fn bind_locked(&self, a: SocketAddr, explicit: bool) -> Result<()> {
        self.fabric().advance(Some(self.network.0.key));
        if self.family == 10 && a.is_ipv4() {
            return Err(NetError(22));
        }
        let requested = self.normalize(a)?;
        let mut a = requested;
        if self.network.0.finished.get() {
            return Err(NetError(100));
        }
        if self.state.borrow().bound.is_some() {
            return Err(NetError(22));
        }
        if self.kind == 3 {
            match a.ip() {
                IpAddr::V6(ip) if ip.is_multicast() || ip.to_ipv4_mapped().is_some() => {
                    return Err(NetError(22));
                }
                IpAddr::V4(ip) if self.udp_group(ip.into()) => return Err(NetError(99)),
                _ => {}
            }
        }
        if !(self.own(a.ip())
            || (self.kind == 2 || self.raw_udp()) && self.udp_group(a.ip())
            || a.is_ipv6() && self.ipv6_nonlocal_bind())
        {
            return Err(NetError(99));
        }
        if self.kind == 4 {
            a.set_port(0);
        } else if a.port() == 0 {
            let fabric = self.network.0.fabric.0.borrow();
            let node = fabric.nodes.get(&self.network.0.key).ok_or(NetError(100))?;
            // UDP bind(0) uses the ordinary overlap and reuse rules while
            // scanning the range. TCP bind(0) reserves an unused port.
            let usage = if self.kind == 2 {
                PortUse::Bind
            } else {
                PortUse::Ephemeral
            };
            a.set_port(self.choose_port(node, a.ip(), usage, None)?.0);
        } else if !self.port_free(a, PortUse::Bind) {
            return Err(NetError(98));
        }
        if self.kind == 3 {
            let mut i = self.network.0.fabric.0.borrow_mut();
            let n = i.nodes.get_mut(&self.network.0.key).ok_or(NetError(100))?;
            let mut s = icmp::Socket::new_owned(16, BUFFER);
            s.observe_errors(Arc::new(raw_errors::Receiver(Arc::downgrade(&self.meta))));
            s.set_hop_limit(Some(self.state.borrow().hop_limit));
            s.bind(a.port()).map_err(|_| NetError(22))?;
            self.state.borrow_mut().handles = vec![n.sockets.add(s)];
        }
        if self.kind == 4 && self.state.borrow().handles.is_empty() {
            self.open_raw()?;
        }
        if self.kind == 2 {
            let addresses = self.addresses(a);
            let mut i = self.network.0.fabric.0.borrow_mut();
            let n = i.nodes.get_mut(&self.network.0.key).ok_or(NetError(100))?;
            n.udp_bind_order += 1;
            let mut state = self.state.borrow_mut();
            state.udp_bind_order = n.udp_bind_order;
            if let Some(source) = &state.udp_readable {
                n.udp_readers.insert(state.udp_bind_order, source.clone());
            }
            state.udp_group = state.reuse_port.then(|| self.reuse_port_group());
            let specific = !a.ip().is_unspecified();
            for (index, address) in addresses.into_iter().enumerate() {
                if let Some(handle) = state.handles.get(index) {
                    state.bind_udp_handle(
                        n.sockets.get_mut::<udp::Socket>(*handle),
                        address,
                        specific,
                    )?;
                } else {
                    let socket = state.bound_udp_handle(address, specific)?;
                    state.handles.push(n.sockets.add(socket));
                }
            }
        }
        if self.kind == 1 {
            // Keep this in the same fabric transaction as publishing the binding.
            let mut fabric = self.network.0.fabric.0.borrow_mut();
            let n = fabric
                .nodes
                .get_mut(&self.network.0.key)
                .ok_or(NetError(100))?;
            let mut state = self.state.borrow_mut();
            let bucket = n.tcp_binds.entry(a.port()).or_insert(TcpBindBucket {
                owners: 0,
                reuse: None,
            });
            bucket.record(
                state.reuse_port,
                self.uid.get(),
                a,
                self.family == 10 && !state.v6_only,
            );
            bucket.owners += 1;
            state.tcp_bind_port = a.port();
            state.bound = Some(a);
            state.requested_bind = explicit.then_some(requested);
            return Ok(());
        }
        let mut state = self.state.borrow_mut();
        if explicit {
            state.requested_bind = Some(requested);
        }
        state.bound = Some(a);
        drop(state);
        if self.kind == 3 {
            let mut fabric = self.network.0.fabric.0.borrow_mut();
            let n = fabric
                .nodes
                .get_mut(&self.network.0.key)
                .ok_or(NetError(100))?;
            n.icmp_identifiers
                .entry(a.port())
                .or_default()
                .push(Arc::downgrade(&self.meta));
        }
        Ok(())
    }
    pub(crate) fn preflight_listen(&self, _backlog: u32) -> Result<()> {
        if self.kind != 1 {
            return Err(NetError(95));
        }
        let state = self.state.borrow();
        if state.connection == Connection::Listening {
            return Ok(());
        }
        if state.connection != Connection::Idle {
            return Err(NetError(22));
        }
        let bound = state.bound.ok_or(NetError(22))?;
        drop(state);
        if !self.state.borrow().shared_tcp_binding || self.port_free(bound, PortUse::Listen) {
            Ok(())
        } else {
            Err(NetError(98))
        }
    }
    // Keep completed and half-open children even when the new limit is
    // smaller. Only idle slots can be removed. Grow lazily after each SYN.
    fn resize_listener(&self, backlog: usize) -> Result<()> {
        let mut fabric = self.network.0.fabric.0.borrow_mut();
        let n = fabric
            .nodes
            .get_mut(&self.network.0.key)
            .ok_or(NetError(100))?;
        let mut state = self.state.borrow_mut();
        if state.connection != Connection::Listening {
            return Err(NetError(22));
        }
        if state.backlog == backlog {
            return Ok(());
        }
        let mut addresses = BTreeMap::new();
        for &handle in &state.handles {
            let slot = n.sockets.get::<tcp::Socket>(handle);
            let local = slot.listen_endpoint().addr.expect("per-address listener");
            let entry = addresses.entry(local).or_insert((0usize, None));
            if slot.is_listening() {
                entry.1 = Some(handle);
            } else {
                entry.0 += 1;
            }
        }
        let port = state.bound.expect("bound listener").port();
        for (ip, (pending, idle)) in addresses {
            let ep = SocketAddr::new(ip, port);
            if let Some(handle) = idle {
                if pending >= backlog {
                    state.handles.retain(|&h| h != handle);
                    n.tcp_waiters.remove(&handle);
                    n.sockets.remove(handle);
                } else {
                    // Same endpoint updates capacity without resetting the slot.
                    n.sockets
                        .get_mut::<tcp::Socket>(handle)
                        .listen_queued(ep, backlog)
                        .map_err(|_| NetError(22))?;
                }
            } else if pending < backlog {
                let mut slot = state.new_tcp_socket(self.mark.get(), n.port.ip_settings.as_deref());
                slot.listen_queued(ep, backlog).map_err(|_| NetError(22))?;
                state.add_listener_slot(slot, &mut n.sockets, &mut n.tcp_waiters);
            }
        }
        if state.backlog == 1 && backlog > 1 {
            n.growing_listeners.push(Arc::downgrade(&self.meta));
        } else if state.backlog > 1 && backlog == 1 {
            n.growing_listeners
                .retain(|w| w.as_ptr() != Arc::as_ptr(&self.meta));
        }
        state.backlog = backlog;
        Ok(())
    }

    pub fn listen(&self, backlog: u32) -> Result<()> {
        if self.kind != 1 {
            return Err(NetError(95));
        }
        // The Linux accept queue is full once the count exceeds sk_max_ack_backlog.
        let backlog = backlog as usize + 1;
        let state = self.state.borrow();
        match state.connection {
            Connection::Listening => {
                drop(state);
                return self.resize_listener(backlog);
            }
            Connection::Idle => {}
            _ => return Err(NetError(22)),
        }
        let bound = state.bound;
        drop(state);
        let bound = match bound {
            Some(address) => address,
            None => {
                // An unbound Linux TCP listener acquires an ephemeral port
                // in its own network namespace on the first listen.
                self.ensure_bound()?;
                self.state.borrow().bound.ok_or(NetError(22))?
            }
        };
        let shared = self.state.borrow().shared_tcp_binding;
        let _binding = shared.then(|| self.network.0.fabric.0.transaction());
        if shared && !self.port_free(bound, PortUse::Listen) {
            return Err(NetError(98));
        }
        let addresses = self.addresses(bound);
        let mut i = self.network.0.fabric.0.borrow_mut();
        let n = i.nodes.get_mut(&self.network.0.key).ok_or(NetError(100))?;
        let mut state = self.state.borrow_mut();
        if state.reuse_port {
            n.next_listener += 1;
            state.listener_rank = n.next_listener;
        }
        if backlog > 1 {
            n.growing_listeners.push(Arc::downgrade(&self.meta));
        }
        for a in addresses {
            let mut socket = state.new_tcp_socket(self.mark.get(), n.port.ip_settings.as_deref());
            socket.listen_queued(a, backlog).map_err(|_| NetError(22))?;
            state.add_listener_slot(socket, &mut n.sockets, &mut n.tcp_waiters);
        }
        // listen takes the port again with the socket's current reuse options.
        if let Some(bucket) = n.tcp_binds.get_mut(&state.tcp_bind_port) {
            bucket.record(
                state.reuse_port,
                self.uid.get(),
                bound,
                self.family == 10 && !state.v6_only,
            );
        }
        state.connection = Connection::Listening;
        state.read_closed = false;
        state.write_closed = false;
        state.backlog = backlog;
        Ok(())
    }
    pub fn accept(&self) -> Result<(Arc<Socket>, SocketAddr)> {
        if self.kind != 1 {
            return Err(NetError(95));
        }
        let reservation = self.network.reserve()?;
        let mut i = self.network.0.fabric.0.borrow_mut();
        i.observe();
        let n = i.nodes.get_mut(&self.network.0.key).ok_or(NetError(100))?;
        let mut state = self.state.borrow_mut();
        if state.connection != Connection::Listening {
            return Err(NetError(22));
        }
        let index = state
            .handles
            .iter()
            .position(|h| n.sockets.get::<tcp::Socket>(*h).accept_ready())
            .ok_or(NetError(11))?;
        let handle = state.handles.swap_remove(index);
        let s = n.sockets.get_mut::<tcp::Socket>(handle);
        let (local, peer) = s.accept_endpoints().expect("ready passive child");
        let connected = s.state() != tcp::State::Closed;
        let listen_address = s.listen_endpoint().addr.expect("per-address listener");
        let receive_filter = s.receive_filter();
        s.leave_accept_queue();
        if state.open_ready.is_some() {
            s.observe_io(None);
            n.tcp_waiters.remove(&handle);
        }
        let mut occupied = 0;
        let has_idle = state.handles.iter().any(|&other| {
            let slot = n.sockets.get::<tcp::Socket>(other);
            if slot.listen_endpoint().addr != Some(listen_address) {
                return false;
            }
            occupied += 1;
            slot.is_listening()
        });
        if !has_idle && occupied < state.backlog {
            let mut replacement =
                state.new_tcp_socket(self.mark.get(), n.port.ip_settings.as_deref());
            replacement
                .listen_queued(SocketAddr::new(listen_address, local.port()), state.backlog)
                .map_err(|_| NetError(22))?;
            state.add_listener_slot(replacement, &mut n.sockets, &mut n.tcp_waiters);
        }
        let accepted = State {
            handles: vec![handle],
            connection: Connection::Connected,
            bound: Some(local),
            peer: connected.then_some(peer),
            error: None,
            connect_result_pending: false,
            read_closed: false,
            write_closed: false,
            v6_only: state.v6_only,
            reuse: state.reuse,
            reuse_port: state.reuse_port,
            listener_rank: 0,
            shared_tcp_binding: state.shared_tcp_binding,
            tcp_bind_port: 0,
            udp_bind_order: 0,
            requested_bind: None,
            udp_readable: None,
            open_ready: None,
            receive_filter,
            udp_errors: None,
            udp_group: None,
            nodelay: state.nodelay,
            cork: state.cork,
            max_segment: state.max_segment,
            quick_ack: state.quick_ack,
            congestion: state.congestion,
            fin_wait_seconds: state.fin_wait_seconds,
            syn_retries: state.syn_retries,
            defer_accept_secs: state.defer_accept_secs,
            user_timeout_ms: state.user_timeout_ms,
            window_clamp: state.window_clamp,
            max_pacing_rate: state.max_pacing_rate,
            buffer_locked: state.buffer_locked,
            linger_closing: false,
            receive_inq: state.receive_inq,
            receive_low_water: state.receive_low_water,
            oob_inline: state.oob_inline,
            no_check: state.no_check,
            udp_gro: false,
            udp_segment: 0,
            pending_udp: None,
            timestamp_option: state.timestamp_option,
            last_packet_ns: None,
            keepalive: state.keepalive,
            keep_idle: state.keep_idle,
            keep_interval: state.keep_interval,
            keep_count: state.keep_count,
            backlog: 1,
            hop_limit: state.hop_limit,
            receive_hops: state.receive_hops,
            ipv4_pmtu: state.ipv4_pmtu,
            ipv6_pmtu: state.ipv6_pmtu,
            udp_options: state.udp_options,
            last_hop: None,
            broadcast: state.broadcast,
            multicast: None,
            icmp_filter: state.icmp_filter,
            icmp6_filter: state.icmp6_filter,
            raw_checksum: state.raw_checksum,
            header_included: state.header_included,
            hop_message: state.hop_message,
            device: state.device,
            raw_identifiers: alloc::collections::BTreeSet::new(),
            receive_buffer: state.receive_buffer,
            send_buffer: state.send_buffer,
        };
        drop(state);
        drop(i);
        let socket = self.network.wrap(self.family, 1, 6, accepted, reservation);
        socket.linger_policy.set(self.linger_policy.get());
        socket.uid.set(self.uid.get());
        socket.mark.set(self.mark.get());
        socket.route_device.set(self.route_device.get());
        if connected {
            self.network
                .0
                .fabric
                .0
                .borrow_mut()
                .pair_tcp(&socket, local, peer, handle);
        }
        Ok((socket, self.presented(peer)))
    }
    pub fn disconnect_udp(&self) -> Result<()> {
        if self.kind != 2 {
            return Err(NetError(97));
        }
        let mut fabric = self.network.0.fabric.0.borrow_mut();
        let node = fabric
            .nodes
            .get_mut(&self.network.0.key)
            .ok_or(NetError(100))?;
        let mut state = self.state.borrow_mut();
        state.peer = None;
        state.connection = Connection::Idle;
        state.device = None;
        self.route_device.set(0);
        let explicit = state.requested_bind.filter(|a| a.port() != 0);
        if explicit.is_none() {
            node.udp_readers.remove(&state.udp_bind_order);
            state.udp_bind_order = 0;
        }
        for &h in &state.handles {
            let s = node.sockets.get_mut::<udp::Socket>(h);
            if explicit.is_some() {
                s.set_receive_peer(None);
            } else {
                s.release_binding();
            }
        }
        state.bound = explicit;
        Ok(())
    }
    pub fn connect(&self, a: SocketAddr) -> Result<()> {
        // Dual-stack UDP accepts a sockaddr_in directly on connect (glibc
        // probes available address families this way).
        let a = if self.kind == 2 {
            self.udp_destination_address(a)?
        } else {
            self.normalize(a)?
        };
        let a = inet::destination(a);
        // UDP connect is also Linux's source-route probe: a zero destination
        // port selects the source without establishing a getpeername peer.
        let group_source = if (self.kind == 2 || self.raw_udp()) && self.udp_group(a.ip()) {
            Some(self.group_source(a, None)?.1)
        } else {
            None
        };
        if group_source.is_none() {
            if self.kind == 2 || self.kind == 1 && a.port() == 0 {
                self.destination_ip(a.ip())?;
            } else {
                self.destination(a)?;
            }
        }
        let mut state = self.state.borrow_mut();
        if self.kind == 1 && state.existing_tcp_connect()? {
            return Ok(());
        }
        if self.family == 10 && matches!(self.kind, 1 | 2) {
            if let Some(local) = state.requested_bind.filter(|b| !b.ip().is_unspecified()) {
                if local.is_ipv4() != a.is_ipv4() {
                    return Err(NetError(if a.is_ipv4() { 101 } else { 97 }));
                }
            }
        }
        let bound = state.bound;
        drop(state);
        if self.kind != 1 && bound.is_none() {
            self.ensure_bound()?;
        }
        if self.kind != 1 {
            let mut fabric = self.network.0.fabric.0.borrow_mut();
            let mut s = self.state.borrow_mut();
            if (self.kind == 2 || self.raw_transport())
                && s.requested_bind.is_none_or(|b| b.ip().is_unspecified())
            {
                let source = if let Some(source) = group_source {
                    source
                } else if let Some(view) = self.network.0.routing.get() {
                    self.route_source(view, a.ip())?
                } else if a.ip().is_loopback() {
                    if a.is_ipv4() {
                        Ipv4Addr::LOCALHOST.into()
                    } else {
                        Ipv6Addr::LOCALHOST.into()
                    }
                } else if a.is_ipv4() {
                    self.network.0.info.ipv4.into()
                } else {
                    self.network.0.info.ipv6.into()
                };
                s.bound.as_mut().unwrap().set_ip(source);
            }
            if self.kind == 2 {
                let node = fabric
                    .nodes
                    .get_mut(&self.network.0.key)
                    .ok_or(NetError(100))?;
                for handle in &s.handles {
                    node.sockets
                        .get_mut::<udp::Socket>(*handle)
                        .set_receive_peer((a.port() != 0).then_some(a));
                }
            }
            s.peer = Some(a);
            s.connection = Connection::Connected;
            return Ok(());
        }
        let binding = bound
            .is_none()
            .then(|| self.network.0.fabric.0.transaction());
        let mut bound = self.state.borrow().bound.unwrap_or_else(|| self.wildcard());
        if bound.ip().is_unspecified() {
            bound.set_ip(if let Some(view) = self.network.0.routing.get() {
                self.route_source(view, a.ip())?
            } else if a.ip().is_loopback() {
                if a.is_ipv4() {
                    Ipv4Addr::LOCALHOST.into()
                } else {
                    Ipv6Addr::LOCALHOST.into()
                }
            } else if a.is_ipv4() {
                self.network.0.info.ipv4.into()
            } else {
                self.network.0.info.ipv6.into()
            });
        }
        if bound.is_ipv4() != a.is_ipv4() {
            return Err(NetError(97));
        }
        if bound.ip().is_loopback() != a.ip().is_loopback() {
            return Err(NetError(99));
        }
        let mut i = self.network.0.fabric.0.borrow_mut();
        if binding.is_some() {
            i.observe();
        }
        let now = i.now();
        // A preceding bind(0) has already selected a port. Leave it
        // intact but count its owner when placing subsequent flows.
        // Gateway services are pinned to pair zero by the device ABI.
        let pairs = if !gateway_ip(a.ip()) {
            i.external
                .as_ref()
                .and_then(|link| link.tcp_pairs(bound, a))
        } else {
            None
        };
        let n = i.nodes.get_mut(&self.network.0.key).ok_or(NetError(100))?;
        // Recheck after entering the fabric transaction if another opener
        // raced the route lookup on this descriptor.
        if self.state.borrow_mut().existing_tcp_connect()? {
            return Ok(());
        }
        let slot = if bound.port() == 0 {
            let (port, slot) = self.choose_port(n, bound.ip(), PortUse::Connect(a, now), pairs)?;
            bound.set_port(port);
            slot
        } else {
            PortSlot::Free
        };
        let mut state = self.state.borrow_mut();
        if state.shared_tcp_binding
            && state.requested_bind.is_some()
            && n.sockets
                .tcp_flow(now, bound, a, state.device.unwrap_or(0))
                .is_some()
        {
            return Err(NetError(99));
        }
        n.opening.try_reserve(1).map_err(|_| NetError(12))?;
        let mut s = state.new_tcp_socket(self.mark.get(), n.port.ip_settings.as_deref());
        s.connect(n.iface.context(), a, bound)
            .map_err(|_| NetError(22))?;
        if let Some(width) = pairs {
            let pair = crate::virtio::tcp_pair(
                width,
                Tuple {
                    source: bound,
                    destination: a,
                },
            );
            n.next_tcp_pair = Some((pair + 1) % width);
        }
        if let PortSlot::Recycle(index, sequence) = slot {
            s.inherit_time_wait_sequence(sequence);
            n.sockets.remove(n.detached.swap_remove(index).handle);
        }
        state.handles.push(n.sockets.add(s));
        state.bound = Some(bound);
        state.peer = Some(a);
        state.connect_result_pending = true;
        state.connection = Connection::Connecting;
        n.opening.push(Arc::downgrade(&self.meta));
        n.dirty = true;
        drop(state);
        // Submit the active open once. With a protocol executor, leave the
        // handshake to its normal input turn, after releasing the caller's
        // descriptor and transport. Standalone fabrics drive their own I/O.
        i.driver_dirty = true;
        i.observe();
        Err(NetError(115))
    }
    pub fn connect_complete(&self) -> Result<bool> {
        self.network.0.fabric.0.borrow_mut().observe();
        match self.state.borrow().connection {
            Connection::Connecting => Ok(false),
            Connection::Connected => Ok(true),
            Connection::Failed(e) => Err(NetError(e)),
            _ => Err(NetError(107)),
        }
    }
    pub fn resume_connect(&self) -> Result<bool> {
        let r = self.connect_complete();
        let mut s = self.state.borrow_mut();
        if !matches!(r, Ok(false)) {
            s.connect_result_pending = false;
            if matches!(s.connection, Connection::Failed(_)) {
                s.connection = Connection::Idle;
                s.error = None;
            }
        }
        r
    }
    pub fn local_addr(&self) -> Result<SocketAddr> {
        let state = self.state.borrow();
        let mut addr = self.presented(
            state
                .bound
                .or(state.requested_bind)
                .unwrap_or_else(|| self.wildcard()),
        );
        if self.raw_transport() {
            addr.set_port(u16::from(self.protocol));
        }
        Ok(addr)
    }
    pub fn peer_addr(&self) -> Result<SocketAddr> {
        self.state
            .borrow()
            .peer
            .filter(|a| !self.raw_transport() && (self.kind != 2 || a.port() != 0))
            .map(|a| self.presented(a))
            .ok_or(NetError(107))
    }
    pub fn shutdown(&self, how: u32) -> Result<()> {
        if how > 2 {
            return Err(NetError(22));
        }
        let mut i = self.network.0.fabric.0.borrow_mut();
        let now = i.now();
        let n = i.nodes.get_mut(&self.network.0.key).ok_or(NetError(100))?;
        let mut state = self.state.borrow_mut();
        if self.kind == 1 {
            match state.connection {
                Connection::Listening | Connection::Connecting => {
                    if state.connection == Connection::Listening && how == 1 {
                        return Ok(());
                    }
                    if state.connection == Connection::Listening && state.backlog > 1 {
                        n.growing_listeners
                            .retain(|weak| weak.as_ptr() != Arc::as_ptr(&self.meta));
                    }
                    for &handle in &state.handles {
                        let socket = n.sockets.get_mut::<tcp::Socket>(handle);
                        socket.leave_accept_queue();
                        socket.abort_with_context(n.iface.context());
                    }
                    n.iface.poll(now, &mut n.port, &mut n.sockets);
                    for handle in state.handles.drain(..) {
                        n.tcp_waiters.remove(&handle);
                        n.sockets.remove(handle);
                    }
                    if state.connection == Connection::Connecting {
                        n.opening.retain(|w| w.as_ptr() != Arc::as_ptr(&self.meta));
                        state.fail_connect(104, &mut n.tcp_binds);
                    } else {
                        state.connection = Connection::Idle;
                    }
                    n.dirty = true;
                    if let Some(source) = state.open_ready.take() {
                        i.notifications.push(source);
                    }
                    drop(state);
                    i.tick();
                    return Ok(());
                }
                Connection::Connected
                    if matches!(
                        n.sockets.get::<tcp::Socket>(state.handles[0]).state(),
                        tcp::State::Closed | tcp::State::TimeWait
                    ) =>
                {
                    return Err(NetError(107));
                }
                _ => {}
            }
        }
        let connected = state.connection == Connection::Connected;
        if self.raw_transport() && connected {
            return Ok(());
        }
        if !connected && self.kind != 2 {
            return Err(NetError(107));
        }
        let changed = (how != 1 && !state.read_closed) || (how != 0 && !state.write_closed);
        if how != 1 {
            state.read_closed = true;
        }
        if how != 0 {
            state.write_closed = true;
            if self.kind == 1 {
                n.sockets.get_mut::<tcp::Socket>(state.handles[0]).close();
                n.dirty = true;
            }
        }
        // A local half-close makes a parked syscall runnable even if a
        // zero window prevents FIN transmission or the peer stays idle.
        // Publish through the same post-unlock path as protocol changes.
        if self.kind == 1 && changed {
            if let Some(source) = n.tcp_waiters.get(&state.handles[0]).cloned() {
                i.notifications.push(source);
            }
        }
        if how != 1 {
            if let Some(source) = &state.udp_readable {
                i.notifications.push(source.clone());
            }
        }
        drop(state);
        drop(i);
        self.fabric().advance(Some(self.network.0.key));
        if connected {
            Ok(())
        } else {
            Err(NetError(107))
        }
    }
    // The caller has already progressed the original fabric. Never reacquire
    // it here just to recheck the same connection/error state.
    fn before_io(&self) -> Result<()> {
        let mut s = self.state.borrow_mut();
        if s.connection == Connection::Connecting {
            return Err(NetError(11));
        }
        if let Some(e) = s.error.take() {
            return Err(NetError(e));
        }
        Ok(())
    }
    fn append_udp(
        &self,
        bytes: &[u8],
        destination: SocketAddr,
        control: crate::DatagramControl,
        more: bool,
        first: bool,
    ) -> Result<Option<Box<PendingUdp>>> {
        if first {
            if destination.port() == 0 {
                return Err(NetError(22));
            }
            if self.udp_group(destination.ip()) {
                self.group_source(destination, control.packet_info)?;
            } else {
                self.destination(destination)?;
            }
            self.ensure_bound()?;
        }
        let mut state = self.state.borrow_mut();
        if state.write_closed {
            return Err(NetError(32));
        }
        let mut message = state.pending_udp.take().unwrap_or_else(|| {
            Box::new(PendingUdp {
                destination,
                control,
                data: Vec::new(),
            })
        });
        // A failed append discards the partial datagram. Even a zero-byte
        // first fragment owns a destination until it is flushed.
        let max = if message.destination.is_ipv4() {
            65507
        } else {
            65527
        };
        if bytes.len() > max - message.data.len() {
            return Err(NetError(90));
        }
        message.data.extend_from_slice(bytes);
        if more || state.cork {
            state.pending_udp = Some(message);
            Ok(None)
        } else {
            Ok(Some(message))
        }
    }

    fn set_udp_cork(&self, enabled: bool) -> Result<()> {
        let message = {
            let mut state = self.state.borrow_mut();
            state.cork = enabled;
            if enabled {
                return Ok(());
            }
            state.pending_udp.take()
        };
        if let Some(message) = message {
            self.send_control(&message.data, 0, Some(message.destination), message.control)?;
        }
        Ok(())
    }

    pub fn send(&self, bytes: &[u8], flags: u32, destination: Option<SocketAddr>) -> Result<usize> {
        self.send_control(bytes, flags, destination, Default::default())
    }
    pub fn send_control(
        &self,
        bytes: &[u8],
        flags: u32,
        destination: Option<SocketAddr>,
        control: crate::DatagramControl,
    ) -> Result<usize> {
        self.send_control_inner(bytes, flags, destination, control, false)
    }
    pub(crate) fn can_batch_udp(&self) -> bool {
        self.network.0.fabric.0.borrow().private_gateway().is_some()
    }
    pub(crate) fn flush_udp_batch(&self) {
        let mut i = self.network.0.fabric.0.borrow_mut();
        i.tick();
        if i.udp_pressure {
            i.handoff_udp();
        }
    }
    pub(crate) fn send_control_inner(
        &self,
        bytes: &[u8],
        flags: u32,
        destination: Option<SocketAddr>,
        control: crate::DatagramControl,
        defer: bool,
    ) -> Result<usize> {
        // A paired endpoint revalidates both route revisions, its egress
        // grant and all observers. Unpaired sends keep the regular checks.
        if self.kind == 1
            && control == Default::default()
            && flags & !(MSG_DONTWAIT | MSG_NOSIGNAL | MSG_MORE) == 0
            && bytes.len() <= MAX_TRANSFER
        {
            // A persistent TCP_CORK makes an endpoint ineligible for pairing.
            if let Some(result) = self.local_io(false, |s, _| enqueue_tcp(s, bytes, flags, false)) {
                return result;
            }
        }
        if control.udp_segment.is_some() && self.kind != 2 {
            return Err(NetError(95));
        }
        if self.kind == 1 && self.network.0.managed_uplink {
            if let Some(peer) = self.state.borrow().peer {
                self.destination(peer)?;
            }
        }
        if control != Default::default() && self.kind != 2 && !self.raw_transport() {
            return Err(NetError(95));
        }
        // Linux MSG_CONFIRM is a datagram/raw neighbour-reachability hint.
        // This stack owns neighbour discovery; the hint carries no payload or
        // send-order semantics. iputils uses it after receiving an IPv6 reply.
        let flags = if matches!(self.kind, 2..=4) {
            flags & !0x800
        } else {
            flags
        };
        if flags & !(MSG_DONTWAIT | MSG_NOSIGNAL | MSG_OOB | MSG_MORE) != 0
            || flags & MSG_OOB != 0 && self.kind != 1
            || flags & MSG_MORE != 0 && !matches!(self.kind, 1 | 2)
        {
            return Err(NetError(95));
        }
        if bytes.len() > MAX_TRANSFER {
            return Err(NetError(90));
        }
        if !matches!(self.kind, 1 | 2) {
            self.fabric().advance(Some(self.network.0.key));
        }
        if self.kind == 3 {
            return self.send_icmp(bytes, destination);
        }
        if self.kind == 4 {
            return self.send_raw(bytes, destination, control);
        }
        if self.kind == 2 {
            let mut initial = self.state.borrow();
            initial.udp_errors.as_ref().unwrap().check_pending()?;
            let a = if let Some(message) = &initial.pending_udp {
                message.destination
            } else if let Some(a) = destination {
                inet::destination(self.udp_destination_address(a)?)
            } else {
                initial.peer.ok_or(NetError(89))?
            };
            let written = bytes.len();
            let assembled;
            let (a, bytes, control) =
                if flags & MSG_MORE != 0 || initial.cork || initial.pending_udp.is_some() {
                    let first = initial.pending_udp.is_none();
                    let mut control = control;
                    control.udp_segment.get_or_insert(initial.udp_segment);
                    drop(initial);
                    let Some(message) =
                        self.append_udp(bytes, a, control, flags & MSG_MORE != 0, first)?
                    else {
                        return Ok(written);
                    };
                    assembled = message;
                    initial = self.state.borrow();
                    (
                        assembled.destination,
                        assembled.data.as_slice(),
                        assembled.control,
                    )
                } else {
                    (a, bytes, control)
                };
            let info = control.packet_info;
            let policy = if a.is_ipv4() {
                initial.ipv4_pmtu
            } else {
                initial.ipv6_pmtu
            };
            let segment = control.udp_segment.unwrap_or(initial.udp_segment);
            if segment != 0 {
                if bytes.len() > if a.is_ipv4() { 65507 } else { 65527 } {
                    return Err(NetError(90));
                }
                if initial.no_check && a.is_ipv4()
                    || bytes.len()
                        > usize::from(segment) * trames_tcpip_core::device::UDP_MAX_SEGMENTS
                {
                    return Err(NetError(22));
                }
            }
            drop(initial);
            if self.udp_group(a.ip()) {
                let control = crate::DatagramControl {
                    udp_segment: Some(segment),
                    ..control
                };
                return self.send_group(a, bytes, control).map(|_| written);
            }
            if a.port() == 0 {
                return Err(NetError(22));
            }
            let mtu = self.path_mtu(a.ip())?;
            let payload = if segment == 0 {
                bytes.len()
            } else {
                bytes.len().min(usize::from(segment))
            };
            let ip_size = payload + if a.is_ipv4() { 28 } else { 48 };
            if segment != 0 && ip_size > mtu as usize {
                return Err(self.udp_too_big(a, mtu));
            }
            if a.is_ipv4() {
                if policy.enforce_mtu() && ip_size > mtu.min(65535) as usize {
                    return Err(self.udp_too_big(a, mtu));
                }
                if ip_size > 65535 {
                    return Err(NetError(90));
                }
            } else if bytes.len() > 65527 || policy.enforce_mtu() && ip_size > mtu as usize {
                return Err(self.udp_too_big(a, mtu));
            }
            if self.state.borrow().bound.is_none() {
                self.ensure_bound()?;
            }
            let mut i = self.network.0.fabric.0.borrow_mut();
            let state = self.state.borrow();
            if state.write_closed {
                return Err(NetError(32));
            }
            // A mapped local IPv4 address fixes the source family, even on
            // an AF_INET6 descriptor with spare wildcard receive handles.
            if a.is_ipv6() && state.bound.is_some_and(|b| b.is_ipv4()) {
                return Err(NetError(97));
            }
            let group_bound = state.bound.is_some_and(|b| self.udp_group(b.ip()));
            let selected = if let Some(info) = info.filter(|i| !i.address.is_unspecified()) {
                Some(info.address)
            } else if group_bound || state.bound.is_some_and(|b| b.ip().is_unspecified()) {
                self.network
                    .0
                    .routing
                    .get()
                    .map(|view| self.route_source(view, a.ip()))
                    .transpose()?
            } else {
                None
            };
            let now = i.now();
            let n = i.nodes.get_mut(&self.network.0.key).ok_or(NetError(100))?;
            let h = state
                .handles
                .iter()
                .find(|h| {
                    let ep = n.sockets.get::<udp::Socket>(**h).endpoint();
                    ep.addr.is_some_and(|p| {
                        if let Some(source) = selected {
                            p == source || group_bound
                        } else {
                            p.is_ipv4() == a.is_ipv4() && p.is_loopback() == a.ip().is_loopback()
                        }
                    })
                })
                .copied()
                .ok_or_else(|| {
                    if a.is_ipv4()
                        && state
                            .bound
                            .is_some_and(|b| b.is_ipv6() && !b.ip().is_unspecified())
                    {
                        NetError(101)
                    } else {
                        NetError(99)
                    }
                })?;
            if let Some(limit) = n
                .sockets
                .get::<udp::Socket>(h)
                .path_mtu(a.ip(), now)
                .filter(|&limit| {
                    ip_size > limit
                        && (segment != 0 || matches!(policy, PmtuPolicy::Want | PmtuPolicy::Do))
                })
            {
                drop(state);
                drop(i);
                return Err(self.udp_too_big(a, limit as u32));
            }
            n.dirty = true;
            let message = trames_tcpip_core::socket::udp::UdpMetadata {
                endpoint: a,
                received_ns: 0,
                local_port: 0,
                local_address: info
                    .filter(|i| !i.address.is_unspecified())
                    .map(|i| i.address)
                    .or_else(|| selected.filter(|_| group_bound)),
                meta: {
                    let family = usize::from(a.is_ipv6());
                    let defaults = state.udp_options[family].fields;
                    let fields = control.fields[family];
                    trames_tcpip_core::device::PacketMeta {
                        mark: self.mark.get(),
                        traffic_class: fields.traffic_class.or(defaults.traffic_class).unwrap_or(0),
                        dont_fragment: policy.udp_df() && ip_size <= mtu as usize,
                        omit_udp_checksum: state.no_check && a.is_ipv4(),
                        hop_limit: fields.hop_limit.or(defaults.hop_limit),
                        ..Default::default()
                    }
                },
            };
            let socket = n.sockets.get_mut::<udp::Socket>(h);
            let sent = if segment == 0 {
                socket.send_slice(bytes, message)
            } else {
                socket.send_segmented_at(bytes, message, segment, now, mtu as usize)
            }
            .map_err(|e| match e {
                udp::SendError::BufferFull => NetError(11),
                udp::SendError::NoAddress => NetError(99),
                udp::SendError::TooLarge => NetError(90),
                udp::SendError::InvalidSegment => NetError(22),
            });
            drop(state);
            // The batch guard owns the next pump, including on early
            // return. Leave local delivery and control traffic immediate.
            if defer
                && sent.is_ok()
                && segment == 0
                && a.port() != 53
                && !a.ip().is_loopback()
                && !private_ip(a.ip())
                && !gateway_ip(a.ip())
                && i.private_gateway().is_some()
            {
                return Ok(written);
            }
            // A full queue can still own pending IP fragments. Advance that
            // original resource before returning EAGAIN, as on successful IO.
            i.tick();
            if self.empty_udp_at.get() != 0 && i.external.is_none() && !i.dynamic_sources() {
                // A request/reply endpoint often reads while the responder
                // is still in its turn. Recheck after the send, including
                // self delivery, all wildcard binds and asynchronous errors.
                let state = self.state.borrow();
                if !state.read_closed
                    && !state.udp_errors.as_ref().unwrap().ready()
                    && i.nodes.get(&self.network.0.key).is_some_and(|n| {
                        state
                            .handles
                            .iter()
                            .all(|h| !n.sockets.get::<udp::Socket>(*h).can_recv())
                    })
                {
                    self.empty_udp_at.set(i.transaction);
                }
            }
            if i.udp_pressure {
                // Let an already waiting local reader take the fabric
                // before the producer can fill and drop the next datagram.
                i.handoff_udp();
            }
            sent?;
            return Ok(written);
        }
        // Connected TCP always uses its established peer, including sendto().
        let mut i = self.network.0.fabric.0.borrow_mut();
        i.observe_unless(|i| {
            let state = self.state.borrow();
            state.connection == Connection::Connected
                && i.nodes.get(&self.network.0.key).is_some_and(|n| {
                    state
                        .handles
                        .first()
                        .is_some_and(|h| n.sockets.get::<tcp::Socket>(*h).can_send())
                })
        });
        self.before_io()?;
        let state = self.state.borrow();
        if state.write_closed || matches!(state.connection, Connection::Failed(_)) {
            return Err(NetError(32));
        }
        if state.connection != Connection::Connected {
            return Err(NetError(if self.network.0.finished.get() {
                107
            } else {
                32
            }));
        }
        if bytes.is_empty() {
            return Ok(0);
        }
        let n = i.nodes.get_mut(&self.network.0.key).ok_or(NetError(100))?;
        let s = n.sockets.get_mut::<tcp::Socket>(state.handles[0]);
        if !s.may_send() {
            return Err(NetError(s.take_failure().map_or(32, tcp_errno)));
        }
        let count = enqueue_tcp(s, bytes, flags, state.cork)?;
        n.dirty = true;
        drop(state);
        i.tick();
        Ok(count)
    }
    pub fn recv(&self, count: usize, flags: u32) -> Result<Received> {
        // One UDP receive always consumes at most one record. MSG_WAITALL
        // cannot extend it. MSG_CTRUNC is an output flag.
        let wait_all = flags & 0x100 != 0;
        let ignored = MSG_NOSIGNAL | 8 | if matches!(self.kind, 1 | 2) { 0x100 } else { 0 };
        let flags = flags & !ignored;
        if matches!(self.kind, 2..=4) && flags & crate::MSG_ERRQUEUE != 0 {
            if flags & !(crate::MSG_ERRQUEUE | MSG_DONTWAIT | MSG_TRUNC | MSG_PEEK) != 0 {
                return Err(NetError(95));
            }
            self.network.0.fabric.0.borrow_mut().observe();
            let mut result = self
                .state
                .borrow()
                .udp_errors
                .as_ref()
                .unwrap()
                .receive(count, self.family == 10)?;
            result.address = result.address.map(|a| self.presented(a));
            return Ok(result);
        }
        if flags & !(MSG_PEEK | MSG_TRUNC | MSG_DONTWAIT | MSG_OOB) != 0
            || flags & MSG_OOB != 0 && self.kind != 1
        {
            return Err(NetError(95));
        }
        if count > MAX_TRANSFER {
            return Err(NetError(90));
        }
        if !matches!(self.kind, 1 | 2) {
            self.network.0.fabric.0.borrow_mut().observe();
        }
        if self.kind == 3 {
            return self.recv_icmp(count, flags);
        }
        if self.kind == 4 {
            return self.recv_raw(count, flags);
        }
        if self.kind == 1 && flags & MSG_OOB == 0 {
            if let Some(result) = self.local_io(true, |s, options| {
                options.receive(s, count, flags, wait_all)
            }) {
                return result;
            }
        }
        let fabric = &self.network.0.fabric;
        // A failed try alone never implies EAGAIN. Only reuse a proven
        // empty queue from the last fully released transaction. A later
        // commit (including shutdown and errors) invalidates this hint.
        // With no contender always drive the ordinary timers and ingress.
        let mut i = if self.kind == 2 {
            match fabric.0.try_borrow_mut() {
                Some(guard) => guard,
                None if self.empty_udp_at.get() == fabric.1.committed.get() => {
                    return Err(NetError(11))
                }
                None => fabric.0.borrow_mut(),
            }
        } else {
            fabric.0.borrow_mut()
        };
        // Buffered data belongs to this socket. Do not advance unrelated
        // protocol resources just to dequeue it; progress only on exhaustion.
        i.observe_unless(|i| {
            let state = self.state.borrow();
            i.nodes.get(&self.network.0.key).is_some_and(|n| {
                if self.kind == 1 {
                    state.connection == Connection::Connected
                        && state
                            .handles
                            .first()
                            .is_some_and(|h| n.sockets.get::<tcp::Socket>(*h).can_recv())
                } else {
                    state
                        .handles
                        .iter()
                        .any(|h| n.sockets.get::<udp::Socket>(*h).can_recv())
                }
            })
        });
        let mut state = self.state.borrow_mut();
        if let Some(errors) = &state.udp_errors {
            errors.check_pending()?;
        }
        if self.kind == 1 {
            if state.connection == Connection::Connecting {
                return Err(NetError(11));
            }
            if let Some(error) = state.error {
                // An established stream delivers buffered bytes before its
                // pending reset. SO_ERROR and writes can still consume it.
                let drain_first = error == 104
                    && state
                        .handles
                        .first()
                        .and_then(|h| {
                            i.nodes
                                .get(&self.network.0.key)
                                .map(|n| n.sockets.get::<tcp::Socket>(*h).can_recv())
                        })
                        .unwrap_or(false);
                if !drain_first && count != 0 {
                    state.error = None;
                    return Err(NetError(error));
                }
            }
        }
        if self.kind == 1 && state.connection != Connection::Connected {
            if matches!(state.connection, Connection::Failed(_)) {
                return Ok(Received {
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
                });
            }
            return Err(NetError(107));
        }
        let n = i.nodes.get_mut(&self.network.0.key).ok_or(NetError(100))?;
        if self.kind == 1 {
            let s = n.sockets.get_mut::<tcp::Socket>(state.handles[0]);
            let result = TcpRead::from(&*state).receive(s, count, flags, wait_all)?;
            let advertise =
                flags & (MSG_PEEK | MSG_OOB) == 0 && result.length != 0 && s.window_to_update();
            n.dirty |= advertise;
            drop(state);
            if advertise {
                i.tick();
            }
            Ok(result)
        } else {
            for h in &state.handles {
                let s = n.sockets.get::<udp::Socket>(*h);
                if let Ok((data, meta)) = s.peek() {
                    // Peer filtering occurs on ingress. Datagrams queued before
                    // connect retain their original source and delivery order.
                    let mut source = meta.endpoint;
                    if let SocketAddr::V6(peer) = &mut source {
                        if peer.ip().is_unicast_link_local() {
                            peer.set_scope_id(meta.meta.ingress_index);
                        }
                    }
                    let size = data.len();
                    let bytes = if flags & MSG_PEEK != 0 {
                        data[..count.min(size)].to_vec()
                    } else {
                        let (mut bytes, _) = n.sockets.recv_udp(*h).map_err(|_| NetError(11))?;
                        bytes.truncate(count);
                        bytes
                    };
                    let ipv6 = source.is_ipv6();
                    let options = state.udp_options[usize::from(ipv6)];
                    let mapped = !ipv6 && self.family == 10 && state.udp_options[1].receive_info;
                    let stamp = meta.received_ns;
                    let mut headers = crate::ReceivedIp {
                        udp_gro: (meta.meta.udp_segment_size != 0)
                            .then_some(meta.meta.udp_segment_size),
                        error: None,
                        tcp_inq: None,
                        timestamp: (state.timestamp_option != 0)
                            .then_some((state.timestamp_option, stamp)),
                        spec_destination: None,
                        fields: crate::IpFields {
                            hop_limit: meta.meta.hop_limit.filter(|_| options.receive_hops),
                            traffic_class: options.receive_class.then_some(meta.meta.traffic_class),
                        },
                        ipv6,
                        mapped_info: mapped && options.receive_info,
                        original_destination: if options.original_destination {
                            meta.local_address
                                .map(|ip| SocketAddr::new(ip, meta.local_port))
                        } else {
                            None
                        },
                    };
                    let packet_info = if options.receive_info || mapped {
                        meta.local_address.map(|a| {
                            let address = a;
                            let interface = if meta.meta.ingress_index != 0 {
                                let idx = meta.meta.ingress_index;
                                headers.spec_destination = self
                                    .network
                                    .0
                                    .routing
                                    .get()
                                    .and_then(|v| {
                                        v.graph.read().unwrap().device(v.namespace, idx).ok()
                                    })
                                    .and_then(|d| {
                                        d.addresses.iter().find_map(|a| match a.ip {
                                            IpAddr::V4(v) => Some(v),
                                            _ => None,
                                        })
                                    });
                                idx
                            } else {
                                self.network
                                    .0
                                    .routing
                                    .get()
                                    .and_then(|v| {
                                        v.graph
                                            .read()
                                            .unwrap()
                                            .devices(v.namespace)
                                            .into_iter()
                                            .find(|d| d.addresses.iter().any(|a| a.ip == address))
                                    })
                                    .map_or(if address.is_loopback() { 1 } else { 2 }, |d| d.index)
                            };
                            let address = if mapped && !options.receive_info {
                                self.presented(SocketAddr::new(address, 0)).ip()
                            } else {
                                address
                            };
                            crate::PacketInfo { address, interface }
                        })
                    } else {
                        None
                    };
                    if state.timestamp_option == 0 {
                        state.last_packet_ns = Some(stamp);
                    }
                    if flags & MSG_PEEK == 0 && source.is_ipv4() {
                        n.iface.record_udp_read_v4();
                    }
                    return Ok(Received {
                        stream_minimum: 0,
                        packet_address: None,
                        netlink_address: None,
                        credentials: None,
                        ip: headers,
                        packet_info,
                        data: bytes,
                        address: Some(self.presented(source)),
                        length: if flags & MSG_TRUNC != 0 {
                            size
                        } else {
                            count.min(size)
                        },
                        truncated: size > count,
                    });
                }
            }
            if state.read_closed && flags & MSG_DONTWAIT == 0 {
                return Ok(Received {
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
                });
            }
            if !state.read_closed && i.external.is_none() && !i.dynamic_sources() {
                self.empty_udp_at.set(i.transaction);
            }
            Err(NetError(11))
        }
    }
    pub fn poll(&self, events: u16) -> Result<u16> {
        self.sample_poll(events, true).map(|p| p.0)
    }
    pub(crate) fn sample_poll(&self, events: u16, drive: bool) -> Result<(u16, [u64; 2])> {
        let mut i = self.network.0.fabric.0.borrow_mut();
        if drive {
            i.observe();
        }
        let ready = self.readiness(&mut i, events, drive)?;
        Ok((ready, self.epoch(&i)))
    }
    fn readiness(&self, i: &mut Inner, events: u16, arm: bool) -> Result<u16> {
        let state = self.state.borrow();
        if self.kind == 1 && state.connection == Connection::Idle {
            return Ok(16 | (events & (4 | 0x100)));
        }
        if matches!(state.connection, Connection::Failed(_)) {
            return Ok(events & (1 | 4 | 0x40 | 0x100 | 0x2000)
                | 16
                | if state.error.is_some() { 8 } else { 0 });
        }
        let n = i.nodes.get_mut(&self.network.0.key).ok_or(NetError(100))?;
        let mut ready =
            if state.error.is_some() || state.udp_errors.as_ref().is_some_and(|e| e.ready()) {
                8
            } else {
                0
            };
        for h in &state.handles {
            if self.kind == 1 {
                let s = n.sockets.get_mut::<tcp::Socket>(*h);
                if state.connection == Connection::Listening {
                    if s.accept_ready() {
                        ready |= 1 | 0x40;
                    }
                } else if state.connection == Connection::Connected {
                    let threshold = (state.receive_low_water as usize).min(state.receive_buffer);
                    if s.urgent_pending() {
                        ready |= 2;
                    }
                    let normal_bytes = s.recv_queue().saturating_sub(usize::from(
                        !state.oob_inline && s.urgent_offset() == Some(0),
                    ));
                    if normal_bytes >= threshold
                        || !matches!(
                            s.state(),
                            tcp::State::Established | tcp::State::FinWait1 | tcp::State::FinWait2
                        )
                        || state.read_closed
                    {
                        ready |= 1 | 0x40;
                    } else if arm && threshold > 1 && events & (1 | 0x40) != 0 {
                        s.wait_for_readable_bytes(threshold);
                    }
                    if matches!(
                        s.state(),
                        tcp::State::CloseWait
                            | tcp::State::LastAck
                            | tcp::State::Closing
                            | tcp::State::TimeWait
                            | tcp::State::Closed
                    ) || state.read_closed
                    {
                        ready |= 0x2000;
                    }
                    if s.can_send() || !s.may_send() {
                        ready |= 4 | 0x100;
                    }
                    if matches!(
                        s.state(),
                        tcp::State::LastAck
                            | tcp::State::Closing
                            | tcp::State::TimeWait
                            | tcp::State::Closed
                    ) || state.read_closed && state.write_closed
                    {
                        ready |= 16;
                        if s.failure().is_some() {
                            ready |= 8;
                        }
                    }
                }
            } else if self.kind == 4 {
                let s = n.sockets.get::<raw::Socket>(*h);
                if s.can_recv() {
                    ready |= 1;
                }
                if s.can_send() {
                    ready |= 4;
                }
            } else if self.kind == 3 {
                let s = n.sockets.get::<icmp::Socket>(*h);
                if s.can_recv() {
                    ready |= 1;
                }
                if s.can_send() {
                    ready |= 4;
                }
            } else {
                let s = n.sockets.get::<udp::Socket>(*h);
                if s.can_recv() {
                    ready |= 1;
                }
                if s.can_send() {
                    ready |= 4;
                }
            }
        }
        if self.kind == 2 && state.read_closed {
            ready |= 1 | 0x2000;
            if state.write_closed {
                ready |= 16;
            }
        }
        if self.kind != 1 && state.handles.is_empty() {
            ready |= 4;
        }
        Ok((ready & events) | (ready & 24))
    }
    fn set_pacing_rate(&self, rate: u64) -> Result<()> {
        if self.kind != 1 {
            return Err(NetError(92));
        }
        let mut inner = self.network.0.fabric.0.borrow_mut();
        let mut state = self.state.borrow_mut();
        let n = inner
            .nodes
            .get_mut(&self.network.0.key)
            .ok_or(NetError(100))?;
        state.max_pacing_rate = rate;
        for &h in &state.handles {
            n.sockets
                .get_mut::<tcp::Socket>(h)
                .set_max_pacing_rate(pacing_limit(rate));
        }
        n.dirty = true;
        drop(state);
        inner.tick();
        Ok(())
    }
    pub fn max_pacing_rate(&self) -> Result<u64> {
        if self.kind != 1 {
            return Err(NetError(92));
        }
        Ok(self.state.borrow().max_pacing_rate)
    }
    pub fn set_option(&self, level: u32, name: u32, value: i32) -> Result<()> {
        if (level, name) == (17, 1) && self.kind == 2 {
            return self.set_udp_cork(value != 0);
        }
        if (level, name) == (1, 47) {
            return self.set_pacing_rate(if value == -1 {
                u64::MAX
            } else {
                u64::from(value as u32)
            });
        }
        if (level, name) == (255, 1) && self.family == 2 && self.kind == 4 {
            return self.set_option_bytes(level, name, &value.to_le_bytes());
        }
        if (level, name) == (1, 36) {
            let mut fabric = self.network.0.fabric.0.borrow_mut();
            self.mark.set(value as u32);
            if let Some(node) = fabric.nodes.get_mut(&self.network.0.key) {
                for &handle in &self.state.borrow().handles {
                    match self.kind {
                        1 => node
                            .sockets
                            .get_mut::<tcp::Socket>(handle)
                            .set_mark(value as u32),
                        4 => node
                            .sockets
                            .get_mut::<raw::Socket>(handle)
                            .set_mark(value as u32),
                        _ => break,
                    }
                }
            }
            return Ok(());
        }
        if (level, name) == (41, 17) && self.kind == 2 && self.family == 10 {
            let index = value as u32;
            if index != 0 {
                let view = self.network.0.routing.get().ok_or(NetError(19))?;
                view.graph.read().unwrap().device(view.namespace, index)?;
            }
            let mut state = self.state.borrow_mut();
            if index != 0 && state.device.is_some_and(|bound| bound != index) {
                return Err(NetError(22));
            }
            state
                .multicast
                .get_or_insert_with(Default::default)
                .v6_interface = index;
            return Ok(());
        }
        let mut i = self.network.0.fabric.0.borrow_mut();
        let mut state = self.state.borrow_mut();
        match (level, name) {
            (0, 1) | (41, 67) if self.kind == 1 && (level == 0 || self.family == 10) => {
                let class = if level == 41 {
                    if !(-1..=255).contains(&value) {
                        return Err(NetError(22));
                    }
                    value.max(0) as u8
                } else {
                    value as u8
                };
                // ECN is transport state, not an application QoS choice.
                let fields = &mut state.udp_options[usize::from(level == 41)].fields;
                fields.traffic_class = Some((class & !3) | (fields.traffic_class.unwrap_or(0) & 3));
            }
            (41, 23) if self.family == 10 && matches!(self.kind, 1 | 2) => {
                state.ipv6_pmtu = PmtuPolicy::parse(value)?;
                return Ok(());
            }
            (0, 10) if matches!(self.kind, 1 | 2) => {
                let policy = PmtuPolicy::parse(value)?;
                if self.kind == 1 {
                    let node = i.nodes.get_mut(&self.network.0.key).ok_or(NetError(100))?;
                    for &handle in &state.handles {
                        node.sockets
                            .get_mut::<tcp::Socket>(handle)
                            .set_ipv4_dont_fragment(policy.tcp_df());
                    }
                }
                state.ipv4_pmtu = policy;
                return Ok(());
            }
            (0, 11) | (41, 25)
                if self.kind == 2 && (level == 0 || self.family == 10)
                    || matches!(self.kind, 3 | 4) && (level == 0) == (self.family == 2) =>
            {
                state
                    .udp_errors
                    .as_ref()
                    .unwrap()
                    .enable(level == 41, value != 0);
                return Ok(());
            }
            (0, 8 | 12 | 13 | 20) | (41, 49 | 51 | 66 | 74)
                if self.kind == 2 && (level == 0 || self.family == 10)
                    || self.kind == 3
                        && (level == 0) == (self.family == 2)
                        && !matches!(name, 20 | 74) =>
            {
                let options = &mut state.udp_options[usize::from(level == 41)];
                match name {
                    8 | 49 => options.receive_info = value != 0,
                    20 | 74 => options.original_destination = value != 0,
                    12 | 51 => options.receive_hops = value != 0,
                    _ => options.receive_class = value != 0,
                }
                return Ok(());
            }
            (0, 1 | 2) | (41, 16 | 67)
                if self.kind == 2 && (level == 0 || self.family == 10)
                    || self.kind == 3 && (level == 0) == (self.family == 2) =>
            {
                let fields = &mut state.udp_options[usize::from(level == 41)].fields;
                match (level, name) {
                    (0, 1) => fields.traffic_class = Some(value as u8),
                    (41, 67) if (-1..=255).contains(&value) => {
                        fields.traffic_class = u8::try_from(value).ok()
                    }
                    (_, 2 | 16)
                        if value == -1
                            || (1..=255).contains(&value)
                            || level == 41 && value == 0 =>
                    {
                        fields.hop_limit = u8::try_from(value).ok()
                    }
                    _ => return Err(NetError(22)),
                }
                return Ok(());
            }
            (41, 18 | 19 | 29) if self.family == 10 && self.kind == 2 => {
                return state.multicast_scalar(name, value);
            }
            (0, 33 | 34 | 49) if self.kind == 2 || self.raw_udp() => {
                return state.multicast_scalar(name, value);
            }
            (1, 2) => {
                state.reuse = value != 0;
                state.shared_tcp_binding |= self.kind == 1 && state.reuse;
            }
            (1, 15) if matches!(self.kind, 1 | 2) => {
                state.reuse_port = value != 0;
                state.shared_tcp_binding |= self.kind == 1 && state.reuse_port;
                if state.udp_bind_order != 0 {
                    state.udp_group = state.reuse_port.then(|| self.reuse_port_group());
                }
            }
            (1, 29 | 35 | 63 | 64) if matches!(self.kind, 1..=4) => {
                state.timestamp_option = if value == 0 { 0 } else { name };
            }
            (1, 10) => state.oob_inline = value != 0,
            (17, 103) if self.kind == 2 => {
                state.udp_segment = u16::try_from(value).map_err(|_| NetError(22))?;
                return Ok(());
            }
            (17, 104) if self.kind == 2 => {
                let enabled = value != 0;
                let node = i.nodes.get_mut(&self.network.0.key).ok_or(NetError(100))?;
                for &h in &state.handles {
                    node.sockets.get_mut::<udp::Socket>(h).set_gro(enabled);
                }
                state.udp_gro = enabled;
                return Ok(());
            }
            (1, 11) if matches!(self.kind, 1 | 2) => state.no_check = value != 0,
            (1, 16) => return Err(NetError(95)),
            (1, 18) if matches!(self.kind, 1 | 2) => {
                state.receive_low_water = if value < 0 { i32::MAX } else { value.max(1) };
            }
            (1, 9) => state.keepalive = value != 0,
            (1, 6) => state.broadcast = value != 0,
            (0, 2) if self.family == 2 && (1..=255).contains(&value) => {
                state.hop_limit = value as u8
            }
            (41, 16) if self.family == 10 && (-1..=255).contains(&value) => {
                state.hop_limit = if value == -1 { 64 } else { value as u8 }
            }
            (0, 3) | (41, 36) if self.kind == 4 && (self.family == 2) == (level == 0) => {
                state.header_included = value != 0
            }
            (0, 12) if self.family == 2 && self.kind == 4 => state.receive_hops = value != 0,
            (41, 51 | 8) if self.family == 10 && self.kind == 4 => {
                state.receive_hops = value != 0;
                state.hop_message = if name == 8 { 8 } else { 52 };
            }
            (0, 1 | 8 | 13) | (41, 49 | 66 | 67)
                if self.raw_transport() && (level == 41) == (self.family == 10) =>
            {
                let options = &mut state.udp_options[usize::from(level == 41)];
                match name {
                    1 => options.fields.traffic_class = Some(value as u8),
                    67 if (-1..=255).contains(&value) => {
                        options.fields.traffic_class = u8::try_from(value).ok()
                    }
                    67 => return Err(NetError(22)),
                    8 | 49 => options.receive_info = value != 0,
                    _ => options.receive_class = value != 0,
                }
            }
            (41 | 255, 7) if self.family == 10 && self.kind == 4 => {
                if level == 41 && self.protocol == 58 || value >= 0 && value % 2 != 0 {
                    return Err(NetError(22));
                }
                state.raw_checksum = value.max(-1);
            }
            (1, 7 | 8) if self.raw_transport() => {
                let bytes = crate::socket_buffer_size(name, value);
                let receive = name == 8;
                if receive {
                    state.receive_buffer = bytes;
                } else {
                    state.send_buffer = bytes;
                }
                let n = i.nodes.get_mut(&self.network.0.key).ok_or(NetError(100))?;
                let socket = n.sockets.get_mut::<raw::Socket>(state.handles[0]);
                socket.resize_owned_buffer(receive, packet_slots(bytes), bytes);
            }
            (1, 32 | 33) if !matches!(self.kind, 1 | 2) => return Err(NetError(92)),
            (1, 7 | 8 | 32 | 33) => {
                if !matches!(self.kind, 1 | 2) && (value <= 0 || value as usize > MAX_BUFFER) {
                    return Err(NetError(22));
                }
                if matches!(self.kind, 1 | 2) {
                    let bytes = crate::socket_buffer_size(name, value);
                    let mut writable = None;
                    let receive = matches!(name, 8 | 33);
                    state.buffer_locked[usize::from(receive)] = true;
                    if receive {
                        state.receive_buffer = bytes;
                        if let Some(errors) = &state.udp_errors {
                            errors.set_budget(bytes);
                        }
                    } else {
                        state.send_buffer = bytes;
                    }
                    let n = i.nodes.get_mut(&self.network.0.key).ok_or(NetError(100))?;
                    for h in &state.handles {
                        if self.kind == 1 {
                            let socket = n.sockets.get_mut::<tcp::Socket>(*h);
                            let was_writable = socket.can_send();
                            configure_tcp_buffer(socket, receive, bytes);
                            if !receive && !was_writable && socket.can_send() {
                                writable = n.tcp_waiters.get(h).cloned();
                            }
                            if receive && state.window_clamp != 0 {
                                socket.set_receive_window_limit(
                                    bytes.min(state.window_clamp as usize),
                                );
                            }
                            continue;
                        }
                        let s = n.sockets.get_mut::<udp::Socket>(*h);
                        configure_udp_buffer(s, receive, bytes);
                    }
                    i.notifications.extend(writable);
                }
            }
            (0, 33 | 34) if self.kind == 1 => return Err(NetError(22)),
            (6, 7) if self.kind == 1 => {
                if !(1..=127).contains(&value) {
                    return Err(NetError(22));
                }
                state.syn_retries = Some(value as u8);
            }
            (6, 9) if self.kind == 1 => {
                // Linux rounds up to a whole SYN retransmission interval (1,
                // 2, 4, ... seconds, capped at 120) and stores an 8-bit count.
                let mut seconds = 0;
                let mut interval = 1;
                for _ in 0..255 {
                    if seconds >= value {
                        break;
                    }
                    seconds += interval;
                    interval = (interval * 2).min(120);
                }
                state.defer_accept_secs = seconds as u32;
            }
            (6, 10) if self.kind == 1 => {
                if value == 0
                    && !matches!(state.connection, Connection::Idle | Connection::Failed(_))
                {
                    return Err(NetError(22));
                }
                state.window_clamp = if value == 0 {
                    0
                } else {
                    value.max((crate::socket_buffer_size(8, 0) / 2) as i32) as u32
                };
            }
            (6, 36) if self.kind == 1 => {
                state.receive_inq = match value {
                    0 => false,
                    1 => true,
                    _ => return Err(NetError(22)),
                };
                return Ok(());
            }
            (6, 18) if self.kind == 1 => {
                state.user_timeout_ms = value.try_into().map_err(|_| NetError(22))?;
            }
            (6, 8) if self.kind == 1 => {
                state.fin_wait_seconds = if value == 0 { 60 } else { value.clamp(-1, 120) };
                return Ok(());
            }
            (6, 1) if self.kind == 1 => state.nodelay = value != 0,
            (6, 2) if self.kind == 1 => {
                state.max_segment = match value {
                    0 => None,
                    88..=32767 => Some(value as u16),
                    _ => return Err(NetError(22)),
                };
            }
            (6, 3) if self.kind == 1 => state.cork = value != 0,
            (6, 12) if self.kind == 1 => state.quick_ack = value != 0,
            (6, 4..=6) if self.kind == 1 => {
                if !(1..=if name == 6 { 127 } else { 32767 }).contains(&value) {
                    return Err(NetError(22));
                }
                match name {
                    4 => state.keep_idle = value as u32,
                    5 => state.keep_interval = value as u32,
                    _ => state.keep_count = value as u32,
                }
            }
            (41, 26) if self.family == 10 => {
                if matches!(self.kind, 3 | 4) && value == 0 {
                    return Err(NetError(95));
                }
                if state.bound.is_some() {
                    return Err(NetError(22));
                }
                state.v6_only = value != 0;
            }
            (1, 20 | 21) => return Err(NetError(95)),
            _ => return Err(NetError(92)),
        }
        let transport_changed = self.kind == 1 && !state.handles.is_empty();
        let mut push = false;
        if transport_changed {
            let flush = ((level, name) == (6, 1) && state.nodelay
                || (level, name) == (6, 3) && !state.cork)
                .then(|| i.now());
            let n = i.nodes.get_mut(&self.network.0.key).ok_or(NetError(100))?;
            n.dirty = true;
            for h in &state.handles {
                let s = n.sockets.get_mut::<tcp::Socket>(*h);
                match (level, name) {
                    (0, 1) | (41, 67) => s.set_traffic_class(
                        level == 41,
                        state.udp_options[usize::from(level == 41)]
                            .fields
                            .traffic_class
                            .unwrap_or(0),
                    ),
                    (0, 2) | (41, 16) => s.set_hop_limit(Some(state.hop_limit)),
                    (6, 1) => s.set_nagle_enabled(!state.nodelay),
                    (1, 29 | 35 | 63 | 64) => {
                        s.enable_receive_timestamps(state.timestamp_option != 0)
                    }
                    (6, 9) => s.set_defer_accept(state.defer_accept_secs),
                    (6, 7) => s.set_syn_retries(state.syn_retries.unwrap()),
                    (6, 10) => s.set_receive_window_limit(if state.window_clamp == 0 {
                        state.receive_buffer
                    } else {
                        state.receive_buffer.min(state.window_clamp as usize)
                    }),
                    (6, 18) => s.set_user_timeout((state.user_timeout_ms != 0).then(|| {
                        trames_tcpip_core::time::Duration::from_millis(state.user_timeout_ms.into())
                    })),
                    // TCP_MAXSEG configures the next handshake. An established
                    // socket keeps the negotiated MSS, including its option allowance.
                    (6, 2) if matches!(s.state(), tcp::State::Closed | tcp::State::Listen) => {
                        s.set_max_segment(state.max_segment)
                    }
                    (6, 3) => s.set_cork(state.cork),
                    (6, 12) => s.set_quick_ack(state.quick_ack),
                    (1, 9) | (6, 4..=6) => s.set_keepalive(state.keepalive_policy()),
                    _ => {}
                }
                if let Some(now) = flush.filter(|_| s.send_queue() != 0) {
                    s.push_corked(now);
                    push = true;
                }
            }
        }
        if matches!(self.kind, 2 | 3) {
            let n = i.nodes.get_mut(&self.network.0.key).ok_or(NetError(100))?;
            for h in &state.handles {
                if self.kind == 2 {
                    let socket = n.sockets.get_mut::<udp::Socket>(*h);
                    if (level, name) == (1, 15) {
                        socket.set_reuse_port_group(state.udp_group);
                    }
                    socket.set_hop_limit(Some(state.hop_limit));
                } else {
                    n.sockets
                        .get_mut::<icmp::Socket>(*h)
                        .set_hop_limit(Some(state.hop_limit));
                }
            }
        }
        drop(state);
        i.driver_dirty |= transport_changed;
        if push {
            // Deliver the explicit flush before the next paired read.
            i.tick();
        }
        Ok(())
    }
    pub fn next_datagram_len(&self, peer: Option<SocketAddr>) -> Result<Option<usize>> {
        if self.kind != 2 {
            return Err(NetError(25));
        }
        let mut fabric = self.network.0.fabric.0.borrow_mut();
        fabric.observe();
        let node = fabric.nodes.get(&self.network.0.key).ok_or(NetError(100))?;
        let peer = peer.map(|p| SocketAddr::new(p.ip().to_canonical(), p.port()));
        Ok(self
            .state
            .borrow()
            .handles
            .iter()
            .find_map(|h| node.sockets.get::<udp::Socket>(*h).next_datagram_len(peer)))
    }
    pub fn at_mark(&self) -> Result<bool> {
        let mut fabric = self.network.0.fabric.0.borrow_mut();
        fabric.observe();
        let state = self.state.borrow();
        let node = fabric.nodes.get(&self.network.0.key).ok_or(NetError(100))?;
        Ok(state
            .handles
            .first()
            .is_some_and(|h| node.sockets.get::<tcp::Socket>(*h).urgent_offset() == Some(0)))
    }
    pub fn tcp_readable_bytes(&self) -> Result<usize> {
        let mut fabric = self.network.0.fabric.0.borrow_mut();
        fabric.observe();
        let state = self.state.borrow();
        if state.connection == Connection::Listening {
            return Err(NetError(22));
        }
        let node = fabric.nodes.get(&self.network.0.key).ok_or(NetError(100))?;
        Ok(state.handles.first().map_or(0, |h| {
            let s = node.sockets.get::<tcp::Socket>(*h);
            let len = s.recv_queue();
            match s.urgent_offset() {
                Some(0) if !state.oob_inline => len.saturating_sub(1),
                Some(offset) if offset != 0 => len.min(offset),
                _ => len,
            }
        }))
    }
    pub fn tcp_info(&self) -> Result<[u8; 104]> {
        if self.kind != 1 {
            return Err(NetError(95));
        }
        let state_code = self.info().state;
        let fabric = self.network.0.fabric.0.borrow();
        let state = self.state.borrow();
        let socket = state.handles.first().and_then(|handle| {
            fabric
                .nodes
                .get(&self.network.0.key)
                .map(|node| node.sockets.get::<tcp::Socket>(*handle))
        });
        let mut out = [0; 104];
        out[0] = state_code;
        if let Some(socket) = socket {
            out[5] = u8::from(socket.ecn_negotiated()) << 3
                | u8::from(socket.sack_negotiated()) << 1
                | u8::from(
                    socket.remote_endpoint().is_some()
                        && socket.state() != tcp::State::SynSent
                        && socket.timestamp_enabled(),
                );
            let metrics = socket.transport_metrics();
            let rtt = metrics.smoothed_rtt.unwrap_or_default();
            for (offset, value) in [
                (8, metrics.rto.as_micros() as u32),
                (16, metrics.send_mss as u32),
                (60, socket.path_mtu(fabric.now()) as u32),
                (68, rtt.as_micros() as u32),
                (72, metrics.rtt_variance.as_micros() as u32),
                (
                    80,
                    (metrics.congestion_window_bytes / metrics.send_mss.max(1)) as u32,
                ),
                (96, metrics.receive_credit_bytes as u32),
            ] {
                out[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            }
        }
        Ok(out)
    }
    pub fn get_option(&self, level: u32, name: u32) -> Result<i32> {
        if (level, name) == (255, 1) && self.family == 2 && self.kind == 4 {
            if self.protocol != 1 {
                return Err(NetError(95));
            }
            return Ok(i32::from_le_bytes(self.state.borrow().icmp_filter));
        }
        if self.family == 2 && self.kind == 2 && level == 41 {
            return Err(NetError(95));
        }
        if (level, name) == (1, 36) {
            return Ok(self.mark.get() as i32);
        }
        if (level, name) == (1, 4) {
            let mut i = self.network.0.fabric.0.borrow_mut();
            i.observe();
            let mut state = self.state.borrow_mut();
            if let Some(errors) = &state.udp_errors {
                return Ok(errors.take_pending() as i32);
            }
            if let Some(error) = state.error.take() {
                return Ok(error as i32);
            }
            if self.kind == 1 && state.connection == Connection::Connected {
                let node = i.nodes.get_mut(&self.network.0.key).ok_or(NetError(100))?;
                if let Some(failure) = node
                    .sockets
                    .get_mut::<tcp::Socket>(state.handles[0])
                    .take_failure()
                {
                    return Ok(tcp_errno(failure) as i32);
                }
            }
            return Ok(0);
        }
        if (level, name) == (1, 47) {
            return Ok(self.max_pacing_rate()?.min(u64::from(u32::MAX)) as i32);
        }
        if self.kind == 1 && level == 1 && matches!(name, 7 | 8) {
            let fabric = self.network.0.fabric.0.borrow();
            let state = self.state.borrow();
            if state.connection == Connection::Connected {
                let node = fabric.nodes.get(&self.network.0.key).ok_or(NetError(100))?;
                if let Some(&h) = state.handles.first() {
                    return Ok(node.sockets.get::<tcp::Socket>(h).buffer_limit(name == 8) as i32);
                }
            }
        }
        if self.kind == 1 && level == 6 && matches!(name, 2 | 12) {
            let fabric = self.network.0.fabric.0.borrow();
            let state = self.state.borrow();
            if state.connection == Connection::Connected {
                let node = fabric.nodes.get(&self.network.0.key).ok_or(NetError(100))?;
                let socket = node.sockets.get::<tcp::Socket>(state.handles[0]);
                return Ok(if name == 2 {
                    socket.send_mss() as i32
                } else {
                    i32::from(socket.quick_ack())
                });
            }
            return Ok(if name == 2 {
                i32::from(state.max_segment.unwrap_or(536))
            } else {
                i32::from(state.quick_ack)
            });
        }
        let state = self.state.borrow();
        if self.kind == 1
            && ((level, name) == (0, 1) || (level, name) == (41, 67) && self.family == 10)
        {
            return Ok(state.udp_options[usize::from(level == 41)]
                .fields
                .traffic_class
                .unwrap_or(0)
                .into());
        }
        if matches!(self.kind, 1 | 2) && (level == 0 || level == 41 && self.family == 10) {
            match (level, name) {
                (0, 10) => return Ok(state.ipv4_pmtu as i32),
                (41, 23) => return Ok(state.ipv6_pmtu as i32),
                (0, 14) | (41, 24) => {
                    let peer = state.peer.ok_or(NetError(107))?;
                    drop(state);
                    if self.kind == 2 && self.udp_group(peer.ip()) {
                        return Ok(self.group_source(peer, None)?.0.mtu as i32);
                    }
                    let mtu = self.path_mtu(peer.ip())?;
                    let fabric = self.network.0.fabric.0.borrow();
                    let now = fabric.now();
                    let n = fabric.nodes.get(&self.network.0.key).ok_or(NetError(100))?;
                    let state = self.state.borrow();
                    let learned = state
                        .handles
                        .iter()
                        .filter_map(|&h| {
                            if self.kind == 1 {
                                n.sockets.get::<tcp::Socket>(h).learned_path_mtu(now)
                            } else {
                                n.sockets.get::<udp::Socket>(h).path_mtu(peer.ip(), now)
                            }
                        })
                        .min();
                    return Ok(learned.map_or(mtu, |value| mtu.min(value as u32)) as i32);
                }
                _ => {}
            }
        }
        if matches!(self.kind, 3 | 4)
            && ((level, name) == (0, 11) && self.family == 2
                || (level, name) == (41, 25) && self.family == 10)
        {
            return Ok(i32::from(
                state.udp_errors.as_ref().unwrap().enabled(level == 41),
            ));
        }
        if self.kind == 2 && (level == 0 || level == 41 && self.family == 10)
            || self.kind == 3 && level == if self.family == 2 { 0 } else { 41 }
        {
            let options = state.udp_options[usize::from(level == 41)];
            match (level, name) {
                (0, 1) | (41, 67) => {
                    return Ok(i32::from(options.fields.traffic_class.unwrap_or(0)));
                }
                (0, 2) | (41, 16) => return Ok(i32::from(options.fields.hop_limit.unwrap_or(64))),
                (0, 11) | (41, 25) if matches!(self.kind, 2..=4) => {
                    return Ok(i32::from(
                        state.udp_errors.as_ref().unwrap().enabled(level == 41),
                    ));
                }
                (0, 8) | (41, 49) => return Ok(i32::from(options.receive_info)),
                (0, 20) | (41, 74) if self.kind == 2 => {
                    return Ok(i32::from(options.original_destination));
                }
                (0, 13) | (41, 66) => return Ok(i32::from(options.receive_class)),
                (0, 12) | (41, 51) => return Ok(i32::from(options.receive_hops)),
                _ => {}
            }
        }
        match (level, name) {
            (0, 3) | (41, 36) if self.kind == 4 && (self.family == 2) == (level == 0) => {
                Ok(i32::from(state.header_included))
            }
            (1, 3) => Ok(if self.kind == 3 {
                2
            } else if self.kind == 4 {
                3
            } else {
                self.kind as i32
            }),
            (1, 39) => Ok(self.family as i32),
            (1, 38) => Ok(i32::from(self.protocol)),
            (1, 30) => Ok(i32::from(state.connection == Connection::Listening)),
            (41, 17..=19 | 29) if self.family == 10 && self.kind == 2 => {
                Ok(state.multicast_value(name))
            }
            (0, 33 | 34) if self.kind == 1 => Ok(state.multicast_value(name)),
            (0, 32 | 33 | 34 | 49) if self.kind == 2 || self.raw_udp() => {
                Ok(state.multicast_value(name))
            }
            (1, 2) => Ok(i32::from(state.reuse)),
            (1, 15) if matches!(self.kind, 1 | 2) => Ok(i32::from(state.reuse_port)),
            (1, 29 | 35 | 63 | 64) if matches!(self.kind, 1..=4) => {
                Ok(i32::from(state.timestamp_option == name))
            }
            (17, 1) if self.kind == 2 => Ok(i32::from(state.cork)),
            (17, 103) if self.kind == 2 => Ok(i32::from(state.udp_segment)),
            (17, 104) if self.kind == 2 => Ok(i32::from(state.udp_gro)),
            (1, 11) if matches!(self.kind, 1 | 2) => Ok(i32::from(state.no_check)),
            (1, 16) => Err(NetError(95)),
            (1, 10) => Ok(i32::from(state.oob_inline)),
            (1, 18) if matches!(self.kind, 1 | 2) => Ok(state.receive_low_water),
            (1, 9) => Ok(i32::from(state.keepalive)),
            (1, 6) => Ok(i32::from(state.broadcast)),
            (0, 2) if self.family == 2 => Ok(state.hop_limit as i32),
            (41, 16) if self.family == 10 => Ok(state.hop_limit as i32),
            (0, 12) | (41, 51 | 8) => Ok(i32::from(state.receive_hops)),
            (0, 1 | 8 | 13) | (41, 49 | 66 | 67)
                if self.raw_transport() && (level == 41) == (self.family == 10) =>
            {
                let options = state.udp_options[usize::from(level == 41)];
                Ok(match name {
                    1 | 67 => options.fields.traffic_class.unwrap_or(0).into(),
                    8 | 49 => i32::from(options.receive_info),
                    _ => i32::from(options.receive_class),
                })
            }
            (41, 7) if self.family == 2 && self.kind == 4 => Err(NetError(95)),
            (41 | 255, 7) if self.family == 10 && self.kind == 4 => Ok(state.raw_checksum),
            (1, 7 | 8) => Ok(if matches!(self.kind, 1 | 2) || self.raw_transport() {
                if name == 8 {
                    state.receive_buffer
                } else {
                    state.send_buffer
                }
            } else {
                BUFFER
            } as i32),
            (6, 3) if self.kind == 1 => Ok(i32::from(state.cork)),
            (6, 7) if self.kind == 1 => Ok(state.syn_retries.unwrap_or(6).into()),
            (6, 9) if self.kind == 1 => Ok(state.defer_accept_secs as i32),
            (6, 10) if self.kind == 1 => Ok(state.window_clamp as i32),
            (6, 36) if self.kind == 1 => Ok(i32::from(state.receive_inq)),
            (6, 18) if self.kind == 1 => Ok(state.user_timeout_ms as i32),
            (6, 8) if self.kind == 1 => Ok(state.fin_wait_seconds),
            (6, 1) if self.kind == 1 => Ok(i32::from(state.nodelay)),
            (6, 4) if self.kind == 1 => Ok(state.keep_idle as i32),
            (6, 5) if self.kind == 1 => Ok(state.keep_interval as i32),
            (6, 6) if self.kind == 1 => Ok(state.keep_count as i32),
            (41, 26) if self.family == 10 => Ok(i32::from(state.v6_only)),
            _ => Err(NetError(92)),
        }
    }
}

impl Socket {
    pub fn last_packet_ns(&self) -> Result<u64> {
        if !matches!(self.kind, 2..=4) {
            return Err(NetError(25));
        }
        self.state.borrow().last_packet_ns.ok_or(NetError(2))
    }
    pub(crate) fn congestion_name(&self) -> Result<[u8; 16]> {
        if self.kind != 1 {
            return Err(NetError(95));
        }
        let name: &[u8] = match self.state.borrow().congestion {
            tcp::CongestionControl::Cubic => b"cubic",
            tcp::CongestionControl::Reno => b"reno",
            tcp::CongestionControl::Bbr => b"bbr",
            tcp::CongestionControl::None => b"none",
        };
        let mut out = [0; 16];
        out[..name.len()].copy_from_slice(name);
        Ok(out)
    }
    // Called only after close has removed the last file description and socket
    // lease. The caller can park while the original transport drains its FIN.
    pub(crate) fn start_linger(&self) -> Option<Duration> {
        let [enabled, seconds] = self.linger_policy.get();
        if self.kind != 1 || enabled == 0 || seconds == 0 {
            return None;
        }
        let mut fabric = self.network.0.fabric.0.borrow_mut();
        let mut state = self.state.borrow_mut();
        if state.connection != Connection::Connected {
            return None;
        }
        let node = fabric.nodes.get_mut(&self.network.0.key)?;
        let tcp = node.sockets.get_mut::<tcp::Socket>(state.handles[0]);
        if tcp.recv_queue() != 0 {
            return None;
        }
        tcp.close_final();
        if !matches!(
            tcp.state(),
            tcp::State::FinWait1 | tcp::State::Closing | tcp::State::LastAck
        ) {
            return None;
        }
        state.linger_closing = true;
        drop(state);
        node.dirty = true;
        fabric.tick();
        Some(Duration::from_secs(seconds.into()))
    }
    pub(crate) fn linger_done(&self) -> bool {
        let mut fabric = self.network.0.fabric.0.borrow_mut();
        fabric.observe();
        let state = self.state.borrow();
        let Some(node) = fabric.nodes.get(&self.network.0.key) else {
            return true;
        };
        !matches!(
            node.sockets.get::<tcp::Socket>(state.handles[0]).state(),
            tcp::State::FinWait1 | tcp::State::Closing | tcp::State::LastAck
        )
    }
    pub(crate) fn bind_device(&self, value: &[u8], can_rebind: bool) -> Result<()> {
        if value.len() > 16 {
            return Err(NetError(22));
        }
        let end = value.iter().position(|b| *b == 0).unwrap_or(value.len());
        let device = if value[..end].is_empty() {
            None
        } else if let Some(view) = self.network.0.routing.get() {
            Some(view.device(&value[..end])?)
        } else {
            match &value[..end] {
                b"lo" => Some(1),
                b"eth0" if !self.network.is_isolated() => Some(2),
                _ => return Err(NetError(19)),
            }
        };
        if self.kind != 4 && self.network.0.routing.get().is_none() {
            return Err(NetError(95));
        }
        let mut fabric = self.network.0.fabric.0.borrow_mut();
        let node = fabric
            .nodes
            .get_mut(&self.network.0.key)
            .ok_or(NetError(100))?;
        let mut state = self.state.borrow_mut();
        if state.device.is_some() && !can_rebind {
            return Err(NetError(1));
        }
        state.device = device;
        state.shared_tcp_binding |= self.kind == 1 && device.is_some();
        let index = device.unwrap_or(0);
        for handle in &state.handles {
            match self.kind {
                1 => node
                    .sockets
                    .get_mut::<tcp::Socket>(*handle)
                    .set_bind_priority(
                        index,
                        state.listener_rank,
                        state.bound.is_some_and(|a| !a.ip().is_unspecified()),
                    ),
                2 => node
                    .sockets
                    .get_mut::<udp::Socket>(*handle)
                    .set_ingress_device(index),
                _ => {}
            }
        }
        self.route_device.set(device.unwrap_or(0));
        Ok(())
    }
    pub(crate) fn bound_device_name(&self) -> Result<Vec<u8>> {
        let Some(index) = self.state.borrow().device else {
            return Ok(Vec::new());
        };
        let mut name = if let Some(view) = self.network.0.routing.get() {
            view.graph
                .read()
                .unwrap()
                .device(view.namespace, index)?
                .name
        } else {
            match index {
                1 => b"lo".to_vec(),
                2 => b"eth0".to_vec(),
                _ => return Err(NetError(19)),
            }
        };
        name.push(0);
        Ok(name)
    }
    pub fn linger(&self) -> Result<[u8; 8]> {
        let [enabled, seconds] = self.linger_policy.get();
        let mut value = [0; 8];
        value[..4].copy_from_slice(&enabled.to_le_bytes());
        value[4..].copy_from_slice(&seconds.to_le_bytes());
        Ok(value)
    }
    pub fn icmp6_filter(&self) -> Result<[u8; 32]> {
        if self.kind == 4 && self.family == 2 {
            return Err(NetError(95));
        }
        if self.kind != 4 || self.protocol != 58 {
            return Err(NetError(92));
        }
        Ok(self.state.borrow().icmp6_filter)
    }
    pub fn set_filter(&self, instructions: Option<&[u8]>) -> Result<()> {
        if !matches!(self.kind, 1 | 2) {
            return Err(NetError(if instructions.is_none() { 2 } else { 92 }));
        }
        let filter = instructions
            .map(crate::socket_filter::Program::new)
            .transpose()?
            .map(|program| Arc::new(program) as Arc<dyn trames_tcpip_core::socket::ReceiveFilter>);
        let mut fabric = self.network.0.fabric.0.borrow_mut();
        let mut state = self.state.borrow_mut();
        if filter.is_none() && state.receive_filter.is_none() {
            return Err(NetError(2));
        }
        let node = fabric
            .nodes
            .get_mut(&self.network.0.key)
            .ok_or(NetError(100))?;
        for &handle in &state.handles {
            if self.kind == 1 {
                let socket = node.sockets.get_mut::<tcp::Socket>(handle);
                // Half-open slots still use the listener policy. Established children
                // have their own snapshot even before accept().
                if state.connection != Connection::Listening
                    || matches!(socket.state(), tcp::State::Listen | tcp::State::SynReceived)
                {
                    socket.set_receive_filter(filter.clone());
                }
            } else {
                node.sockets
                    .get_mut::<udp::Socket>(handle)
                    .set_receive_filter(filter.clone());
            }
        }
        state.receive_filter = filter;
        Ok(())
    }

    pub fn set_option_bytes(&self, level: u32, name: u32, value: &[u8]) -> Result<()> {
        if (level, name) == (1, 47) && value.len() >= 8 {
            return self.set_pacing_rate(u64::from_le_bytes(value[..8].try_into().unwrap()));
        }
        if (level, name) == (255, 1) && self.family == 2 && self.kind == 4 {
            if self.protocol != 1 {
                return Err(NetError(95));
            }
            let mut fabric = self.network.0.fabric.0.borrow_mut();
            let mut state = self.state.borrow_mut();
            let length = value.len().min(4);
            state.icmp_filter[..length].copy_from_slice(&value[..length]);
            let node = fabric
                .nodes
                .get_mut(&self.network.0.key)
                .ok_or(NetError(100))?;
            node.sockets
                .get_mut::<raw::Socket>(state.handles[0])
                .set_icmp_filter(u32::from_le_bytes(state.icmp_filter));
            return Ok(());
        }
        if (level, name) == (1, 27) {
            return self.set_filter(None);
        }
        if (level, name) == (6, 13) && self.kind == 1 {
            let name = value.split(|b| *b == 0).next().unwrap_or_default();
            let selected = match name {
                b"reno" => tcp::CongestionControl::Reno,
                b"bbr" => tcp::CongestionControl::Bbr,
                b"cubic" => tcp::CongestionControl::Cubic,
                _ => return Err(NetError(2)),
            };
            let mut fabric = self.network.0.fabric.0.borrow_mut();
            let mut state = self.state.borrow_mut();
            if state.congestion != selected {
                let node = fabric
                    .nodes
                    .get_mut(&self.network.0.key)
                    .ok_or(NetError(100))?;
                for &h in &state.handles {
                    node.sockets
                        .get_mut::<tcp::Socket>(h)
                        .set_congestion_control(selected);
                }
                state.congestion = selected;
                node.dirty = true;
            }
            return Ok(());
        }
        if level == 41 && self.family == 10 && self.kind == 2 && matches!(name, 20 | 21) {
            return self.ipv6_membership(name == 20, value);
        }
        if level == 0 && (self.kind == 2 || self.raw_udp()) && matches!(name, 32 | 35 | 36) {
            return self.membership(name, value);
        }
        if (self.kind == 2 || self.raw_udp())
            && (level == 0 && (37..=48).contains(&name)
                || level == 41 && self.family == 10 && (42..=48).contains(&name))
        {
            return self.source_membership(level, name, value);
        }
        if (level, name) == (1, 13) {
            let linger = crate::parse_linger(value)?;
            self.linger_policy
                .update(|[_, seconds]| linger.map_or([0, seconds], |d| [1, d.as_secs() as u32]));
            return Ok(());
        }
        if (level, name) == (58, 1) && self.protocol == 58 && self.kind == 4 {
            let length = value.len().min(32);
            let mut fabric = self.network.0.fabric.0.borrow_mut();
            let mut state = self.state.borrow_mut();
            state.icmp6_filter[..length].copy_from_slice(&value[..length]);
            let node = fabric
                .nodes
                .get_mut(&self.network.0.key)
                .ok_or(NetError(100))?;
            node.sockets
                .get_mut::<raw::Socket>(state.handles[0])
                .set_icmp6_filter(state.icmp6_filter);
            return Ok(());
        }
        if (level, name) == (1, 25) {
            return self.bind_device(value, true);
        }
        if value.len() < 4 {
            return Err(NetError(22));
        }
        self.set_option(
            level,
            name,
            i32::from_le_bytes(value[..4].try_into().unwrap()),
        )
    }
    pub fn ancillary_hop(&self) -> Option<(u32, u32, u8)> {
        let state = self.state.borrow();
        if !state.receive_hops {
            return None;
        }
        state.last_hop.map(|hop| {
            if self.family == 2 {
                (0, 2, hop)
            } else {
                (41, state.hop_message, hop)
            }
        })
    }
    fn icmp_or_raw_source(&self, bound: IpAddr, a: SocketAddr) -> Result<IpAddr> {
        Ok(if !bound.is_unspecified() {
            bound
        } else if let Some(view) = self.network.0.routing.get() {
            self.route_source(view, a.ip())?
        } else if a.ip().is_loopback() {
            if self.family == 2 {
                Ipv4Addr::LOCALHOST.into()
            } else {
                Ipv6Addr::LOCALHOST.into()
            }
        } else if self.family == 2 {
            self.network.0.info.ipv4.into()
        } else {
            self.network.0.info.ipv6.into()
        })
    }
    fn send_raw(
        &self,
        bytes: &[u8],
        destination: Option<SocketAddr>,
        control: crate::DatagramControl,
    ) -> Result<usize> {
        if self.family == 10 && destination.is_some_and(|a| a.is_ipv4()) {
            return Err(NetError(22));
        }
        let a = destination
            .map(|a| self.normalize(a))
            .transpose()?
            .or(self.state.borrow().peer)
            .ok_or(NetError(89))?;
        let hdrincl = self.state.borrow().header_included;
        if (hdrincl || self.raw_udp()) && self.udp_group(a.ip()) {
            return self.send_group(a, bytes, control);
        }
        let ipv6 = self.family == 10;
        if control.packet_info.is_some() || control.fields[usize::from(!ipv6)] != Default::default()
        {
            return Err(NetError(95));
        }
        let maximum = if hdrincl || self.raw_transport() {
            let mtu = self.path_mtu(a.ip())? as usize;
            if hdrincl {
                mtu.min(if ipv6 { 65575 } else { 65535 })
            } else if ipv6 {
                mtu.saturating_sub(40).min(65535)
            } else {
                mtu.min(65535).saturating_sub(20)
            }
        } else {
            self.destination(a)?;
            1400
        };
        if bytes.len() > maximum {
            return Err(NetError(90));
        }
        if self.state.borrow().bound.is_none() {
            self.ensure_bound()?;
        }
        if !hdrincl
            && !self.raw_transport()
            && bytes.len() >= 8
            && bytes[0] == if self.family == 2 { 8 } else { 128 }
            && bytes[1] == 0
        {
            let mut state = self.state.borrow_mut();
            let identifier = u16::from_be_bytes([bytes[4], bytes[5]]);
            if state.raw_identifiers.len() >= 32 && !state.raw_identifiers.contains(&identifier) {
                return Err(NetError(105));
            }
            state.raw_identifiers.insert(identifier);
        }
        let mut fabric = self.network.0.fabric.0.borrow_mut();
        let state = self.state.borrow();
        if state.write_closed {
            return Err(NetError(32));
        }
        if state
            .device
            .is_some_and(|i| (i == 1) != a.ip().is_loopback())
        {
            return Err(NetError(101));
        }
        let source = self.icmp_or_raw_source(state.bound.unwrap().ip(), a)?;
        let n = fabric
            .nodes
            .get_mut(&self.network.0.key)
            .ok_or(NetError(100))?;
        let fields = control.fields[usize::from(ipv6)];
        let class = fields
            .traffic_class
            .or(state.udp_options[usize::from(ipv6)].fields.traffic_class)
            .unwrap_or(0);
        let mut route = None;
        let data = if hdrincl {
            let (packet, header_destination) = n.port.complete_raw_header(bytes, source)?;
            route = (header_destination != a.ip()).then_some(a.ip());
            packet
        } else if self.family == 2 {
            let (IpAddr::V4(source), IpAddr::V4(destination)) = (source, a.ip()) else {
                return Err(NetError(97));
            };
            let mut header = packet::raw_ipv4(
                source,
                destination,
                self.protocol,
                fields.hop_limit.unwrap_or(state.hop_limit),
                bytes,
            );
            header[1] = class;
            trames_tcpip_core::wire::ip::fill_v4_checksum(&mut header).expect("IPv4 header");
            header
        } else {
            let (IpAddr::V6(source), IpAddr::V6(destination)) = (source, a.ip()) else {
                return Err(NetError(97));
            };
            let mut header = vec![0; 40];
            header[0] = 0x60 | (class >> 4);
            header[1] = class << 4;
            header[4..6].copy_from_slice(&(bytes.len() as u16).to_be_bytes());
            header[6] = self.protocol;
            header[7] = fields.hop_limit.unwrap_or(state.hop_limit);
            header[8..24].copy_from_slice(&source.octets());
            header[24..40].copy_from_slice(&destination.octets());
            header.extend_from_slice(bytes);
            if let Ok(offset) = usize::try_from(state.raw_checksum) {
                let payload = &mut header[40..];
                payload
                    .get_mut(offset..offset + 2)
                    .ok_or(NetError(22))?
                    .fill(0);
                let sum = packet::raw_v6_checksum(source, destination, self.protocol, payload);
                let sum = if sum == 0 && self.protocol == 17 {
                    u16::MAX
                } else {
                    sum
                };
                payload[offset..offset + 2].copy_from_slice(&sum.to_be_bytes());
            }
            header
        };
        if hdrincl || self.raw_transport() {
            n.port.send_raw(data, route, self.mark.get())?;
        } else {
            n.sockets
                .get_mut::<raw::Socket>(state.handles[0])
                .send_slice(&data)
                .map_err(|_| NetError(11))?;
        }
        drop(fabric);
        drop(state);
        self.fabric().advance(Some(self.network.0.key));
        if let Some(errno) = self.state.borrow_mut().error.take() {
            Err(NetError(errno))
        } else {
            Ok(bytes.len())
        }
    }
    fn raw_receive_header(
        &self,
        state: &State,
        data: &[u8],
        interface: u32,
    ) -> Option<(packet::Header, u32)> {
        let header = packet::header(data)?;
        let peer = header.tuple.source.ip();
        let destination = header.tuple.destination.ip();
        let ingress = if interface != 0 {
            interface
        } else if destination.is_loopback() {
            1
        } else {
            2
        };
        if state.peer.is_some_and(|a| a.ip() != peer)
            || state
                .bound
                .is_some_and(|a| !a.ip().is_unspecified() && a.ip() != destination)
            || state.device.is_some_and(|index| index != ingress)
        {
            return None;
        }
        if self.raw_transport() && state.raw_checksum >= 0 {
            if let (IpAddr::V6(src), IpAddr::V6(dst)) = (peer, destination) {
                let payload = &data[header.offset..];
                if payload.len() < state.raw_checksum as usize + 2
                    || packet::raw_v6_checksum(src, dst, self.protocol, payload) != 0
                {
                    return None;
                }
            }
        }
        Some((header, ingress))
    }
    fn recv_raw(&self, count: usize, flags: u32) -> Result<Received> {
        if !self.raw_transport() && self.state.borrow().bound.is_none() {
            self.ensure_bound()?;
        }
        let mut fabric = self.network.0.fabric.0.borrow_mut();
        let mut state = self.state.borrow_mut();
        state.udp_errors.as_ref().unwrap().check_pending()?;
        if let Some(errno) = state.error.take() {
            return Err(NetError(errno));
        }
        if state.read_closed {
            return Ok(Received {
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
            });
        }
        let n = fabric
            .nodes
            .get_mut(&self.network.0.key)
            .ok_or(NetError(100))?;
        let socket = n.sockets.get_mut::<raw::Socket>(state.handles[0]);
        // Leave a peeked packet in the protocol queue. It still consumes
        // receive credit, including the one-datagram empty queue allowance.
        let mut remaining = 16;
        let (packet, stamp, header, ingress) = loop {
            if remaining == 0 {
                return Err(NetError(11));
            }
            remaining -= 1;
            let (metadata, data) = socket.peek_with_metadata().map_err(|_| NetError(11))?;
            if let Some((header, ingress)) =
                self.raw_receive_header(&state, data, metadata.interface)
            {
                break (data, metadata.received_ns, header, ingress);
            }
            socket.recv_with_metadata().map_err(|_| NetError(11))?;
        };
        let peer = header.tuple.source.ip();
        state.last_hop = Some(if self.family == 2 {
            packet[8]
        } else {
            packet[7]
        });
        let ipv6 = self.family == 10;
        let data = if ipv6 {
            &packet[header.offset..]
        } else {
            packet
        };
        let length = data.len();
        let options = state.udp_options[usize::from(ipv6)];
        let destination = header.tuple.destination.ip();
        let timestamp = (state.timestamp_option != 0).then_some((state.timestamp_option, stamp));
        let received = Received {
            stream_minimum: 0,
            packet_address: None,
            netlink_address: None,
            credentials: None,
            ip: crate::ReceivedIp {
                ipv6,
                timestamp,
                fields: crate::IpFields {
                    traffic_class: options.receive_class.then(|| {
                        if ipv6 {
                            (packet[0] << 4) | packet[1] >> 4
                        } else {
                            packet[1]
                        }
                    }),
                    ..Default::default()
                },
                ..Default::default()
            },
            packet_info: options.receive_info.then_some(crate::PacketInfo {
                interface: ingress,
                address: destination,
            }),
            data: data[..count.min(length)].to_vec(),
            address: Some(SocketAddr::new(peer, 0)),
            length,
            truncated: count < length,
        };
        if state.timestamp_option == 0 {
            state.last_packet_ns = Some(stamp);
        }
        if flags & MSG_PEEK == 0 {
            socket.recv_with_metadata().map_err(|_| NetError(11))?;
        }
        Ok(received)
    }
    fn send_icmp(&self, bytes: &[u8], destination: Option<SocketAddr>) -> Result<usize> {
        let a = if let Some(a) = destination {
            self.normalize(a)?
        } else {
            self.state.borrow().peer.ok_or(NetError(89))?
        };
        self.destination(a)?;
        if bytes.len() > if a.is_ipv4() { 65535 - 20 } else { 65535 } {
            return Err(NetError(90));
        }
        if bytes.len() < 8 || bytes[0] != if a.is_ipv4() { 8 } else { 128 } || bytes[1] != 0 {
            return Err(NetError(22));
        }
        if self.state.borrow().bound.is_none() {
            self.ensure_bound()?;
        }
        let mut i = self.network.0.fabric.0.borrow_mut();
        let state = self.state.borrow();
        if state.write_closed {
            return Err(NetError(32));
        }
        let bound = state.bound.unwrap();
        let source = self.icmp_or_raw_source(bound.ip(), a)?;
        if source.is_ipv4() != a.is_ipv4() {
            return Err(NetError(97));
        }
        let fields = state.udp_options[usize::from(a.is_ipv6())].fields;
        let mut metadata = icmp::MessageMetadata::from(a.ip());
        metadata.local = Some(source);
        metadata.ip.mark = self.mark.get();
        metadata.ip.traffic_class = fields.traffic_class.unwrap_or(0);
        metadata.ip.hop_limit = fields.hop_limit;
        let n = i.nodes.get_mut(&self.network.0.key).ok_or(NetError(100))?;
        let data = n
            .sockets
            .get_mut::<icmp::Socket>(state.handles[0])
            .send_with_metadata(bytes.len(), metadata)
            .map_err(|_| NetError(11))?;
        data.copy_from_slice(bytes);
        data[4..6].copy_from_slice(&bound.port().to_be_bytes());
        drop(i);
        drop(state);
        self.fabric().advance(Some(self.network.0.key));
        if let Some(errno) = self.state.borrow_mut().error.take() {
            Err(NetError(errno))
        } else {
            Ok(bytes.len())
        }
    }
    fn recv_icmp(&self, count: usize, flags: u32) -> Result<Received> {
        let mut i = self.network.0.fabric.0.borrow_mut();
        let mut state = self.state.borrow_mut();
        state.udp_errors.as_ref().unwrap().check_pending()?;
        if let Some(errno) = state.error.take() {
            return Err(NetError(errno));
        }
        if state.read_closed {
            return Ok(Received {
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
            });
        }
        let node = i.nodes.get_mut(&self.network.0.key).ok_or(NetError(100))?;
        let handle = *state.handles.first().ok_or(NetError(11))?;
        let socket = node.sockets.get_mut::<icmp::Socket>(handle);
        let ipv6 = self.family == 10;
        let options = state.udp_options[usize::from(ipv6)];
        loop {
            let (data, meta) = socket.peek_with_metadata().map_err(|_| NetError(11))?;
            let peer = meta.peer;
            let destination = meta.local.expect("received ICMP destination");
            if data.first() != Some(&if ipv6 { 129 } else { 0 })
                || state.peer.is_some_and(|a| a.ip() != peer)
                || state
                    .bound
                    .is_some_and(|a| !a.ip().is_unspecified() && a.ip() != destination)
            {
                socket.recv().map_err(|_| NetError(11))?;
                continue;
            }
            let length = data.len();
            let stamp = meta.received_ns;
            let timestamp =
                (state.timestamp_option != 0).then_some((state.timestamp_option, stamp));
            let received = Received {
                stream_minimum: 0,
                packet_address: None,
                netlink_address: None,
                credentials: None,
                ip: crate::ReceivedIp {
                    ipv6,
                    timestamp,
                    spec_destination: Some(Ipv4Addr::UNSPECIFIED),
                    fields: crate::IpFields {
                        traffic_class: options.receive_class.then_some(meta.ip.traffic_class),
                        hop_limit: meta.ip.hop_limit.filter(|_| options.receive_hops),
                    },
                    ..Default::default()
                },
                packet_info: options.receive_info.then(|| crate::PacketInfo {
                    interface: if meta.ip.ingress_index != 0 {
                        meta.ip.ingress_index
                    } else if destination.is_loopback() {
                        1
                    } else {
                        2
                    },
                    address: destination,
                }),
                data: data[..count.min(length)].to_vec(),
                address: Some(SocketAddr::new(peer, 0)),
                length: if flags & MSG_TRUNC != 0 {
                    length
                } else {
                    count.min(length)
                },
                truncated: count < length,
            };
            if state.timestamp_option == 0 {
                state.last_packet_ns = Some(stamp);
            }
            if flags & MSG_PEEK == 0 {
                socket.recv().map_err(|_| NetError(11))?;
            }
            return Ok(received);
        }
    }
}
