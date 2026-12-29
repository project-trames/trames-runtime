// SPDX-License-Identifier: GPL-3.0-or-later
//! Native network policy, lifecycle, DNS and accounting over nonblocking endpoints.
use crate::direct_dns;
use crate::shared_state::{Cell, State as SharedState};
#[cfg(unix)]
use nix::libc;
use trames_shared::prelude::*;
#[cfg(windows)]
mod host_windows;
#[cfg(windows)]
use host_windows::{libc, poll, HostErrno, PollFd, PollFlags, PollTimeout};
#[cfg(not(target_os = "none"))]
use trames_platform::fd::{AsFd, BorrowedFd};
mod control;
mod direct;
pub mod egress;
#[cfg(not(target_os = "none"))]
mod host_wait;
mod state;
#[cfg(target_os = "none")]
pub(crate) use egress::ready_many;
#[cfg(target_os = "none")]
use egress::Projected as Endpoint;
#[cfg(not(target_os = "none"))]
pub(crate) use host_wait::{wait_with_fds, wait_with_link};
#[cfg(target_vendor = "apple")]
mod urgent;
pub use control::DirectControl;
pub(crate) use control::SavedOptions;
#[cfg(not(target_os = "none"))]
mod endpoint;
#[cfg(not(target_os = "none"))]
mod host_io;
#[cfg(not(target_os = "none"))]
mod host_options;
use crate::socket_quota::{Quota, Reservation};
use alloc::sync::Arc;
pub use direct::{DirectTcp, TcpPoll};
#[cfg(not(target_os = "none"))]
use endpoint::{configure, Endpoint, NativeSocket};
#[cfg(not(target_os = "none"))]
pub(crate) use host_io::ready_many;
#[cfg(not(target_os = "none"))]
use host_io::{from_errno, from_io};
pub use trames_kernel_net::transport::NetworkMode;
use trames_kernel_net::transport::{native_ingress, unmapped, Connection, Links};
use trames_shared::state::Slot;
#[cfg(unix)]
#[path = "native_events.rs"]
mod edge;
#[cfg(windows)]
#[path = "native_events_windows.rs"]
mod edge;
#[cfg(unix)]
#[path = "native_pktinfo.rs"]
mod pktinfo;
#[cfg(windows)]
#[path = "native_pktinfo_windows.rs"]
mod pktinfo;
#[cfg(target_os = "linux")]
#[path = "native_udp_errors.rs"]
mod udp_errors;
#[cfg(not(target_os = "none"))]
use trames_platform::fd::AsRawFd;
#[cfg(unix)]
#[path = "native_icmp.rs"]
mod icmp;
#[cfg(windows)]
#[path = "native_icmp_windows.rs"]
mod icmp;
#[path = "native_icmp_common.rs"]
mod icmp_common;
use core::{net::IpAddr, net::Ipv4Addr, net::Ipv6Addr, net::SocketAddr, time::Duration};
#[cfg(unix)]
use nix::{
    errno::Errno as HostErrno,
    poll::{poll, PollFd, PollFlags, PollTimeout},
};
#[cfg(not(target_os = "none"))]
use socket2::{Domain, Protocol, SockRef, Socket as RawNativeSocket, TcpKeepalive, Type};
#[cfg(not(target_os = "none"))]
use std::{net::Shutdown, net::TcpStream, net::UdpSocket};
#[cfg(not(target_os = "none"))]
use trames_shared::io;
use trames_shared::time::Instant;

pub use trames_kernel_net::{
    MAX_BUFFER, MAX_TRANSFER, MSG_DONTWAIT, MSG_MORE, MSG_NOSIGNAL, MSG_OOB, MSG_PEEK, MSG_TRUNC,
};

pub use trames_kernel_net::{decode_address, encode_address, NetError};
type Result<T> = core::result::Result<T, NetError>;

struct Namespace {
    mode: NetworkMode,
    sockets: Arc<Quota>,
    dns: Arc<direct_dns::Service>,
    interfaces: Slot<Option<(Instant, Option<crate::NetworkInfo>)>>,
    links: Arc<Links>,
}
#[derive(Clone)]
pub struct Network(Arc<Namespace>);
/// Actual transport and creating native namespace, before owner-only socket
/// projections are attached. Creation/cancellation can run on an executor;
/// finishing attaches controls to this same endpoint, without another quota.
struct PreparedSocket {
    native: Arc<Endpoint>,
    network: Network,
    family: u32,
    kind: u32,
}
impl PreparedSocket {
    fn finish(self) -> Arc<Socket> {
        Arc::new(Socket {
            native: self.native,
            tcp_peer: Default::default(),
            network: self.network,
            family: self.family,
            kind: self.kind,
            dns: SharedState::new(empty_dns()),
            dns_revision: Cell::new(0),
            dns_target: Cell::new(direct_dns::ADDRESS),
            dns_peer: Cell::new(false),
            dns_receive_errors: Cell::new(false),
            echo: SharedState::default(),
            policy: None,
            mark: Cell::new(0),
            receive_controls: Cell::new(0),

            policy_forward: SharedState::default(),
        })
    }
}
impl Default for Network {
    fn default() -> Self {
        Self::new(NetworkMode::Off)
    }
}
impl Network {
    pub(super) fn mode(&self) -> NetworkMode {
        self.0.mode
    }
    pub fn new(mode: NetworkMode) -> Self {
        Self::with_socket_limit(mode, usize::MAX)
    }
    pub(crate) fn with_socket_limit(mode: NetworkMode, limit: usize) -> Self {
        Self(Arc::new(Namespace {
            mode,
            sockets: Arc::new(Quota::with_limit(limit)),
            dns: direct_dns::Service::new(mode),
            interfaces: Slot::default(),
            links: Arc::default(),
        }))
    }
    pub fn info(&self) -> Option<crate::NetworkInfo> {
        if matches!(self.0.mode, NetworkMode::Off | NetworkMode::Loopback) {
            return None;
        }
        self.interface_snapshot(crate::interfaces::primary)
    }
    fn interface_snapshot(
        &self,
        sample: impl FnOnce() -> Option<crate::NetworkInfo>,
    ) -> Option<crate::NetworkInfo> {
        let now = Instant::now();
        if let Some((at, info)) = self.0.interfaces.get() {
            if now.saturating_duration_since(at) < Duration::from_secs(1) {
                return info;
            }
        }
        // Never enumerate interfaces under the cache gate. A slower refresh
        // cannot overwrite a sample that started later, including a cached miss.
        let info = sample();
        self.0.interfaces.with(|slot| {
            if let Some((at, current)) = *slot {
                if at >= now {
                    return current;
                }
            }
            *slot = Some((now, info));
            info
        })
    }
    pub fn links(&self) -> [crate::LinkStats; 2] {
        self.0.links.snapshot()
    }
    fn account(&self, ip: Option<IpAddr>, count: usize, transmit: bool) {
        self.0.links.account(ip, count, transmit);
    }
    #[cfg(test)]
    pub fn live_sockets(&self) -> usize {
        self.0.sockets.live()
    }
    pub fn socket(&self, family: u32, kind: u32, protocol: u32) -> Result<Arc<Socket>> {
        Ok(self.prepare_socket(family, kind, protocol)?.finish())
    }
    fn prepare_socket(&self, family: u32, kind: u32, protocol: u32) -> Result<PreparedSocket> {
        use crate::admission::Internet;
        let request = Internet::new(family, kind, protocol)?;
        let reservation = self.reserve()?;
        Ok(PreparedSocket {
            native: Endpoint::open(family, request, reservation)?,
            network: self.clone(),
            family,
            kind: request.transport.tag(),
        })
    }
    pub(crate) fn reserve(&self) -> Result<Reservation> {
        if self.0.mode == NetworkMode::Off {
            Err(NetError(13))
        } else {
            self.0.sockets.reserve()
        }
    }
    fn destination(&self, address: SocketAddr) -> Result<()> {
        self.0.mode.destination(address)
    }
    fn binding(&self, address: SocketAddr, kind: u32) -> Result<()> {
        self.0.mode.binding(address, kind)
    }
}

