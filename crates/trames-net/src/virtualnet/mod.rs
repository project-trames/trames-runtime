// SPDX-License-Identifier: GPL-3.0-or-later
//! A bounded IP fabric. Only the trusted gateway opens native sockets.
use crate::dns;
use crate::shared_state::{Cell, FabricMember, FabricState};
use crate::socket_quota::{Quota, Reservation};
use core::ops::Deref;
use trames_shared::prelude::*;
#[cfg(not(target_os = "none"))]
mod discovery;
#[cfg(not(target_os = "none"))]
mod endpoint;
mod ethernet;
#[cfg(not(target_os = "none"))]
pub use endpoint::EthernetGateway;
mod multicast;
mod queue_link;
#[cfg(not(target_os = "none"))]
mod wire;
mod wire_tcp;
use trames_shared::flows;
#[cfg(not(target_os = "none"))]
pub use wire::{WireSource, WireWait};
pub use wire_tcp::WireQueueStats;
mod gateway;
mod gso;
mod link;
mod local_tcp;
use crate::LinkSignal;
pub use link::{ExternalLink, LinkWait};
pub use local_tcp::OffloadStats;
#[cfg(test)]
mod icmp_tests;
pub(crate) mod packet;
mod raw_errors;
mod sockets;
mod udp_errors;
use super::native::{
    self, NetError, NetworkMode, Received, MAX_BUFFER, MAX_TRANSFER, MSG_DONTWAIT, MSG_MORE,
    MSG_NOSIGNAL, MSG_OOB, MSG_PEEK, MSG_TRUNC,
};
use crate::ethernet::PacketType;
use alloc::{collections::BTreeMap, collections::VecDeque, sync::Arc, sync::Weak};
use core::{net::IpAddr, net::Ipv4Addr, net::Ipv6Addr, net::SocketAddr, time::Duration};
use packet::{Port, Tuple};
use trames_shared::time::Instant;
use trames_tcpip_core::{
    iface::{Config, Interface, IpCidr, SocketHandle, SocketSet},
    socket::{icmp, raw, tcp, udp},
    storage::PacketQueue,
};
type Result<T> = core::result::Result<T, NetError>;
fn tcp_errno(failure: tcp::Failure) -> u32 {
    match failure {
        tcp::Failure::HostUnreachable => 113,
        tcp::Failure::NetworkUnreachable => 101,
        tcp::Failure::PermissionDenied => 13,
        tcp::Failure::ProtocolUnreachable => 92,
        tcp::Failure::ParameterProblem => 71,
        tcp::Failure::Refused => 111,
        tcp::Failure::Reset => 104,
        tcp::Failure::PeerAlreadyClosed => 32,
        tcp::Failure::TimedOut => 110,
    }
}
pub use trames_kernel_net::transport::{LinkStats, NetworkInfo, NetworkStats};
const BUFFER: usize = 65536;
#[derive(Clone)]
// Reading an event-source revision must not open a packet transaction.
// Only the fabric owner writes the counter. It is a hint for rearming,
// never a publication channel for socket state.
pub struct Fabric(FabricState<Inner>, Arc<Revisions>);
struct Revisions {
    uplink: Cell<u64>,
    committed: Cell<u64>,
}
pub(crate) struct ProtocolSnapshot {
    pub external: Option<LinkWait>,
    pub deadline: Option<Instant>,
    pub dns: Option<(Arc<LinkSignal>, Instant)>,
    pub native: Vec<(Arc<native::Socket>, u16)>,
}
struct TransitPacket {
    segmentation: Option<packet::Segmentation>,
    mark: u32,
    node: u64,
    ingress: Option<(u32, PacketType)>,
    route: Option<IpAddr>,
    source: [u8; 6],
    bytes: Vec<u8>,
}
impl TransitPacket {
    fn outgoing(node: u64, tx: packet::Outgoing) -> Self {
        let packet::Outgoing {
            bytes,
            route,
            mark,
            segmentation,
        } = tx;
        Self {
            segmentation,
            node,
            ingress: None,
            source: [0; 6],
            route,
            mark,
            bytes,
        }
    }
}
struct Inner {
    // Last complete control transaction. A contended nonblocking reader
    // may reuse its empty observation until another turn publishes state.
    transaction: u64,
    drivers: Vec<Weak<trames_shared::Readiness>>,
    active_tcp: Vec<Arc<local_tcp::Pair>>,
    wire_tcp: wire_tcp::Queues,
    offload_stats: local_tcp::OffloadStats,
    driver_dirty: bool,
    udp_pressure: bool,
    armed_until: Option<Instant>,
    close_batch_until: Option<Instant>,
    notifications: Vec<Arc<trames_shared::Readiness>>,
    transit: VecDeque<TransitPacket>,
    ethernet: VecDeque<(crate::netdev::View, crate::ethernet::Action)>,
    ethernet_switch: Arc<crate::ethernet::Switch>,
    started: Instant,
    next_node: u64,
    // Keep per-node protocol state out of B-tree insertion/split frames.
    nodes: BTreeMap<u64, Box<Node>>,
    gateway: gateway::Gateway,
    stats: NetworkStats,
    drop_every: u32,
    corrupt_every: u32,
    external: Option<link::External>,
    revision: Arc<Revisions>,
}
struct DetachedTcp {
    reuse_addr: bool,
    device: Option<u32>,
    handle: SocketHandle,
    deadline: Instant,
    fin_wait_seconds: i32,
    in_fin_wait2: bool,
}

impl DetachedTcp {
    fn new(
        handle: SocketHandle,
        fin_wait_seconds: i32,
        now: Instant,
        reuse_addr: bool,
        device: Option<u32>,
    ) -> Self {
        Self {
            handle,
            reuse_addr,
            device,
            fin_wait_seconds,
            deadline: now + Duration::from_secs(30),
            in_fin_wait2: false,
        }
    }

    fn observe(&mut self, state: tcp::State, now: Instant) {
        let fin_wait2 = state == tcp::State::FinWait2;
        if self.in_fin_wait2 != fin_wait2 {
            self.in_fin_wait2 = fin_wait2;
            let seconds = if fin_wait2 {
                self.fin_wait_seconds.max(0) as u64
            } else {
                30
            };
            self.deadline = now + Duration::from_secs(seconds);
        }
    }
}

// Linux TCP remembers the last admitted reuse-port owner at bind time.
// A mixed REUSEADDR/REUSEPORT bucket uses a directional address match.
struct TcpBindBucket {
    owners: usize,
    reuse: Option<TcpReuseOwner>,
}

struct TcpReuseOwner {
    uid: u32,
    address: Option<(SocketAddr, bool)>,
}

impl TcpReuseOwner {
    fn admits(&self, uid: u32, address: SocketAddr, dual: bool) -> bool {
        self.uid == uid
            && self.address.is_none_or(|(cached, cached_dual)| {
                (cached.ip().is_unspecified() || cached.ip() == address.ip())
                    && sockets::addresses_overlap(cached, cached_dual, address, dual)
            })
    }
}

impl TcpBindBucket {
    fn record(&mut self, reusable: bool, uid: u32, address: SocketAddr, dual: bool) {
        if !reusable {
            self.reuse = None;
        } else if !self
            .reuse
            .as_ref()
            .is_some_and(|owner| owner.admits(uid, address, dual))
        {
            self.reuse = Some(TcpReuseOwner {
                uid,
                address: (self.owners != 0).then_some((address, dual)),
            });
        }
    }
}

struct Node {
    // Only a private EthernetGateway can grant a whole network node to a VM.
    // Ordinary fabric nodes always require a registered socket for egress.
    #[cfg(not(target_os = "none"))]
    packet_endpoint: bool,
    tcp_binds: BTreeMap<u16, TcpBindBucket>,
    // A successful private NIC open guides the next implicit TCP bind.
    next_tcp_pair: Option<u16>,
    udp_bind_order: u64,
    udp_readers: BTreeMap<u64, Arc<trames_shared::Readiness>>,
    next_listener: u64,
    growing_listeners: Vec<Weak<SocketMeta>>,
    tcp_waiters: BTreeMap<SocketHandle, Arc<trames_shared::Readiness>>,
    id: u8,
    owner: Weak<NamespaceData>,
    iface: Interface,
    sockets: SocketSet<'static>,
    port: Port,
    filter_rx: Port,
    gateway_rx: Port,
    registry: Vec<Weak<SocketMeta>>,
    multicast: multicast::Links,
    // The fabric owns transitions into and out of Connecting. Idle sockets
    // and accepted streams never participate in handshake completion.
    opening: Vec<Weak<SocketMeta>>,
    raw: Vec<Weak<SocketMeta>>,
    icmp_identifiers: BTreeMap<u16, Vec<Weak<SocketMeta>>>,
    detached: Vec<DetachedTcp>,
    links: [LinkStats; 2],
    configuration_revision: u64,
    dirty: bool,
    next_poll: Option<trames_tcpip_core::time::Instant>,
    #[cfg(test)]
    polls: u64,
    configuration_lo: bool,
}
impl Node {
    fn packet_endpoint(&self) -> bool {
        #[cfg(not(target_os = "none"))]
        return self.packet_endpoint;
        #[cfg(target_os = "none")]
        false
    }
    fn owns_flow(&self, socket: &Weak<SocketMeta>) -> bool {
        socket.strong_count() != 0 || self.packet_endpoint()
    }
    fn fragment_deadline(&self) -> Option<Instant> {
        [&self.port, &self.filter_rx, &self.gateway_rx]
            .into_iter()
            .filter_map(|p| p.fragments.deadline())
            .min()
    }
    fn expire_fragments(&mut self, now: Instant) {
        for p in [&mut self.port, &mut self.filter_rx, &mut self.gateway_rx] {
            if p.fragments.active() {
                p.fragments.expire(now);
            }
        }
    }
    fn set_ip_settings(&mut self, settings: &Arc<crate::IpSettings>) {
        for port in [&mut self.port, &mut self.filter_rx, &mut self.gateway_rx] {
            port.ip_settings = Some(settings.clone());
        }
    }
}
struct Namespace {
    data: Arc<NamespaceData>,
}
impl Deref for Namespace {
    type Target = NamespaceData;
    fn deref(&self) -> &Self::Target {
        &self.data
    }
}
// Packet observers may outlive the final control owner briefly. Their metadata
// carries no close callback, so dropping an observer under the fabric cannot
// recursively acquire the fabric lock.
struct NamespaceData {
    fabric: Fabric,
    key: u64,
    info: NetworkInfo,
    mode: NetworkMode,
    live: Arc<Quota>,
    ephemeral_port: Cell<u16>,
    standalone_ports: trames_kernel_net::PortSettings,
    finished: Cell<bool>,
    isolated: Cell<bool>,
    loopback_up: alloc::sync::Arc<crate::netdev::Loopback>,
    routing: trames_shared::Published<crate::netdev::View>,
    managed_uplink: bool,
}
#[derive(Clone)]
pub(super) struct Network(Arc<Namespace>);
use trames_kernel_net::transport::Connection;
#[derive(Clone, Copy, Default)]
struct UdpOptions {
    fields: crate::IpFields,
    receive_class: bool,
    receive_hops: bool,
    receive_info: bool,
    original_destination: bool,
}
/// Linux IP_MTU_DISCOVER and IPV6_MTU_DISCOVER. Mapped peers use IPv4.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
#[repr(i32)]
enum PmtuPolicy {
    Dont,
    #[default]
    Want,
    Do,
    Probe,
    Interface,
    Omit,
}

impl PmtuPolicy {
    fn parse(value: i32) -> Result<Self> {
        match value {
            0 => Ok(Self::Dont),
            1 => Ok(Self::Want),
            2 => Ok(Self::Do),
            3 => Ok(Self::Probe),
            4 => Ok(Self::Interface),
            5 => Ok(Self::Omit),
            _ => Err(NetError(22)),
        }
    }
    fn enforce_mtu(self) -> bool {
        matches!(self, Self::Do | Self::Probe | Self::Interface)
    }
    fn udp_df(self) -> bool {
        matches!(self, Self::Want | Self::Do | Self::Probe)
    }
    fn tcp_df(self) -> bool {
        matches!(self, Self::Want | Self::Do)
    }
}

struct State {
    handles: Vec<SocketHandle>,
    connection: Connection,
    bound: Option<SocketAddr>,
    peer: Option<SocketAddr>,
    error: Option<u32>,
    connect_result_pending: bool,
    read_closed: bool,
    write_closed: bool,
    v6_only: bool,
    reuse: bool,
    reuse_port: bool,
    listener_rank: u64,
    shared_tcp_binding: bool,
    tcp_bind_port: u16,
    udp_bind_order: u64,
    // Address and port requested by bind(2), before ephemeral allocation.
    requested_bind: Option<SocketAddr>,
    udp_readable: Option<Arc<trames_shared::Readiness>>,
    // A passive open shares readiness across its listener slots. An active
    // open waits on the socket itself until the handshake succeeds or fails.
    open_ready: Option<Arc<trames_shared::Readiness>>,
    udp_group: Option<u64>,
    nodelay: bool,
    cork: bool,
    max_segment: Option<u16>,
    quick_ack: bool,
    congestion: tcp::CongestionControl,
    fin_wait_seconds: i32,
    syn_retries: Option<u8>,
    defer_accept_secs: u32,
    user_timeout_ms: u32,
    window_clamp: u32,
    max_pacing_rate: u64,
    buffer_locked: [bool; 2],
    linger_closing: bool,
    receive_inq: bool,
    receive_low_water: i32,
    oob_inline: bool,
    no_check: bool,
    udp_segment: u16,
    pending_udp: Option<Box<sockets::PendingUdp>>,
    udp_gro: bool,
    timestamp_option: u32,
    last_packet_ns: Option<u64>,
    keepalive: bool,
    keep_idle: u32,
    keep_interval: u32,
    keep_count: u32,
    backlog: usize,
    hop_limit: u8,
    receive_hops: bool,
    ipv4_pmtu: PmtuPolicy,
    ipv6_pmtu: PmtuPolicy,
    udp_options: [UdpOptions; 2],
    receive_filter: Option<Arc<dyn trames_tcpip_core::socket::ReceiveFilter>>,
    udp_errors: Option<Arc<udp_errors::Errors>>,
    multicast: Option<Box<multicast::Options>>,
    last_hop: Option<u8>,
    broadcast: bool,
    icmp_filter: [u8; 4],
    icmp6_filter: [u8; 32],
    raw_checksum: i32,
    header_included: bool,
    hop_message: u32,
    device: Option<u32>,
    raw_identifiers: alloc::collections::BTreeSet<u16>,
    receive_buffer: usize,
    send_buffer: usize,
}
pub(super) struct Socket {
    network: Network,
    meta: Arc<SocketMeta>,
    _reservation: Reservation,
}
impl Deref for Socket {
    type Target = SocketMeta;
    fn deref(&self) -> &Self::Target {
        &self.meta
    }
}
pub(super) struct SocketMeta {
    family: u32,
    protocol: u8,
    kind: u32,
    // Protocol callbacks and application operations edit the same socket
    // under its actual fabric. A registry observer can outlive Socket and
    // retains the gate, never a second socket or a close callback.
    state: FabricMember<Inner, State>,
    local_tcp: trames_shared::Published<local_tcp::Endpoint>,
    wire_tcp: trames_shared::Published<Box<wire_tcp::Endpoint>>,
    empty_udp_at: Cell<u64>,
    // SO_LINGER is one socket option. A final close with no wait needs
    // neither the transport state nor a separate pass through the fabric.
    linger_policy: Cell<[u32; 2]>,
    mark: Cell<u32>,
    uid: Cell<u32>,
    route_device: Cell<u32>,
}
impl SocketMeta {
    fn raw_transport(&self) -> bool {
        self.kind == 4 && matches!(self.protocol, 6 | 17 | 255)
    }
    fn raw_udp(&self) -> bool {
        self.family == 2 && self.kind == 4 && self.protocol == 17
    }
}
fn v4(id: u8) -> Ipv4Addr {
    Ipv4Addr::new(10, 0, 0, id)
}
fn v6(id: u8) -> Ipv6Addr {
    Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, id as u16)
}
fn tcp_socket() -> tcp::Socket {
    tcp_socket_with_buffers(BUFFER, BUFFER)
}
fn initial_buffer(bytes: usize) -> usize {
    if bytes > MAX_BUFFER {
        BUFFER
    } else {
        bytes
    }
}
fn tcp_socket_with_buffers(receive: usize, send: usize) -> tcp::Socket {
    let mut s = tcp::Socket::new(initial_buffer(receive), initial_buffer(send));
    if receive > MAX_BUFFER {
        configure_tcp_buffer(&mut s, true, receive);
    }
    if send > MAX_BUFFER {
        configure_tcp_buffer(&mut s, false, send);
    }
    s.set_timestamps(true);
    s.set_ecn(tcp::EcnMode::Passive);
    s.set_ack_delay(Some(trames_tcpip_core::time::Duration::from_millis(10)));
    s.set_handshake_timeout(trames_tcpip_core::time::Duration::from_secs(60));
    s
}
fn packet_slots(bytes: usize) -> usize {
    (bytes / 64).max(1)
}

// Randomize once per namespace and visit each candidate at most once.
// The caller holds the node or gateway for selection and publication.
fn choose_ephemeral<T>(
    cursor: &Cell<u16>,
    [low, high]: [u16; 2],
    preferred: Option<u16>,
    mut available: impl FnMut(u16) -> Option<T>,
) -> Result<Option<(u16, T)>> {
    let current = preferred.unwrap_or_else(|| cursor.get());
    let span = u32::from(high) - u32::from(low) + 1;
    let first = if (low..=high).contains(&current) {
        u32::from(current - low)
    } else {
        let mut seed = [0; 2];
        trames_shared::entropy::fill(&mut seed).map_err(|_| NetError(5))?;
        u32::from(u16::from_ne_bytes(seed)) % span
    };

    for offset in 0..span {
        let port = low + ((first + offset) % span) as u16;
        if let Some(slot) = available(port) {
            cursor.set(if port == high { low } else { port + 1 });
            return Ok(Some((port, slot)));
        }
    }
    Ok(None)
}

fn udp_socket() -> udp::Socket {
    udp_socket_with_buffers(BUFFER, BUFFER)
}
impl State {
    /// A pending nonblocking result is consumed once by a repeated connect.
    fn existing_tcp_connect(&mut self) -> Result<bool> {
        match self.connection {
            Connection::Connecting => Err(NetError(114)),
            Connection::Connected if core::mem::take(&mut self.connect_result_pending) => Ok(true),
            Connection::Connected => Err(NetError(106)),
            Connection::Listening => Err(NetError(22)),
            Connection::Failed(_) => {
                self.connection = Connection::Idle;
                self.connect_result_pending = false;
                Err(NetError(self.error.take().unwrap_or(103)))
            }
            Connection::Idle => Ok(false),
        }
    }

    fn release_tcp_bind(&mut self, buckets: &mut BTreeMap<u16, TcpBindBucket>) {
        let port = core::mem::take(&mut self.tcp_bind_port);
        if port != 0 {
            let bucket = buckets.get_mut(&port).unwrap();
            bucket.owners -= 1;
            if bucket.owners == 0 {
                buckets.remove(&port);
            }
        }
    }

    fn fail_connect(&mut self, error: u32, buckets: &mut BTreeMap<u16, TcpBindBucket>) {
        self.error = Some(error);
        self.peer = None;
        // An explicitly chosen port remains bound. An ephemeral port is
        // released as soon as the active open fails, even if the FD lives on.
        self.bound = self.requested_bind.filter(|addr| addr.port() != 0);
        if self.bound.is_none() {
            self.release_tcp_bind(buckets);
        }
        self.connection = Connection::Failed(error);
    }

    fn add_listener_slot(
        &mut self,
        socket: tcp::Socket,
        sockets: &mut SocketSet<'static>,
        waiters: &mut BTreeMap<SocketHandle, Arc<trames_shared::Readiness>>,
    ) {
        let handle = sockets.add(socket);
        if let Some(source) = &self.open_ready {
            sockets
                .get_mut::<tcp::Socket>(handle)
                .observe_io(Some(handle));
            waiters.insert(handle, source.clone());
        }
        self.handles.push(handle);
    }

    fn keepalive_policy(&self) -> Option<tcp::KeepAlive> {
        self.keepalive.then_some(tcp::KeepAlive {
            idle: Duration::from_secs(self.keep_idle.into()),
            interval: Duration::from_secs(self.keep_interval.into()),
            probes: self.keep_count as u8,
        })
    }
    fn new_tcp_socket(&self, mark: u32, settings: Option<&crate::IpSettings>) -> tcp::Socket {
        let mut socket = tcp_socket_with_buffers(self.receive_buffer, self.send_buffer);
        if let Some(settings) = settings {
            for knob in [
                crate::IpSysctl::TcpEcn,
                crate::IpSysctl::TcpMtuProbing,
                crate::IpSysctl::TcpRecovery,
            ] {
                tcp_policy(&mut socket, knob, settings.get(knob));
            }
        }
        for receive in [false, true] {
            if !self.buffer_locked[usize::from(receive)] {
                socket.set_buffer_autotune(receive, Some(trames_kernel_net::SOCKET_BUFFER_MAX));
            }
        }
        socket.set_max_pacing_rate(pacing_limit(self.max_pacing_rate));
        socket.set_mark(mark);
        socket.set_receive_filter(self.receive_filter.clone());
        socket.set_ipv4_dont_fragment(self.ipv4_pmtu.tcp_df());
        socket.set_bind_priority(
            self.device.unwrap_or(0),
            self.listener_rank,
            self.bound.is_some_and(|a| !a.ip().is_unspecified()),
        );
        if socket.congestion_control() != self.congestion {
            socket.set_congestion_control(self.congestion);
        }
        socket.enable_receive_timestamps(self.timestamp_option != 0);
        socket.set_defer_accept(self.defer_accept_secs);
        if let Some(retries) = self.syn_retries {
            socket.set_syn_retries(retries);
        }
        if self.user_timeout_ms != 0 {
            socket.set_user_timeout(Some(trames_tcpip_core::time::Duration::from_millis(
                self.user_timeout_ms.into(),
            )));
        }
        if self.window_clamp != 0 {
            socket.set_receive_window_limit(self.receive_buffer.min(self.window_clamp as usize));
        }
        socket.set_nagle_enabled(!self.nodelay);
        socket.set_cork(self.cork);
        socket.set_max_segment(self.max_segment);
        socket.set_quick_ack(self.quick_ack);
        socket.set_hop_limit(Some(self.hop_limit));
        for (index, options) in self.udp_options.iter().enumerate() {
            socket.set_traffic_class(index == 1, options.fields.traffic_class.unwrap_or(0));
        }
        socket.set_keepalive(self.keepalive_policy());
        socket
    }
    fn bound_udp_handle(&self, local: SocketAddr, specific: bool) -> Result<udp::Socket> {
        let mut socket = udp_socket_with_buffers(self.receive_buffer, self.send_buffer);
        self.bind_udp_handle(&mut socket, local, specific)?;
        Ok(socket)
    }
    fn bind_udp_handle(
        &self,
        socket: &mut udp::Socket,
        local: SocketAddr,
        specific: bool,
    ) -> Result<()> {
        socket.set_receive_filter(self.receive_filter.clone());
        socket.set_ingress_device(self.device.unwrap_or(0));
        socket.set_gro(self.udp_gro);
        socket.set_allow_oversized_receive(true);
        socket.observe_errors(self.udp_errors.as_ref().unwrap().clone());
        socket.set_bind_priority(self.udp_bind_order, specific);
        if self.udp_readable.is_some() {
            socket.observe_readable(self.udp_bind_order);
        }
        socket.set_reuse_port_group(self.udp_group);
        socket.set_receive_peer(self.peer.filter(|p| p.port() != 0));
        socket.set_hop_limit(Some(self.hop_limit));
        socket.bind(local).map_err(|_| NetError(22))
    }
}
impl SocketMeta {
    fn reuse_port_group(&self) -> u64 {
        (u64::from(self.family) << 32) | u64::from(self.uid.get())
    }
}
fn pacing_limit(rate: u64) -> Option<u64> {
    (rate != u64::MAX && rate != 0).then_some(rate)
}
fn tcp_policy(socket: &mut tcp::Socket, knob: crate::IpSysctl, value: i32) {
    match knob {
        crate::IpSysctl::TcpEcn => socket.set_ecn(match value {
            0 => tcp::EcnMode::Disabled,
            1 => tcp::EcnMode::Active,
            _ => tcp::EcnMode::Passive,
        }),
        crate::IpSysctl::TcpMtuProbing => socket.set_mtu_discovery(match value {
            0 => tcp::MtuDiscovery::Disabled,
            1 => tcp::MtuDiscovery::OnLoss,
            _ => tcp::MtuDiscovery::Always,
        }),
        crate::IpSysctl::TcpRecovery => socket.set_rack_options(tcp::RackOptions {
            static_window: value & 2 != 0,
            time_only: value & 4 != 0,
        }),
        _ => {}
    }
}
fn configure_tcp_buffer(socket: &mut tcp::Socket, receive: bool, bytes: usize) {
    if bytes > MAX_BUFFER {
        socket.set_owned_buffer_budget(receive, bytes);
    } else {
        socket.resize_owned_buffer(receive, bytes);
    }
}
fn configure_udp_buffer(socket: &mut udp::Socket, receive: bool, bytes: usize) {
    if receive {
        socket.resize_receive_buffer(packet_slots(bytes), bytes);
    } else {
        socket.resize_send_buffer(packet_slots(bytes), bytes);
    }
}
fn udp_socket_with_buffers(receive: usize, send: usize) -> udp::Socket {
    udp::Socket::new(
        PacketQueue::new(packet_slots(receive), receive),
        PacketQueue::new(packet_slots(send), send),
    )
}
fn make_node(id: u8, now: trames_tcpip_core::time::Instant) -> Result<Box<Node>> {
    let port = Port::default();
    // Keep the TCP sequence key independent of visible identifiers and
    // protocol jitter. Abort node creation when deployment entropy fails.
    let mut entropy = [0; 24];
    trames_shared::entropy::fill(&mut entropy).map_err(|_| NetError(5))?;
    let (seed, isn_key) = entropy.split_at(8);
    let config = Config {
        receive_clock: trames_shared::time::unix_nanos,
        random_seed: u64::from_ne_bytes(seed.try_into().unwrap()),
        // Both transport endpoints are local to a fabric or its virtual link.
        // Leave two delayed-ACK periods before the first loss probe.
        tcp_min_rto: Duration::from_millis(20),
        ..Config::default()
    };
    let mut iface = Interface::new_with_isn_key(config, now, isn_key.try_into().unwrap());
    iface.update_ip_addrs(|a| {
        a.push(IpCidr::new(v4(id).into(), 24));
        a.push(IpCidr::new(v6(id).into(), 64));
        if id != 1 {
            a.push(IpCidr::new(Ipv4Addr::LOCALHOST.into(), 8));
            a.push(IpCidr::new(Ipv6Addr::LOCALHOST.into(), 128));
        }
    });
    if id == 1 {
        iface.set_any_ip(true);
    }
    Ok(Box::new(Node {
        #[cfg(not(target_os = "none"))]
        packet_endpoint: false,
        tcp_binds: BTreeMap::new(),
        next_tcp_pair: None,
        udp_bind_order: 0,
        udp_readers: BTreeMap::new(),
        next_listener: 0,
        growing_listeners: Vec::new(),
        tcp_waiters: BTreeMap::new(),
        id,
        owner: Weak::new(),
        iface,
        sockets: SocketSet::new(Vec::new()),
        port,
        filter_rx: Port::default(),
        gateway_rx: Port::default(),
        registry: Vec::new(),
        multicast: Default::default(),
        opening: Vec::new(),
        raw: Vec::new(),
        icmp_identifiers: BTreeMap::new(),
        detached: Vec::new(),
        links: [LinkStats::default(); 2],
        configuration_revision: u64::MAX,
        dirty: true,
        next_poll: None,
        #[cfg(test)]
        polls: 0,
        configuration_lo: false,
    }))
}
impl Fabric {
    pub fn new() -> Result<Self> {
        let revision = Arc::new(Revisions {
            uplink: Cell::new(0),
            committed: Cell::new(1),
        });
        let inner = Inner {
            transaction: 1,
            drivers: Vec::new(),
            active_tcp: Vec::new(),
            wire_tcp: Default::default(),
            offload_stats: Default::default(),
            driver_dirty: false,
            udp_pressure: false,
            armed_until: None,
            close_batch_until: None,
            notifications: Vec::new(),
            transit: VecDeque::new(),
            ethernet: VecDeque::new(),
            ethernet_switch: Default::default(),
            started: Instant::now(),
            next_node: 1,
            nodes: BTreeMap::new(),
            gateway: gateway::Gateway::new()?,
            stats: NetworkStats::default(),
            drop_every: 0,
            corrupt_every: 0,
            external: None,
            revision: Arc::clone(&revision),
        };
        Ok(Self(FabricState::new(inner), revision))
    }
    /// Attach a trusted host-provided uplink without filesystem discovery.
    /// NAT policy belongs to the attachment, independent of L2 transport.
    pub fn attach_link(&self, uplink: Box<dyn ExternalLink>, nat: bool) -> Result<()> {
        self.attach_uplink(link::Uplink::Device(uplink), nat)
    }
    /// Attach a board NIC. Only the negotiated private multiqueue
    /// grant can lend queue pairs to established transports.
    pub fn attach_nic(&self, nic: crate::virtio::Nic) -> Result<()> {
        self.attach_uplink(link::Uplink::Nic(Box::new(nic)), false)
    }
    fn attach_uplink(&self, link: link::Uplink, nat: bool) -> Result<()> {
        let uplink = link::External {
            link,
            nat,
            deferred: VecDeque::new(),
        };
        if !(2..=254).contains(&uplink.local_id()) || nat && uplink.owns_gateway() {
            return Err(NetError(22));
        }
        let mut inner = self.0.borrow_mut();
        if inner.external.is_some() {
            return Err(NetError(16));
        }
        inner.external = Some(uplink);
        inner.uplink_changed();
        Ok(())
    }
    pub(crate) fn bind_driver(&self, changed: &Arc<trames_shared::Readiness>) {
        self.0.borrow_mut().bind_driver(changed);
    }
    /// Admit one synchronous operation on the original fabric. On contention
    /// retain only the subscription and retry the whole operation when woken.
    /// The closure must return before parking or handing off its execution slot.
    pub fn with_admission<R>(
        &self,
        signal: &Arc<trames_shared::IoSignal>,
        f: impl FnOnce() -> R,
    ) -> core::result::Result<R, trames_shared::IoSubscription> {
        self.0.with_admission(signal, f)
    }
    #[cfg(target_os = "none")]
    pub(crate) fn topology_turn(&self) -> impl Drop + '_ {
        self.0.transaction()
    }
    pub(crate) fn protocol_turn(
        &self,
        signal: &Arc<trames_shared::IoSignal>,
    ) -> core::result::Result<ProtocolSnapshot, trames_shared::IoSubscription> {
        #[cfg(target_os = "none")]
        {
            let mut registry = self.0.borrow_registry_on(signal)?;
            if let Some(snapshot) = registry.wire_turn(signal, Instant::now)? {
                return Ok(snapshot);
            }
        }
        #[cfg(not(target_os = "none"))]
        {
            // Draining native observers may enter the OS. Keep only the
            // original sockets alive, and retry admission before mutating.
            let previous = {
                let mut registry = self.0.borrow_registry_on(signal)?;
                if let Some(snapshot) = registry.wire_turn(signal, Instant::now)? {
                    return Ok(snapshot);
                }
                // A paired native relay owns its original socket and
                // readiness state until it returns to the gateway.
                registry.restore_tcp(Some(signal))?;
                registry.gateway.waiters()
            };
            for (socket, _) in previous {
                for source in socket.wait_interests() {
                    source.drain();
                }
            }
        }
        let mut inner = self.0.borrow_on(signal)?;
        #[cfg(not(target_os = "none"))]
        if let Some(wire) = &inner.external {
            wire.waiter().drain();
        }
        inner.pump();
        let deadline = inner.deadline();
        inner.driver_dirty = false;
        inner.armed_until = deadline;
        Ok(ProtocolSnapshot {
            deadline,
            dns: inner.gateway.dns_wait(),
            external: inner.external.as_ref().map(|e| e.waiter()),
            native: inner.gateway.waiters(),
        })
    }
    fn protocol_delay(inner: &mut Inner) -> Option<Duration> {
        let now = inner.now();
        if !inner.ethernet.is_empty()
            || !inner.transit.is_empty()
            || !inner.gateway.node.port.rx.is_empty()
            || inner
                .external
                .as_ref()
                .is_some_and(|e| !e.deferred.is_empty() || e.has_pending())
            || inner
                .nodes
                .values()
                .any(|n| n.dirty || (!n.port.rx.is_empty() && !n.packet_endpoint()))
        {
            return Some(Duration::ZERO);
        }
        // A polled node already computed the next transport deadline. Only
        // the gateway is serviced directly, outside the node poll loop.
        let gateway = &mut inner.gateway.node;
        let mut next = inner
            .nodes
            .values()
            .flat_map(|n| n.next_poll.into_iter().chain(n.multicast.deadline()))
            .chain(gateway.iface.poll_at(now, &mut gateway.sockets))
            .min()
            .map(|at| at - now);
        if let Some(deadline) = inner
            .nodes
            .values()
            .flat_map(|n| &n.detached)
            .map(|e| e.deadline)
            .chain(inner.gateway.dns_session_deadline())
            .chain(inner.gateway.flow_deadline())
            .chain(
                inner
                    .nodes
                    .values()
                    .chain(core::iter::once(&inner.gateway.node))
                    .filter_map(|node| node.fragment_deadline()),
            )
            .min()
        {
            let delay = deadline.saturating_duration_since(Instant::now());
            next = Some(next.map_or(delay, |d| d.min(delay)));
        }
        // A burst of final closes shares one follow-up wake. Other socket I/O
        // can deliver the queued FINs earlier on the normal packet path.
        if let Some(until) = inner.close_batch_until {
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                inner.close_batch_until = None;
            } else {
                next = Some(next.map_or(remaining, |d| d.min(remaining)));
            }
        }
        for view in inner
            .nodes
            .values()
            .filter_map(|n| n.owner.upgrade())
            .filter_map(|o| o.routing.get().cloned())
        {
            let graph = view.graph.read().unwrap();
            if let Some(delay) = graph.packet_block_delay(view.namespace) {
                next = Some(next.map_or(delay, |d| d.min(delay)));
            }
            if let Some(delay) = graph.ethernet_delay(view.namespace) {
                next = Some(next.map_or(delay, |d| d.min(delay)));
            }
        }
        next
    }
    pub(crate) fn dns_wait(&self) -> Option<(Arc<LinkSignal>, Instant)> {
        self.0.borrow().gateway.dns_wait()
    }
    pub(super) fn external_waiter(&self) -> Option<LinkWait> {
        self.0.borrow().external.as_ref().map(|e| e.waiter())
    }
    pub fn publish(&self, host: SocketAddr, guest: SocketAddr, kind: u32) -> Result<()> {
        self.publish_bound(host, guest, kind).map(|_| ())
    }
    /// As publish, returning the address selected for an ephemeral port.
    pub fn publish_bound(
        &self,
        host: SocketAddr,
        guest: SocketAddr,
        kind: u32,
    ) -> Result<SocketAddr> {
        let mut i = self.0.borrow_mut();
        let bound = i.gateway.publish(host, guest, kind)?;
        i.uplink_changed();
        let wake = i.external.as_ref().map(|link| link.waiter());
        drop(i);
        if let Some(wait) = wake {
            wait.wake();
        }
        Ok(bound)
    }
    pub fn unpublish(&self, host: SocketAddr, kind: u32) -> Result<()> {
        let mut i = self.0.borrow_mut();
        i.gateway.unpublish(host, kind)?;
        i.uplink_changed();
        let wake = i.external.as_ref().map(|link| link.waiter());
        drop(i);
        if let Some(wait) = wake {
            wait.wake();
        }
        Ok(())
    }
    pub(super) fn revision(&self) -> u64 {
        self.1.uplink.get()
    }
    /// Explicit trusted native service mapping; never callable by a guest syscall.
    pub fn map_host_ip(&self, virtual_ip: IpAddr, host_ip: IpAddr) -> Result<()> {
        if virtual_ip.is_unspecified()
            || virtual_ip.is_loopback()
            || virtual_ip.is_multicast()
            || private_ip(virtual_ip)
        {
            return Err(NetError(22));
        }
        let mut inner = self.0.borrow_mut();
        if inner.gateway.mappings.len() >= 16 && !inner.gateway.mappings.contains_key(&virtual_ip) {
            return Err(NetError(105));
        }
        inner.gateway.mappings.insert(virtual_ip, host_ip);
        Ok(())
    }
    /// Deterministic link faults for embedders/tests. Corruption happens after checksums.
    pub fn set_link_faults(&self, drop_every: u32, corrupt_every: u32) {
        let mut i = self.0.borrow_mut();
        i.drop_every = drop_every;
        i.corrupt_every = corrupt_every;
    }
    pub fn stats(&self) -> NetworkStats {
        let i = self.0.borrow();
        let mut s = i.stats;
        s.environments = i.nodes.len();
        s.native_flows = i.gateway.flow_count();
        s.gateway_rejected = i.gateway.rejected;
        s.stack_sockets = i.handles();
        s
    }
    #[cfg(any(test, not(target_os = "none")))]
    pub(super) fn same(&self, other: &Self) -> bool {
        self.0.same(&other.0)
    }
    pub(super) fn environment(&self, id: u8, mode: NetworkMode) -> Result<Network> {
        let mut i = self.0.borrow_mut();
        if !(2..=254).contains(&id) {
            return Err(NetError(22));
        }
        if i.nodes.values().any(|n| n.id == id) {
            return Err(NetError(98));
        }
        let key = i.next_node;
        i.next_node = i.next_node.checked_add(1).ok_or(NetError(105))?;
        let info = NetworkInfo {
            id,
            ipv4: v4(id),
            ipv6: v6(id),
            gateway4: v4(1),
            gateway6: v6(1),
            mtu: packet::MTU as u32,
            prefix4: 24,
            prefix6: 64,
        };
        // A fabric node still owns its id and transport state without
        // an uplink. Only attached nodes receive the fabric routes and IPs.
        let uplink = matches!(mode, NetworkMode::Full | NetworkMode::Outbound);
        let mut node = make_node(id, i.now())?;
        let ns = Arc::new(Namespace {
            data: Arc::new(NamespaceData {
                fabric: self.clone(),
                key,
                info,
                mode,
                live: Arc::default(),
                ephemeral_port: Cell::new(0),
                standalone_ports: Default::default(),
                finished: Cell::new(false),
                isolated: Cell::new(!uplink),
                loopback_up: alloc::sync::Arc::new(crate::netdev::Loopback::new(true)),
                routing: trames_shared::Published::new(),
                managed_uplink: uplink,
            }),
        });
        node.owner = Arc::downgrade(&ns.data);
        i.nodes.insert(key, node);
        Ok(Network(ns))
    }
    pub(super) fn dynamic_environment(
        &self,
        mode: NetworkMode,
        namespace: &crate::netlink::Namespace,
    ) -> Result<Network> {
        // All contenders have selected the same group fabric. Check the
        // original namespace under node ownership before allocating a key.
        let mut i = self.0.borrow_mut();
        if let Some(existing) = namespace.stack.get() {
            return Ok(existing.clone());
        }
        let routing = crate::netdev::View {
            graph: namespace.graph.clone(),
            namespace: namespace.id(),
            ip_settings: namespace.ip_settings.clone(),
        };
        let loopback_up = namespace
            .loopback
            .clone()
            .unwrap_or_else(|| Arc::new(crate::netdev::Loopback::new(true)));
        let key = i.next_node;
        let next = key.checked_add(1).ok_or(NetError(28))?;
        let mut node = make_node(2, i.now())?;
        node.set_ip_settings(&routing.ip_settings);
        // Complete fallible setup before constructing a namespace whose
        // destructor would enter this same fabric on an error path.
        let data = Arc::new(NamespaceData {
            fabric: self.clone(),
            key,
            info: NetworkInfo {
                id: 2,
                ipv4: Ipv4Addr::UNSPECIFIED,
                ipv6: Ipv6Addr::UNSPECIFIED,
                gateway4: Ipv4Addr::UNSPECIFIED,
                gateway6: Ipv6Addr::UNSPECIFIED,
                mtu: 1500,
                prefix4: 0,
                prefix6: 0,
            },
            mode,
            live: Arc::default(),
            ephemeral_port: Cell::new(0),
            standalone_ports: Default::default(),
            finished: Cell::new(false),
            isolated: Cell::new(true),
            loopback_up,
            managed_uplink: routing.managed_uplink(),
            routing: trames_shared::Published::from(routing),
        });
        node.owner = Arc::downgrade(&data);
        node.iface.set_any_ip(true);
        node.configure_dynamic()?;
        let ns = Arc::new(Namespace { data });
        i.next_node = next;
        i.nodes.insert(key, node);
        i.bind_driver(&namespace.fabric.changed);
        let stack = Network(ns);
        namespace
            .stack
            .set(stack.clone())
            .ok()
            .expect("exclusive node publication");
        i.driver_dirty = true;
        Ok(stack)
    }
    pub(super) fn tick(&self) {
        self.advance(None);
    }
    fn advance(&self, changed: Option<u64>) {
        let mut inner = self.0.borrow_mut();
        #[cfg(not(target_os = "none"))]
        if let Some(wire) = &inner.external {
            wire.waiter().drain();
        }
        // Control operations mutate socket sets/topology through this entry.
        // Data operations mark only their original node; never poll all nodes
        // just because another application tried to read an empty queue.
        if let Some(key) = changed {
            if let Some(n) = inner.nodes.get_mut(&key) {
                n.dirty = true;
            }
        } else {
            for n in inner.nodes.values_mut() {
                n.dirty = true;
            }
        }
        inner.tick();
    }
    pub(super) fn driven(&self) -> bool {
        // Waiting for one socket only observes the driver registrations.
        // Reclaiming every live transport here would serialize all peers
        // each time an unrelated reader exhausts its receive queue.
        self.0.borrow_registry().driven()
    }
    pub(super) fn next_wait(&self) -> Duration {
        let mut i = self.0.borrow_mut();
        let now = i.now();
        let Inner { nodes, gateway, .. } = &mut *i;
        nodes
            .values_mut()
            .chain(core::iter::once(&mut gateway.node))
            .filter_map(|n| n.iface.poll_at(now, &mut n.sockets))
            .map(|at| at - now)
            .min()
            .unwrap_or(Duration::from_millis(20))
            .min(Duration::from_millis(20))
    }
    pub(super) fn native_waiters(&self) -> Vec<(Arc<native::Socket>, u16)> {
        self.0.borrow().gateway.waiters()
    }
}
// Reserved documentation prefixes are not native Internet destinations.
const HOST_V4: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2));
const HOST_V6: IpAddr = IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 2));
pub(crate) fn router_ip(a: IpAddr) -> bool {
    a == IpAddr::V4(v4(1)) || a == IpAddr::V6(v6(1))
}
pub(crate) fn gateway_ip(a: IpAddr) -> bool {
    router_ip(a) || a == crate::direct_dns::ROUTABLE_ADDRESS.ip()
}
fn private_ip(a: IpAddr) -> bool {
    match a {
        IpAddr::V4(a) => a.octets()[..3] == [10, 0, 0],
        IpAddr::V6(a) => a.segments()[..4] == [0xfd00, 0, 0, 0],
    }
}
impl crate::shared_state::AfterUnlock for Inner {
    fn prepare(
        &mut self,
        signal: Option<&Arc<trames_shared::IoSignal>>,
    ) -> core::result::Result<(), trames_shared::IoSubscription> {
        self.transaction = self.transaction.wrapping_add(1).max(1);
        self.restore_wire(signal)?;
        self.restore_tcp(signal)
    }
    fn take_callbacks(&mut self) -> Vec<Box<dyn FnOnce() + Send>> {
        core::mem::take(&mut self.gateway.dns_kicks)
    }
    fn take_notifications(&mut self) -> Vec<Arc<trames_shared::Readiness>> {
        self.revision.committed.set(self.transaction);
        // Like socket interests, protocol registration precedes the first
        // check under this same fabric lock. Deliver both after releasing it.
        if core::mem::take(&mut self.driver_dirty) {
            self.drivers.retain(|driver| {
                let Some(source) = driver.upgrade() else {
                    return false;
                };
                if source.observed() {
                    self.notifications.push(source);
                }
                true
            });
        }
        core::mem::take(&mut self.notifications)
    }
}
impl Inner {
    fn bind_driver(&mut self, changed: &Arc<trames_shared::Readiness>) {
        if !self
            .drivers
            .iter()
            .any(|d| d.as_ptr() == Arc::as_ptr(changed))
        {
            self.drivers.push(Arc::downgrade(changed));
        }
    }