/// An accepted connected-TCP operation retains its original shared socket,
/// including live namespace policy, across close/reuse and parked retries.
/// Capability/poll snapshots stay weak; no owner-only projection is retained.
#[derive(Clone)]
pub struct TcpLease(pub(super) Arc<Socket>);
impl TcpLease {
    /// Keep readiness bound to the accepted endpoint across descriptor reuse.
    #[cfg(target_os = "none")]
    pub fn subscribe(
        &self,
        signal: &Arc<trames_shared::IoSignal>,
    ) -> trames_shared::IoSubscription {
        self.0.native_readiness().subscribe(signal)
    }
    /// Transfer the existing Arc to a host wait registry without allocating a
    /// wrapper or granting the registry socket/namespace control.
    pub fn into_keepalive(self) -> Arc<dyn Send + Sync> {
        self.0
    }
    /// Compare actual transport lifetime, independently of numeric guest FDs.
    pub fn shares_socket(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0.native, &other.0.native)
    }
}

struct Policy {
    namespace: Arc<crate::netlink::Namespace>,
    firewall: Arc<crate::nftables::Firewall>,
}
type DnsMap = alloc::collections::BTreeMap<SocketAddr, Arc<direct_dns::Endpoint>>;
fn empty_dns() -> Arc<DnsMap> {
    static EMPTY: trames_shared::Published<Arc<DnsMap>> = trames_shared::Published::new();
    EMPTY.get_or_publish(Arc::default).clone()
}
pub struct Socket {
    native: Arc<Endpoint>,
    // An established stream never changes peers. Publish its actual remote
    // address before Connected or before handing an accepted socket to Files.
    // getpeername itself still consults the live endpoint.
    tcp_peer: trames_shared::Published<SocketAddr>,
    network: Network,
    family: u32,
    kind: u32,
    dns: SharedState<Arc<DnsMap>>,
    dns_revision: Cell<u64>,
    dns_target: Cell<SocketAddr>,
    dns_peer: Cell<bool>,
    dns_receive_errors: Cell<bool>,
    echo: SharedState<icmp_common::Echo>,
    receive_controls: Cell<u32>,