    fn uplink_changed(&mut self) {
        self.revision
            .uplink
            .set(self.revision.uplink.get().wrapping_add(1));
        self.driver_dirty = true;
    }
    fn now(&self) -> trames_tcpip_core::time::Instant {
        trames_tcpip_core::time::Instant::from_duration(self.started.elapsed())
    }
    // Statistics only: live descriptors and protocol closing states have
    // independent lifetimes. Counting both must never gate a new connection.
    fn handles(&self) -> usize {
        self.nodes.values().map(|n| n.sockets.len()).sum::<usize>()
            + self.gateway.node.sockets.len()
            + self.gateway.pending_handles()
    }
    fn deadline(&mut self) -> Option<Instant> {
        let now = Instant::now();
        Fabric::protocol_delay(self).and_then(|delay| now.checked_add(delay))
    }
    fn observe(&mut self) {
        self.observe_unless(|_| false);
    }
    // ProtocolEntry registers before its first check and unregisters on
    // cancellation. Retaining an old wake signal cannot keep a driver alive.
    fn driven(&self) -> bool {
        self.drivers
            .iter()
            .filter_map(Weak::upgrade)
            .any(|d| d.observed())
    }
    fn observe_unless(&mut self, buffered: impl FnOnce(&Self) -> bool) {
        if !self.driven() && !buffered(self) {
            self.tick();
        }
    }
    fn dynamic_sources(&self) -> bool {
        self.gateway.has_native_sources()
            || self.gateway.dns_active()
            || self
                .external
                .as_ref()
                .is_some_and(|link| !matches!(link.waiter(), LinkWait::Local(_)))
    }
    fn tick(&mut self) {
        let changing = self.dynamic_sources();
        self.pump();
        // Data edges go to the socket wait queues directly. A stable local
        // uplink needs another executor turn only for work that cannot wait
        // for the already armed timer. A shorter old timer is still safe.
        if self.driver_dirty
            || changing
            || self.dynamic_sources()
            || self.drivers.len() != 1
            || !self.driven()
        {
            self.driver_dirty = true;
        } else if let Some(next) = self.deadline() {
            self.driver_dirty = self.armed_until.is_none_or(|at| next < at);
        }
    }
    fn pump(&mut self) {
        self.udp_pressure = false;
        let dns_waiting = self.gateway.dns_active();
        let time = Instant::now();
        self.ethernet_timers(time);
        self.pump_ethernet();
        let now = self.now();
        let private_nic = self.private_gateway();
        let private_udp = self
            .external
            .as_ref()
            .is_some_and(|e| matches!(&e.link, link::Uplink::Nic(nic) if nic.udp_enabled()));
        self.gateway.node.expire_fragments(time);
        for node in self.nodes.values_mut() {
            node.expire_fragments(time);
            node.port.offload = private_nic
                .filter(|id| *id == node.id && node.raw.is_empty())
                .map(gso::Device::Guest);
            node.port.udp_offload = private_udp && node.port.offload.is_some();
            // Keep the last complete interface image on allocation failure.
            // The revision stays pending and the next fabric transaction retries.
            if node.configure_dynamic().is_err() {
                node.dirty = true;
            }
            node.sync_groups(now);
        }
        self.multicast_reports(now);
        self.gateway.sample_native();
        self.receive_external(now);
        self.pump_ethernet();
        // Bound work per scheduler slice even when a peer produces data continuously.
        for round in 0..32 {
            self.pump_ethernet();
            let egress = self.external.as_ref().is_none_or(|link| link.nat);
            self.gateway.service(now, &self.nodes, egress);
            for (&key, node) in &mut self.nodes {
                let poll = node.dirty
                    || !node.port.rx.is_empty()
                    || node.next_poll.is_some_and(|d| d <= now);
                if poll {
                    node.dirty = false;
                    // A remote stack consumes its own IP receive queue. Polling
                    // the empty host interface here would send spurious resets.
                    if node.packet_endpoint() {
                        continue;
                    }
                    // Policy, taps and packet accounting have already run.
                    // Only batch if the transport owner accepts GRO.
                    node.iface
                        .coalesce(now, &mut node.sockets, &mut node.port.rx);
                    let progress = node.iface.poll(now, &mut node.port, &mut node.sockets);
                    self.udp_pressure |= progress.udp_pressure;
                    node.next_poll = node.iface.poll_at(now, &mut node.sockets);
                    #[cfg(test)]
                    {
                        node.polls += 1;
                    }
                }
                if (round == 0 || poll) && !node.detached.is_empty() {
                    node.detached.retain_mut(|entry| {
                        let socket = node.sockets.get_mut::<tcp::Socket>(entry.handle);
                        let state = socket.state();
                        entry.observe(state, time);
                        if state != tcp::State::Closed && entry.deadline > time {
                            return true;
                        }
                        if state == tcp::State::FinWait2 {
                            socket.abort_with_context(node.iface.context());
                            node.iface.poll(now, &mut node.port, &mut node.sockets);
                        }
                        node.sockets.remove(entry.handle);
                        false
                    });
                }
                // A verified SYN can arrive over loopback, Ethernet, or a guest link.
                // Grow the listener only after its transport has consumed a slot.
                while let Some(endpoint) = node.iface.pop_filled_listener() {
                    node.grow_accept_queue(endpoint);
                }
                for h in node.iface.drain_tcp_ready() {
                    if let Some(source) = node.tcp_waiters.get(&h) {
                        self.notifications.push(source.clone());
                    }
                }
                for token in node.iface.drain_udp_readable() {
                    if let Some(source) = node.udp_readers.get(&token) {
                        self.notifications.push(source.clone());
                    }
                }
                while let Some(tx) = node.port.tx.pop_front() {
                    self.transit.push_back(TransitPacket::outgoing(key, tx));
                }
            }
            self.gateway.node.iface.poll(
                now,
                &mut self.gateway.node.port,
                &mut self.gateway.node.sockets,
            );
            while let Some(tx) = self.gateway.node.port.tx.pop_front() {
                self.transit.push_back(TransitPacket::outgoing(0, tx));
            }
            if self.transit.is_empty() {
                break;
            }
            // Reuse the queue allocation, keeping packets generated by this
            // round for the next one, after its ingress and protocol work.
            for _ in 0..self.transit.len() {
                let TransitPacket {
                    segmentation,
                    node: source,
                    ingress,
                    source: peer,
                    route,
                    mut mark,
                    bytes: mut p,
                } = self.transit.pop_front().unwrap();
                if let Some(tag) = segmentation {
                    match tag {
                        packet::Segmentation::Tcp(mss) => self.send_tcp_batch(source, mss, p, time),
                        packet::Segmentation::Udp(size) => {
                            self.send_udp_batch(source, size, p, mark, time)
                        }
                    }
                    continue;
                }
                let injected = ingress.map(|(index, _)| index);
                let packet_type = ingress.map_or(PacketType::Host, |(_, kind)| kind);
                // The packet stays immutable until fault injection, reassembly
                // or the first routing hook. Reuse its verified header until then.
                let mut parsed = packet::header(&p);
                if private_udp
                    && source != 0
                    && ingress.is_none()
                    && route.is_none()
                    && mark == 0
                    && parsed.as_ref().is_some_and(|h| {
                        h.protocol == 17 && self.send_udp_single(source, &p, h, time)
                    })
                {
                    continue;
                }
                let lo = route.map_or_else(
                    || {
                        parsed
                            .as_ref()
                            .is_some_and(|h| h.tuple.destination.ip().is_loopback())
                    },
                    |ip| ip.is_loopback(),
                );
                if let Some(n) = self.nodes.get_mut(&source) {
                    let s = &mut n.links[usize::from(!lo)];
                    s.tx_packets += 1;
                    s.tx_bytes += p.len() as u64;
                }
                self.stats.packets += 1;
                if self.drop_every != 0 && self.stats.packets.is_multiple_of(self.drop_every as u64)
                {
                    self.stats.dropped += 1;
                    if let Some(n) = self.nodes.get_mut(&source) {
                        n.links[usize::from(!lo)].tx_dropped += 1;
                    }
                    continue;
                }
                if self.corrupt_every != 0
                    && self.stats.packets.is_multiple_of(self.corrupt_every as u64)
                {
                    if let Some(b) = p.last_mut() {
                        *b ^= 1;
                    }
                    self.stats.corrupted += 1;
                    parsed = packet::header(&p);
                }
                let Some(mut h) = parsed else {
                    self.stats.dropped += 1;
                    if let Some(n) = self.nodes.get_mut(&source) {
                        n.links[usize::from(!lo)].tx_dropped += 1;
                    }
                    continue;
                };
                let mut dynamic = self
                    .nodes
                    .get(&source)
                    .and_then(|n| n.owner.upgrade())
                    .and_then(|ns| ns.routing.get().cloned());
                // Reassemble before route lookup, L4 matching and NAT. The
                // last fragment need not carry the transport header.
                let was_fragmented = h.fragmented;
                if h.fragmented && (source == 0 || dynamic.is_some()) {
                    let rx = if source == 0 {
                        &mut self.gateway.node.filter_rx
                    } else {
                        &mut self.nodes.get_mut(&source).unwrap().filter_rx
                    };
                    if !rx.receive_marked(p, injected.unwrap_or(0), mark, Some(time)) {
                        self.stats.dropped += 1;
                        continue;
                    }
                    let Some((complete, reassembled_meta)) = rx.rx.pop_front() else {
                        continue;
                    };
                    mark = reassembled_meta.mark;
                    p = complete;
                    let Some(complete_header) = packet::header(&p) else {
                        continue;
                    };
                    h = complete_header;
                }
                let routed_reply = if source == 0 {
                    let reply = self.gateway.reply_route(&p);
                    dynamic = reply.as_ref().map(|r| r.0.clone()).or_else(|| {
                        self.nodes
                            .values()
                            .find(|n| {
                                h.tuple.destination.ip() == IpAddr::V4(v4(n.id))
                                    || h.tuple.destination.ip() == IpAddr::V6(v6(n.id))
                            })
                            .and_then(|n| n.owner.upgrade())
                            .and_then(|n| n.routing.get().cloned())
                    });
                    reply
                } else {
                    None
                };
                let mut delivery = None;
                let target = if let Some(view) = &dynamic {
                    if let Some(index) = injected.filter(|_| multicast::control_packet(&h, &p)) {
                        if !was_fragmented {
                            self.multicast_control(source, view, index, packet_type, &mut p, mark);
                        }
                        continue;
                    }
                    if !packet::valid_transport_after_header(&p, &h) {
                        // Raw sockets observe local IP traffic before the protocol validates its
                        // header. Keep invalid transport data off forwarding paths and
                        // out of transport queues. Apply the normal local output/input hooks.
                        let delivered = injected.is_none()
                            && matches!(h.protocol, 1 | 6 | 17)
                            && self.nodes.get_mut(&source).is_some_and(|node| {
                                node.receive_local_raw(
                                    view,
                                    &mut p,
                                    h.tuple.destination.ip(),
                                    h.protocol,
                                    route,
                                    mark,
                                )
                            });
                        if !delivered {
                            self.stats.dropped += 1;
                        }
                        continue;
                    }
                    if let Some(index) = injected {
                        if h.tuple.source.is_ipv4()
                            && !view.graph.read().unwrap().accepts_ipv4_ingress(
                                view.namespace,
                                index,
                                h.tuple.source.ip(),
                                h.tuple.destination.ip(),
                            )
                        {
                            self.stats.dropped += 1;
                            continue;
                        }
                        if h.protocol == 17
                            && multicast::group_on(
                                Some(view),
                                Some(index),
                                h.tuple.destination.ip(),
                            )
                        {
                            self.group_input(source, view, index, packet_type, &mut p, mark);
                            continue;
                        }
                    }
                    let original = crate::conntrack::key(&p);
                    let incoming = injected
                        .or_else(|| routed_reply.as_ref().map(|r| r.1))
                        .or_else(|| (source == 0).then_some(2));
                    if let Some(index) = incoming.filter(|_| source == 0) {
                        let graph = view.graph.read().unwrap();
                        if graph.device_kind(view.namespace, index)
                            == Some(crate::DeviceKind::Ethernet)
                        {
                            let actions = graph.ethernet_arrival(
                                view.namespace,
                                index,
                                [2, 0x54, 0x72, 0x61, 0, 1],
                                p,
                            );
                            drop(graph);
                            self.queue_frames(view, actions);
                            continue;
                        }
                    }

                    let step = view.graph.read().unwrap().route_one(
                        view.namespace,
                        incoming.map(|index| (index, packet_type)),
                        &mut p,
                        route,
                        &mut mark,
                    );
                    let Some((route, next_hop)) = step else {
                        self.stats.dropped += 1;
                        continue;
                    };
                    // A frame written to lo in loopback-only mode must remain local
                    // even if a guest route or NAT rule points at another device.
                    if injected == Some(1)
                        && next_hop.is_some()
                        && self
                            .nodes
                            .get(&source)
                            .and_then(|n| n.owner.upgrade())
                            .is_some_and(|n| n.mode == NetworkMode::Loopback)
                    {
                        self.stats.dropped += 1;
                        continue;
                    }
                    delivery = Some(route);
                    if let Some(next_hop) = next_hop.filter(|_| !route.tunnel && !route.external) {
                        let actions = view.graph.read().unwrap().ethernet_ip(
                            view.namespace,
                            route.output,
                            next_hop,
                            p,
                            mark,
                        );
                        self.queue_frames(view, actions);
                        continue;
                    }
                    if route.input == 1 && incoming.is_none() {
                        view.graph.read().unwrap().observe_local_loopback(
                            view.namespace,
                            &p,
                            &mut self.notifications,
                        );
                    } else if route.input == 1 && injected.is_none() {
                        view.graph.read().unwrap().observe(
                            view.namespace,
                            1,
                            peer,
                            &p,
                            false,
                            &mut self.notifications,
                        );
                    }
                    if route.tunnel {
                        view.graph.read().unwrap().observe(
                            view.namespace,
                            route.output,
                            [0; 6],
                            &p,
                            true,
                            &mut self.notifications,
                        );
                        let graph = view.graph.read().unwrap();
                        let len = p.len();
                        let delivered = graph.transmit_tun(
                            route.namespace,
                            route.input,
                            p,
                            &mut self.notifications,
                        );
                        graph.account(route.namespace, route.input, len, true, !delivered);
                        if !delivered {
                            self.stats.dropped += 1;
                        }
                        continue;
                    }
                    if route.external {
                        let Some(wire) = crate::conntrack::key(&p) else {
                            self.stats.dropped += 1;
                            continue;
                        };
                        let mut gateway_view = view.clone();
                        gateway_view.namespace = route.namespace;
                        let allowed = self
                            .nodes
                            .get(&source)
                            .and_then(|n| n.owner.upgrade())
                            .is_some_and(|ns| {
                                matches!(ns.mode, NetworkMode::Full | NetworkMode::Outbound)
                            });
                        let allowed = allowed
                            && (self.external.as_ref().is_none_or(|e| e.nat)
                                || gateway_ip(wire.tuple.destination.ip()));
                        let ok = allowed
                            && self.gateway.route_flow(
                                wire,
                                original.unwrap(),
                                source,
                                gateway_view,
                                route.input,
                            );
                        let h = packet::header(&p).unwrap();
                        if !ok || !self.gateway.ingress(source, p, &h, &self.nodes, now) {
                            self.stats.dropped += 1;
                        }
                        continue;
                    }
                    self.nodes.iter().find_map(|(&key, n)| {
                        n.owner.upgrade().and_then(|ns| {
                            ns.routing.get().and_then(|r| {
                                (r.namespace == route.namespace
                                    && alloc::sync::Arc::ptr_eq(&r.graph, &view.graph))
                                .then_some(key)
                            })
                        })
                    })
                } else {
                    let dst = h.tuple.destination.ip();
                    if dst.is_loopback() {
                        (source != 0).then_some(source)
                    } else {
                        self.nodes
                            .iter()
                            .find(|(_, n)| {
                                n.owner
                                    .upgrade()
                                    .is_some_and(|ns| ns.routing.get().is_none())
                                    && (dst == IpAddr::V4(v4(n.id)) || dst == IpAddr::V6(v6(n.id)))
                            })
                            .map(|(&key, _)| key)
                    }
                };
                let Some(h) = packet::header(&p) else {
                    self.stats.dropped += 1;
                    continue;
                };
                let dst = h.tuple.destination.ip();
                if let Some(key) = target {
                    let permitted = source == key
                        || source == 0
                        || self
                            .nodes
                            .get(&source)
                            .and_then(|n| n.owner.upgrade())
                            .is_some_and(|ns| {
                                matches!(ns.mode, NetworkMode::Outbound | NetworkMode::Full)
                            });
                    let node = self.nodes.get_mut(&key).unwrap();
                    let enabled = node.owner.upgrade().is_some_and(|ns| {
                        ns.mode != NetworkMode::Off
                            && (!lo || ns.loopback_up.get())
                            && (source == key
                                || matches!(ns.mode, NetworkMode::Outbound | NetworkMode::Full))
                    });
                    let size = p.len() as u64;
                    let dropped = !permitted
                        || !enabled
                        || !node.port.receive_on(
                            p,
                            delivery.map_or(if lo { 1 } else { 2 }, |path| path.input),
                        );
                    if let (Some(view), Some(path)) = (&dynamic, delivery) {
                        let graph = view.graph.read().unwrap();
                        graph.account(view.namespace, path.output, size as usize, true, dropped);
                        graph.account(path.namespace, path.input, size as usize, false, dropped);
                    }
                    if dropped {
                        node.links[usize::from(!lo)].rx_dropped += 1;
                        self.stats.dropped += 1;
                    } else {
                        let s = &mut node.links[usize::from(!lo)];
                        s.rx_packets += 1;
                        s.rx_bytes += size;
                    }
                } else if source != 0 && dynamic.is_none() && private_ip(dst) && !gateway_ip(dst) {
                    // Guest-owned links always use Ethernet; no legacy raw-IP wire.
                    self.stats.dropped += 1;
                } else if source != 0
                    && dynamic.is_none()
                    && (gateway_ip(dst) || self.external.as_ref().is_none_or(|e| e.nat))
                    && (!private_ip(dst) || gateway_ip(dst))
                {
                    if !self.gateway.ingress(source, p, &h, &self.nodes, now) {
                        self.stats.dropped += 1;
                    }
                } else {
                    self.stats.dropped += 1;
                    if let Some(n) = self.nodes.get_mut(&source) {
                        n.links[usize::from(!lo)].tx_dropped += 1;
                    }
                }
            }
        }
        for (&_key, node) in &mut self.nodes {
            node.opening.retain(|weak| {
                let Some(socket) = weak.upgrade() else {
                    return false;
                };
                let mut state = socket.state.borrow_mut();
                if state.connection == Connection::Connecting {
                    if let Some(&h) = state.handles.first() {
                        match node.sockets.get::<tcp::Socket>(h).state() {
                            tcp::State::Established | tcp::State::CloseWait => {
                                state.connection = Connection::Connected;
                                if let Some((local, peer)) = state.bound.zip(state.peer) {
                                    if self.external.is_none() {
                                        #[cfg(not(target_os = "none"))]
                                        self.gateway.pair_open(_key, &socket, h, local, peer);
                                    } else {
                                        self.wire_tcp.register(
                                            &self.external,
                                            _key,
                                            &socket,
                                            h,
                                            local,
                                            peer,
                                        );
                                    }
                                }
                            }
                            tcp::State::Closed => {
                                let e = state
                                    .error
                                    .or_else(|| {
                                        node.sockets
                                            .get_mut::<tcp::Socket>(h)
                                            .take_failure()
                                            .map(tcp_errno)
                                    })
                                    .unwrap_or(110);
                                state.fail_connect(e, &mut node.tcp_binds);
                                state.handles.clear();
                                node.sockets.remove(h);
                            }
                            _ => {}
                        }
                    }
                }
                if state.connection != Connection::Connecting {
                    if let Some(source) = state.open_ready.take() {
                        self.notifications.push(source);
                    }
                    return false;
                }
                true
            });
        }
        if dns_waiting != self.gateway.dns_active() {
            self.revision
                .uplink
                .set(self.revision.uplink.get().wrapping_add(1));
        }
    }
}
impl Node {
    fn receive_local_raw(
        &mut self,
        view: &crate::netdev::View,
        packet: &mut [u8],
        dest: IpAddr,
        protocol: u8,
        route_hint: Option<IpAddr>,
        mut mark: u32,
    ) -> bool {
        let matches = |s: &SocketMeta| {
            s.kind == 4 && s.protocol == protocol && (s.family == 2) == dest.is_ipv4()
        };
        if !self
            .raw
            .iter()
            .filter_map(Weak::upgrade)
            .any(|s| matches(&s))
        {
            return false;
        }
        let graph = view.graph.read().unwrap();
        if !graph.own(view.namespace, route_hint.unwrap_or(dest)) {
            return false;
        }
        let Some((route, None)) =
            graph.route_one(view.namespace, None, packet, route_hint, &mut mark)
        else {
            return false;
        };
        if route.namespace != view.namespace || route.external || route.tunnel {
            return false;
        }
        let Some(header) = packet::header(packet) else {
            return false;
        };
        drop(graph);
        let mut delivered = false;
        for socket in self
            .raw
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|s| matches(s))
        {
            let state = socket.state.borrow();
            if protocol == 1
                && packet.get(header.offset).is_some_and(|kind| {
                    *kind < 32 && u32::from_le_bytes(state.icmp_filter) & (1u32 << *kind) != 0
                })
            {
                continue;
            }
            if protocol == 58
                && packet.get(header.offset).is_none_or(|kind| {
                    state.icmp6_filter[*kind as usize / 8] & (1 << (*kind % 8)) != 0
                })
            {
                continue;
            }
            if state.accepts_raw(header.tuple, route.input) {
                if let Some(handle) = state.handles.first() {
                    self.sockets
                        .get_mut::<raw::Socket>(*handle)
                        .enqueue_ip_packet(packet, route.input, trames_shared::time::unix_nanos());
                    delivered = true;
                }
            }
        }
        delivered
    }

    fn grow_accept_queue(&mut self, target: SocketAddr) {
        'listeners: for entry in &self.growing_listeners {
            let Some(listener) = entry.upgrade() else {
                continue;
            };
            let mut state = listener.state.borrow_mut();
            if state.connection != Connection::Listening
                || state.bound.is_none_or(|b| b.port() != target.port())
            {
                continue;
            }
            let endpoint = target;
            let mut slots = 0;
            let mut listen_endpoint = endpoint;
            for &handle in &state.handles {
                let socket = self.sockets.get::<tcp::Socket>(handle);
                if socket.listens_on_address(endpoint.ip()) {
                    listen_endpoint
                        .set_ip(socket.listen_endpoint().addr.expect("per-address listener"));
                    if socket.is_listening() {
                        continue 'listeners;
                    }
                    slots += 1;
                }
            }
            if slots > 0 && slots < state.backlog {
                let mut socket =
                    state.new_tcp_socket(listener.mark.get(), self.port.ip_settings.as_deref());
                if socket.listen_queued(listen_endpoint, state.backlog).is_ok() {
                    state.add_listener_slot(socket, &mut self.sockets, &mut self.tcp_waiters);
                }
            }
        }
    }
    fn configure_dynamic(&mut self) -> Result<()> {
        let Some(owner) = self.owner.upgrade() else {
            return Ok(());
        };
        let Some(view) = owner.routing.get() else {
            return Ok(());
        };
        let (revision, loopback, mut addresses, expected) = {
            let graph = view.graph.read().unwrap();
            let revision = graph.revision();
            let loopback = owner.loopback_up.get();
            if self.configuration_revision == revision && self.configuration_lo == loopback {
                return Ok(());
            }
            let (addresses, expected) = graph.interface_addresses(view.namespace)?;
            (revision, loopback, addresses, expected)
        };
        self.dirty = true;
        self.multicast.dirty = true;
        self.iface.set_any_ip(true);
        // The IP-medium ICMPv4 socket uses the interface's primary address.
        // Preserve the real link address before loopback when installing a view.
        addresses.sort_by_key(|a| a.ip.is_loopback());
        let old = self.iface.ip_addrs();
        if old.len() == addresses.len()
            && old
                .iter()
                .zip(&addresses)
                .all(|(old, new)| old.address() == new.ip && old.prefix_len() == new.prefix)
        {
            self.configuration_revision = revision;
            self.configuration_lo = loopback;
            return Ok(());
        }
        let mut reserved = false;
        self.iface.update_ip_addrs(|out| {
            let additional = addresses.len().saturating_sub(out.len());
            if out.try_reserve(additional).is_ok() {
                out.clear();
                out.extend(addresses.iter().map(|a| IpCidr::new(a.ip, a.prefix)));
                reserved = true;
            }
        });
        if !reserved {
            return Err(NetError(12));
        }
        self.configuration_revision = revision;
        self.configuration_lo = loopback;
        // The fabric topology owns all egress route decisions.
        // Wildcard listeners/bindings must acquire addresses configured after
        // bind(). Keep established TCP handles intact during address changes.
        for weak in &self.registry {
            let Some(socket) = weak.upgrade() else {
                continue;
            };
            let mut state = socket.state.borrow_mut();
            let Some(bound) = state.bound.filter(|a| a.ip().is_unspecified()) else {
                continue;
            };
            if socket.kind != 2 && !(socket.kind == 1 && state.connection == Connection::Listening)
            {
                continue;
            }
            let ipv4 = socket.family == 2;
            let dual = socket.family == 10 && !state.v6_only;
            let desired: alloc::collections::BTreeSet<_> = expected
                .iter()
                .copied()
                .filter(|a| a.is_ipv4() == ipv4 || dual)
                .collect();
            let mut present = alloc::collections::BTreeSet::new();
            state.handles.retain(|&h| {
                let endpoint = if socket.kind == 2 {
                    self.sockets.get::<udp::Socket>(h).endpoint().addr
                } else {
                    self.sockets.get::<tcp::Socket>(h).listen_endpoint().addr
                };
                if endpoint.is_some_and(|a| !desired.contains(&a)) {
                    if socket.kind == 1
                        && (self.sockets.get::<tcp::Socket>(h).is_active()
                            || self.sockets.get::<tcp::Socket>(h).accept_ready())
                    {
                        true
                    } else {
                        self.tcp_waiters.remove(&h);
                        self.sockets.remove(h);
                        false
                    }
                } else {
                    if let Some(address) = endpoint {
                        present.insert(address);
                    }
                    true
                }
            });
            // Retain device/address order even though membership uses sets.
            for a in &expected {
                if desired.contains(a) && present.insert(*a) {
                    let ep = SocketAddr::new(*a, bound.port());
                    if socket.kind == 2 {
                        let Ok(u) = state.bound_udp_handle(ep, false) else {
                            continue;
                        };
                        state.handles.push(self.sockets.add(u));
                    } else {
                        let mut t = state
                            .new_tcp_socket(socket.mark.get(), self.port.ip_settings.as_deref());
                        if t.listen_queued(ep, state.backlog).is_err() {
                            continue;
                        }
                        state.add_listener_slot(t, &mut self.sockets, &mut self.tcp_waiters);
                    }
                }
            }
        }
        Ok(())
    }
}
impl NamespaceData {
    // Only a successful Session exit may wait. A namespace drop, an
    // aborted run and an ordinary descriptor close must stay nonblocking.
    // One deadline covers all connections, including a peer with no window.
    fn drain_nic(&self, budget: Duration) {
        let until = Instant::now() + budget;
        let wake = {
            let inner = self.fabric.0.borrow();
            let Some(link) = inner.external.as_ref() else {
                return;
            };
            if !matches!(link.link, link::Uplink::Nic(_))
                || inner
                    .nodes
                    .get(&self.key)
                    .is_none_or(|n| n.detached.is_empty())
            {
                return;
            }
            match link.waiter() {
                LinkWait::Local(signal) => signal,
                #[cfg(not(target_os = "none"))]
                LinkWait::Wire(_) => return,
            }
        };
        let Ok(mut wait) = trames_shared::EmbeddingWait::new() else {
            return;
        };
        let _wake = wake.ready.subscribe(wait.signal());
        loop {
            // Register before the last check. A completion before begin()
            // is already visible to pump. Never hold a fabric guard in wait.
            wait.begin();
            wait.until(until);
            {
                let mut inner = self.fabric.0.borrow_mut();
                inner.pump();
                let Some(n) = inner.nodes.get(&self.key) else {
                    return;
                };
                if !n.detached.iter().any(|d| {
                    let t = n.sockets.get::<tcp::Socket>(d.handle);
                    matches!(
                        t.state(),
                        tcp::State::FinWait1 | tcp::State::Closing | tcp::State::LastAck
                    ) && t.local_endpoint().zip(t.remote_endpoint()).is_some_and(
                        |(local, remote)| gso::Device::Guest(n.id).limit(local, remote) != 0,
                    )
                }) {
                    return;
                }
                if let Some(next) = inner.deadline() {
                    wait.until(next);
                }
            }
            if Instant::now() >= until || wait.wait().is_err() {
                return;
            }
        }
    }