    // Attached while this socket is unique, before any capability/publication.
    policy: Option<Policy>,
    pub(super) mark: Cell<u32>,
    policy_forward: SharedState<
        alloc::collections::BTreeMap<
            (SocketAddr, SocketAddr),
            (crate::netdev::NativeForward, Instant),
        >,
    >,
}
pub struct Received {
    /// Remaining input can arrive on a guest byte stream. Zero denotes a
    /// completed record, shutdown, or a transport with its own read policy.
    pub stream_minimum: usize,
    /// Non-IP source identity, retained with the individual netlink datagram.
    pub(crate) netlink_address: Option<[u8; 12]>,
    pub(crate) packet_address: Option<[u8; 20]>,
    /// Sender credentials requested on an original guest-kernel netlink socket.
    pub credentials: Option<[u32; 3]>,
    pub packet_info: Option<crate::PacketInfo>,
    pub ip: crate::ReceivedIp,
    pub data: Vec<u8>,
    pub address: Option<SocketAddr>,
    pub length: usize,
    pub truncated: bool,
}
impl Socket {
    pub fn poll_epoch(&self) -> Option<[u64; 2]> {
        let mut epoch = self.native.poll_epoch()?;
        for dns in self.dns.borrow().values() {
            epoch[0] = epoch[0].wrapping_add(dns.epoch());
            epoch[1] = epoch[1].wrapping_add(dns.write_epoch());
        }
        Some(epoch)
    }
    pub(crate) fn attach_policy(self: &mut Arc<Self>, namespace: Arc<crate::netlink::Namespace>) {
        let firewall = namespace.graph.read().unwrap().firewall(namespace.id());
        Arc::get_mut(self)
            .expect("policy attachment precedes socket publication")
            .policy = Some(Policy {
            namespace,
            firewall,
        });
    }
    fn filtered(&self) -> bool {
        self.policy.as_ref().is_some_and(|p| p.firewall.has_rules())
    }
    fn policy_check(&self, input: bool, peer: SocketAddr, bytes: &[u8], flags: u8) -> Result<()> {
        self.policy_check_source(input, peer, bytes, flags, None)
    }
    fn policy_check_source(
        &self,
        input: bool,
        peer: SocketAddr,
        bytes: &[u8],
        flags: u8,
        source: Option<IpAddr>,
    ) -> Result<()> {
        if !self.native.error_queue()
            && self.dns_receive_errors.get()
            && !direct_dns::system_address(peer)
        {
            return Err(NetError(92));
        }

        let Some(policy) = self.policy.as_ref() else {
            return Ok(());
        };
        if !policy.firewall.has_rules() {
            return Ok(());
        }
        let namespace = &policy.namespace;
        namespace.refresh_native();
        let mut local = self.local_addr()?;
        let peer = unmapped(peer);
        if local.port() == 0 && matches!(self.kind, 1 | 2) {
            self.native.bind(SocketAddr::new(
                if self.family == 2 {
                    Ipv4Addr::UNSPECIFIED.into()
                } else {
                    Ipv6Addr::UNSPECIFIED.into()
                },
                0,
            ))?;
            local = self.local_addr()?;
        }
        local = unmapped(local);
        if let Some(source) = source.filter(|ip| !ip.is_unspecified()) {
            local.set_ip(unmapped(SocketAddr::new(source, 0)).ip());
        }
        if local.ip().is_unspecified() {
            local.set_ip(if peer.ip().is_loopback() {
                if peer.is_ipv4() {
                    Ipv4Addr::LOCALHOST.into()
                } else {
                    Ipv6Addr::LOCALHOST.into()
                }
            } else {
                namespace
                    .graph
                    .read()
                    .unwrap()
                    .source_for(
                        namespace.id(),
                        peer.ip(),
                        crate::netdev::RouteContext {
                            mark: if input { 0 } else { self.mark.get() },
                            ..Default::default()
                        },
                    )
                    .map(|v| v.0)
                    .unwrap_or(local.ip())
            });
        }
        let protocol = if self.kind == 1 {
            6
        } else if self.kind == 2 {
            17
        } else if peer.is_ipv4() {
            1
        } else {
            58
        };
        let (source, dest) = if input { (peer, local) } else { (local, peer) };
        let mut packet = crate::conntrack::message(source, dest, protocol, flags, bytes);
        let binding = self
            .policy_forward
            .borrow()
            .get(&(local, peer))
            .filter(|(_, at)| at.elapsed() < Duration::from_secs(300))
            .map(|(f, _)| *f);
        let result = namespace.graph.read().unwrap().native_policy(
            namespace.id(),
            input.then(|| native_ingress(peer.ip(), local.ip())),
            &mut packet,
            binding,
            self.mark.get(),
        );
        if let Some(forward) = result {
            if input {
                let mut cache = self.policy_forward.borrow_mut();
                if let Some(forward) = forward {
                    cache.retain(|_, (_, at)| at.elapsed() < Duration::from_secs(300));
                    if cache.len() >= 512 && !cache.contains_key(&(local, peer)) {
                        if let Some(key) =
                            cache.iter().min_by_key(|(_, (_, at))| *at).map(|(k, _)| *k)
                        {
                            cache.remove(&key);
                        }
                    }
                    cache.insert((local, peer), (forward, Instant::now()));
                } else {
                    cache.remove(&(local, peer));
                }
            }
            Ok(())
        } else {
            Err(NetError(13))
        }
    }
    // A receive, resize or timer turn can wake a consumer which opens
    // another resolver alias. No map guard may span those callbacks.
    fn dns_snapshot(&self) -> Arc<DnsMap> {
        self.dns.borrow().clone()
    }
    pub(crate) fn dns_delay(&self) -> Option<Duration> {
        self.dns_snapshot()
            .iter()
            .filter(|(address, _)| !self.dns_peer.get() || **address == self.dns_target.get())
            .filter_map(|(_, dns)| dns.wait_deadline())
            .min()
            .map(|at| at.saturating_duration_since(Instant::now()))
    }
    fn dns_endpoint(&self, address: SocketAddr) -> Result<Arc<direct_dns::Endpoint>> {
        self.network.destination(address)?;
        if self.family != 2 || !matches!(self.kind, 1 | 2) {
            return Err(NetError(97));
        }
        if let Some(endpoint) = self.dns.borrow().get(&address) {
            return Ok(endpoint.clone());
        }
        let mut endpoints = self.dns.borrow_mut();
        if !endpoints.contains_key(&address) {
            if self.local_addr()?.port() == 0 {
                self.native.bind(SocketAddr::from((
                    if self.kind == 1 {
                        [127, 0, 0, 1]
                    } else {
                        [0; 4]
                    },
                    0,
                )))?;
            }
            let endpoint = direct_dns::Endpoint::with_capacity(
                self.network.0.dns.clone(),
                self.kind == 1,
                self.native.recv_buffer_size()?,
            );
            if self.kind == 1 {
                endpoint.set_send_capacity(self.native.send_buffer_size()?);
            }
            Arc::make_mut(&mut *endpoints).insert(address, endpoint);
            self.dns_revision.set(self.dns_revision.get() + 1);
        }
        Ok(endpoints[&address].clone())
    }
    pub(crate) fn wait_revision(&self) -> u64 {
        self.dns_revision.get()
    }
    pub fn datagram_readable_bytes(&self) -> Result<usize> {
        if self.kind != 2 {
            return Err(NetError(25));
        }
        for (&address, dns) in self.dns_snapshot().iter() {
            if self.dns_peer.get() && address != self.dns_target.get() {
                continue;
            }
            if let Some(len) = dns.next_datagram_len() {
                return Ok(len);
            }
        }
        if self.dns_peer.get() {
            return Ok(0);
        }
        self.native.datagram_readable_bytes()
    }
    pub fn at_mark(&self) -> Result<bool> {
        self.native.at_mark()
    }
    pub fn tcp_readable_bytes(&self) -> Result<usize> {
        if self.native.state.connection() == Connection::Listening {
            return Err(NetError(22));
        }
        if self.dns_peer.get() && self.kind == 1 {
            return Ok(self
                .dns_endpoint(self.dns_target.get())?
                .stream_readable_bytes());
        }
        self.native.tcp_readable_bytes()
    }
    pub fn info(&self) -> super::SocketInfo {
        super::SocketInfo {
            namespace_id: 0, // Filled by the public socket wrapper.
            family: self.family,
            kind: match self.kind {
                3 => 2,
                4 => 3,
                n => n,
            },
            protocol: if self.kind == 1 {
                6
            } else if matches!(self.kind, 3 | 4) {
                if self.family == 2 {
                    1
                } else {
                    58
                }
            } else {
                17
            },
            state: if self.kind != 1 {
                if self.peer_addr().is_ok() {
                    1
                } else {
                    7
                }
            } else {
                match self.native.state.connection() {
                    Connection::Listening => 10,
                    Connection::Connecting => 2,
                    Connection::Connected => 1,
                    _ => 7,
                }
            },
            local: self.local_addr().ok(),
            peer: self.peer_addr().ok(),
            tx_queue: None,
            rx_queue: None,
        }
    }
    pub fn address_size(&self) -> usize {
        if self.family == 2 {
            16
        } else {
            28
        }
    }
    fn check_address(&self, address: SocketAddr) -> Result<()> {
        if address.is_ipv4() != (self.family == 2) {
            return Err(NetError(97));
        }
        // Native interface indices are not exposed to the guest namespace yet.
        if matches!(address, SocketAddr::V6(v) if v.scope_id() != 0) {
            return Err(NetError(95));
        }
        Ok(())
    }
    pub fn bind(&self, address: SocketAddr) -> Result<()> {
        if direct_dns::system_address(address) {
            return Err(NetError(98));
        }
        self.check_address(address)?;
        self.network.binding(address, self.kind)?;
        self.native.bind(address)
    }
    pub fn listen(&self, backlog: u32) -> Result<()> {
        if self.kind != 1 {
            return Err(NetError(95));
        }
        if self.dns_peer.get() {
            return Err(NetError(22));
        }
        // Do not let listen() implicitly bind a wildcard TCP endpoint.
        let local = self.local_addr()?;
        if local.port() == 0 {
            return Err(NetError(22));
        }
        self.network.binding(local, self.kind)?;
        self.native.listen(backlog.min(i32::MAX as u32) as i32)?;
        self.native.state.set_connection(Connection::Listening);
        Ok(())
    }
    pub fn accept(&self) -> Result<(Arc<Socket>, SocketAddr)> {
        if self.native.state.connection() != Connection::Listening {
            return Err(NetError(22));
        }
        let reservation = self.network.reserve()?;
        let (native, peer) = self.native.accept(reservation)?;
        let mut accepted = PreparedSocket {
            native,
            network: self.network.clone(),
            family: self.family,
            kind: 1,
        }
        .finish();
        let _ = accepted.tcp_peer.set(peer);
        accepted.mark.set(self.mark.get());
        if let Some(policy) = &self.policy {
            accepted.attach_policy(policy.namespace.clone());
        }
        if accepted.policy_check(true, peer, &[], 2).is_err()
            || accepted.policy_check(false, peer, &[], 18).is_err()
        {
            let _ = accepted.shutdown(2);
            return Err(NetError(11));
        }
        Ok((accepted, peer))
    }
    pub fn connect(&self, address: SocketAddr) -> Result<()> {
        self.check_address(address)?;
        self.network.destination(address)?;
        if self.kind == 1 {
            match self.native.state.connection() {
                Connection::Connecting => return Err(NetError(114)),
                Connection::Connected => return Err(NetError(106)),
                Connection::Listening => return Err(NetError(22)),
                Connection::Failed(e) => return Err(NetError(e)),
                Connection::Idle => {}
            }
        }
        if matches!(self.kind, 1 | 2) {
            self.policy_check(false, address, &[], 2)?;
        }
        if direct_dns::system_address(address) && !self.native.dedicated_echo() {
            self.dns_endpoint(address)?;
            self.dns_target.set(address);
            self.dns_peer.set(true);
            self.native.state.set_connection(Connection::Connected);
            return Ok(());
        }
        self.dns_peer.set(false);
        match self.native.connect(address) {
            Ok(()) => {
                if self.kind == 1 {
                    // The kernel may normalize a wildcard destination.
                    if let Ok(peer) = self.native.peer_addr() {
                        let _ = self.tcp_peer.set(peer);
                    }
                }
                self.native.state.set_connection(Connection::Connected);
                Ok(())
            }
            Err(NetError(115 | 114)) if self.kind == 1 => {
                self.native.state.set_connection(Connection::Connecting);
                Err(NetError(115))
            }
            Err(e) => Err(e),
        }
    }
    /// A blocked guest connect resumes without issuing connect a second time.
    pub fn connect_complete(&self) -> Result<bool> {
        self.native.complete_connect(|peer| {
            self.policy_check(true, peer, &[], 18)?;
            if self.kind == 1 {
                let _ = self.tcp_peer.set(peer);
            }
            Ok(())
        })
    }

    pub fn resume_connect(&self) -> Result<bool> {
        let result = self.connect_complete();
        self.native.state.consume_blocking_error();
        result
    }
    fn before_io(&self) -> Result<()> {
        if self.native.state.connection() == Connection::Connecting {
            match self.connect_complete() {
                Ok(false) => return Err(NetError(11)),
                Ok(true) => {}
                Err(_) => {}
            }
        }
        if matches!(self.native.state.connection(), Connection::Failed(_)) {
            if let Some(error) = self.native.state.take_error() {
                return Err(NetError(error));
            }
        }
        Ok(())
    }
    /// Owner-only admission: no accepted direct TCP byte request can exist.
    /// Called with the actual Files membership locked. Every normal worker
    /// byte admission retains Endpoint under that same lock. Snapshot controls
    /// remain weak, and their read gate is excluded by the caller's writer.
    pub fn quiescent_tcp(self: &Arc<Self>) -> bool {
        (self.idle_tcp() || self.direct_tcp_admitted())
            && Arc::strong_count(self) == 1
            && Arc::strong_count(&self.native) == 1
    }
    pub fn idle_tcp(&self) -> bool {
        self.kind == 1
            && self.native.state.connection() == Connection::Idle
            && !self.dns_peer.get()
            && self.dns.borrow().is_empty()
    }
    pub fn local_addr(&self) -> Result<SocketAddr> {
        self.native.local_addr(self.family)
    }
    pub fn peer_addr(&self) -> Result<SocketAddr> {
        if self.dns_peer.get() {
            return Ok(self.dns_target.get());
        }
        self.native.peer_addr()
    }
    pub fn shutdown(&self, how: u32) -> Result<()> {
        if self.dns_peer.get() {
            return self.dns_endpoint(self.dns_target.get())?.shutdown(how);
        }
        if how > 2 {
            return Err(NetError(22));
        }
        self.native.shutdown(how)
    }
    pub fn send_datagram(
        &self,
        bytes: &[u8],
        flags: u32,
        address: Option<SocketAddr>,
        control: crate::DatagramControl,
    ) -> Result<usize> {
        if control.fields != [crate::IpFields::default(); 2]
            || control.udp_segment.is_some_and(|size| size != 0)
        {
            return Err(NetError(95));
        }
        if let Some(info) = control.packet_info {
            self.send_packet(bytes, flags, address, info)
        } else {
            self.send(bytes, flags, address)
        }
    }
    pub fn send_packet(
        &self,
        bytes: &[u8],
        flags: u32,
        address: Option<SocketAddr>,
        info: crate::PacketInfo,
    ) -> Result<usize> {
        if self.kind != 2 {
            return Err(NetError(95));
        }
        if flags & !(MSG_DONTWAIT | MSG_NOSIGNAL) != 0 {
            return Err(NetError(95));
        }
        if bytes.len() > if self.family == 2 { 65507 } else { 65527 } {
            return Err(NetError(90));
        }
        let peer = address
            .or_else(|| self.peer_addr().ok())
            .ok_or(NetError(89))?;
        self.network.destination(peer)?;
        if peer.is_ipv4() != info.address.is_ipv4() {
            return Err(NetError(22));
        }
        if info.address.is_unspecified() {
            return self.send(bytes, flags, address);
        }
        self.policy_check_source(false, peer, bytes, 24, Some(info.address))?;
        let n = if direct_dns::system_address(peer) {
            self.send_inner(bytes, flags, address)?
        } else {
            self.native.send_packet(bytes, peer, info.address)?
        };
        self.network.account(Some(peer.ip()), n, true);
        Ok(n)
    }
    pub fn send(&self, bytes: &[u8], flags: u32, address: Option<SocketAddr>) -> Result<usize> {
        let bytes = if self.kind == 1 {
            &bytes[..bytes.len().min(MAX_TRANSFER)]
        } else {
            bytes
        };
        if let Some(peer) = address.or_else(|| self.peer_addr().ok()) {
            self.policy_check(false, peer, bytes, 24)?;
        }
        let sent = self.send_inner(bytes, flags, address)?;
        if sent != 0 || self.kind != 1 {
            self.network.account(
                address.or_else(|| self.peer_addr().ok()).map(|a| a.ip()),
                sent,
                true,
            );
        }
        Ok(sent)
    }
    fn send_inner(&self, bytes: &[u8], flags: u32, address: Option<SocketAddr>) -> Result<usize> {
        if flags & !(MSG_DONTWAIT | MSG_NOSIGNAL | MSG_OOB | MSG_MORE) != 0
            || flags & (MSG_OOB | MSG_MORE) != 0 && self.kind != 1
        {
            return Err(NetError(95));
        }
        if bytes.len() > MAX_TRANSFER {
            return Err(NetError(90));
        }
        if self.kind == 2 && bytes.len() > if self.family == 2 { 65507 } else { 65527 } {
            return Err(NetError(90));
        }
        if address.is_some_and(direct_dns::system_address)
            || address.is_none() && self.dns_peer.get()
        {
            return self
                .dns_endpoint(address.unwrap_or(self.dns_target.get()))?
                .send(bytes);
        }
        if self.kind == 1 {
            self.before_io()?;
            if matches!(self.native.state.connection(), Connection::Failed(_)) {
                return Err(NetError(32));
            }
        }
        let echo_id = if self.kind == 4 {
            Some(self.check_echo(bytes)?)
        } else {
            None
        };
        let urgent = flags & MSG_OOB != 0;
        if let Some(peer) = address.filter(|_| !urgent) {
            self.check_address(peer)?;
            self.network.destination(peer)?;
        }
        // MSG_MORE is a per-write hint on TCP. Hosts without an equivalent
        // still send the bytes, without toggling a shared socket option.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if flags & MSG_MORE != 0 && !urgent {
            return self.native.send_tcp_more(bytes);
        }
        let result = self.native.send(bytes, urgent, address);
        if result.is_ok() {
            if let Some(id) = echo_id {
                self.echo.borrow_mut().identifier = Some(id);
            }
        }
        result
    }
    fn read_stream(&self, data: &mut [u8], flags: u32) -> Result<usize> {
        self.before_io()?;
        if matches!(self.native.state.connection(), Connection::Failed(_)) {
            return if self.native.state.blocking_failed() {
                Err(NetError(107))
            } else {
                Ok(0)
            };
        }
        if data.is_empty() {
            return Ok(0);
        }
        self.native.read_tcp(data, flags)
    }
    fn accept_stream_input(&self, data: &[u8], flags: u32) -> Result<()> {
        let peer = self.peer_addr().ok();
        if let Some(address) = peer {
            if self.policy_check(true, address, data, 24).is_err() {
                let _ = self.shutdown(2);
                return Err(NetError(13));
            }
        }
        if flags & MSG_PEEK == 0 && !data.is_empty() {
            self.network
                .account(peer.map(|a| a.ip()), data.len(), false);
        }
        Ok(())
    }
    /// Receive into the gateway's uncommitted TCP reservation. Account
    /// and authorize the bytes before the transport can publish them.
    pub(crate) fn receive_gateway(&self, data: &mut [u8]) -> Result<usize> {
        if self.kind != 1 || data.is_empty() || data.len() > MAX_TRANSFER {
            return Err(NetError(22));
        }
        if self.dns_peer.get() || self.dns_receive_errors.get() || !self.dns.borrow().is_empty() {
            let received = self.recv(data.len(), 0)?;
            data[..received.data.len()].copy_from_slice(&received.data);
            return Ok(received.data.len());
        }
        let n = self.read_stream(data, 0)?;
        let bytes = data.get(..n).ok_or(NetError(5))?;
        self.accept_stream_input(bytes, 0)?;
        Ok(n)
    }
    /// Connected UDP relay. Keep one full-size scratch slice at the
    /// gateway and run the same source policy and accounting as recv.
    pub(crate) fn receive_gateway_udp(&self, scratch: &mut [u8]) -> Result<usize> {
        if self.kind != 2 || scratch.len() != 65536 {
            return Err(NetError(22));
        }
        if self.dns_peer.get()
            || self.dns_receive_errors.get()
            || !self.dns.borrow().is_empty()
            || self.receive_controls.get() != 0
        {
            let r = self.recv(65535, 0)?;
            scratch[..r.data.len()].copy_from_slice(&r.data);
            return Ok(r.data.len());
        }
        for _ in 0..16 {
            let (n, peer, _) = self.native.receive_datagram(scratch, false, false)?;
            let data = scratch.get(..n).ok_or(NetError(5))?;
            if self.policy_check_source(true, peer, data, 24, None).is_ok() {
                self.network.account(Some(peer.ip()), n, false);
                return Ok(n);
            }
        }
        Err(NetError(11))
    }
    pub fn recv(&self, count: usize, flags: u32) -> Result<Received> {
        // Host descriptors must stay nonblocking. MessageProgress retains
        // WAITALL across reads, whereas one datagram is always one result.
        let flags = flags & !(MSG_NOSIGNAL | trames_kernel_net::MSG_WAITALL);
        let mut received = self.recv_inner(count, flags)?;
        if self.kind == 1 && received.address.is_none() {
            self.accept_stream_input(&received.data, flags)?;
            return Ok(received);
        }
        let mut allowed = false;
        for attempt in 0..16 {
            let Some(peer) = received.address.or_else(|| self.peer_addr().ok()) else {
                break;
            };
            if self
                .policy_check_source(
                    true,
                    peer,
                    &received.data,
                    24,
                    received.packet_info.map(|i| i.address),
                )
                .is_ok()
            {
                allowed = true;
                break;
            }
            if self.kind == 1 {
                let _ = self.shutdown(2);
                return Err(NetError(13));
            }
            if flags & MSG_PEEK != 0 {
                let _ = self.recv_inner(65536, flags & !MSG_PEEK);
            }
            if attempt == 15 {
                return Err(NetError(11));
            }
            received = self.recv_inner(count, flags)?;
        }
        if !allowed && (received.address.is_some() || self.peer_addr().is_ok()) {
            return Err(NetError(11));
        }
        if flags & MSG_PEEK == 0 && (received.length != 0 || self.kind != 1) {
            self.network.account(
                received
                    .address
                    .or_else(|| self.peer_addr().ok())
                    .map(|a| a.ip()),
                received.length,
                false,
            );
        }
        Ok(received)
    }
    fn recv_inner(&self, count: usize, flags: u32) -> Result<Received> {
        if flags & 0x2000 != 0 {
            // MSG_ERRQUEUE is always nonblocking.
            if flags & !(0x2000 | MSG_DONTWAIT | MSG_PEEK | MSG_TRUNC) != 0 {
                return Err(NetError(95));
            }
            if self.native.error_queue()
                && self.family == 2
                && self.kind == 2
                && !self.dns_peer.get()
            {
                return self
                    .native
                    .receive_error(count, flags, self.receive_controls.get());
            }
            if self.kind == 2
                && (self.dns_peer.get()
                    || self.dns_receive_errors.get()
                        && self.native.state.connection() == Connection::Idle)
            {
                // An in-process DNS service has no ICMP route: failures are DNS
                // replies. Reading its genuinely empty error queue consumes no
                // normal reply. Other hosts retain this DNS-only capability.
                return Err(NetError(11));
            }
            return Err(NetError(95));
        }

        if flags & !(MSG_PEEK | MSG_TRUNC | MSG_DONTWAIT | MSG_OOB) != 0
            || flags & MSG_OOB != 0 && self.kind != 1
        {
            return Err(NetError(95));
        }
        if self.kind == 1 && flags & MSG_TRUNC != 0 {
            return Err(NetError(95));
        }
        if count > MAX_TRANSFER {
            return Err(NetError(22));
        }
        if self.kind == 4 || self.native.dedicated_echo() {
            return self.recv_echo(count, flags);
        }
        for (&address, dns) in self.dns_snapshot().iter() {
            if self.dns_peer.get() && address != self.dns_target.get() {
                continue;
            }
            match dns.recv(count, flags) {
                Err(NetError(11)) => {}
                Ok(mut r) => {
                    if r.address.is_some() {
                        r.address = Some(address);
                    }
                    return Ok(r);
                }
                Err(e) => return Err(e),
            }
        }
        if self.dns_peer.get()
            || !self.native.error_queue()
                && self.dns_receive_errors.get()
                && !self.dns.borrow().is_empty()
        {
            return Err(NetError(11));
        }
        if !self.native.error_queue() && self.dns_receive_errors.get() {
            return Err(NetError(92));
        }
        // Receive a complete UDP datagram into one bounded scratch buffer, even
        // for a zero-sized guest buffer. This preserves MSG_TRUNC and datagrams.
        let mut data = vec![0; if self.kind != 1 { 65536 } else { count }];
        let mut packet_info = None;
        let mut original_destination = None;
        let (length, address) = if self.kind == 1 {
            (self.read_stream(&mut data, flags)?, None)
        } else {
            let controls = self.receive_controls.get();
            let destination_port = if controls & 2 != 0 {
                Some(self.local_addr()?.port())
            } else {
                None
            };
            let (length, peer, dest) =
                self.native
                    .receive_datagram(&mut data, flags & MSG_PEEK != 0, controls != 0)?;
            original_destination = dest
                .zip(destination_port)
                .map(|(ip, port)| SocketAddr::new(ip, port));
            packet_info = dest
                .filter(|_| controls & 1 != 0)
                .map(|ip| crate::PacketInfo {
                    address: ip,
                    interface: if unmapped(SocketAddr::new(ip, 0)).ip().is_loopback() {
                        1
                    } else {
                        2
                    },
                });
            (length, Some(peer))
        };
        data.truncate(length.min(count));
        Ok(Received {
            // One byte satisfies an ordinary stream read. A short peek
            // leaves the same bytes readable and must not rearm on them.
            stream_minimum: usize::from(
                self.kind == 1 && length != 0 && flags & (MSG_PEEK | MSG_OOB) == 0,
            ),
            packet_address: None,
            netlink_address: None,
            credentials: None,
            ip: crate::ReceivedIp {
                original_destination,
                ..Default::default()
            },
            packet_info,
            data,
            address,
            length,
            truncated: self.kind == 2 && length > count,
        })
    }
    fn native_poll(&self, events: u16) -> Result<u16> {
        self.native.poll(events)
    }

    pub fn poll(&self, events: u16) -> Result<u16> {
        if self.native.state.connection() == Connection::Connecting {
            let _ = self.connect_complete();
        }
        if let Connection::Failed(_) = self.native.state.connection() {
            return Ok((events & 4)
                | 16
                | if self.native.state.pending_error().is_some() {
                    8
                } else {
                    0
                });
        }
        if !self.dns.borrow().is_empty() {
            let ready = self
                .dns_snapshot()
                .iter()
                .filter(|(a, _)| !self.dns_peer.get() || **a == self.dns_target.get())
                .fold(0, |out, (_, dns)| out | dns.poll(events));
            if self.dns_peer.get() {
                return Ok(ready);
            }
            return self.native_poll(events).map(|native| native | ready);
        }
        self.native_poll(events)
    }
    pub fn ancillary_hop(&self) -> Option<(u32, u32, u8)> {
        let e = self.echo.borrow();
        if !e.receive_hop {
            return None;
        }
        e.hop.map(|h| {
            if self.family == 2 {
                (0, 2, h)
            } else {
                (41, 52, h)
            }
        })
    }
    pub fn linger(&self) -> Result<[u8; 8]> {
        self.native.linger().map(crate::linger_bytes)
    }
    pub fn icmp6_filter(&self) -> Result<[u8; 32]> {
        if self.kind == 4 && self.family == 2 {
            return Err(NetError(95));
        }
        if self.family != 10 || self.kind != 4 {
            return Err(NetError(92));
        }
        let words = self.echo.borrow().filter;
        Ok(core::array::from_fn(|i| words[i / 4].to_le_bytes()[i % 4]))
    }
    pub fn set_option_bytes(&self, level: u32, name: u32, value: &[u8]) -> Result<()> {
        if (level, name) == (1, 13) {
            return self.native.set_linger(crate::parse_linger(value)?);
        }
        if (level, name) == (58, 1) && self.family == 10 && self.kind == 4 {
            let length = value.len().min(32);
            let mut bytes = self.icmp6_filter()?;
            bytes[..length].copy_from_slice(&value[..length]);
            self.echo.borrow_mut().filter = core::array::from_fn(|i| {
                u32::from_le_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap())
            });
            return Ok(());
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
    pub fn set_option(&self, level: u32, name: u32, value: i32) -> Result<()> {
        if (level, name) == (1, 36) {
            self.mark.set(value as u32);
            return Ok(());
        }
        if (level, name) == (0, 11) && self.family == 2 && self.kind == 2 {
            // Keep the native option and its shadow in one object-level update.
            let _update = self.native.receive_control_update.lock().unwrap();
            if self.native.error_queue() {
                self.native.enable_errors(value != 0)?;
            } else if value != 0
                && self.native.state.connection() != Connection::Idle
                && !self.dns_peer.get()
            {
                return Err(NetError(92));
            }
            self.dns_receive_errors.set(value != 0);
            return Ok(());
        }
        if self.kind == 4 {
            if (level, name) == (255, 7) && self.family == 10 {
                return if value == 2 {
                    Ok(())
                } else {
                    Err(NetError(95))
                };
            }
            if (level == 41 && matches!(name, 8 | 51) && self.family == 10)
                || (level == 0 && name == 12 && self.family == 2)
            {
                self.echo.borrow_mut().receive_hop = value != 0;
                return Ok(());
            }
        }
        if matches!((level,name),(0,8|20)if self.family==2)
            || matches!((level,name),(41,49|74)if self.family==10)
        {
            if self.kind != 2 {
                return Err(NetError(92));
            }
            let _update = self.native.receive_control_update.lock().unwrap();
            let old = self.receive_controls.get();
            let bit = if matches!(name, 20 | 74) { 2 } else { 1 };
            let new = if value != 0 { old | bit } else { old & !bit };
            if (old == 0) != (new == 0) {
                self.native
                    .enable_packet_info(self.family == 10, new != 0)?;
            }
            self.receive_controls.set(new);
            return Ok(());
        }
        self.native
            .set_option(self.family, self.kind, level, name, value)?;
        if level == 1 && (name == 8 || name == 7 && self.kind == 1) && self.family == 2 {
            let endpoints = self.dns_snapshot();
            if !endpoints.is_empty() {
                let capacity = if name == 8 {
                    self.native.recv_buffer_size()?
                } else {
                    self.native.send_buffer_size()?
                };
                for endpoint in endpoints.values() {
                    if name == 8 {
                        endpoint.set_capacity(capacity);
                    } else {
                        endpoint.set_send_capacity(capacity);
                    }
                }
            }
        }
        Ok(())
    }

    pub fn tcp_info(&self) -> Result<[u8; 104]> {
        if self.kind != 1 {
            return Err(NetError(95));
        }
        self.native.tcp_info()
    }
    pub fn get_option(&self, level: u32, name: u32) -> Result<i32> {
        if self.family == 2 && self.kind == 2 && level == 41 {
            return Err(NetError(95));
        }
        match (level, name) {
            (0, 11) if self.family == 2 && self.kind == 2 => {
                Ok(i32::from(self.dns_receive_errors.get()))
            }
            (0, 8) if self.family == 2 => Ok(i32::from(self.receive_controls.get() & 1 != 0)),
            (0, 20) if self.family == 2 && self.kind == 2 => {
                Ok(i32::from(self.receive_controls.get() & 2 != 0))
            }
            (41, 74) if self.family == 10 && self.kind == 2 => {
                Ok(i32::from(self.receive_controls.get() & 2 != 0))
            }
            (41, 49) if self.family == 10 => Ok(i32::from(self.receive_controls.get() & 1 != 0)),
            (1, 3) => Ok(match self.kind {
                3 => 2,
                4 => 3,
                n => n as i32,
            }),
            (1, 39) => Ok(self.family as i32),
            (1, 36) => Ok(self.mark.get() as i32),
            (1, 38) => Ok(if self.kind == 1 {
                6
            } else if matches!(self.kind, 3 | 4) {
                if self.family == 2 {
                    1
                } else {
                    58
                }
            } else {
                17
            }),
            (1, 30) => Ok(i32::from(
                self.native.state.connection() == Connection::Listening,
            )),
            (1, 4) => {
                if self.native.state.connection() == Connection::Connecting {
                    let _ = self.connect_complete();
                }
                if let Some(error) = self.native.state.take_error() {
                    return Ok(error as i32);
                }
                Ok(self.native.take_error()?.unwrap_or(0) as i32)
            }
            _ => self.native.get_option(self.family, self.kind, level, name),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn interface_refresh_retains_a_newer_negative_sample_without_locking_the_provider() {
        let network = Network::new(NetworkMode::Outbound);
        let old = crate::NetworkInfo {
            id: 1,
            ipv4: Ipv4Addr::LOCALHOST,
            ipv6: Ipv6Addr::LOCALHOST,
            gateway4: Ipv4Addr::UNSPECIFIED,
            gateway6: Ipv6Addr::UNSPECIFIED,
            mtu: 1500,
            prefix4: 8,
            prefix6: 128,
        };
        let sample = network.interface_snapshot(|| {
            assert_eq!(network.interface_snapshot(|| None), None);
            Some(old)
        });
        assert_eq!(sample, None);
        assert_eq!(network.interface_snapshot(|| panic!("cached miss")), None);
    }

    #[test]
    fn native_ingress_requires_two_loopback_endpoints() {
        for (peer, local, device) in [
            ("127.0.0.2:4000", "127.0.0.1:80", 1),
            ("[::1]:4000", "[::1]:80", 1),
            ("[::ffff:127.0.0.1]:4000", "[::ffff:127.0.0.1]:80", 1),
            ("192.0.2.2:4000", "127.0.0.1:80", 2),
            ("127.0.0.1:4000", "192.0.2.2:80", 2),
            ("192.0.2.2:4000", "192.0.2.1:80", 2),
        ] {
            let peer = unmapped(peer.parse().unwrap());
            let local = unmapped(local.parse().unwrap());
            assert_eq!(native_ingress(peer.ip(), local.ip()), device);
        }
    }

    #[test]
    fn native_tcp_info_and_requested_half_close_keep_host_transport_semantics() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let network = Network::new(NetworkMode::Loopback);
        let client = network.socket(2, 1, 0).unwrap();
        assert!(matches!(
            client.connect(listener.local_addr().unwrap()),
            Ok(()) | Err(NetError(115))
        ));
        let (peer, _) = listener.accept().unwrap();
        for _ in 0..100 {
            if client.connect_complete().unwrap() {
                break;
            }
        }
        let info = client.tcp_info().unwrap();
        assert_eq!(info[0], 1);
        assert!(u32::from_le_bytes(info[16..20].try_into().unwrap()) > 0);
        use trames_shared::io::Write;
        (&peer).write_all(b"tail").unwrap();
        peer.shutdown(std::net::Shutdown::Write).unwrap();
        let until = Instant::now() + Duration::from_secs(2);
        while client.poll(0x2001).unwrap() & 0x2000 == 0 {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(client.poll(1).unwrap() & 0x2000, 0);
        assert_eq!(client.poll(0x2001).unwrap() & 0x2001, 0x2001);
        let all = trames_kernel_net::MSG_WAITALL;
        let peek = client.recv(8, all | MSG_PEEK).unwrap();
        assert_eq!(peek.data, b"tail");
        assert_eq!(peek.stream_minimum, 0);
        let part = client.recv(8, all).unwrap();
        assert_eq!(part.data, b"tail");
        assert_eq!(part.stream_minimum, 1);
        let eof = client.recv(4, all).unwrap();
        assert!(eof.data.is_empty());
        assert_eq!(eof.stream_minimum, 0);
    }

    #[test]
    fn shared_native_namespace_reserves_real_transports_and_cancels_on_workers() {
        fn shared<T: Send + Sync>() {}
        shared::<Network>();
        shared::<PreparedSocket>();
        let network = Network::with_socket_limit(NetworkMode::Loopback, 64);
        let ready = std::sync::Barrier::new(9);
        let release = std::sync::Barrier::new(9);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                let (network, ready, release) = (network.clone(), &ready, &release);
                scope.spawn(move || {
                    let sockets: Vec<_> = (0..8)
                        .map(|_| network.prepare_socket(2, 2, 0).unwrap())
                        .collect();
                    ready.wait();
                    release.wait();
                    drop(sockets);
                });
            }
            ready.wait();
            assert_eq!(network.live_sockets(), 64);
            assert!(matches!(network.prepare_socket(2, 2, 0), Err(NetError(24))));
            release.wait();
        });
        assert_eq!(network.live_sockets(), 0);
        assert!(matches!(
            Network::new(NetworkMode::Off).prepare_socket(2, 1, 0),
            Err(NetError(13))
        ));
    }
    #[test]
    fn native_dns_stream_fionread_includes_length_prefix_and_unread_suffix() {
        let network = Network::new(NetworkMode::Loopback);
        let s = network.socket(2, 1, 0).unwrap();
        s.connect(direct_dns::ADDRESS).unwrap();
        s.set_option(1, 7, 128 * 1024).unwrap();
        s.set_option(1, 8, 128 * 1024).unwrap();
        let packet = b"\0\x0c\x12\x34\x01\0\0\0\0\0\0\0\0\0";
        assert_eq!(s.send(packet, 0, None), Ok(packet.len()));
        let len = s.recv(512, MSG_PEEK).unwrap().data.len();
        assert_eq!(s.tcp_readable_bytes(), Ok(len));
        assert_eq!(s.recv(2, 0).unwrap().data, (len as u16 - 2).to_be_bytes());
        assert_eq!(s.tcp_readable_bytes(), Ok(len - 2));
        assert_eq!(s.recv(512, 0).unwrap().data.len(), len - 2);
        assert_eq!(s.tcp_readable_bytes(), Ok(0));
    }
    #[test]
    fn prepared_socket_attaches_original_namespace_and_can_outlive_its_creator() {
        let network = Network::new(NetworkMode::Loopback);
        let worker = network.clone();
        let prepared = std::thread::spawn(move || worker.prepare_socket(2, 2, 0).unwrap())
            .join()
            .unwrap();
        let original = prepared.native.clone();
        assert_eq!(network.live_sockets(), 1);
        let socket = prepared.finish();
        assert!(Arc::ptr_eq(&socket.native, &original));
        assert!(Arc::ptr_eq(&socket.network.0, &network.0));
        let dns = socket.dns_endpoint(direct_dns::ADDRESS).unwrap();
        drop(socket);
        assert_eq!(network.live_sockets(), 1); // actual endpoint lease
        std::thread::spawn(move || drop(original)).join().unwrap();
        assert_eq!(network.live_sockets(), 0);
        drop(dns);
        let prepared = network.prepare_socket(10, 1, 0).unwrap();
        let namespace = Arc::downgrade(&network.0);
        drop(network);
        assert!(namespace.upgrade().is_some());
        std::thread::spawn(move || drop(prepared)).join().unwrap();
        assert!(namespace.upgrade().is_none());
    }
    #[test]
    fn sockaddr_roundtrip_network_port_and_flow_host_scope() {
        for address in [
            "127.0.0.1:32123".parse().unwrap(),
            SocketAddr::V6(core::net::SocketAddrV6::new(
                Ipv6Addr::LOCALHOST,
                443,
                0x12345678,
                7,
            )),
        ] {
            let bytes = encode_address(address);
            assert_eq!(decode_address(&bytes), Ok(address));
            assert_eq!(&bytes[2..4], &address.port().to_be_bytes());
        }
    }
    #[test]
    fn short_and_unknown_sockaddrs_are_bounded_errors() {
        for family in [2u16, 10] {
            let length = if family == 2 { 16 } else { 28 };
            for n in 0..length {
                let mut bytes = vec![0; n];
                if n >= 2 {
                    bytes[..2].copy_from_slice(&family.to_le_bytes());
                }
                assert_eq!(decode_address(&bytes), Err(NetError(22)));
            }
        }
        assert_eq!(decode_address(&[1, 0]), Err(NetError(97)));
    }
    #[test]
    fn policy_checks_mapped_loopback_and_client_udp_binding() {
        let local = Network::new(NetworkMode::Loopback);
        assert!(local
            .destination("[::ffff:127.0.0.1]:1234".parse().unwrap())
            .is_ok());
        assert_eq!(
            local.destination("192.0.2.1:443".parse().unwrap()),
            Err(NetError(13))
        );
        assert_eq!(
            local.binding("0.0.0.0:0".parse().unwrap(), 2),
            Err(NetError(13))
        );
        let outbound = Network::new(NetworkMode::Outbound);
        assert!(outbound.binding("0.0.0.0:0".parse().unwrap(), 2).is_ok());
        assert_eq!(
            outbound.binding("0.0.0.0:0".parse().unwrap(), 1),
            Err(NetError(13))
        );
        assert_eq!(
            outbound.binding("127.0.0.1:53".parse().unwrap(), 2),
            Err(NetError(13))
        );
        assert_eq!(
            outbound.destination("0.0.0.0:443".parse().unwrap()),
            Err(NetError(13))
        );
        let full = Network::new(NetworkMode::Full);
        assert!(full.binding("[::]:12345".parse().unwrap(), 1).is_ok());
    }
}