    fn finish(&self, session: bool) {
        if self.finished.replace(true) {
            return;
        }
        let mut i = self.fabric.0.borrow_mut();
        let now = i.now();
        let nic_exit = session
            && matches!(
                i.external.as_ref().map(|l| &l.link),
                Some(link::Uplink::Nic(_))
            );
        if let Some(n) = i.nodes.get_mut(&self.key) {
            for (_, item) in n.sockets.iter_mut() {
                if let trames_tcpip_core::socket::Socket::Tcp(t) = item {
                    // The gateway has already acknowledged these FINs.
                    // A reset here could discard its pending native writes.
                    if nic_exit && matches!(t.state(), tcp::State::FinWait2 | tcp::State::TimeWait)
                    {
                        continue;
                    }
                    t.abort();
                }
            }
            n.iface.poll(now, &mut n.port, &mut n.sockets);
        }
        i.tick();
        i.gateway.close_node(self.key);
        i.nodes.remove(&self.key);
        if i.external.is_none() {
            i.ethernet_switch.forget(self.key as u32);
        }
    }
}
impl Drop for Namespace {
    fn drop(&mut self) {
        self.finish(false);
    }
}
impl Network {
    pub(super) fn loopback(&self) -> Arc<crate::netdev::Loopback> {
        self.0.loopback_up.clone()
    }
    pub(super) fn fabric(&self) -> Fabric {
        self.0.fabric.clone()
    }
    pub(crate) fn inject(&self, interface: u32, protocol: u16, packet: &[u8]) -> Result<()> {
        if self.0.mode == NetworkMode::Off {
            return Err(NetError(13));
        }
        let view = self.0.routing.get().ok_or(NetError(95))?;
        let mut inner = self.0.fabric.0.borrow_mut();
        if inner.transit.len() >= 96 {
            return Err(NetError(11));
        }
        if packet.len() > 65575 {
            return Err(NetError(90));
        }
        {
            let graph = view.graph.read().unwrap();
            let device = graph
                .device(view.namespace, interface)
                .map_err(|_| NetError(77))?;
            if !device.up {
                return Err(NetError(5));
            }
            let hub = graph.packet_hub(view.namespace);
            if hub.active() {
                let frame = crate::ethernet::Frame::build([0; 6], [0; 6], protocol, packet);
                hub.observe_wire(&device, &frame, false, &mut inner.notifications);
            }
        }
        // Packet sockets tap ingress before IP validates its header or checksum.
        if !matches!(
            (protocol, packet.first().map(|b| b >> 4)),
            (0x0800, Some(4)) | (0x86dd, Some(6))
        ) {
            return Ok(());
        }
        inner.transit.push_back(TransitPacket {
            segmentation: None,
            node: self.0.key,
            ingress: Some((interface, PacketType::Host)),
            route: None,
            source: [0; 6],
            mark: 0,
            bytes: packet.to_vec(),
        });
        inner.tick();
        Ok(())
    }
    pub(crate) fn attach_routing(&self, view: crate::netdev::View) -> Result<()> {
        if let Some(old) = self.0.routing.get() {
            return if old.namespace == view.namespace && Arc::ptr_eq(&old.graph, &view.graph) {
                Ok(())
            } else {
                Err(NetError(16))
            };
        }
        let settings = view.ip_settings.clone();
        self.0.routing.set(view).map_err(|_| NetError(16))?;
        let mut fabric = self.0.fabric.0.borrow_mut();
        let node = fabric.nodes.get_mut(&self.0.key).ok_or(NetError(100))?;
        node.set_ip_settings(&settings);
        if self.is_isolated() {
            node.configure_dynamic()?;
        }
        Ok(())
    }
    pub(crate) fn inject_frame(
        &self,
        index: u32,
        frame: crate::ethernet::Frame,
        sender: Option<&crate::packet_socket::Receiver>,
    ) -> Result<()> {
        if self.0.mode == NetworkMode::Off || self.0.mode == NetworkMode::Loopback && index != 1 {
            return Err(NetError(13));
        }
        let view = self.0.routing.get().ok_or(NetError(95))?;
        let d = view.graph.read().unwrap().device(view.namespace, index)?;
        if !d.up {
            return Err(NetError(100));
        }
        if !matches!(
            d.kind,
            crate::DeviceKind::Loopback
                | crate::DeviceKind::Veth { .. }
                | crate::DeviceKind::Bridge
                | crate::DeviceKind::Tap
                | crate::DeviceKind::Ethernet
        ) {
            return Err(NetError(95));
        }
        if (d.kind != crate::DeviceKind::Tap || sender.is_some())
            && frame.0.len() > d.mtu as usize + 22
        {
            return Err(NetError(90));
        }
        let mut inner = self.0.fabric.0.borrow_mut();
        if inner.ethernet.len() >= 96 {
            return Err(NetError(11));
        }
        let action = if d.kind == crate::DeviceKind::Loopback {
            let graph = view.graph.read().unwrap();
            graph.packet_hub(view.namespace).observe_wire_except(
                &d,
                &frame,
                true,
                sender,
                &mut inner.notifications,
            );
            graph.account(view.namespace, index, frame.0.len(), true, false);
            crate::ethernet::Action::Receive(view.namespace, index, frame)
        } else if sender.is_some() {
            crate::ethernet::Action::Send(view.namespace, index, frame)
        } else {
            crate::ethernet::Action::Receive(view.namespace, index, frame)
        };
        inner.ethernet.push_back((view.clone(), action));
        inner.tick();
        Ok(())
    }
    pub(super) fn transport_counters(
        &self,
    ) -> Option<(trames_tcpip_core::iface::TransportCounters, usize)> {
        let fabric = self.0.fabric.0.borrow();
        let node = fabric.nodes.get(&self.0.key)?;
        let established = node
            .sockets
            .iter()
            .filter(|(_, socket)| {
                matches!(socket, trames_tcpip_core::socket::Socket::Tcp(t)
                if matches!(t.state(), tcp::State::Established | tcp::State::CloseWait))
            })
            .count();
        Some((node.iface.transport_counters(), established))
    }

    fn ports(&self) -> &trames_kernel_net::PortSettings {
        self.0
            .routing
            .get()
            .map_or(&self.0.standalone_ports, |view| &view.ip_settings.ports)
    }
    pub(super) fn port_range(&self) -> [u16; 2] {
        self.ports().range()
    }
    // A namespace write is rare. Refresh idle listener slots here so
    // packet input and established stream I/O need no settings lookup.
    pub(super) fn update_tcp_policy(&self, knob: crate::IpSysctl, settings: &crate::IpSettings) {
        let mut fabric = self.0.fabric.0.borrow_mut();
        let Some(node) = fabric.nodes.get_mut(&self.0.key) else {
            return;
        };
        let value = settings.get(knob);
        for (_, entry) in node.sockets.iter_mut() {
            if let trames_tcpip_core::socket::Socket::Tcp(t) = entry {
                if t.is_listening() || matches!(knob, crate::IpSysctl::TcpRecovery) {
                    tcp_policy(t, knob, value);
                }
            }
        }
        node.dirty = true;
    }
    pub(super) fn tcp_sack(&self) -> Result<bool> {
        let fabric = self.0.fabric.0.borrow();
        Ok(fabric
            .nodes
            .get(&self.0.key)
            .ok_or(NetError(100))?
            .iface
            .tcp_sack())
    }
    pub(super) fn set_tcp_sack(&self, enabled: bool) -> Result<()> {
        let mut fabric = self.0.fabric.0.borrow_mut();
        fabric
            .nodes
            .get_mut(&self.0.key)
            .ok_or(NetError(100))?
            .iface
            .set_tcp_sack(enabled);
        Ok(())
    }
    pub(super) fn mode(&self) -> NetworkMode {
        self.0.mode
    }
    pub(super) fn is_isolated(&self) -> bool {
        self.0.isolated.get()
    }
    pub fn links(&self) -> [LinkStats; 2] {
        self.0
            .fabric
            .0
            .borrow()
            .nodes
            .get(&self.0.key)
            .map_or([LinkStats::default(); 2], |n| n.links)
    }
    pub fn info(&self) -> NetworkInfo {
        self.0.info
    }
    pub fn finish(&self) {
        self.0.finish(false);
    }
    pub(super) fn finish_session(&self) {
        self.0.drain_nic(Duration::from_secs(1));
        self.0.finish(true);
    }
    fn reserve(&self) -> Result<Reservation> {
        if self.0.finished.get() {
            Err(NetError(100))
        } else if self.0.mode == NetworkMode::Off {
            Err(NetError(13))
        } else {
            self.0.live.reserve()
        }
    }
    pub fn socket(&self, family: u32, kind: u32, protocol: u32) -> Result<Arc<Socket>> {
        let request = crate::admission::Internet::new(family, kind, protocol)?;
        let kind = request.transport.tag();
        let protocol = request.protocol;
        let reservation = self.reserve()?;
        let socket = self.wrap(
            family,
            kind,
            protocol,
            State {
                handles: Vec::new(),
                connection: Connection::Idle,
                bound: None,
                peer: None,
                error: None,
                connect_result_pending: false,
                read_closed: false,
                write_closed: false,
                v6_only: family == 10 && matches!(kind, 3 | 4),
                reuse: false,
                reuse_port: false,
                listener_rank: 0,
                shared_tcp_binding: false,
                tcp_bind_port: 0,
                udp_bind_order: 0,
                requested_bind: None,
                udp_readable: None,
                open_ready: None,
                receive_filter: None,
                udp_errors: matches!(kind, 2..=4).then(|| Arc::new(udp_errors::Errors::default())),
                udp_group: None,
                nodelay: false,
                cork: false,
                max_segment: None,
                quick_ack: true,
                congestion: tcp::CongestionControl::Cubic,
                fin_wait_seconds: 60,
                syn_retries: None,
                defer_accept_secs: 0,
                user_timeout_ms: 0,
                window_clamp: 0,
                max_pacing_rate: u64::MAX,
                buffer_locked: [false; 2],
                linger_closing: false,
                receive_inq: false,
                receive_low_water: 1,
                oob_inline: false,
                no_check: false,
                udp_segment: 0,
                pending_udp: None,
                udp_gro: false,
                timestamp_option: 0,
                last_packet_ns: None,
                keepalive: false,
                keep_idle: 7200,
                keep_interval: 75,
                keep_count: 9,
                backlog: 1,
                hop_limit: 64,
                receive_hops: false,
                ipv4_pmtu: PmtuPolicy::default(),
                ipv6_pmtu: PmtuPolicy::default(),
                udp_options: Default::default(),
                last_hop: None,
                broadcast: false,
                multicast: None,
                icmp_filter: [0; 4],
                icmp6_filter: [0; 32],
                header_included: protocol == 255,
                raw_checksum: if protocol == 58 { 2 } else { -1 },
                hop_message: 52,
                device: None,
                raw_identifiers: alloc::collections::BTreeSet::new(),
                receive_buffer: BUFFER,
                send_buffer: BUFFER,
            },
            reservation,
        );
        if socket.kind == 4 {
            socket.open_raw()?;
        }
        Ok(socket)
    }
    fn wrap(
        &self,
        family: u32,
        kind: u32,
        protocol: u8,
        state: State,
        reservation: Reservation,
    ) -> Arc<Socket> {
        let s = Arc::new(Socket {
            network: self.clone(),
            meta: Arc::new(SocketMeta {
                family,
                kind,
                protocol,
                state: self.0.fabric.0.member(state),
                local_tcp: Default::default(),
                wire_tcp: Default::default(),
                empty_udp_at: Cell::new(0),
                linger_policy: Cell::default(),
                mark: Cell::new(0),
                uid: Cell::new(0),
                route_device: Cell::new(0),
            }),
            _reservation: reservation,
        });
        if let Some(n) = self.0.fabric.0.borrow_mut().nodes.get_mut(&self.0.key) {
            n.registry.push(Arc::downgrade(&s.meta));
            if kind == 4 {
                n.raw.push(Arc::downgrade(&s.meta));
            }
        }
        s
    }
}
impl Drop for Socket {
    fn drop(&mut self) {
        let mut i = self.network.0.fabric.0.borrow_mut();
        let now = i.now();
        let mut pending_fin = false;
        if let Some(end) = self.wire_tcp.get() {
            i.wire_tcp.unregister(self.network.0.key, end);
        }
        if let Some(n) = i.nodes.get_mut(&self.network.0.key) {
            n.dirty = true;
            let mut state = self.state.borrow_mut();
            // Unlink at final close, even if an observer still owns metadata.
            let other = |weak: &Weak<SocketMeta>| weak.as_ptr() != Arc::as_ptr(&self.meta);
            n.registry.retain(other);
            let memberships = state.has_memberships();
            n.multicast.dirty |= memberships;
            if self.kind == 4 {
                n.raw.retain(other);
            }
            if state.connection == Connection::Connecting {
                n.opening.retain(other);
            }
            state.release_tcp_bind(&mut n.tcp_binds);
            if self.kind == 3 {
                if let Some(bound) = state.bound {
                    if let Some(owners) = n.icmp_identifiers.get_mut(&bound.port()) {
                        owners.retain(|owner| owner.as_ptr() != Arc::as_ptr(&self.meta));
                        if owners.is_empty() {
                            n.icmp_identifiers.remove(&bound.port());
                        }
                    }
                }
            }
            if state.udp_readable.is_some() {
                n.udp_readers.remove(&state.udp_bind_order);
            }
            if state.connection == Connection::Listening && state.backlog > 1 {
                n.growing_listeners
                    .retain(|weak| weak.as_ptr() != Arc::as_ptr(&self.meta));
            }
            let abort =
                state.connection == Connection::Listening || self.linger_policy.get() == [1, 0];
            let fin_wait_seconds = state.fin_wait_seconds;
            let reuse_addr = state.reuse;
            let device = state.device;
            let linger_closing = state.linger_closing;
            for h in state.handles.drain(..) {
                if self.kind == 1 {
                    let s = n.sockets.get_mut::<tcp::Socket>(h);
                    if n.tcp_waiters.remove(&h).is_some() {
                        s.observe_io(None);
                    }
                    if s.is_listening() || s.state() == tcp::State::Closed {
                        n.sockets.remove(h);
                    } else if abort || !linger_closing && s.recv_queue() != 0 {
                        // Linux aborts a stream whose final owner discards unread data.
                        s.abort_with_context(n.iface.context());
                        n.iface.poll(now, &mut n.port, &mut n.sockets);
                        n.sockets.remove(h);
                    } else {
                        s.close_final();
                        pending_fin |= matches!(
                            s.state(),
                            tcp::State::FinWait1 | tcp::State::LastAck | tcp::State::FinWait2
                        );
                        n.detached.push(DetachedTcp::new(
                            h,
                            fin_wait_seconds,
                            Instant::now(),
                            reuse_addr,
                            device,
                        ));
                    }
                } else {
                    n.sockets.remove(h);
                }
            }
            // An abort queued output before detaching the handle. Route it
            // just like send(), while we still own the transport. A sleeping
            // peer need not poll or reacquire the fabric to deliver its reset.
            drop(state);
            if memberships || !n.port.tx.is_empty() {
                i.tick();
            }
        }
        if pending_fin && i.close_batch_until.is_none() {
            // Wake the existing driver on the first close. Further closes in
            // this interval are covered by its deadline, including an idle guest.
            i.close_batch_until = Some(Instant::now() + Duration::from_millis(4));
            i.driver_dirty = true;
        }
    }
}