#[cfg(test)]
mod dns_error_options {
    use super::*;
    #[test]
    fn resolver_error_option_and_empty_error_queue_preserve_normal_reply() {
        let network = crate::Network::new(NetworkMode::Outbound);
        let socket = network.socket(2, 2, 0).unwrap();
        socket.set_option(0, 11, 1).unwrap();
        assert_eq!(socket.get_option(0, 11), Ok(1));
        socket.connect(direct_dns::ROUTABLE_ADDRESS).unwrap();
        assert_eq!(socket.send(b"xx", 0, None), Ok(2));
        assert!(matches!(socket.recv(512, 0x2000), Err(NetError(11))));
        let answer = socket.recv(512, 0).unwrap();
        assert_eq!(&answer.data[..2], b"xx");
        assert_eq!(answer.data[3] & 15, 1);
        assert!(matches!(
            socket.recv(512, 0x2000 | MSG_DONTWAIT),
            Err(NetError(11))
        ));
        socket.set_option(0, 11, 0).unwrap();
        assert_eq!(socket.get_option(0, 11), Ok(0));
    }
    #[cfg(not(target_os = "linux"))]
    #[test]
    fn native_udp_does_not_silently_claim_linux_icmp_error_queue_support() {
        let network = crate::Network::new(NetworkMode::Loopback);
        let socket = network.socket(2, 2, 0).unwrap();
        socket.set_option(0, 11, 1).unwrap();
        let peer = SocketAddr::from(([127, 0, 0, 1], 9));
        assert_eq!(socket.connect(peer), Err(NetError(92)));
        assert_eq!(socket.send(b"not sent", 0, Some(peer)), Err(NetError(92)));
        socket.set_option(0, 11, 0).unwrap();
        socket.connect(peer).unwrap();
        assert_eq!(socket.set_option(0, 11, 1), Err(NetError(92)));
        assert_eq!(socket.get_option(0, 11), Ok(0));
    }
}

impl Socket {
    pub(crate) fn wait_interests(self: &Arc<Self>) -> Vec<crate::WaitSource> {
        let mut sources = Vec::new();
        if !self.dns_peer.get() {
            sources.push(crate::WaitSource::Native(self.clone()));
        }
        sources.extend(
            self.dns
                .borrow()
                .values()
                .map(|dns| crate::WaitSource::Local(dns.waiter())),
        );
        sources
    }
}