#[cfg(test)]
mod shared_lifetime_tests {
    use super::*;
    #[test]
    fn host_publication_owns_requested_wildcard_bind_until_teardown() {
        for kind in [1, 2] {
            let fabric = Fabric::new().unwrap();
            fabric
                .publish(
                    "0.0.0.0:0".parse().unwrap(),
                    "10.0.0.2:32123".parse().unwrap(),
                    kind,
                )
                .unwrap();
            let address = fabric
                .native_waiters()
                .into_iter()
                .find_map(|(s, _)| {
                    s.local_addr()
                        .ok()
                        .filter(|a| a.ip().is_unspecified() && a.port() != 0)
                })
                .expect("published host socket");
            if kind == 1 {
                assert!(std::net::TcpListener::bind(address).is_err());
            } else {
                assert!(std::net::UdpSocket::bind(address).is_err());
            }
            fabric.unpublish(address, kind).unwrap();
            if kind == 1 {
                std::net::TcpListener::bind(address).unwrap();
            } else {
                std::net::UdpSocket::bind(address).unwrap();
            }
        }
    }

    #[test]
    fn namespace_nodes_survive_tree_splits_and_removals() {
        let fabric = Fabric::new().unwrap();
        let mut networks: Vec<_> = (2..18)
            .map(|id| fabric.environment(id, NetworkMode::Full).unwrap())
            .collect();
        assert_eq!(fabric.stats().environments, 16);
        networks.retain(|network| network.0.info.id % 2 != 0);
        assert_eq!(fabric.stats().environments, 8);
        for network in &networks {
            let rx = network.socket(2, 2, 0).unwrap();
            let tx = network.socket(2, 2, 0).unwrap();
            let address = "127.0.0.1:34373".parse().unwrap();
            rx.bind(address).unwrap();
            let data = [network.0.info.id];
            assert_eq!(tx.send(&data, 0, Some(address)), Ok(1));
            assert_eq!(rx.recv(1, 0).unwrap().data, data);
        }
        drop(networks);
        assert_eq!(fabric.stats().environments, 0);
    }
    #[test]
    fn relisten_resizes_without_evicting_pending_tcp_children() {
        let fabric = Fabric::new().unwrap();
        let network = crate::Network::virtual_network(&fabric, 2, NetworkMode::Full).unwrap();
        let listener = network.socket(2, 1, 0).unwrap();
        let crate::SocketBackend::Virtual(inner) = &listener.backend else {
            panic!()
        };
        let address = "127.0.0.1:34035".parse().unwrap();
        listener.bind(address).unwrap();
        let resize = |value| {
            network
                .set_ip_sysctl(crate::IpSysctl::Somaxconn, value)
                .unwrap();
            listener.listen(u32::MAX).unwrap();
            assert_eq!(inner.state.borrow().backlog, value as usize + 1);
        };
        let connect = || {
            let client = network.socket(2, 1, 0).unwrap();
            assert_eq!(client.connect(address), Err(NetError(115)));
            for _ in 0..100 {
                if client.connect_complete().unwrap() {
                    return client;
                }
            }
            panic!("loopback handshake");
        };
        resize(0);
        let first = connect();
        resize(5000);
        let second = connect();
        assert_eq!(inner.state.borrow().handles.len(), 3);
        resize(0);
        assert_eq!(inner.state.borrow().handles.len(), 2);
        let (child_a, _) = listener.accept().unwrap();
        assert_eq!(inner.state.borrow().handles.len(), 1);
        let (child_b, _) = listener.accept().unwrap();
        assert_eq!(inner.state.borrow().handles.len(), 1);
        let third = connect();
        let (child_c, _) = listener.accept().unwrap();
        drop((first, second, third, child_a, child_b, child_c));
    }
    #[test]
    fn abortive_close_reaches_the_virtual_peer() {
        let fabric = Fabric::new().unwrap();
        let network = fabric.environment(2, NetworkMode::Full).unwrap();
        let listener = network.socket(2, 1, 0).unwrap();
        let address = "127.0.0.1:34031".parse().unwrap();
        listener.bind(address).unwrap();
        listener.listen(1).unwrap();
        let abort = crate::linger_bytes(Some(Duration::ZERO));
        listener.set_option_bytes(1, 13, &abort).unwrap();
        let client = network.socket(2, 1, 0).unwrap();
        assert_eq!(client.connect(address), Err(NetError(115)));
        for _ in 0..100 {
            if client.connect_complete().unwrap() {
                break;
            }
        }
        let (peer, _) = listener.accept().unwrap();
        assert_eq!(peer.linger(), Ok(abort));
        drop(peer);
        for _ in 0..100 {
            if client.poll(0x19).unwrap() & (8 | 16) != 0 {
                break;
            }
        }
        assert!(client.poll(0x19).unwrap() & (8 | 16) != 0);
    }
    #[test]
    fn reused_listener_can_receive_a_new_syn_for_a_detached_time_wait_tuple() {
        for (family, host) in [(2, "127.0.0.1"), (10, "[::1]")] {
            let fabric = Fabric::new().unwrap();
            let net = fabric.environment(2, NetworkMode::Full).unwrap();
            let dest = format!("{host}:34121").parse().unwrap();
            let source = format!("{host}:34122").parse().unwrap();
            for _ in 0..3 {
                let listener = net.socket(family, 1, 0).unwrap();
                listener.set_option(1, 2, 1).unwrap();
                listener.bind(dest).unwrap();
                listener.listen(2).unwrap();
                let client = net.socket(family, 1, 0).unwrap();
                client.set_option(1, 2, 1).unwrap();
                client.bind(source).unwrap();
                assert_eq!(client.connect(dest), Err(NetError(115)));
                assert!(client.connect_complete().unwrap());
                let (peer, addr) = listener.accept().unwrap();
                assert_eq!(addr, source);
                drop((peer, listener));
                fabric.advance(Some(net.0.key));
                assert!(client.recv(1, 0).unwrap().data.is_empty());
                drop(client);
                fabric.advance(Some(net.0.key));
                let inner = fabric.0.borrow();
                let node = &inner.nodes[&net.0.key];
                assert_eq!(
                    node.detached
                        .iter()
                        .filter(|entry| {
                            node.sockets.get::<tcp::Socket>(entry.handle).state()
                                == tcp::State::TimeWait
                        })
                        .count(),
                    1
                );
            }
        }
    }
    #[test]
    fn unspecified_tcp_port_zero_reports_refusal_without_waiting_for_a_timer() {
        let fabric = Fabric::new().unwrap();
        let net = fabric.environment(2, NetworkMode::Full).unwrap();
        for (family, remote) in [(2, "0.0.0.0:0"), (10, "[::]:0"), (10, "[::ffff:0.0.0.0]:0")] {
            let client = net.socket(family, 1, 0).unwrap();
            assert_eq!(client.connect(remote.parse().unwrap()), Err(NetError(115)));
            assert_eq!(client.resume_connect(), Err(NetError(111)), "{remote}");
            assert!(fabric.0.borrow().nodes[&net.0.key].opening.is_empty());
        }
    }

    #[test]
    fn unspecified_connect_tcp_info_and_half_close_share_original_transport() {
        let fabric = Fabric::new().unwrap();
        let network = fabric.environment(2, NetworkMode::Full).unwrap();
        let listener = network.socket(2, 1, 0).unwrap();
        listener.bind("127.0.0.1:34011".parse().unwrap()).unwrap();
        listener.listen(2).unwrap();
        let client = network.socket(2, 1, 0).unwrap();
        assert_eq!(client.tcp_info().unwrap()[0], 7);
        assert_eq!(
            client.connect("0.0.0.0:34011".parse().unwrap()),
            Err(NetError(115))
        );
        for _ in 0..100 {
            if client.connect_complete().unwrap() {
                break;
            }
        }
        let (peer, _) = listener.accept().unwrap();
        let info = client.tcp_info().unwrap();
        assert_eq!(info[0], 1);
        for offset in [8, 16, 80] {
            assert!(u32::from_le_bytes(info[offset..offset + 4].try_into().unwrap()) > 0);
        }
        assert_eq!(peer.send(b"tail", 0, None), Ok(4));
        peer.shutdown(1).unwrap();
        for _ in 0..100 {
            if client.poll(0x2001).unwrap() & 0x2000 != 0 {
                break;
            }
        }
        assert_eq!(client.poll(0x2001), Ok(0x2001));
        assert_eq!(client.tcp_info().unwrap()[0], 8);
    }
    #[test]
    fn closed_tcp_protocol_states_do_not_exhaust_later_accepts() {
        let fabric = Fabric::new().unwrap();
        let clients = fabric.environment(2, NetworkMode::Full).unwrap();
        let servers = fabric.environment(3, NetworkMode::Full).unwrap();
        let listener = servers.socket(2, 1, 0).unwrap();
        let address = "10.0.0.3:34001".parse().unwrap();
        listener.bind(address).unwrap();
        listener.listen(2).unwrap();
        for sequence in 0u32..384 {
            let client = clients.socket(2, 1, 0).unwrap();
            client
                .bind(SocketAddr::new(v4(2).into(), 35000 + sequence as u16))
                .unwrap();
            assert_eq!(
                client.connect(address),
                Err(NetError(115)),
                "connect {sequence}"
            );
            let mut connected = false;
            for _ in 0..100 {
                if client.connect_complete().unwrap() {
                    connected = true;
                    break;
                }
            }
            assert!(connected, "connect {sequence}");
            let (accepted, _) = listener
                .accept()
                .unwrap_or_else(|e| panic!("accept {sequence}: {e:?}"));
            assert_eq!(client.send(&sequence.to_le_bytes(), 0, None), Ok(4));
            assert_eq!(accepted.recv(4, 0).unwrap().data, sequence.to_le_bytes());
            drop(client);
            drop(accepted);
            fabric.0.borrow_mut().tick();
        }
        assert!(
            fabric.stats().stack_sockets > 256,
            "protocol close states are retained until their actual deadlines"
        );
        assert_eq!(clients.0.live.live(), 0);
        assert_eq!(servers.0.live.live(), 1);
    }

    #[test]
    fn concurrent_short_connections_progress_with_closing_peers() {
        let fabric = Fabric::new().unwrap();
        let clients = fabric.environment(2, NetworkMode::Full).unwrap();
        let servers = fabric.environment(3, NetworkMode::Full).unwrap();
        let listener = servers.socket(2, 1, 0).unwrap();
        let address = "10.0.0.3:34003".parse().unwrap();
        listener.bind(address).unwrap();
        listener.listen(8).unwrap();
        for _ in 0..64 {
            let batch: Vec<_> = (0..8)
                .map(|_| {
                    let socket = clients.socket(2, 1, 0).unwrap();
                    assert_eq!(socket.connect(address), Err(NetError(115)));
                    socket
                })
                .collect();
            for client in &batch {
                let mut connected = false;
                for _ in 0..100 {
                    if client.connect_complete().unwrap() {
                        connected = true;
                        break;
                    }
                }
                assert!(connected);
            }
            for _ in 0..8 {
                let (accepted, peer) = listener.accept().unwrap();
                let client = batch
                    .iter()
                    .find(|c| c.local_addr().unwrap() == peer)
                    .unwrap();
                assert_eq!(client.send(b"short", 0, None), Ok(5));
                let mut received = None;
                for _ in 0..100 {
                    match accepted.recv(5, 0) {
                        Ok(message) => {
                            received = Some(message.data);
                            break;
                        }
                        Err(NetError(11)) => {}
                        Err(error) => panic!("{error:?}"),
                    }
                }
                assert_eq!(received.as_deref(), Some(b"short".as_slice()));
            }
        }
    }

    #[test]
    fn automatic_port_cursor_wraps_skips_live_bindings_and_survives_fd_close() {
        let fabric = Fabric::new().unwrap();
        let network = fabric.environment(2, NetworkMode::Full).unwrap();
        let busy = network.socket(2, 2, 0).unwrap();
        busy.bind("10.0.0.2:32768".parse().unwrap()).unwrap();
        network.0.ephemeral_port.set(60999);
        for expected in [60999, 32769, 32770] {
            let socket = network.socket(2, 2, 0).unwrap();
            socket.bind("10.0.0.2:0".parse().unwrap()).unwrap();
            assert_eq!(socket.local_addr().unwrap().port(), expected);
        }
    }

    #[test]
    fn datagram_size_queries_preserve_empty_records_and_pending_delivery() {
        let fabric = Fabric::new().unwrap();
        let net = crate::Network::virtual_network(&fabric, 2, NetworkMode::Full).unwrap();
        for (family, address) in [(2, "127.0.0.1:34113"), (10, "[::1]:34113")] {
            let socket = net.socket(family, 2, 0).unwrap();
            let address = address.parse().unwrap();
            socket.bind(address).unwrap();
            socket.connect(address).unwrap();
            for payload in [b"".as_slice(), b"12", b"345"] {
                socket.send(payload, 0, None).unwrap();
            }
            socket.shutdown(0).unwrap();
            for length in [0, 2, 3] {
                assert_eq!(socket.readable_bytes(), Ok(Some(length)));
                assert_eq!(socket.recv(1, MSG_PEEK | MSG_TRUNC).unwrap().length, length);
                assert_eq!(socket.readable_bytes(), Ok(Some(length)));
                socket.recv(1, 0).unwrap();
            }
            assert!(matches!(socket.recv(1, MSG_DONTWAIT), Err(NetError(11))));
            assert_eq!(socket.recv(1, 0).unwrap().length, 0);
        }
        let ping = net.socket(2, 2, 1).unwrap();
        assert_eq!(ping.readable_bytes(), Err(NetError(25)));
    }

    #[test]
    fn udp_cork_and_more_preserve_the_first_peer_and_discard_failed_assemblies() {
        let fabric = Fabric::new().unwrap();
        let net = crate::Network::virtual_network(&fabric, 2, NetworkMode::Full).unwrap();
        for (family, address) in [(2, "127.0.0.1:34118"), (10, "[::1]:34118")] {
            let address: SocketAddr = address.parse().unwrap();
            let other = SocketAddr::new(address.ip(), 34119);
            let tx = net.socket(family, 2, 0).unwrap();
            let first = net.socket(family, 2, 0).unwrap();
            let second = net.socket(family, 2, 0).unwrap();
            first.bind(address).unwrap();
            second.bind(other).unwrap();
            assert_eq!(tx.send(b"a", MSG_MORE, None), Err(NetError(89)));
            assert_eq!(tx.send(b"first", MSG_MORE, Some(address)), Ok(5));
            assert_ne!(tx.local_addr().unwrap().port(), 0);
            assert_eq!(tx.get_option(17, 1), Ok(0));
            assert!(matches!(first.recv(12, MSG_DONTWAIT), Err(NetError(11))));
            assert_eq!(tx.send(b"second", 0, Some(other)), Ok(6));
            assert_eq!(first.recv(12, 0).unwrap().data, b"firstsecond");
            assert!(matches!(second.recv(12, MSG_DONTWAIT), Err(NetError(11))));
            tx.send(b"", MSG_MORE, Some(other)).unwrap();
            assert_eq!(tx.send(b"tail", 0, None), Ok(4));
            assert_eq!(second.recv(12, 0).unwrap().data, b"tail");
            tx.send(b"", MSG_MORE, Some(other)).unwrap();
            tx.set_option(17, 1, 0).unwrap();
            assert_eq!(second.recv(12, 0).unwrap().length, 0);

            tx.set_option_bytes(17, 1, &1i32.to_le_bytes()).unwrap();
            assert_eq!(tx.get_option(17, 1), Ok(1));
            tx.send(b"x", 0, Some(address)).unwrap();
            tx.send(b"y", 0, None).unwrap();
            assert!(matches!(first.recv(8, MSG_DONTWAIT), Err(NetError(11))));
            tx.set_option(17, 1, 0).unwrap();
            assert_eq!(first.recv(8, 0).unwrap().data, b"xy");

            tx.send(&vec![0; 60000], MSG_MORE, Some(address)).unwrap();
            assert_eq!(tx.send(&[0; 6000], 0, None), Err(NetError(90)));
            tx.send(b"new", 0, Some(address)).unwrap();
            assert_eq!(first.recv(65535, 0).unwrap().data, b"new");

            let c = crate::DatagramControl {
                udp_segment: Some(3),
                ..Default::default()
            };
            assert_eq!(tx.send_datagram(b"abcd", MSG_MORE, Some(address), c), Ok(4));
            assert_eq!(tx.send(b"efg", 0, None), Ok(3));
            for expected in [&b"abc"[..], b"def", b"g"] {
                assert_eq!(first.recv(10, 0).unwrap().data, expected);
            }
        }
    }

    #[test]
    fn udp_offload_default_override_gro_and_short_tail() {
        let fabric = Fabric::new().unwrap();
        let net = crate::Network::virtual_network(&fabric, 2, NetworkMode::Full).unwrap();
        for (family, address) in [(2, "127.0.0.1:34117"), (10, "[::1]:34117")] {
            let address = address.parse().unwrap();
            let tx = net.socket(family, 2, 0).unwrap();
            let rx = net.socket(family, 2, 0).unwrap();
            assert_eq!(rx.get_option(17, 104), Ok(0));
            if family == 10 {
                rx.set_option(17, 104, 1).unwrap();
            }
            rx.bind(address).unwrap();
            tx.connect(address).unwrap();
            assert_eq!(tx.get_option(17, 103), Ok(0));
            tx.set_option(17, 103, 1000).unwrap();
            assert_eq!(tx.set_option(17, 103, -1), Err(NetError(22)));
            assert_eq!(tx.set_option(17, 103, 65536), Err(NetError(22)));
            assert_eq!(tx.get_option(17, 103), Ok(1000));
            let data = (0..3501).map(|i| (i % 251) as u8).collect::<Vec<_>>();
            for enable in [family == 10, family != 10] {
                rx.set_option(17, 104, i32::from(enable)).unwrap();
                assert_eq!(rx.get_option(17, 104), Ok(i32::from(enable)));
                assert_eq!(tx.send(&data, 0, None), Ok(data.len()));
                if enable {
                    for flags in [MSG_PEEK, 0] {
                        let r = rx.recv(4096, flags).unwrap();
                        assert_eq!(r.ip.udp_gro, Some(1000));
                        assert_eq!(r.data, data);
                    }
                } else {
                    for d in data.chunks(1000) {
                        let r = rx.recv(4096, 0).unwrap();
                        assert!(r.ip.udp_gro.is_none());
                        assert_eq!(r.data, d);
                    }
                }
                assert!(matches!(rx.recv(4096, 0), Err(NetError(11))));
            }
            rx.set_option(17, 104, 1).unwrap();
            for size in [0, 701] {
                let m = crate::DatagramControl {
                    udp_segment: Some(size),
                    ..Default::default()
                };
                assert_eq!(tx.send_datagram(&data, 0, None, m), Ok(data.len()));
                let r = rx.recv(4096, 0).unwrap();
                assert_eq!(r.ip.udp_gro, (size != 0).then_some(size));
                assert_eq!(r.data, data);
            }
            assert_eq!(tx.get_option(17, 103), Ok(1000));
            tx.set_option(17, 103, 1).unwrap();
            assert_eq!(tx.send(&data, 0, None), Err(NetError(22)));
            if family == 2 {
                tx.set_option(1, 11, 1).unwrap();
                assert_eq!(tx.send(&[1; 2], 0, None), Err(NetError(22)));
                tx.set_option(1, 11, 0).unwrap();
            }
            assert!(matches!(rx.recv(4096, 0), Err(NetError(11))));
        }
    }

    #[test]
    fn udp_header_overrides_stay_with_one_datagram_across_peeks() {
        let fabric = Fabric::new().unwrap();
        let net = crate::Network::virtual_network(&fabric, 2, NetworkMode::Full).unwrap();
        for (family, address) in [(2, "127.0.0.1:34113"), (10, "[::1]:34113")] {
            let v6 = family == 10;
            let level = if v6 { 41 } else { 0 };
            let socket = net.socket(family, 2, 0).unwrap();
            let address = address.parse().unwrap();
            socket.bind(address).unwrap();
            socket.connect(address).unwrap();
            socket
                .set_option(level, if v6 { 51 } else { 12 }, 1)
                .unwrap();
            socket
                .set_option(level, if v6 { 66 } else { 13 }, 1)
                .unwrap();
            socket
                .set_option(level, if v6 { 16 } else { 2 }, 32)
                .unwrap();
            socket
                .set_option(level, if v6 { 67 } else { 1 }, 0x23)
                .unwrap();
            let defaults = crate::IpFields {
                hop_limit: Some(32),
                traffic_class: Some(0x23),
            };
            let once = crate::IpFields {
                hop_limit: Some(if v6 { 0 } else { 1 }),
                traffic_class: Some(0xc3),
            };
            let mut control = crate::DatagramControl::default();
            control.fields[usize::from(v6)] = once;
            socket.send(b"a", 0, None).unwrap();
            socket.send_datagram(b"b", 0, None, control).unwrap();
            socket.send(b"c", 0, None).unwrap();
            for (byte, fields) in [(b'a', defaults), (b'b', once), (b'c', defaults)] {
                for flags in [MSG_PEEK, 0] {
                    let record = socket.recv(4, flags).unwrap();
                    assert_eq!(record.data, [byte]);
                    assert_eq!(record.ip.fields, fields);
                    assert_eq!(record.ip.ipv6, v6);
                }
            }
        }
    }

    #[test]
    fn udp_disconnect_retains_queued_records_and_releases_only_automatic_ports() {
        let fabric = Fabric::new().unwrap();
        let net = crate::Network::virtual_network(&fabric, 2, NetworkMode::Full).unwrap();
        for (family, addr, level, orig) in
            [(2, "127.0.0.1:34117", 0, 20), (10, "[::1]:34117", 41, 74)]
        {
            let server = net.socket(family, 2, 0).unwrap();
            let address: SocketAddr = addr.parse().unwrap();
            server.bind(address).unwrap();
            let client = net.socket(family, 2, 0).unwrap();
            client.connect(address).unwrap();
            client.set_option(level, orig, 1).unwrap();
            let previous = client.local_addr().unwrap();
            server.send(b"queued", 0, Some(previous)).unwrap();

            client.connect_bytes(&[0, 0]).unwrap();
            assert_eq!(client.peer_addr(), Err(NetError(107)));
            assert_eq!(client.local_addr().unwrap().port(), 0);
            assert_eq!(client.readable_bytes().unwrap(), Some(6));
            let replacement = net.socket(family, 2, 0).unwrap();
            replacement.bind(previous).unwrap();
            server.send(b"new owner", 0, Some(previous)).unwrap();
            assert_eq!(
                replacement.recv(32, MSG_DONTWAIT).unwrap().data,
                b"new owner"
            );

            client.connect(address).unwrap();
            let current = client.local_addr().unwrap();
            assert_ne!(previous.port(), current.port());
            server.send(b"new", 0, Some(current)).unwrap();
            for (bytes, dst) in [
                (b"queued".as_slice(), previous),
                (b"new".as_slice(), current),
            ] {
                for flag in [MSG_PEEK, 0] {
                    let packet = client.recv(32, flag | MSG_DONTWAIT).unwrap();
                    assert_eq!(packet.data, bytes);
                    assert_eq!(packet.ip.original_destination, Some(dst));
                }
            }
            let bound = net.socket(family, 2, 0).unwrap();
            let mut specific = address;
            specific.set_port(0);
            bound.bind(specific).unwrap();
            bound.connect(address).unwrap();
            bound.connect_bytes(&[0, 0]).unwrap();
            assert_eq!(bound.local_addr().unwrap(), specific);
            bound.connect(address).unwrap();
            assert_eq!(bound.local_addr().unwrap().ip(), specific.ip());
        }
    }

    #[test]
    fn udp_timestamp_stays_with_the_packet_across_peeks_and_option_changes() {
        let fabric = Fabric::new().unwrap();
        let net = crate::Network::virtual_network(&fabric, 2, NetworkMode::Full).unwrap();
        let socket = net.socket(2, 2, 0).unwrap();
        let address = "127.0.0.1:34114".parse().unwrap();
        socket.bind(address).unwrap();
        socket.connect(address).unwrap();
        assert_eq!(socket.last_packet_ns(), Err(NetError(2)));
        socket.send(b"first", 0, None).unwrap();
        assert!(socket.recv(8, 0).unwrap().ip.timestamp.is_none());
        let first = socket.last_packet_ns().unwrap();
        assert_ne!(first, 0);
        socket.send(b"second", 0, None).unwrap();
        let mut previous = None;
        for (kind, flags) in [(35, MSG_PEEK), (63, MSG_PEEK), (64, 0)] {
            socket.set_option(1, kind, 1).unwrap();
            let (returned_kind, ns) = socket.recv(8, flags).unwrap().ip.timestamp.unwrap();
            assert_eq!(returned_kind, kind);
            assert_ne!(ns, 0);
            assert_eq!(previous.replace(ns).unwrap_or(ns), ns);
            assert_eq!(socket.last_packet_ns(), Ok(first));
        }
    }

    #[test]
    fn udp_counters_follow_the_receiving_namespace_and_ignore_peeks() {
        let fabric = Fabric::new().unwrap();
        let clients = fabric.environment(2, NetworkMode::Full).unwrap();
        let servers = fabric.environment(3, NetworkMode::Full).unwrap();
        let tx = clients.socket(2, 2, 0).unwrap();
        let rx = servers.socket(2, 2, 0).unwrap();
        let endpoint = "10.0.0.3:34112".parse().unwrap();
        rx.bind(endpoint).unwrap();
        tx.send(b"sample", 0, Some(endpoint)).unwrap();
        assert_eq!(rx.recv(1, MSG_PEEK).unwrap().data, b"s");
        let sent = clients.transport_counters().unwrap().0;
        let pending = servers.transport_counters().unwrap().0;
        assert_eq!((sent.udp_out, sent.udp_in), (1, 0));
        assert_eq!((pending.udp_out, pending.udp_in), (0, 0));
        assert_eq!(rx.recv(1, 0).unwrap().data, b"s");
        assert_eq!(servers.transport_counters().unwrap().0.udp_in, 1);
        drop(rx);
        tx.send(b"dropped", 0, Some(endpoint)).unwrap();
        fabric.tick();
        assert_eq!(servers.transport_counters().unwrap().0.udp_no_ports, 1);
        assert_eq!(clients.transport_counters().unwrap().0.udp_no_ports, 0);
    }

    #[test]
    fn tcp_policy_is_per_namespace_and_ecn_survives_live_policy_changes() {
        use crate::IpSysctl::*;
        let fabric = Fabric::new().unwrap();
        let net = crate::Network::virtual_network(&fabric, 2, NetworkMode::Full).unwrap();
        let other = crate::Network::virtual_network(&fabric, 3, NetworkMode::Full).unwrap();
        let addr = "127.0.0.1:34114".parse().unwrap();
        net.set_ip_sysctl(TcpEcn, 0).unwrap();
        let listener = net.socket(2, 1, 0).unwrap();
        listener.bind(addr).unwrap();
        listener.listen(1).unwrap();
        // The passive slot was allocated before the change.
        net.set_ip_sysctl(TcpEcn, 1).unwrap();
        net.set_ip_sysctl(TcpMtuProbing, 2).unwrap();
        assert_eq!(other.ip_sysctl(TcpEcn), 2);
        assert_eq!(other.ip_sysctl(TcpMtuProbing), 1);
        let client = net.socket(2, 1, 0).unwrap();
        assert_eq!(client.connect(addr), Err(NetError(115)));
        assert!((0..100).any(|_| client.connect_complete().unwrap()));
        let (peer, _) = listener.accept().unwrap();
        net.set_ip_sysctl(TcpEcn, 0).unwrap();
        net.set_ip_sysctl(TcpRecovery, 6).unwrap();
        for end in [&client, &peer] {
            let info = end.tcp_info().unwrap();
            assert_eq!(info[5] & 8, 8);
            assert_eq!(u32::from_le_bytes(info[60..64].try_into().unwrap()), 1200);
            let crate::SocketBackend::Virtual(inner) = &end.backend else {
                panic!()
            };
            let guard = fabric.0.borrow();
            let h = inner.state.borrow().handles[0];
            let t = guard.nodes[&inner.network.0.key]
                .sockets
                .get::<tcp::Socket>(h);
            assert_eq!(
                t.rack_options(),
                tcp::RackOptions {
                    static_window: true,
                    time_only: true
                }
            );
        }
        assert_eq!(other.ip_sysctl(TcpRecovery), 1);
        let later = net.socket(2, 1, 0).unwrap();
        assert_eq!(later.connect(addr), Err(NetError(115)));
        assert!((0..100).any(|_| later.connect_complete().unwrap()));
        assert_eq!(later.tcp_info().unwrap()[5] & 8, 0);
    }

    #[test]
    fn pacing_and_explicit_tcp_limits_follow_accept_and_live_updates() {
        let fabric = Fabric::new().unwrap();
        let net = crate::Network::virtual_network(&fabric, 2, NetworkMode::Full).unwrap();
        let listener = net.socket(2, 1, 0).unwrap();
        let rate = 1u64 << 37;
        listener
            .set_option_bytes(1, 47, &rate.to_le_bytes())
            .unwrap();
        assert_eq!(listener.max_pacing_rate(), Ok(rate));
        assert_eq!(listener.get_option(1, 47), Ok(-1));
        listener.set_option(1, 8, 32768).unwrap();
        let addr = "127.0.0.1:34115".parse().unwrap();
        listener.bind(addr).unwrap();
        listener.listen(2).unwrap();
        let client = net.socket(2, 1, 0).unwrap();
        assert_eq!(client.connect(addr), Err(NetError(115)));
        assert!((0..100).any(|_| client.connect_complete().unwrap()));
        let (peer, _) = listener.accept().unwrap();
        assert_eq!(peer.max_pacing_rate(), Ok(rate));
        assert_eq!(client.max_pacing_rate(), Ok(u64::MAX));
        peer.set_option(1, 47, 123456).unwrap();
        assert_eq!(peer.max_pacing_rate(), Ok(123456));
        assert_eq!(listener.max_pacing_rate(), Ok(rate));
        let inspect = || {
            let crate::SocketBackend::Virtual(inner) = &peer.backend else {
                panic!()
            };
            let guard = fabric.0.borrow();
            let h = inner.state.borrow().handles[0];
            let t = guard.nodes[&inner.network.0.key]
                .sockets
                .get::<tcp::Socket>(h);
            t.pacing_rate()
        };
        assert_eq!(inspect(), Some(123456));
        peer.set_option(1, 47, -1).unwrap();
        assert_eq!(inspect(), None);
        assert_eq!(client.send(&vec![10; BUFFER], 0, None), Ok(BUFFER));
        assert_eq!(peer.recv(BUFFER, 0).unwrap().data, vec![10; BUFFER]);
        assert_eq!(peer.get_option(1, 8), Ok(BUFFER as i32));
        assert!(client.get_option(1, 7).unwrap() > BUFFER as i32);
        client.set_option(1, 7, 32768).unwrap();
        assert_eq!(client.get_option(1, 7), Ok(BUFFER as i32));
    }

    #[test]
    fn sack_negotiation_survives_later_namespace_changes() {
        for (active, passive) in [(false, false), (false, true), (true, false), (true, true)] {
            let fabric = Fabric::new().unwrap();
            let clients = fabric.environment(2, NetworkMode::Full).unwrap();
            let servers = fabric.environment(3, NetworkMode::Full).unwrap();
            let listener = servers.socket(2, 1, 0).unwrap();
            let address = "10.0.0.3:34012".parse().unwrap();
            listener.bind(address).unwrap();
            listener.listen(1).unwrap();
            clients.set_tcp_sack(active).unwrap();
            servers.set_tcp_sack(passive).unwrap();
            let client = clients.socket(2, 1, 0).unwrap();
            assert_eq!(client.connect(address), Err(NetError(115)));
            assert!((0..100).any(|_| client.connect_complete().unwrap()));
            let (accepted, _) = listener.accept().unwrap();
            clients.set_tcp_sack(!active).unwrap();
            servers.set_tcp_sack(!passive).unwrap();
            for end in [&client, &accepted] {
                assert_eq!(end.tcp_info().unwrap()[5] & 2 != 0, active && passive);
            }
        }
    }

    #[test]
    fn shared_udp_binding_delivers_once_and_prefers_the_connected_peer() {
        let fabric = Fabric::new().unwrap();
        let clients = fabric.environment(2, NetworkMode::Full).unwrap();
        let servers = fabric.environment(3, NetworkMode::Full).unwrap();
        let destination = "10.0.0.3:41012".parse().unwrap();
        let source = "10.0.0.2:41011".parse().unwrap();
        let sender = clients.socket(2, 2, 0).unwrap();
        sender.bind(source).unwrap();
        let first = servers.socket(2, 2, 0).unwrap();
        let last = servers.socket(2, 2, 0).unwrap();
        for sock in [&first, &last] {
            sock.set_option(1, 2, 1).unwrap();
            sock.bind(destination).unwrap();
        }
        assert_eq!(sender.send(b"a", 0, Some(destination)), Ok(1));
        assert_eq!(last.recv(1, 0).unwrap().data, b"a");
        assert!(matches!(first.recv(1, 0), Err(NetError(11))));
        first.connect(source).unwrap();
        assert_eq!(sender.send(b"b", 0, Some(destination)), Ok(1));
        assert_eq!(first.recv(1, 0).unwrap().data, b"b");
        let other = clients.socket(2, 2, 0).unwrap();
        assert_eq!(other.send(b"c", 0, Some(destination)), Ok(1));
        assert_eq!(last.recv(1, 0).unwrap().data, b"c");
        drop(last);
        assert_eq!(sender.send(b"d", 0, Some(destination)), Ok(1));
        assert_eq!(first.recv(1, 0).unwrap().data, b"d");
    }

    #[test]
    fn failed_neighbor_probe_matches_only_the_original_syn() {
        for (local, remote) in [
            ("10.0.0.2:41002", "10.0.0.3:0"),
            ("[fd00::2]:41002", "[fd00::3]:0"),
        ] {
            let fabric = Fabric::new().unwrap();
            let network = fabric.environment(2, NetworkMode::Full).unwrap();
            let mut inner = fabric.0.borrow_mut();
            let now = inner.now();
            let node = inner.nodes.get_mut(&network.0.key).unwrap();
            let (local, remote) = (local.parse().unwrap(), remote.parse().unwrap());
            let mut socket = tcp::Socket::new(1024, 1024);
            socket.connect(node.iface.context(), remote, local).unwrap();
            let handle = node.sockets.add(socket);
            node.iface.poll(now, &mut node.port, &mut node.sockets);
            let syn = node
                .port
                .tx
                .iter()
                .find_map(|packet::Outgoing { bytes: p, .. }| {
                    let h = packet::header(p)?;
                    if h.protocol != 6 {
                        return None;
                    }
                    let tcp =
                        trames_tcpip_core::wire::transport::Tcp::parse(&p[h.offset..]).ok()?;
                    tcp.has(trames_tcpip_core::wire::transport::SYN)
                        .then_some(tcp.seq)
                })
                .unwrap();
            let tcp = node.sockets.get_mut::<tcp::Socket>(handle);
            let cx = node.iface.context();
            assert!(!tcp.fail_unresolved_syn(cx, local, remote, syn.wrapping_add(1)));
            assert!(!tcp.fail_unresolved_syn(cx, remote, local, syn));
            assert_eq!(tcp.state(), tcp::State::SynSent);
            assert!(tcp.fail_unresolved_syn(cx, local, remote, syn));
            assert_eq!(tcp.take_failure(), Some(tcp::Failure::HostUnreachable));
            assert!(!tcp.fail_unresolved_syn(cx, local, remote, syn));
        }
    }

    #[test]
    fn tcp_mixed_bind_bucket_tracks_owner_listener_and_last_close() {
        for (family, local) in [(2, "127.0.0.1:42017"), (10, "[::1]:42017")] {
            let fabric = Fabric::new().unwrap();
            let net = fabric.environment(2, NetworkMode::Full).unwrap();
            let address = local.parse().unwrap();
            let socket = |uid, addr, port| {
                let s = net.socket(family, 1, 0).unwrap();
                s.set_owner_uid(uid);
                s.set_option(1, 2, addr).unwrap();
                s.set_option(1, 15, port).unwrap();
                s
            };
            let first = socket(1000, 1, 0);
            first.bind(address).unwrap();
            let mixed = socket(1000, 1, 1);
            mixed.bind(address).unwrap();
            drop(mixed);
            let outsider = socket(1001, 0, 1);
            assert_eq!(outsider.bind(address), Err(NetError(98)));
            let same = socket(1000, 0, 1);
            same.bind(address).unwrap();
            first.listen(1).unwrap();
            assert_eq!(same.listen(1), Err(NetError(98)));
            assert_eq!(socket(1000, 0, 1).bind(address), Err(NetError(98)));
            drop(first);
            drop(same);
            outsider.bind(address).unwrap();
            assert_eq!(socket(1000, 0, 1).bind(address), Err(NetError(98)));
        }
    }

    #[test]
    fn reuseport_enforces_guest_owner_and_keeps_each_flow_on_one_receiver() {
        struct Reader;
        impl trames_shared::IoWake for Reader {
            fn wake_io(&self, _: &Arc<trames_shared::IoSignal>) {}
        }
        let target: Arc<dyn trames_shared::IoWake> = Arc::new(Reader);
        let waiter = Arc::downgrade(&target);
        for (family, target) in [(2, "10.0.0.3:41017"), (10, "[fd00::3]:41017")] {
            let fabric = Fabric::new().unwrap();
            let clients = fabric.environment(2, NetworkMode::Full).unwrap();
            let servers = fabric.environment(3, NetworkMode::Full).unwrap();
            let destination = target.parse().unwrap();
            let mut group = Vec::new();
            let mut readers = Vec::new();
            for idx in 0..3 {
                let socket = servers.socket(family, 2, 0).unwrap();
                socket.set_owner_uid(1000);
                socket.set_option(1, 15, 1).unwrap();
                let signal = trames_shared::IoSignal::new(idx, waiter.clone());
                let subscription = if idx == 0 {
                    let sub = socket.subscribe_udp_readable(&signal).unwrap();
                    socket.bind(destination).unwrap();
                    sub
                } else {
                    socket.bind(destination).unwrap();
                    socket.subscribe_udp_readable(&signal).unwrap()
                };
                group.push(socket);
                readers.push((signal, subscription));
            }
            let outsider = servers.socket(family, 2, 0).unwrap();
            outsider.set_owner_uid(1001);
            outsider.set_option(1, 15, 1).unwrap();
            assert_eq!(outsider.bind(destination), Err(NetError(98)));
            let mut hits = [0; 3];
            for _ in 0..64 {
                let sender = clients.socket(family, 2, 0).unwrap();
                for data in [b"a", b"b"] {
                    sender.send(data, 0, Some(destination)).unwrap();
                }
                let mut owners = 0;
                for (idx, receiver) in group.iter().enumerate() {
                    match receiver.recv(1, 0) {
                        Ok(packet) => {
                            assert!(readers[idx].0.ready());
                            readers[idx].0.reset();
                            assert_eq!(packet.data, b"a");
                            assert_eq!(receiver.recv(1, 0).unwrap().data, b"b");
                            hits[idx] += 1;
                            owners += 1;
                        }
                        Err(NetError(11)) => assert!(!readers[idx].0.ready()),
                        Err(err) => panic!("{err:?}"),
                    }
                }
                assert_eq!(owners, 1);
            }
            assert!(hits.iter().all(|n| *n > 0), "{hits:?}");
            assert_eq!(group[0].shutdown(0), Err(NetError(107)));
            assert!(readers[0].0.ready());
        }
    }

    #[test]
    fn ping_identifiers_ignore_udp_range_wrap_and_retire_the_original_binding() {
        let fabric = Fabric::new().unwrap();
        let net = fabric.environment(2, NetworkMode::Full).unwrap();
        net.ports().set_range(65534, 65535).unwrap();
        net.0.ephemeral_port.set(65535);
        let first = net.socket(2, 2, 1).unwrap();
        first.ensure_bound().unwrap();
        assert_eq!(first.local_addr().unwrap().port(), 65535);
        let second = net.socket(2, 2, 1).unwrap();
        second.ensure_bound().unwrap();
        assert_eq!(second.local_addr().unwrap().port(), 1);
        net.0.ephemeral_port.set(1);
        let third = net.socket(2, 2, 1).unwrap();
        third.ensure_bound().unwrap();
        assert_eq!(third.local_addr().unwrap().port(), 2);
        let replacement = net.socket(2, 2, 1).unwrap();
        assert_eq!(
            replacement.bind("0.0.0.0:1".parse().unwrap()),
            Err(NetError(98))
        );
        drop(second);
        replacement.bind("0.0.0.0:1".parse().unwrap()).unwrap();
        let v6 = net.socket(10, 2, 58).unwrap();
        v6.bind("[::]:1".parse().unwrap()).unwrap();
        drop((first, third, replacement, v6));
        assert!(fabric.0.borrow().nodes[&net.0.key]
            .icmp_identifiers
            .is_empty());
        let sockets: Vec<_> = (0..1025).map(|_| net.socket(2, 2, 1).unwrap()).collect();
        assert_eq!(sockets.len(), 1025);
    }

    #[test]
    fn concurrent_port_sysctls_cannot_commit_an_overlapping_range() {
        let fabric = Fabric::new().unwrap();
        let ns = crate::Network::virtual_network(&fabric, 2, NetworkMode::Full).unwrap();
        let start = std::sync::Barrier::new(2);
        std::thread::scope(|threads| {
            let other = threads.spawn(|| {
                start.wait();
                ns.set_unprivileged_port(30000)
            });
            start.wait();
            let range = ns.set_local_port_range(20000, 20000);
            let floor = other.join().unwrap();
            assert!(matches!(
                (range, floor),
                (Ok(()), Err(NetError(22))) | (Err(NetError(22)), Ok(()))
            ));
            assert!(ns.unprivileged_port() <= ns.local_port_range()[0]);
        });
        ns.set_unprivileged_port(0).unwrap();
        ns.set_local_port_range(32767, 32767).unwrap();
        let s = ns.socket(2, 2, 0).unwrap();
        s.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        assert_eq!(s.local_addr().unwrap().port(), 32767);
    }
    #[test]
    fn ephemeral_range_and_privileged_floor_are_namespace_local() {
        let fabric = Fabric::new().unwrap();
        let first = crate::Network::virtual_network(&fabric, 2, NetworkMode::Full).unwrap();
        let second = crate::Network::virtual_network(&fabric, 3, NetworkMode::Full).unwrap();
        first.set_local_port_range(65534, 65535).unwrap();
        assert_eq!(first.local_port_range(), [65534, 65535]);
        assert_eq!(second.local_port_range(), [32768, 60999]);
        assert_eq!(first.set_unprivileged_port(65535), Err(NetError(22)));
        first.set_unprivileged_port(65534).unwrap();
        assert_eq!(first.set_local_port_range(65533, 65535), Err(NetError(22)));
        assert_eq!(first.local_port_range(), [65534, 65535]);
    }

    fn tcp_io_waiter() -> (Arc<dyn trames_shared::IoWake>, Arc<trames_shared::IoSignal>) {
        struct Reader;
        impl trames_shared::IoWake for Reader {
            fn wake_io(&self, _: &Arc<trames_shared::IoSignal>) {}
        }
        let target: Arc<dyn trames_shared::IoWake> = Arc::new(Reader);
        let signal = trames_shared::IoSignal::new(1, Arc::downgrade(&target));
        (target, signal)
    }

    #[test]
    fn pending_open_is_removed_on_close_without_polling_idle_nodes() {
        let fabric = Fabric::new().unwrap();
        let net = fabric.environment(2, NetworkMode::Full).unwrap();
        let other = fabric.environment(3, NetworkMode::Full).unwrap();
        let idle = || fabric.0.borrow().nodes[&other.0.key].polls;
        let counts = || {
            let f = fabric.0.borrow();
            let node = &f.nodes[&net.0.key];
            (node.registry.len(), node.opening.len(), node.raw.len())
        };
        fabric.set_link_faults(1, 0);
        fabric.tick();
        let client = net.socket(2, 1, 0).unwrap();
        let observer = client.meta.clone();
        let start = idle();
        assert_eq!(
            client.connect("127.0.0.1:34038".parse().unwrap()),
            Err(NetError(115))
        );
        assert_eq!(counts(), (1, 1, 0));
        assert_eq!(idle(), start);
        drop(client);
        assert_eq!(counts(), (0, 0, 0));
        drop(observer);
        fabric.tick();
        assert_eq!(counts(), (0, 0, 0));
    }
    #[test]
    fn active_open_notifies_on_establishment_refusal_and_shutdown() {
        let fabric = Fabric::new().unwrap();
        let net = fabric.environment(2, NetworkMode::Full).unwrap();
        let listener = net.socket(2, 1, 0).unwrap();
        let address = "127.0.0.1:34038".parse().unwrap();
        listener.bind(address).unwrap();
        listener.listen(2).unwrap();
        let closed = "127.0.0.1:34039".parse().unwrap();
        for (peer, result) in [
            (address, Ok(true)),
            (closed, Err(NetError(111))),
            (address, Err(NetError(104))),
        ] {
            let client = net.socket(2, 1, 0).unwrap();
            fabric.set_link_faults(1, 0);
            assert_eq!(client.connect(peer), Err(NetError(115)));
            assert_eq!(client.connect_complete(), Ok(false));
            assert_eq!(fabric.0.borrow().nodes[&net.0.key].opening.len(), 1);
            let (_target, signal) = tcp_io_waiter();
            let _subscription = client.subscribe_tcp_ready(&signal).unwrap();
            assert!(!signal.ready());
            fabric.set_link_faults(0, 0);
            if result == Err(NetError(104)) {
                client.shutdown(2).unwrap();
            } else {
                // Let the transport retransmit the lost SYN without polling the caller.
                fabric.0.borrow_mut().started -= Duration::from_secs(2);
                fabric.tick();
            }
            assert!(signal.ready());
            assert!(fabric.0.borrow().nodes[&net.0.key].opening.is_empty());
            assert_eq!(client.resume_connect(), result);
            assert!(client.state.borrow().open_ready.is_none());
        }
    }
    #[test]
    fn growing_listener_retains_reset_child_until_accepted() {
        let fabric = Fabric::new().unwrap();
        let net = fabric.environment(2, NetworkMode::Full).unwrap();
        let listener = net.socket(2, 1, 0).unwrap();
        let addr = "127.0.0.1:34037".parse().unwrap();
        listener.bind(addr).unwrap();
        listener.listen(512).unwrap();
        assert_eq!(listener.state.borrow().handles.len(), 1);
        let connect = || {
            let client = net.socket(2, 1, 0).unwrap();
            assert_eq!(client.connect(addr), Err(NetError(115)));
            assert_eq!(client.resume_connect(), Ok(true));
            client
        };
        let mut clients = (0..12).map(|_| connect()).collect::<Vec<_>>();
        assert_eq!(listener.state.borrow().handles.len(), clients.len() + 1);
        let reset = clients.pop().unwrap();
        let reset_peer = reset.local_addr().unwrap();
        reset
            .set_option_bytes(1, 13, &crate::linger_bytes(Some(Duration::ZERO)))
            .unwrap();
        drop(reset);
        clients.push(connect());
        // One reset child, all live children, and one spare listening slot.
        assert_eq!(listener.state.borrow().handles.len(), clients.len() + 2);
        let mut errors = Vec::new();
        for _ in 0..=clients.len() {
            let (child, peer) = listener.accept().unwrap();
            if child.get_option(1, 4).unwrap() == 104 {
                assert_eq!(child.get_option(1, 4), Ok(0));
                assert_eq!(child.peer_addr(), Err(NetError(107)));
                errors.push(peer);
            } else {
                assert_eq!(child.peer_addr(), Ok(peer));
            }
        }
        assert_eq!(errors, [reset_peer]);
        assert_eq!(listener.state.borrow().handles.len(), 1);
    }

    #[test]
    fn aborting_the_last_owner_wakes_a_peer_without_a_readiness_probe() {
        let (owner, peer) = tcp_io_waiter();
        let fabric = Fabric::new().unwrap();
        let net = crate::Network::virtual_network(&fabric, 2, NetworkMode::Full).unwrap();
        let listener = net.socket(2, 1, 0).unwrap();
        let addr = "127.0.0.1:34034".parse().unwrap();
        listener.bind(addr).unwrap();
        listener.listen(1).unwrap();
        let client = net.socket(2, 1, 0).unwrap();
        assert_eq!(client.connect(addr), Err(NetError(115)));
        let (server, _) = listener.accept().unwrap();
        client.send(b"unread", 0, None).unwrap();
        let mut driver = trames_shared::ProtocolEntry::new(net.protocol(), Arc::downgrade(&owner));
        let advance = |driver: &mut trames_shared::ProtocolEntry| {
            driver
                .progress(&|| panic!("unexpected native input"))
                .unwrap();
        };
        advance(&mut driver);
        let _wait = client.subscribe_io_ready(&peer, true).unwrap();
        assert!(!driver.signal().ready());
        drop(server);
        assert!(peer.ready());
        assert_eq!(client.recv(1, 0).err(), Some(NetError(104)));
    }

    #[test]
    fn observed_tcp_reader_wakes_for_data_and_peer_shutdown() {
        let (_target, signal) = tcp_io_waiter();
        let fabric = Fabric::new().unwrap();
        let net = fabric.environment(2, NetworkMode::Full).unwrap();
        let listener = net.socket(2, 1, 0).unwrap();
        let addr = "127.0.0.1:34033".parse().unwrap();
        listener.bind(addr).unwrap();
        listener.listen(1).unwrap();
        let client = net.socket(2, 1, 0).unwrap();
        assert_eq!(client.connect(addr), Err(NetError(115)));
        assert!(client.connect_complete().unwrap());
        let (peer, _) = listener.accept().unwrap();
        let _subscription = peer.subscribe_tcp_ready(&signal).unwrap();
        assert!(!signal.ready());
        client.send(b"x", 0, None).unwrap();
        assert!(signal.ready());
        client.set_option(6, 1, 1).unwrap();
        peer.set_option(1, 18, 6).unwrap();
        assert_eq!(peer.poll(1).unwrap(), 0);
        assert_eq!(peer.recv(4, MSG_PEEK | 0x100).unwrap().data, b"x");
        signal.reset();
        client.send(b"yz", 0, None).unwrap();
        assert!(!signal.ready());
        client.send(b"4", 0, None).unwrap();
        assert!(signal.ready());
        assert_eq!(peer.poll(1).unwrap(), 0);
        signal.reset();
        client.send(b"56", 0, None).unwrap();
        assert!(signal.ready());
        assert_eq!(peer.poll(1).unwrap(), 1);
        assert_eq!(peer.recv(6, 0).unwrap().data, b"xyz456");
        signal.reset();
        client.shutdown(1).unwrap();
        assert!(signal.ready());
        assert_eq!(peer.recv(1, 0).unwrap().length, 0);
    }

    #[test]
    fn forced_udp_buffers_grow_beyond_eager_storage_and_shrink_losslessly() {
        let fabric = Fabric::new().unwrap();
        let net = fabric.environment(2, NetworkMode::Full).unwrap();
        let rx = net.socket(2, 2, 0).unwrap();
        let tx = net.socket(2, 2, 0).unwrap();
        let addr = "127.0.0.1:34371".parse().unwrap();
        rx.set_option(1, 33, i32::MAX).unwrap();
        rx.bind(addr).unwrap();
        tx.set_option(1, 32, i32::MAX).unwrap();
        assert_eq!(tx.get_option(1, 7), Ok(i32::MAX - 1));
        let mut data = [0x51; 1024];
        for id in 0..384u32 {
            data[..4].copy_from_slice(&id.to_le_bytes());
            assert_eq!(tx.send(&data, 0, Some(addr)), Ok(data.len()));
        }
        rx.set_option(1, 8, 4096).unwrap();
        assert_eq!(rx.get_option(1, 8), Ok(8192));
        for id in 0..384u32 {
            data[..4].copy_from_slice(&id.to_le_bytes());
            assert_eq!(rx.recv(1024, 0).unwrap().data, data);
        }
    }

    #[test]
    fn forced_tcp_budgets_follow_the_listener_and_grow_with_live_data() {
        let fabric = Fabric::new().unwrap();
        let net = fabric.environment(2, NetworkMode::Full).unwrap();
        let listener = net.socket(2, 1, 0).unwrap();
        listener.set_option(1, 33, i32::MAX).unwrap();
        let addr = "127.0.0.1:34372".parse().unwrap();
        listener.bind(addr).unwrap();
        listener.listen(8).unwrap();
        let client = net.socket(2, 1, 0).unwrap();
        client.set_option(1, 32, i32::MAX).unwrap();
        assert_eq!(client.connect(addr), Err(NetError(115)));
        assert!(client.connect_complete().unwrap());
        let (peer, _) = listener.accept().unwrap();
        assert_eq!(peer.get_option(1, 8), Ok(i32::MAX - 1));
        assert_eq!(client.get_option(1, 7), Ok(i32::MAX - 1));
        let capacity = |socket: &Socket, receive| {
            let guard = fabric.0.borrow();
            let handle = socket.state.borrow().handles[0];
            let tcp = guard.nodes[&net.0.key].sockets.get::<tcp::Socket>(handle);
            if receive {
                tcp.recv_capacity()
            } else {
                tcp.send_capacity()
            }
        };
        assert_eq!(capacity(&peer, true), BUFFER);
        assert_eq!(capacity(&client, false), BUFFER);
        let data: Vec<u8> = (0..(2 * MAX_BUFFER)).map(|i| (i % 251) as u8).collect();
        assert_eq!(client.send(&data, 0, None), Ok(data.len()));
        let deadline = Instant::now() + Duration::from_secs(5);
        while peer.tcp_readable_bytes().unwrap() < data.len() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(capacity(&peer, true) >= data.len());
        assert_eq!(capacity(&client, false), data.len());
        peer.set_option(1, 33, -1).unwrap();
        assert_eq!(peer.get_option(1, 8), Ok(2304));
        assert_eq!(peer.recv(data.len(), 0).unwrap().data, data);
    }

    #[test]
    fn local_shutdown_wakes_a_parked_tcp_writer_with_a_full_peer_window() {
        for (family, address) in [(2, "127.0.0.1:34060"), (10, "[::1]:34060")] {
            let fabric = Fabric::new().unwrap();
            let net = fabric.environment(2, NetworkMode::Full).unwrap();
            let socket = net.socket(family, 1, 0).unwrap();
            let local = address.parse().unwrap();
            socket.bind(local).unwrap();
            assert_eq!(socket.connect(local), Err(NetError(115)));
            assert!(socket.connect_complete().unwrap());
            let data = vec![23; BUFFER];
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                match socket.send(&data, 0, None) {
                    Ok(n) => assert!(n > 0 && Instant::now() < deadline),
                    Err(NetError(11)) => break,
                    other => panic!("unexpected send result {other:?}"),
                }
            }
            let (_target, signal) = tcp_io_waiter();
            let _sub = socket.subscribe_tcp_ready(&signal).unwrap();
            assert!(!signal.ready());
            socket.shutdown(1).unwrap();
            assert!(signal.ready());
            assert_eq!(socket.send(b"x", 0, None), Err(NetError(32)));
        }
    }

    #[test]
    fn local_shutdown_wakes_a_parked_tcp_reader_without_peer_traffic() {
        let fabric = Fabric::new().unwrap();
        let net = fabric.environment(2, NetworkMode::Full).unwrap();
        let listener = net.socket(2, 1, 0).unwrap();
        let address = "127.0.0.1:34061".parse().unwrap();
        listener.bind(address).unwrap();
        listener.listen(1).unwrap();
        let client = net.socket(2, 1, 0).unwrap();
        assert_eq!(client.connect(address), Err(NetError(115)));
        assert!(client.connect_complete().unwrap());
        let (peer, _) = listener.accept().unwrap();
        assert!(matches!(peer.recv(1, 0), Err(NetError(11))));
        let (_target, signal) = tcp_io_waiter();
        let _sub = peer.subscribe_tcp_ready(&signal).unwrap();
        assert!(!signal.ready());
        peer.shutdown(0).unwrap();
        assert!(signal.ready());
        assert_eq!(peer.recv(1, 0).unwrap().length, 0);
        assert_eq!(peer.send(b"x", 0, None), Ok(1));
    }

    #[test]
    fn raising_the_send_budget_wakes_a_blocked_stream_writer() {
        let fabric = Fabric::new().unwrap();
        let net = fabric.environment(2, NetworkMode::Full).unwrap();
        let listener = net.socket(2, 1, 0).unwrap();
        let addr = "127.0.0.1:34373".parse().unwrap();
        listener.bind(addr).unwrap();
        listener.listen(1).unwrap();
        let client = net.socket(2, 1, 0).unwrap();
        assert_eq!(client.connect(addr), Err(NetError(115)));
        assert!(client.connect_complete().unwrap());
        let (_peer, _) = listener.accept().unwrap();
        let data = vec![23; BUFFER];
        let deadline = Instant::now() + Duration::from_secs(5);
        while client.send(&data, 0, None).is_ok() {
            assert!(Instant::now() < deadline);
        }
        let (_target, signal) = tcp_io_waiter();
        let _sub = client.subscribe_tcp_ready(&signal).unwrap();
        assert!(!signal.ready());
        client.set_option(1, 32, 2 * MAX_BUFFER as i32).unwrap();
        assert!(signal.ready());
        assert_eq!(client.send(&data, 0, None), Ok(BUFFER));
    }

    #[test]
    fn draining_full_tcp_receive_window_releases_already_queued_sender_data() {
        let fabric = Fabric::new().unwrap();
        let net = fabric.environment(2, NetworkMode::Full).unwrap();
        let listener = net.socket(2, 1, 0).unwrap();
        let addr = "127.0.0.1:34032".parse().unwrap();
        listener.bind(addr).unwrap();
        listener.listen(1).unwrap();
        let client = net.socket(2, 1, 0).unwrap();
        assert_eq!(client.connect(addr), Err(NetError(115)));
        assert!(client.connect_complete().unwrap());
        let (peer, _) = listener.accept().unwrap();
        client.set_option(6, 1, 1).unwrap();
        assert_eq!(client.send(&vec![0x25; BUFFER], 0, None), Ok(BUFFER));
        let end = Instant::now() + Duration::from_secs(3);
        while peer.tcp_readable_bytes().unwrap() < BUFFER {
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(client.send(b"tail", 0, None), Ok(4));
        assert_eq!(peer.recv(BUFFER, MSG_TRUNC).unwrap().length, BUFFER);
        // Inspect the queue before another guest send/receive or fabric tick.
        let handle = peer.state.borrow().handles[0];
        let inner = fabric.0.borrow();
        let socket = inner.nodes[&net.0.key].sockets.get::<tcp::Socket>(handle);
        assert_eq!(socket.recv_queue(), 4);

        drop(inner);
        let payload = vec![0x42; BUFFER];
        while peer.tcp_readable_bytes().unwrap() < BUFFER {
            let _ = client.send(&payload, 0, None);
            assert!(Instant::now() < end);
        }
        loop {
            match client.send(&payload, 0, None) {
                Ok(_) => assert!(Instant::now() < end),
                Err(NetError(11)) => break,
                other => panic!("unexpected send result {other:?}"),
            }
        }
        let (_target, signal) = tcp_io_waiter();
        let _subscription = client.subscribe_tcp_ready(&signal).unwrap();
        assert!(!signal.ready());
        assert_eq!(peer.recv(BUFFER, MSG_TRUNC).unwrap().length, BUFFER);
        while !signal.ready() {
            fabric.tick();
            assert!(Instant::now() < end);
            std::thread::yield_now();
        }
        assert_eq!(client.send(b"x", 0, None), Ok(1));
    }

    #[test]
    fn tcp_urgent_byte_survives_wire_and_preserves_read_boundaries() {
        for addr in ["127.0.0.1:34285", "[::1]:34285"] {
            for inline in [false, true] {
                let fabric = Fabric::new().unwrap();
                let net = fabric.environment(2, NetworkMode::Full).unwrap();
                let addr: SocketAddr = addr.parse().unwrap();
                let family = if addr.is_ipv4() { 2 } else { 10 };
                let listener = net.socket(family, 1, 0).unwrap();
                listener.set_option(1, 10, i32::from(inline)).unwrap();
                listener.bind(addr).unwrap();
                listener.listen(1).unwrap();
                let client = net.socket(family, 1, 0).unwrap();
                assert_eq!(client.connect(addr), Err(NetError(115)));
                let (peer, _) = listener.accept().unwrap();
                assert_eq!(peer.get_option(1, 10), Ok(i32::from(inline)));
                client.set_option(6, 1, 1).unwrap();
                client.send(b"ab", MSG_OOB, None).unwrap();
                client.send(b"cd!", MSG_OOB, None).unwrap();
                client.send(b"tail", 0, None).unwrap();
                assert_eq!(peer.poll(2).unwrap(), 2);
                assert_eq!(peer.recv(64, MSG_PEEK).unwrap().data, b"abcd");
                assert_eq!(peer.tcp_readable_bytes(), Ok(4));
                assert_eq!(peer.recv(64, 0).unwrap().data, b"abcd");
                assert!(peer.at_mark().unwrap());
                if inline {
                    assert!(matches!(peer.recv(1, MSG_OOB), Err(NetError(22))));
                    assert_eq!(peer.recv(1, 0).unwrap().data, b"!");
                } else {
                    assert_eq!(peer.recv(1, MSG_OOB | MSG_PEEK).unwrap().data, b"!");
                    assert_eq!(peer.recv(1, MSG_OOB).unwrap().data, b"!");
                    assert_eq!(peer.poll(2).unwrap(), 0);
                    assert!(matches!(peer.recv(1, MSG_OOB), Err(NetError(22))));
                }
                assert_eq!(peer.recv(8, MSG_PEEK).unwrap().data, b"tail");
                assert_eq!(peer.recv(8, 0).unwrap().data, b"tail");
                assert!(!peer.at_mark().unwrap());
                assert_eq!(peer.poll(2).unwrap(), 0);
            }
        }
    }

    #[test]
    fn tcp_inq_includes_peer_fin_and_preserves_zero_length_and_peek_reads() {
        let fabric = Fabric::new().unwrap();
        let net = fabric.environment(2, NetworkMode::Full).unwrap();
        let listener = net.socket(2, 1, 0).unwrap();
        let addr = "127.0.0.1:34284".parse().unwrap();
        listener.set_option(6, 36, 1).unwrap();
        listener.bind(addr).unwrap();
        listener.listen(1).unwrap();
        let client = net.socket(2, 1, 0).unwrap();
        assert_eq!(client.connect(addr), Err(NetError(115)));
        let (peer, _) = listener.accept().unwrap();
        client.send(b"tail", 0, None).unwrap();
        client.shutdown(1).unwrap();
        fabric.tick();
        assert_eq!(peer.recv(0, 0).unwrap().ip.tcp_inq, Some(5));
        assert_eq!(peer.recv(2, MSG_PEEK).unwrap().ip.tcp_inq, Some(5));
        assert_eq!(peer.recv(4, 0).unwrap().ip.tcp_inq, Some(1));
        assert_eq!(peer.recv(1, 0).unwrap().ip.tcp_inq, Some(1));
    }

    #[test]
    fn inherited_delivery_deadline_wakes_and_reports_the_error_once() {
        let fabric = Fabric::new().unwrap();
        let net = fabric.environment(2, NetworkMode::Full).unwrap();
        let listener = net.socket(2, 1, 0).unwrap();
        let addr = "127.0.0.1:34037".parse().unwrap();
        listener.bind(addr).unwrap();
        listener.listen(1).unwrap();
        listener.set_option(6, 18, 200).unwrap();
        let client = net.socket(2, 1, 0).unwrap();
        assert_eq!(client.connect(addr), Err(NetError(115)));
        let (peer, _) = listener.accept().unwrap();
        assert_eq!(peer.get_option(6, 18), Ok(200));
        fabric.0.borrow_mut().started -= Duration::from_secs(2);
        assert_eq!(peer.get_option(1, 4), Ok(0));
        fabric.set_link_faults(1, 0);
        assert_eq!(peer.send(b"data", 0, None), Ok(4));
        let (_target, signal) = tcp_io_waiter();
        let _subscription = peer.subscribe_tcp_ready(&signal).unwrap();
        fabric.0.borrow_mut().started -= Duration::from_millis(201);
        fabric.tick();
        assert!(signal.ready());
        assert_ne!(peer.poll(1).unwrap() & 8, 0);
        assert_eq!(peer.get_option(1, 4), Ok(110));
        assert_eq!(peer.get_option(1, 4), Ok(0));
        assert_eq!(peer.poll(1).unwrap() & 8, 0);
    }

    #[test]
    fn bbr_is_opt_in_inherited_and_switchable_after_data() {
        for addr in ["127.0.0.1:35093", "[::1]:35093"] {
            let family = if addr.starts_with('[') { 10 } else { 2 };
            let address = addr.parse().unwrap();
            let fabric = Fabric::new().unwrap();
            let network = fabric.environment(2, NetworkMode::Full).unwrap();
            let listener = network.socket(family, 1, 0).unwrap();
            assert_eq!(&listener.congestion_name().unwrap()[..6], b"cubic\0");
            listener.set_option_bytes(6, 13, b"bbr\0").unwrap();
            listener.bind(address).unwrap();
            listener.listen(1).unwrap();
            let client = network.socket(family, 1, 0).unwrap();
            assert_eq!(client.connect(address), Err(NetError(115)));
            let (peer, _) = listener.accept().unwrap();
            assert_eq!(&peer.congestion_name().unwrap()[..4], b"bbr\0");
            assert_eq!(&client.congestion_name().unwrap()[..6], b"cubic\0");
            peer.set_option_bytes(1, 47, &1_000_000u64.to_le_bytes())
                .unwrap();
            let h = peer.state.borrow().handles[0];
            {
                let inner = fabric.0.borrow();
                let socket = inner.nodes[&network.0.key].sockets.get::<tcp::Socket>(h);
                assert!(socket.bbr_info().is_some());
                assert!(socket.pacing_rate().unwrap() <= 1_000_000);
            }
            assert_eq!(peer.send(b"first", 0, None), Ok(5));
            assert_eq!(client.recv(5, 0).unwrap().data, b"first");
            peer.set_option_bytes(6, 13, b"reno").unwrap();
            client.set_option_bytes(6, 13, b"bbr").unwrap();
            assert_eq!(&peer.congestion_name().unwrap()[..5], b"reno\0");
            assert_eq!(&listener.congestion_name().unwrap()[..4], b"bbr\0");
            assert_eq!(client.send(b"second", 0, None), Ok(6));
            assert_eq!(peer.recv(6, 0).unwrap().data, b"second");
            assert_eq!(peer.set_option_bytes(6, 13, b"bbr3"), Err(NetError(2)));
            let inner = fabric.0.borrow();
            assert!(inner.nodes[&network.0.key]
                .sockets
                .get::<tcp::Socket>(h)
                .bbr_info()
                .is_none());
        }
    }

    #[test]
    fn accepted_transport_inherits_congestion_and_expires_only_after_last_close() {
        for seconds in [-1, 17] {
            let fabric = Fabric::new().unwrap();
            let network = fabric.environment(2, NetworkMode::Full).unwrap();
            let listener = network.socket(2, 1, 0).unwrap();
            let address = "127.0.0.1:35012".parse().unwrap();
            listener.set_option_bytes(6, 13, b"reno").unwrap();
            listener.set_option(6, 8, seconds).unwrap();
            listener.bind(address).unwrap();
            listener.listen(1).unwrap();
            let client = network.socket(2, 1, 0).unwrap();
            assert_eq!(client.connect(address), Err(NetError(115)));
            for _ in 0..100 {
                if client.connect_complete().unwrap() {
                    break;
                }
            }
            let (peer, _) = listener.accept().unwrap();
            let handle = peer.state.borrow().handles[0];
            {
                let inner = fabric.0.borrow();
                let tcp = inner.nodes[&network.0.key]
                    .sockets
                    .get::<tcp::Socket>(handle);
                assert_eq!(tcp.congestion_control(), tcp::CongestionControl::Reno);
                assert_eq!(tcp.timeout(), None);
            }
            peer.set_option_bytes(6, 13, b"cubic").unwrap();
            assert_eq!(peer.get_option(6, 8), Ok(seconds));
            peer.shutdown(1).unwrap();
            fabric.tick();
            assert_eq!(peer.tcp_info().unwrap()[0], 5);
            assert_eq!(client.send(b"still open", 0, None), Ok(10));
            assert_eq!(peer.recv(10, 0).unwrap().data, b"still open");
            drop(peer);
            fabric.tick();
            if seconds > 0 {
                let mut inner = fabric.0.borrow_mut();
                let node = inner.nodes.get_mut(&network.0.key).unwrap();
                let orphan = node
                    .detached
                    .iter_mut()
                    .find(|e| e.handle == handle)
                    .unwrap();
                assert!(orphan.in_fin_wait2);
                assert!(
                    orphan.deadline.saturating_duration_since(Instant::now())
                        > Duration::from_secs(15)
                );
                orphan.deadline = Instant::now();
            }
            fabric.tick();
            assert!(fabric.0.borrow().nodes[&network.0.key].detached.is_empty());
            assert_ne!(client.poll(0x18).unwrap() & 0x18, 0);
        }
    }

    #[test]
    fn active_opens_share_only_distinct_tuples_and_recycle_quiet_loopback() {
        for (family, local) in [(2, "127.0.0.1"), (10, "::1")] {
            let fabric = Fabric::new().unwrap();
            let net = fabric.environment(2, NetworkMode::Full).unwrap();
            net.ports().set_range(38000, 38000).unwrap();
            let local: IpAddr = local.parse().unwrap();
            let listen = |port| {
                let socket = net.socket(family, 1, 0).unwrap();
                socket.bind(SocketAddr::new(local, port)).unwrap();
                socket.listen(2).unwrap();
                socket
            };
            let first = listen(34041);
            let second = listen(34042);
            let client = || net.socket(family, 1, 0).unwrap();
            let a = client();
            let b = client();
            let dst = first.local_addr().unwrap();
            assert_eq!(a.connect(dst), Err(NetError(115)));
            assert_eq!(b.connect(second.local_addr().unwrap()), Err(NetError(115)));
            assert_eq!(a.local_addr().unwrap(), b.local_addr().unwrap());
            let (a_peer, _) = first.accept().unwrap();
            let (b_peer, _) = second.accept().unwrap();
            assert_ne!(a.tcp_info().unwrap()[5] & 1, 0);
            let retry = client();
            assert_eq!(retry.connect(dst), Err(NetError(99)));
            assert_eq!(retry.local_addr().unwrap().port(), 0);
            let bind = client();
            assert_eq!(bind.bind(SocketAddr::new(local, 0)), Err(NetError(98)));

            a.shutdown(2).unwrap();
            a_peer.shutdown(2).unwrap();
            drop(a);
            drop(a_peer);
            fabric.tick();
            assert_eq!(retry.connect(dst), Err(NetError(99)));
            fabric.0.borrow_mut().started -= Duration::from_millis(1100);
            assert_eq!(retry.connect(dst), Err(NetError(115)));
            let (new_peer, _) = first.accept().unwrap();
            retry.send(b"new", 0, None).unwrap();
            b.send(b"other", 0, None).unwrap();
            assert_eq!(new_peer.recv(8, 0).unwrap().data, b"new");
            assert_eq!(b_peer.recv(8, 0).unwrap().data, b"other");
        }
    }

    #[test]
    fn closing_tcp_ports_remain_bound_until_protocol_retirement() {
        for (family, address, local) in [
            (2, "10.0.0.3:34002", "10.0.0.2:35000"),
            (10, "[fd00::3]:34002", "[fd00::2]:35000"),
        ] {
            let fabric = Fabric::new().unwrap();
            let clients = fabric.environment(2, NetworkMode::Full).unwrap();
            let servers = fabric.environment(3, NetworkMode::Full).unwrap();
            let listener = servers.socket(family, 1, 0).unwrap();
            listener.bind(address.parse().unwrap()).unwrap();
            listener.listen(1).unwrap();
            let client = clients.socket(family, 1, 0).unwrap();
            client.bind(local.parse().unwrap()).unwrap();
            assert_eq!(client.connect(address.parse().unwrap()), Err(NetError(115)));
            for _ in 0..100 {
                if client.connect_complete().unwrap() {
                    break;
                }
            }
            let (accepted, _) = listener.accept().unwrap();
            drop(client);
            drop(accepted);
            fabric.tick();
            let next = clients.socket(family, 1, 0).unwrap();
            assert_eq!(next.bind(local.parse().unwrap()), Err(NetError(98)));
            // Expiring the original protocol lease, rather than another FD's
            // close, makes this port available again. No wall-clock sleep.
            {
                let mut inner = fabric.0.borrow_mut();
                let node = inner.nodes.get_mut(&clients.0.key).unwrap();
                assert!(!node.detached.is_empty());
                for entry in &mut node.detached {
                    entry.deadline = Instant::now();
                }
            }
            fabric.tick();
            next.bind(local.parse().unwrap()).unwrap();
        }
    }

    #[test]
    fn packet_observers_never_own_socket_or_namespace_close_callbacks() {
        let fabric = Fabric::new().unwrap();
        let network = fabric.environment(2, NetworkMode::Outbound).unwrap();
        let original_handles = fabric.stats().stack_sockets;
        let socket = network.socket(2, 2, 0).unwrap();
        let socket_observer = socket.meta.clone();
        let namespace_observer = network.0.data.clone();
        socket.bind("10.0.0.2:34000".parse().unwrap()).unwrap();
        drop(socket);
        assert_eq!(fabric.stats().stack_sockets, original_handles);
        drop(network);
        assert_eq!(fabric.stats().environments, 0);
        // These are the last references. Neither destructor may reenter fabric.
        let _fabric = fabric.0.borrow_mut();
        drop(socket_observer);
        drop(namespace_observer);
    }
}

#[cfg(test)]
mod work_tests {
    use super::*;
    #[cfg(unix)]
    #[test]
    fn socket_wait_leaves_wire_readiness_to_the_live_driver() {
        use trames_shared::{IoSignal, IoWake, ProtocolEntry};
        struct Target;
        impl IoWake for Target {
            fn wake_io(&self, _: &Arc<IoSignal>) {}
        }
        let dir = std::env::temp_dir().join(format!("tn-owner-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        {
            let target: Arc<dyn IoWake> = Arc::new(Target);
            let fabric = Fabric::new().unwrap();
            fabric.attach(&dir, 2, false).unwrap();
            let net = crate::Network::virtual_network(&fabric, 2, NetworkMode::Full).unwrap();
            let rx = net.socket(2, 2, 0).unwrap();
            rx.bind("10.0.0.2:34567".parse().unwrap()).unwrap();
            let standalone = || {
                let (sources, delay) = rx.wait_interests();
                assert!(sources
                    .iter()
                    .any(|s| matches!(s, crate::WaitSource::Wire(_))));
                assert!(delay.is_some());
            };
            standalone();
            let driver = ProtocolEntry::new(net.protocol(), Arc::downgrade(&target));
            let (sources, delay) = rx.wait_interests();
            assert!(sources.is_empty() && delay.is_none());
            drop(driver);
            standalone();
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn polling_and_datagram_delivery_do_not_schedule_protocol_turns() {
        use trames_shared::{IoSignal, IoWake, ProtocolEntry};
        struct Target;
        impl IoWake for Target {
            fn wake_io(&self, _: &Arc<IoSignal>) {}
        }
        let target: Arc<dyn IoWake> = Arc::new(Target);
        let fabric = Fabric::new().unwrap();
        let net = crate::Network::virtual_network(&fabric, 2, NetworkMode::Full).unwrap();
        let tx = net.socket(2, 2, 0).unwrap();
        let rx = net.socket(2, 2, 0).unwrap();
        let addr = "127.0.0.1:34804".parse().unwrap();
        rx.bind(addr).unwrap();
        tx.bind("127.0.0.1:34805".parse().unwrap()).unwrap();
        let polls = || fabric.0.borrow().nodes.values().next().unwrap().polls;
        // With no driver a real poll must advance the protocol, but a
        // notification sampling the same socket cannot start another turn.
        for node in fabric.0.borrow_mut().nodes.values_mut() {
            node.dirty = true;
        }
        let before = polls();
        assert_eq!(rx.peek_poll(1).unwrap().0, 0);
        assert_eq!(polls(), before);
        assert_eq!(rx.poll_state(1).unwrap().0, 0);
        assert!(polls() > before);
        let mut driver = ProtocolEntry::new(net.protocol(), Arc::downgrade(&target));
        let progress = |driver: &mut ProtocolEntry| {
            driver
                .progress(&|| panic!("loopback needs no external descriptor"))
                .unwrap();
        };
        progress(&mut driver);
        let start = polls();
        let signal = IoSignal::new(1, Arc::downgrade(&target));
        let _wait = rx.subscribe_io_ready(&signal, true).unwrap();
        for _ in 0..32 {
            assert_eq!(rx.poll(1), Ok(0));
            assert_eq!(rx.poll_state(1).unwrap().0, 0);
            assert_eq!(rx.recv(1, 0).err(), Some(NetError(11)));
        }
        assert_eq!(polls(), start);
        assert!(!driver.signal().ready());
        tx.send(b"x", 0, Some(addr)).unwrap();
        assert!(signal.ready());
        let delivered = polls();
        assert!(delivered > start);
        assert_eq!(rx.poll_state(1).unwrap().0, 1);
        assert_eq!(rx.recv(1, 0).unwrap().data, b"x");
        assert_eq!(polls(), delivered);
        assert!(!driver.signal().ready(), "already delivered to the reader");

        // A lost SYN creates a real retransmission timer on the same node.
        let client = net.socket(2, 1, 0).unwrap();
        fabric.set_link_faults(1, 0);
        let before = polls();
        assert_eq!(client.connect(addr), Err(NetError(115)));
        assert_eq!(polls(), before, "open submitted without a nested handshake");
        assert!(driver.signal().ready());
        progress(&mut driver);
        assert!(driver.deadline().is_some());
        let attempts = polls();
        assert_eq!(client.connect_complete(), Ok(false));
        assert_eq!(client.poll_state(4).unwrap().0, 0);
        assert_eq!(polls(), attempts);
        assert!(!driver.signal().ready());
        let old_signal = driver.signal().clone();
        drop(driver);
        // A standalone user has no executor. It must still process pending I/O.
        fabric
            .0
            .borrow_mut()
            .nodes
            .values_mut()
            .next()
            .unwrap()
            .dirty = true;
        rx.poll(1).unwrap();
        assert!(polls() > attempts);
        assert!(!old_signal.ready());
    }
    #[test]
    fn udp_empty_hint_is_only_valid_until_a_delivery_error_or_shutdown() {
        let fabric = Fabric::new().unwrap();
        let a = fabric.environment(2, NetworkMode::Outbound).unwrap();
        let b = fabric.environment(3, NetworkMode::Outbound).unwrap();
        let rx = a.socket(2, 2, 0).unwrap();
        let tx = b.socket(2, 2, 0).unwrap();
        let addr = SocketAddr::new(v4(2).into(), 34802);
        rx.bind(addr).unwrap();
        let empty = || assert_eq!(rx.recv(16, MSG_DONTWAIT).err(), Some(NetError(11)));
        let current = || rx.empty_udp_at.get() == fabric.1.committed.get();
        empty();
        assert!(current());
        // A connection registration can hold the registry without changing
        // the last completed delivery. An empty reader need not queue on it.
        std::thread::scope(|scope| {
            let (done, ready) = std::sync::mpsc::channel();
            let held = fabric.0.borrow_registry();
            scope.spawn(move || {
                empty();
                done.send(()).unwrap();
            });
            let result = ready.recv_timeout(Duration::from_secs(2));
            drop(held);
            result.unwrap();
        });
        assert_eq!(tx.send(b"", 0, Some(addr)), Ok(0));
        assert!(!current());
        assert_eq!(rx.recv(16, MSG_DONTWAIT).unwrap().length, 0);
        empty();
        assert_eq!(rx.send(b"self", 0, Some(addr)), Ok(4));
        assert!(!current());
        assert_eq!(rx.recv(16, MSG_DONTWAIT).unwrap().data, b"self");
        rx.connect(SocketAddr::new(v4(3).into(), 34803)).unwrap();
        empty();
        assert_eq!(rx.send(b"closed port", 0, None), Ok(11));
        assert!(!current());
        assert_eq!(rx.recv(16, MSG_DONTWAIT).err(), Some(NetError(111)));
        empty();
        assert!(current());
        rx.shutdown(0).unwrap();
        assert!(!current());
        assert_eq!(rx.recv(16, 0).unwrap().length, 0);
    }

    #[test]
    fn empty_reads_and_buffered_udp_do_not_poll_unrelated_protocol_resources() {
        let fabric = Fabric::new().unwrap();
        let a = crate::Network::virtual_network(&fabric, 2, NetworkMode::Outbound).unwrap();
        let b = crate::Network::virtual_network(&fabric, 3, NetworkMode::Outbound).unwrap();
        let _other = crate::Network::virtual_network(&fabric, 4, NetworkMode::Outbound).unwrap();
        let tx = a.socket(2, 2, 0).unwrap();
        tx.bind("10.0.0.2:34801".parse().unwrap()).unwrap();
        let rx = b.socket(2, 2, 0).unwrap();
        rx.bind("10.0.0.3:34800".parse().unwrap()).unwrap();
        assert_eq!(rx.recv(100, 0).err(), Some(NetError(11)));
        let counts = || {
            fabric
                .0
                .borrow()
                .nodes
                .iter()
                .map(|(&k, n)| (k, n.polls))
                .collect::<Vec<_>>()
        };
        let idle = counts();
        for _ in 0..64 {
            assert_eq!(rx.recv(100, 0).err(), Some(NetError(11)));
        }
        assert_eq!(counts(), idle, "empty reader repolled an idle fabric");
        tx.send(b"ready", 0, Some("10.0.0.3:34800".parse().unwrap()))
            .unwrap();
        let queued = counts();
        assert_eq!(rx.recv(100, 0).unwrap().data, b"ready");
        assert_eq!(
            counts(),
            queued,
            "buffered UDP read advanced unrelated resources"
        );
        let other = fabric
            .0
            .borrow()
            .nodes
            .iter()
            .find(|(_, n)| n.id == 4)
            .map(|(&k, _)| k)
            .unwrap();
        assert_eq!(
            idle.iter().find(|v| v.0 == other),
            queued.iter().find(|v| v.0 == other)
        );
    }
}
