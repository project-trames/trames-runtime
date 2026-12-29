// SPDX-License-Identifier: GPL-3.0-or-later
//! Checked sockets with native and isolated userspace packet-stack backends.
#![no_std]
// Prove Send + Sync through the shared topology and mapped packet storage.
#![recursion_limit = "256"]
extern crate alloc;
// Hosted adapters still depend on std explicitly. No implicit std prelude.
#[cfg(not(target_os = "none"))]
extern crate std;
use trames_shared::prelude::*;
mod conntrack;
mod direct_dns;
mod dns;
#[cfg(target_os = "none")]
pub use dns::{
    guest_queue as dns_queue, Lookup as DnsLookup, Question as DnsQuestion, Queue as DnsQueue,
    Response as DnsResponse,
};
mod ethernet;
#[cfg(not(target_os = "none"))]
mod host_wait;
pub mod virtio;
#[cfg(not(target_os = "none"))]
pub use host_wait::{wait, wait_with_fds};
mod wait;
pub use virtualnet::WireQueueStats;
#[cfg(not(target_os = "none"))]
pub use virtualnet::{WireSource, WireWait};
pub use wait::WaitSource;
mod hybrid;
mod interfaces;
mod native;
pub use native::egress;
mod netdev;
mod netlink;
mod nftables;
pub use nftables::{legacy as xtables_abi, xt_revision};
mod packet_ring;
mod packet_socket;
mod protocol;
mod rtnetlink;
mod shared_state;
mod signal;
pub use signal::LinkSignal;
mod socket_filter;
mod socket_quota;
#[cfg(test)]
mod test_wait {
    pub fn readable(fd: impl trames_platform::fd::AsFd, timeout: u16) -> i32 {
        use trames_platform::fd::AsRawFd;
        let mut source = trames_platform::pollfd {
            fd: fd.as_fd().as_raw_fd(),
            events: trames_platform::POLLIN,
            revents: 0,
        };
        // SAFETY: one original borrowed resource, retained for the bounded wait.
        let result = unsafe { trames_platform::poll(&mut source, 1, i32::from(timeout)) };
        assert!(
            result >= 0,
            "native wait failed: {}",
            trames_shared::io::Error::last_os_error()
        );
        result
    }
}
pub use trames_kernel_net::{
    admission, batch, channel as local_channel, local_control, local_input, SocketCall,
    LOCAL_CONTROL_INLINE, MAX_RIGHTS,
};
pub mod tun;
pub use netdev::{Address as DeviceAddress, Device, DeviceKind, Ipv4Ingress, Route as DeviceRoute};
mod virtualnet;
use crate::shared_state::Cell;
use alloc::sync::Arc;
use core::{net::SocketAddr, time::Duration};
pub use ethernet::Frame as EthernetFrame;
pub use native::{
    decode_address, encode_address, DirectControl, DirectTcp, NetError, NetworkMode, Received,
    TcpLease, TcpPoll, MAX_BUFFER, MAX_TRANSFER, MSG_DONTWAIT, MSG_MORE, MSG_NOSIGNAL, MSG_OOB,
    MSG_PEEK, MSG_TRUNC,
};
pub use trames_tcpip_core::iface::TransportCounters;
#[cfg(not(target_os = "none"))]
pub use virtualnet::EthernetGateway;
pub use virtualnet::{
    ExternalLink, Fabric, LinkStats, LinkWait, NetworkInfo, NetworkStats, OffloadStats,
};
type Result<T> = core::result::Result<T, NetError>;
use trames_kernel_net::{linger_bytes, parse_linger};

#[derive(Clone)]
pub struct SocketInfo {
    /// Identity of the socket's creating network namespace, retained across setns.
    pub namespace_id: u64,
    pub family: u32,
    pub kind: u32,
    pub protocol: u32,
    pub state: u8,
    pub local: Option<SocketAddr>,
    pub peer: Option<SocketAddr>,
    pub tx_queue: Option<usize>,
    pub rx_queue: Option<usize>,
}
pub use trames_kernel_net::{
    address_bytes, parse_timeout, socket_timestamp, timeout_bytes, DatagramControl, ExtendedError,
    IpFields, PacketInfo, ReceiveControl, ReceivedIp, MAX_IP_CONTROL, MSG_ERRQUEUE,
};

pub use trames_kernel_net::{packet_control, IpSysctl, MessageProgress, ReceiveRecord};
use trames_kernel_net::{socket_buffer_size, IpSettings};

#[derive(Clone)]
pub struct Network(Backend, Arc<netlink::Namespace>);
#[derive(Clone)]
enum Backend {
    Native(native::Network),
    Virtual(virtualnet::Network),
}
impl Default for Network {
    fn default() -> Self {
        Self::new(NetworkMode::Off)
    }
}
impl Network {
    pub fn xtables_names(&self, family: u8) -> Vec<u8> {
        let firewall = self.1.graph.read().unwrap().firewall(self.namespace_id());
        firewall.legacy_names(family)
    }

    pub fn listen_backlog(&self, requested: u32) -> u32 {
        self.1.ip_settings.listen_backlog(requested)
    }
    pub fn ip_sysctl(&self, knob: IpSysctl) -> i32 {
        self.1.ip_settings.get(knob)
    }
    pub fn set_ip_sysctl(&self, knob: IpSysctl, value: i32) -> Result<()> {
        self.1.ip_settings.set(knob, value)?;
        if matches!(
            knob,
            IpSysctl::TcpRecovery | IpSysctl::TcpEcn | IpSysctl::TcpMtuProbing
        ) {
            if let Backend::Virtual(stack) = &self.0 {
                stack.update_tcp_policy(knob, &self.1.ip_settings);
            }
        }
        Ok(())
    }
    pub fn is_managed_uplink(&self) -> bool {
        self.1.graph.read().unwrap().managed(self.namespace_id())
    }
    pub fn stable_secret(&self, scope: u32) -> Result<core::net::Ipv6Addr> {
        self.1
            .graph
            .read()
            .unwrap()
            .stable_secret(self.namespace_id(), scope)
    }
    pub fn set_stable_secret(&self, scope: u32, secret: core::net::Ipv6Addr) -> Result<()> {
        self.1
            .edit_topology()
            .set_stable_secret(self.namespace_id(), scope, secret)
    }
    pub fn ipv6_knob(&self, scope: u32, knob: usize) -> Result<i32> {
        self.1
            .graph
            .read()
            .unwrap()
            .ipv6_knob(self.namespace_id(), scope, knob)
    }
    pub fn set_ipv6_knob(&self, scope: u32, knob: usize, value: i32) -> Result<()> {
        let changes =
            self.1
                .edit_topology()
                .set_ipv6_knob(self.namespace_id(), scope, knob, value)?;
        self.1.notify(changes);
        Ok(())
    }
    /// Admit the original packet stack before a namespace operation which
    /// may create its first route, tunnel or virtual socket. Construction can
    /// fail independently of contention. Native-only callers skip this path.
    pub fn with_packet_path<R>(
        &self,
        signal: &Arc<trames_shared::IoSignal>,
        run: impl FnOnce(&Self) -> Result<R>,
    ) -> core::result::Result<Result<R>, trames_shared::IoSubscription> {
        let fabric = match self.1.fabric.fabric() {
            Ok(fabric) => fabric,
            Err(error) => return Ok(Err(error)),
        };
        fabric.with_admission(signal, || {
            #[cfg(target_os = "none")]
            let _configuration = self.1.graph.reserve_on(signal)?;
            Ok(run(self))
        })?
    }
    /// Trusted embedder test/service mapping; never reachable from a guest syscall.
    pub fn map_host_ip(
        &self,
        virtual_ip: core::net::IpAddr,
        host_ip: core::net::IpAddr,
    ) -> Result<()> {
        let fabric = self.1.fabric.fabric()?;
        fabric.map_host_ip(virtual_ip, host_ip)
    }
    /// Host-authorized mapping on an existing private network, never a syscall.
    pub fn publish_port(&self, host: SocketAddr, port: u16, kind: u32) -> Result<()> {
        let Backend::Virtual(stack) = &self.0 else {
            return Err(NetError(95));
        };
        let info = stack.info();
        let guest = SocketAddr::new(
            if host.is_ipv4() {
                info.ipv4.into()
            } else {
                info.ipv6.into()
            },
            port,
        );
        stack.fabric().publish(host, guest, kind)
    }
    pub fn unpublish_port(&self, host: SocketAddr, kind: u32) -> Result<()> {
        let Backend::Virtual(stack) = &self.0 else {
            return Err(NetError(95));
        };
        stack.fabric().unpublish(host, kind)
    }
    /// Snapshot the live sockfs inodes in this network namespace. Endpoint
    /// locks are acquired by readers after releasing the membership lock.
    pub fn inet_inodes(&self) -> Vec<(u64, Arc<Socket>)> {
        self.1.inet_inodes.inspect(|table| {
            table
                .iter()
                .filter_map(|(&(id, _), weak)| weak.upgrade().map(|socket| (id, socket)))
                .collect()
        })
    }
    pub fn namespace_id(&self) -> u64 {
        self.1.id()
    }
    pub fn ping_range(&self) -> [u32; 2] {
        self.1.ping_range.get()
    }
    pub fn set_ping_range(&self, range: [u32; 2]) {
        self.1.ping_range.set(range);
    }
    pub fn unprivileged_port(&self) -> u16 {
        self.1.ip_settings.ports.unprivileged()
    }
    pub fn set_unprivileged_port(&self, port: u16) -> Result<()> {
        self.1.ip_settings.ports.set_unprivileged(port)
    }
    pub fn has_guest_transport(&self) -> bool {
        matches!(self.0, Backend::Virtual(_))
    }
    pub fn local_port_range(&self) -> [u16; 2] {
        self.1.ip_settings.ports.range()
    }
    pub fn set_local_port_range(&self, low: u16, high: u16) -> Result<()> {
        if !self.has_guest_transport() {
            return Err(NetError(95));
        }
        self.1.ip_settings.ports.set_range(low, high)
    }
    pub fn tcp_sack(&self) -> Result<bool> {
        let Backend::Virtual(stack) = &self.0 else {
            return Err(NetError(95));
        };
        stack.tcp_sack()
    }
    pub fn set_tcp_sack(&self, enabled: bool) -> Result<()> {
        let Backend::Virtual(stack) = &self.0 else {
            return Err(NetError(95));
        };
        stack.set_tcp_sack(enabled)
    }
    /// A new Linux network namespace starts with an unconfigured, down lo and
    /// no external devices. Its stack never binds a host listener.
    pub fn protocol(&self) -> Arc<dyn trames_shared::Protocol> {
        self.1.driver.clone()
    }
    pub fn isolated(&self) -> Result<Self> {
        self.new_isolated(None)
    }
    /// Retain the creator's accounting receipt through final socket teardown.
    pub fn isolated_with_owner(&self, owner: Arc<dyn Send + Sync>) -> Result<Self> {
        self.new_isolated(Some(owner))
    }
    fn new_isolated(&self, owner: Option<Arc<dyn Send + Sync>>) -> Result<Self> {
        let mode = match &self.0 {
            Backend::Native(n) => n.mode(),
            Backend::Virtual(n) => n.mode(),
        };
        let loopback = Arc::new(netdev::Loopback::new(false));
        let namespace = Arc::new(self.1.isolated(loopback, owner));
        let stack = namespace.initialize_stack(mode)?;
        namespace.nft_packet_hooks.set(true);
        Ok(Self(Backend::Virtual(stack), namespace))
    }
    pub fn devices(&self) -> Vec<Device> {
        self.1.refresh_native();
        self.1.graph.read().unwrap().devices(self.namespace_id())
    }
    pub fn set_device_up(&self, index: u32, up: bool) -> Result<()> {
        self.configure_device(index, None, Some(up), None)
    }
    pub fn configure_device(
        &self,
        index: u32,
        name: Option<&[u8]>,
        up: Option<bool>,
        mtu: Option<u32>,
    ) -> Result<()> {
        self.update_link(|graph, ns| graph.device(ns, index), name, up, mtu, None)
    }
    pub fn set_tx_queue_len(&self, name: &[u8], length: i32) -> Result<()> {
        self.update_link(
            |graph, ns| graph.named(ns, name),
            None,
            None,
            None,
            Some(length),
        )
    }
    fn update_link(
        &self,
        lookup: impl FnOnce(&netdev::Topology, u64) -> Result<Device>,
        name: Option<&[u8]>,
        up: Option<bool>,
        mtu: Option<u32>,
        queue: Option<i32>,
    ) -> Result<()> {
        if self.1.native.get().is_some() {
            self.1.root_stack()?;
        }
        let changes = {
            let ns = self.namespace_id();
            let mut graph = self.1.edit_topology();
            let before = lookup(&graph, ns)?;
            let index = before.index;
            let length = queue
                .map(u32::try_from)
                .transpose()
                .map_err(|_| NetError(22))?;
            let mut changes =
                graph.change_link(ns, index, name, None, up, None, None, length, mtu)?;
            let after = graph.device(ns, index)?;
            if before.same_link_configuration(&after) {
                return Ok(());
            }
            changes.push((ns, 16, 1, rtnetlink::link_data(&graph, &after)));
            changes
        };
        self.1.notify(changes);
        Ok(())
    }
    pub fn loopback_up(&self) -> bool {
        self.1.loopback_up()
    }
    pub fn set_loopback_up(&self, up: bool) -> Result<()> {
        if self.1.loopback.is_none() {
            return if up { Ok(()) } else { Err(NetError(95)) };
        }
        self.set_device_up(1, up)
    }
    pub fn new(mode: NetworkMode) -> Self {
        Self::with_native(mode, netlink::Namespace::default())
    }
    fn with_native(mode: NetworkMode, namespace: netlink::Namespace) -> Self {
        let native = native::Network::new(mode);
        let namespace = Arc::new(namespace);
        namespace.graph.write().unwrap().add_space(
            namespace.id(),
            namespace.loopback.clone(),
            native.info(),
            namespace.ip_settings.clone(),
        );
        namespace
            .native
            .set(native.clone())
            .ok()
            .expect("new native namespace");
        namespace.refresh_native();
        Self(Backend::Native(native), namespace)
    }
    /// Configurable guest IP link with the existing userspace/native gateway;
    /// host interface addresses and routes remain outside guest control.
    pub fn managed_uplink(mode: NetworkMode) -> Result<Self> {
        let mut namespace = netlink::Namespace::default();
        namespace.loopback = Some(Arc::new(netdev::Loopback::new(true)));
        let network = Self::with_native(mode, namespace);
        network.1.graph.write().unwrap().manage_uplink(
            network.namespace_id(),
            matches!(mode, NetworkMode::Full | NetworkMode::Outbound),
        );
        let stack = network.1.root_stack()?;
        Ok(Self(Backend::Virtual(stack), network.1))
    }
    pub fn set_device_ipv4(
        &self,
        index: u32,
        address: Option<core::net::Ipv4Addr>,
        prefix: Option<u8>,
    ) -> Result<()> {
        let changes = {
            let mut graph = self.1.edit_topology();
            let before = graph.device(self.namespace_id(), index)?;
            graph.ioctl_ipv4(self.namespace_id(), index, address, prefix)?;
            let after = graph.device(self.namespace_id(), index)?;
            let mut changes = Vec::new();
            rtnetlink::address_changes(&before, &after, &mut changes);
            changes
        };
        self.1.notify(changes);
        Ok(())
    }
    pub fn virtual_network(fabric: &Fabric, id: u8, mode: NetworkMode) -> Result<Self> {
        let stack = fabric.environment(id, mode)?;
        let mut namespace = netlink::Namespace::default();
        namespace.loopback = Some(stack.loopback());
        let namespace = Arc::new(namespace);
        namespace.fabric.install(fabric.clone());
        fabric.bind_driver(&namespace.fabric.changed);
        namespace.nft_packet_hooks.set(false);
        namespace.graph.write().unwrap().add_space(
            namespace.id(),
            namespace.loopback.clone(),
            (!stack.is_isolated()).then(|| stack.info()),
            namespace.ip_settings.clone(),
        );
        namespace
            .stack
            .set(stack.clone())
            .ok()
            .expect("new explicit fabric namespace stack");
        stack.attach_routing(netdev::View {
            graph: namespace.graph.clone(),
            namespace: namespace.id(),
            ip_settings: namespace.ip_settings.clone(),
        })?;
        namespace.nft_packet_hooks.set(true);
        Ok(Self(Backend::Virtual(stack), namespace))
    }
    pub fn ipv4_ingress(&self, scope: u32, flag: Ipv4Ingress) -> Result<bool> {
        self.1
            .graph
            .read()
            .unwrap()
            .ipv4_ingress(self.namespace_id(), scope, flag)
    }
    pub fn set_ipv4_ingress(&self, scope: u32, flag: Ipv4Ingress, enabled: bool) -> Result<()> {
        self.1
            .edit_topology()
            .set_ipv4_ingress(self.namespace_id(), scope, flag, enabled)
    }
    pub fn forwarding(&self, ipv6: bool) -> bool {
        self.1
            .graph
            .read()
            .unwrap()
            .forwarding(self.namespace_id(), ipv6)
    }
    pub fn set_forwarding(&self, ipv6: bool, enabled: bool) {
        self.1
            .edit_topology()
            .set_forwarding(self.namespace_id(), ipv6, enabled);
    }
    pub fn bridge_filter(&self, ipv6: bool) -> bool {
        self.1
            .graph
            .read()
            .unwrap()
            .bridge_filter(self.namespace_id(), ipv6)
    }
    pub fn set_bridge_filter(&self, ipv6: bool, enabled: bool) {
        self.1
            .edit_topology()
            .set_bridge_filter(self.namespace_id(), ipv6, enabled);
    }
    pub fn routes(&self) -> Vec<DeviceRoute> {
        self.1.refresh_native();
        self.1.graph.read().unwrap().routes(self.namespace_id())
    }
    pub fn device_carrier(&self, d: &Device) -> bool {
        self.1.graph.read().unwrap().carrier(d)
    }
    pub fn live_sockets(&self) -> usize {
        self.1.socket_count.live()
    }
    pub fn info(&self) -> Option<NetworkInfo> {
        self.1.refresh_native();
        match &self.0 {
            Backend::Native(n) => n.info(),
            Backend::Virtual(n) => (!n.is_isolated()).then(|| n.info()),
        }
    }
    /// Counters describe the guest transport in this namespace. Native host
    /// traffic has no per-guest protocol counters.
    pub fn transport_counters(&self) -> Option<(TransportCounters, usize)> {
        match &self.0 {
            Backend::Virtual(stack) => stack.transport_counters(),
            Backend::Native(_) => None,
        }
    }
    pub fn links(&self) -> Option<[LinkStats; 2]> {
        match &self.0 {
            Backend::Native(n) => Some(n.links()),
            Backend::Virtual(n) => Some(n.links()),
        }
    }
    pub fn finish(&self) {
        if let Some(stack) = self.1.stack.get() {
            stack.finish_session();
        } else if let Backend::Virtual(n) = &self.0 {
            n.finish_session();
        }
    }
    pub fn socket(&self, family: u32, kind: u32, protocol: u32) -> Result<Arc<Socket>> {
        let reservation = self.1.socket_count.reserve()?;
        if family == 17 {
            return Ok(Socket::wrap(
                SocketBackend::Packet(packet_socket::Socket::new(self.1.clone(), kind, protocol)?),
                self.1.clone(),
                reservation,
                kind,
                false,
            ));
        }
        if family == 16 {
            return Ok(Socket::wrap(
                SocketBackend::Netlink(netlink::Socket::new(
                    self.1.clone(),
                    self.info(),
                    kind,
                    protocol,
                )?),
                self.1.clone(),
                reservation,
                kind,
                false,
            ));
        }
        let backend = match &self.0 {
            // Raw transports and ICMP keep the Linux packet/option ABI even
            // on host-backed networks. The gateway still uses unprivileged
            // native echo sockets for external ICMP, without host raw sockets.
            // In particular, Darwin's datagram ICMP framing and lack of Linux
            // RECVERR options must not leak into Debian's ping socket.
            Backend::Native(_)
                if admission::Internet::new(family, kind, protocol)?
                    .transport
                    .packet_stack() =>
            {
                SocketBackend::Virtual(self.1.root_stack()?.socket(family, kind, protocol)?)
            }
            Backend::Native(n) => SocketBackend::Hybrid(hybrid::Socket::new(
                n.clone(),
                self.1.clone(),
                family,
                kind,
                protocol,
            )?),
            Backend::Virtual(n) => SocketBackend::Virtual(n.socket(family, kind, protocol)?),
        };
        let socket = Socket::wrap(
            backend,
            self.1.clone(),
            reservation,
            kind,
            kind & 0xf == 2 && matches!((family, protocol), (2, 1) | (10, 58)),
        );
        if family == 10 && matches!(kind, 1 | 2) && self.ip_sysctl(IpSysctl::BindV6Only) != 0 {
            socket.set_option_bytes(41, 26, &1i32.to_ne_bytes())?;
        }
        Ok(socket)
    }
}
/// Closing task's wait for acknowledgement of the original stream's FIN.
pub struct TcpLinger {
    socket: Arc<virtualnet::Socket>,
    deadline: trames_shared::time::Instant,
}
impl TcpLinger {
    pub fn ready(&self) -> bool {
        trames_shared::time::Instant::now() >= self.deadline || self.socket.linger_done()
    }
    pub fn deadline(&self) -> trames_shared::time::Instant {
        self.deadline
            .min(trames_shared::time::Instant::now() + self.socket.fabric().next_wait())
    }
    pub fn subscribe(
        &self,
        signal: &Arc<trames_shared::IoSignal>,
    ) -> Option<trames_shared::IoSubscription> {
        self.socket.subscribe_tcp_ready(signal)
    }
}
pub struct Socket {
    proc_inode: trames_shared::Published<(u64, usize)>,
    inode_owner: Cell<u64>,
    // Immutable ABI type, retained across native/virtual endpoint transitions.
    kind: u32,
    ping: bool,
    // Serializes endpoint/control transitions, while ordinary data operations
    // can run concurrently. Cached native byte capabilities bypass this gate.
    operation: trames_shared::access::Operations,
    backend: SocketBackend,
    namespace: Arc<netlink::Namespace>,
    timeouts: trames_shared::state::Slot<[Option<Duration>; 2]>,
    // Drop after the backend and namespace; the lease itself contains no Arc.
    _reservation: socket_quota::Reservation,
    changed: Arc<trames_shared::Readiness>,
}
/// A single sendmmsg turn on a virtual UDP socket. Messages still enter
/// the original socket independently. No socket or fabric lock is held
/// across user memory access. Drop also covers partial calls and faults.
pub struct UdpSendBatch<'a> {
    socket: &'a Socket,
    guest: &'a virtualnet::Socket,
    pending: usize,
    bytes: usize,
}
impl UdpSendBatch<'_> {
    pub fn send(
        &mut self,
        bytes: &[u8],
        flags: u32,
        destination: Option<SocketAddr>,
        control: DatagramControl,
    ) -> Result<usize> {
        if self.pending >= 16 || self.bytes.saturating_add(bytes.len()) > 32768 {
            self.flush();
        }
        let sent = self
            .socket
            .send_datagram_inner(bytes, flags, destination, control, true)?;
        self.pending += 1;
        self.bytes += sent;
        Ok(sent)
    }
    pub fn flush(&mut self) {
        if self.pending != 0 {
            self.pending = 0;
            self.bytes = 0;
            self.guest.flush_udp_batch();
        }
    }
}
impl Drop for UdpSendBatch<'_> {
    fn drop(&mut self) {
        self.flush();
    }
}
enum SocketBackend {
    Packet(Arc<packet_socket::Socket>),
    Hybrid(Arc<hybrid::Socket>),
    Netlink(Arc<netlink::Socket>),
    Native(Arc<native::Socket>),
    Virtual(Arc<virtualnet::Socket>),
}
macro_rules! delegate {
    ($gate:ident, $name:ident($($arg:ident:$ty:ty),*) -> $ret:ty) => {
        pub fn $name(&self,$($arg:$ty),*) -> $ret {
            let _operation = self.operation.$gate();
            match &self.backend {SocketBackend::Packet(s)=>s.$name($($arg),*), SocketBackend::Hybrid(s)=>s.$name($($arg),*), SocketBackend::Native(s)=>s.$name($($arg),*),SocketBackend::Virtual(s)=>s.$name($($arg),*), SocketBackend::Netlink(s)=>s.$name($($arg),*) }
        }
    }
}
impl Drop for Socket {
    fn drop(&mut self) {
        if let Some(inode) = self.proc_inode.get() {
            self.namespace.inet_inodes.edit(|t| t.remove(inode));
        }
    }
}
impl Socket {
    /// Enter one synchronous data turn. Return the subscription to the
    /// scheduler on contention, before invoking any transport method.
    pub fn with_data<R>(
        &self,
        signal: &Arc<trames_shared::IoSignal>,
        run: impl FnOnce(&Self) -> R,
    ) -> core::result::Result<R, trames_shared::IoSubscription> {
        if self.may_bind() {
            return self.with_control(signal, run);
        }
        self.operation
            .with_data(signal, || self.with_transport(signal, false, run))?
    }
    /// Exclusive control turns include bind, connect, option and ownership
    /// changes. The closure returns before a task can give up its stack.
    pub fn with_control<R>(
        &self,
        signal: &Arc<trames_shared::IoSignal>,
        run: impl FnOnce(&Self) -> R,
    ) -> core::result::Result<R, trames_shared::IoSubscription> {
        self.operation
            .with_control(signal, || self.with_transport(signal, true, run))?
    }
    // Enter the socket before the packet stack. Every subsequent step is
    // nonblocking. A miss drops earlier permits before returning a waiter.
    // A native stream without packet policy never needs fabric custody.
    fn with_transport<R>(
        &self,
        signal: &Arc<trames_shared::IoSignal>,
        control: bool,
        run: impl FnOnce(&Self) -> R,
    ) -> core::result::Result<R, trames_shared::IoSubscription> {
        let group = &self.namespace.fabric;
        let fabric = match &self.backend {
            SocketBackend::Virtual(socket) => Some(socket.fabric()),
            SocketBackend::Packet(_) => group.installed().cloned(),
            SocketBackend::Netlink(_) if control => group.installed().cloned(),
            SocketBackend::Hybrid(socket) if control || socket.can_use_fabric() => {
                group.installed().cloned()
            }
            SocketBackend::Native(_) if control => group.installed().cloned(),
            _ => None,
        };
        let enter = || {
            let _receiver = match &self.backend {
                SocketBackend::Packet(socket) => Some(socket.admit_on(signal)?),
                _ => None,
            };
            #[cfg(target_os = "none")]
            {
                self.with_resources(signal, control, fabric.is_some(), run)
            }
            #[cfg(not(target_os = "none"))]
            {
                Ok(run(self))
            }
        };
        if !control {
            let local = match &self.backend {
                SocketBackend::Virtual(socket) => socket.admit_local_tcp(signal)?,
                SocketBackend::Hybrid(socket) if socket.uses_guest_transport() => {
                    match socket.active_guest() {
                        Some(guest) => guest.admit_local_tcp(signal)?,
                        None => None,
                    }
                }
                _ => None,
            };
            if let Some(_turn) = local {
                return enter();
            }
        }
        match &fabric {
            Some(fabric) => fabric.with_admission(signal, enter)?,
            None => enter(),
        }
    }
    #[cfg(target_os = "none")]
    fn with_resources<R>(
        &self,
        signal: &Arc<trames_shared::IoSignal>,
        control: bool,
        in_fabric: bool,
        run: impl FnOnce(&Self) -> R,
    ) -> core::result::Result<R, trames_shared::IoSubscription> {
        let ns = &self.namespace;
        // Link changes and multicast fanout can visit other namespaces and
        // reply queues. Reserve the original topology before the first edit.
        if let SocketBackend::Netlink(socket) = &self.backend {
            if control {
                let _edit = ns.graph.reserve_on(signal)?;
                return Ok(run(self));
            }
            let _view = ns.graph.read_on(signal)?;
            let _queue = socket.reserve_replies(signal)?;
            return Ok(run(self));
        }
        let view = ns.graph.read_on(signal)?;
        if matches!(self.backend, SocketBackend::Packet(_)) {
            return Ok(run(self));
        }
        let rules = view.firewall(ns.id());
        let _writer = control.then(|| rules.reserve_on(signal)).transpose()?;
        let _reader = (!control).then(|| rules.read_on(signal)).transpose()?;
        // Test the selector only after pinning the rules. Otherwise a
        // concurrently installed filter could send an unadmitted native
        // stream through a peer namespace while its driver is running.
        if !control && !rules.has_rules() {
            return Ok(run(self));
        }
        let track = || {
            let connections = view.connections(ns.id());
            let _tracking = connections.reserve_on(signal)?;
            Ok(run(self))
        };
        if !in_fabric {
            if let Some(fabric) = ns.fabric.installed() {
                return fabric.with_admission(signal, track)?;
            }
        }
        track()
    }
    fn may_bind(&self) -> bool {
        matches!(&self.backend,SocketBackend::Hybrid(socket) if socket.may_bind())
    }
    fn with_send<R>(&self, send: impl FnOnce() -> R) -> R {
        if self.may_bind() {
            let _operation = self.operation.write();
            send()
        } else {
            let _operation = self.operation.read_recursive();
            send()
        }
    }
    fn firewall(&self) -> Arc<nftables::Firewall> {
        self.namespace
            .graph
            .read()
            .unwrap()
            .firewall(self.namespace.id())
    }

    pub fn xtables_get(
        &self,
        family: u8,
        option: u32,
        header: &[u8],
        len: usize,
    ) -> Result<Vec<u8>> {
        self.firewall().legacy_get(family, option, header, len)
    }

    pub fn xtables_replace(
        &self,
        family: u8,
        image: &[u8],
        counters: impl FnOnce(u64, &[u8]) -> Result<()>,
    ) -> Result<()> {
        self.firewall().legacy_replace(family, image, counters)
    }

    pub fn xtables_add_counters(&self, family: u8, bytes: &[u8]) -> Result<()> {
        self.firewall().legacy_add_counters(family, bytes)
    }

    pub fn original_destination(&self, family: u8) -> Result<SocketAddr> {
        let info = self.info().ok_or(NetError(92))?;
        if !matches!(info.protocol, 6 | 132) && (info.kind != 1 || info.protocol != 0) {
            return Err(NetError(92));
        }
        let address = |address: Option<SocketAddr>| {
            let address = address.ok_or(NetError(2))?;
            match (family, address) {
                (2, SocketAddr::V4(_)) | (10, SocketAddr::V6(_)) => Ok(address),
                (2, SocketAddr::V6(v6)) => v6
                    .ip()
                    .to_ipv4_mapped()
                    .map(|ip| (ip, v6.port()).into())
                    .ok_or(NetError(2)),
                _ => Err(NetError(2)),
            }
        };
        let key = conntrack::Key {
            protocol: if info.protocol == 132 { 132 } else { 6 },
            tuple: virtualnet::packet::Tuple {
                source: address(info.local)?,
                destination: address(info.peer)?,
            },
        };
        let connections = self
            .namespace
            .graph
            .read()
            .unwrap()
            .connections(self.namespace.id());
        let result = connections
            .lock()
            .unwrap()
            .original_destination(key)
            .ok_or(NetError(2));
        result
    }

    /// Called once for a fresh file description, including accepted sockets.
    pub fn publish_inode(self: &Arc<Self>, id: u64, owner: (u32, u32)) {
        self.initialize_inode_owner(owner.0, owner.1);
        if matches!(
            self.backend,
            SocketBackend::Packet(_) | SocketBackend::Netlink(_)
        ) {
            return;
        }
        // Embedders may attach separate file-ID allocators to the same stack.
        let key = (id, Arc::as_ptr(self) as usize);
        self.proc_inode.set(key).expect("new socket inode");
        let weak = Arc::downgrade(self);
        self.namespace
            .inet_inodes
            .edit(|t| t.insert(key, weak.clone()));
    }
    pub fn inode_owner(&self) -> [u32; 2] {
        let v = self.inode_owner.get();
        [v as u32, (v >> 32) as u32]
    }
    /// Set the fresh sockfs inode's creator, before publishing the descriptor.
    /// Accepted transport routing UID is inherited separately from its listener.
    pub fn initialize_inode_owner(&self, uid: u32, gid: u32) {
        self.inode_owner.set(uid as u64 | ((gid as u64) << 32));
    }
    /// Serialize the actual inode metadata change and its Linux sk_uid update
    /// on this socket's existing control gate, without a service thread.
    pub fn chown(
        &self,
        uid: u32,
        gid: u32,
        authorize: impl FnOnce([u32; 2]) -> Result<()>,
    ) -> Result<()> {
        let _operation = self.operation.write();
        let mut owner = self.inode_owner();
        authorize(owner)?;
        if uid != u32::MAX {
            self.set_owner_uid(uid);
            owner[0] = uid;
        }
        if gid != u32::MAX {
            owner[1] = gid;
        }
        self.initialize_inode_owner(owner[0], owner[1]);
        Ok(())
    }
    pub fn set_owner_uid(&self, uid: u32) {
        match &self.backend {
            SocketBackend::Virtual(socket) => socket.set_owner_uid(uid),
            SocketBackend::Hybrid(socket) => socket.set_owner_uid(uid),
            _ => {}
        }
    }
    fn wrap(
        backend: SocketBackend,
        namespace: Arc<netlink::Namespace>,
        reservation: socket_quota::Reservation,
        kind: u32,
        ping: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            proc_inode: Default::default(),
            inode_owner: Cell::new(0),
            kind: kind & 0xf,
            ping,
            operation: Default::default(),
            backend,
            namespace,
            timeouts: Default::default(),
            _reservation: reservation,
            changed: Arc::default(),
        })
    }
    pub fn is_guest_tcp(&self) -> bool {
        self.is_stream()
            && match &self.backend {
                SocketBackend::Virtual(_) => true,
                SocketBackend::Hybrid(socket) => socket.uses_guest_transport(),
                _ => false,
            }
    }
    /// The pipe splice write path submits the reserved pipe prefix as one message.
    pub fn is_inet_message(&self) -> bool {
        matches!(self.kind, 2 | 3)
            && !matches!(
                self.backend,
                SocketBackend::Netlink(_) | SocketBackend::Packet(_)
            )
    }
    pub fn datagram_limit(&self) -> Option<usize> {
        if self.is_stream() {
            None
        } else if self.ping {
            Some(u16::MAX as usize)
        } else {
            Some(MAX_TRANSFER)
        }
    }
    pub fn is_stream(&self) -> bool {
        self.kind == 1
    }
    /// Connected-native transport capability with the original live policy.
    /// Ordinary snapshots stay weak; accepted calls retain the actual socket.
    pub fn quiescent_tcp(&self) -> bool {
        let _operation = self.operation.observe();
        match &self.backend {
            SocketBackend::Native(s) => s.quiescent_tcp(),
            SocketBackend::Hybrid(s) => s.quiescent_tcp(),
            _ => false,
        }
    }
    pub fn idle_tcp(&self) -> bool {
        let _operation = self.operation.observe();
        match &self.backend {
            SocketBackend::Native(socket) => socket.idle_tcp(),
            SocketBackend::Hybrid(socket) => socket.idle_tcp(),
            _ => false,
        }
    }
    pub fn direct_control(&self) -> Option<DirectControl> {
        let _operation = self.operation.observe();
        let mut control = match &self.backend {
            SocketBackend::Native(s) => s.direct_control(),
            SocketBackend::Hybrid(s) => s.direct_control(),
            _ => None,
        }?;
        control.timeouts = self.io_timeouts();
        Some(control)
    }
    /// Native control stays on the same endpoint while the operation runs.
    /// The full socket, not a publication mirror, owns control transitions.
    pub fn with_direct_control<T>(&self, operation: impl FnOnce(&DirectControl) -> T) -> Option<T> {
        let _operation = self.operation.read_recursive();
        let control = self.direct_control()?;
        let _lease = control.retain().ok()?;
        Some(operation(&control))
    }
    /// Weak byte capability from original stream metadata. Files may hold
    /// membership during admission, so never query the host or wait on a
    /// control turn here. An unselected hybrid path stays on full socket I/O.
    pub fn direct_tcp(&self) -> Option<DirectTcp> {
        match &self.backend {
            SocketBackend::Native(s) => s.direct_tcp(),
            SocketBackend::Hybrid(s) => s.direct_tcp(),
            _ => None,
        }
    }
    /// Guest socket timeouts are enforced by the virtual task scheduler; host
    /// sockets remain nonblocking. The shared socket owns them across dup/fork.
    pub fn set_io_timeout(&self, receive: bool, timeout: Option<Duration>) {
        let _operation = self.operation.write();
        self.timeouts
            .with(|values| values[usize::from(receive)] = timeout);
    }
    pub fn io_timeout(&self, receive: bool) -> Option<Duration> {
        self.io_timeouts()[usize::from(receive)]
    }
    pub fn io_timeouts(&self) -> [Option<Duration>; 2] {
        self.timeouts.get()
    }
    pub fn poll_epoch(&self) -> Option<[u64; 2]> {
        let _operation = self.operation.observe();
        match &self.backend {
            SocketBackend::Packet(s) => Some(s.poll_epoch()),
            SocketBackend::Netlink(s) => Some(s.poll_epoch()),
            SocketBackend::Native(s) => s.poll_epoch(),
            SocketBackend::Hybrid(s) => s.poll_epoch(),
            SocketBackend::Virtual(s) => Some(s.poll_epoch()),
        }
    }
    /// Capture the readiness mask and both edge counters in the same
    /// transport turn. A native descriptor may have no software counters.
    pub fn poll_state(&self, events: u16) -> Result<(u16, [u64; 2])> {
        self.sample_poll(events, true)
    }

    /// A notification predicate must only sample transport readiness. Driving
    /// the fabric here would publish fresh notifications to this same waiter.
    pub fn peek_poll(&self, events: u16) -> Result<(u16, [u64; 2])> {
        self.sample_poll(events, false)
    }

    fn sample_poll(&self, events: u16, drive: bool) -> Result<(u16, [u64; 2])> {
        let _operation = self.operation.observe();
        match &self.backend {
            SocketBackend::Virtual(s) => s.sample_poll(events, drive),
            SocketBackend::Hybrid(s) => s.sample_poll(events, drive),
            SocketBackend::Native(s) => Ok((s.poll(events)?, s.poll_epoch().unwrap_or_default())),
            SocketBackend::Packet(s) => Ok((s.poll(events)?, s.poll_epoch())),
            SocketBackend::Netlink(s) => Ok((s.poll(events)?, s.poll_epoch())),
        }
    }
    /// Timer of the original packet stack without duplicating native FDs.
    pub fn wait_delay(&self) -> Option<Duration> {
        let _operation = self.operation.observe();
        // A live protocol driver owns retransmissions and link progress.
        // TCP observers cover accept, connect, data, write space and close.
        // Keep the standalone fallback for transports without full edges.
        let delay =
            |fabric: Fabric| (self.kind != 1 || !fabric.driven()).then(|| fabric.next_wait());
        match &self.backend {
            SocketBackend::Packet(socket) => socket.wait_delay(),
            SocketBackend::Native(socket) => socket.dns_delay(),
            SocketBackend::Hybrid(socket) => {
                let (native, fabric) = socket.waiters(5);
                native
                    .and_then(|(s, _)| s.dns_delay())
                    .into_iter()
                    .chain(fabric.and_then(delay))
                    .min()
            }
            SocketBackend::Virtual(socket) => delay(socket.fabric()),
            _ => None,
        }
    }
    /// Queue transitions complement the existing protocol timers and native FDs.
    pub fn subscribe_io_ready(
        &self,
        signal: &Arc<trames_shared::IoSignal>,
        read: bool,
    ) -> Option<trames_shared::IoSubscription> {
        if self.kind == 1 {
            return match &self.backend {
                SocketBackend::Virtual(s) => s.subscribe_tcp_ready(signal),
                SocketBackend::Hybrid(s) => s.subscribe_tcp_ready(signal),
                _ => None,
            };
        }
        if read {
            self.subscribe_udp_readable(signal)
        } else {
            None
        }
    }
    /// Additional receive edge for the guest packet stack. Native FDs and
    /// protocol deadlines remain independent sources for the same operation.
    pub fn subscribe_udp_readable(
        &self,
        signal: &Arc<trames_shared::IoSignal>,
    ) -> Option<trames_shared::IoSubscription> {
        match &self.backend {
            SocketBackend::Virtual(socket) => socket.subscribe_udp_readable(signal),
            SocketBackend::Hybrid(socket) => socket.subscribe_udp_readable(signal),
            _ => None,
        }
    }
    pub fn subscribe_changes(
        &self,
        signal: &Arc<trames_shared::IoSignal>,
    ) -> trames_shared::IoSubscription {
        self.changed.subscribe(signal)
    }
    /// Identity of the original event-source selection, not a data epoch.
    pub fn wait_revision(&self) -> u64 {
        match &self.backend {
            SocketBackend::Hybrid(socket) => socket.wait_revision(),
            SocketBackend::Native(socket) => socket.wait_revision(),
            SocketBackend::Virtual(socket) => socket.fabric().revision(),
            _ => 0,
        }
    }
    /// Rearm event observers after the transport operation has returned.
    pub fn publish_changes(&self) {
        self.changed.notify_atomic();
    }
    pub fn info(&self) -> Option<SocketInfo> {
        let _operation = self.operation.observe();
        let mut info = match &self.backend {
            SocketBackend::Hybrid(s) => Some(s.info()),
            SocketBackend::Virtual(s) => Some(s.info()),
            SocketBackend::Native(s) => Some(s.info()),
            SocketBackend::Packet(_) | SocketBackend::Netlink(_) => None,
        }?;
        info.namespace_id = self.namespace.id();
        Some(info)
    }
    pub fn at_mark(&self) -> Result<bool> {
        if self.kind != 1 {
            return Err(NetError(25));
        }
        match &self.backend {
            SocketBackend::Native(s) => s.at_mark(),
            SocketBackend::Virtual(s) => s.at_mark(),
            SocketBackend::Hybrid(s) => s.at_mark(),
            _ => Err(NetError(25)),
        }
    }
    pub fn tcp_readable_bytes(&self) -> Result<Option<usize>> {
        if self.kind == 1 {
            self.readable_bytes()
        } else {
            Ok(None)
        }
    }
    pub fn readable_bytes(&self) -> Result<Option<usize>> {
        if !matches!(self.kind, 1 | 2) {
            return Ok(None);
        }
        let _operation = self.operation.observe();
        match &self.backend {
            SocketBackend::Native(s) if self.kind == 2 => s.datagram_readable_bytes().map(Some),
            SocketBackend::Hybrid(s) if self.kind == 2 => s.datagram_readable_bytes().map(Some),
            SocketBackend::Virtual(s) if self.kind == 2 => {
                Ok(Some(s.next_datagram_len(None)?.unwrap_or(0)))
            }
            SocketBackend::Native(s) => s.tcp_readable_bytes().map(Some),
            SocketBackend::Hybrid(s) => s.tcp_readable_bytes().map(Some),
            SocketBackend::Virtual(s) => s.tcp_readable_bytes().map(Some),
            _ => Ok(None),
        }
    }
    pub fn last_packet_ns(&self) -> Result<u64> {
        match &self.backend {
            SocketBackend::Virtual(s) => s.last_packet_ns(),
            SocketBackend::Hybrid(s) => s.last_packet_ns(),
            SocketBackend::Packet(s) => s.last_packet_ns(),
            _ => Err(NetError(25)),
        }
    }
    pub fn into_linger(self) -> Option<TcpLinger> {
        let socket = match &self.backend {
            SocketBackend::Virtual(s) => s.clone(),
            SocketBackend::Hybrid(s) => s.active_guest()?,
            _ => return None,
        };
        let deadline = trames_shared::time::Instant::now() + socket.start_linger()?;
        let wait = TcpLinger { socket, deadline };
        (!wait.ready()).then_some(wait)
    }
    pub fn linger(&self) -> Result<[u8; 8]> {
        let _operation = self.operation.observe();
        match &self.backend {
            SocketBackend::Native(s) => s.linger(),
            SocketBackend::Hybrid(s) => s.linger(),
            SocketBackend::Virtual(s) => s.linger(),
            SocketBackend::Packet(s) => Ok(s.linger()),
            _ => Err(NetError(92)),
        }
    }
    pub fn set_bound_device(&self, name: &[u8], can_rebind: bool) -> Result<()> {
        let _operation = self.operation.write();
        match &self.backend {
            SocketBackend::Virtual(s) => s.bind_device(name, can_rebind),
            SocketBackend::Hybrid(s) => s.set_bound_device(name, can_rebind),
            _ => Err(NetError(92)),
        }
    }
    pub fn bound_device_name(&self) -> Result<Vec<u8>> {
        match &self.backend {
            SocketBackend::Virtual(s) => s.bound_device_name(),
            SocketBackend::Hybrid(s) => s.bound_device_name(),
            _ => Err(NetError(92)),
        }
    }
    pub fn congestion_name(&self) -> Result<[u8; 16]> {
        let _operation = self.operation.read_recursive();
        match &self.backend {
            SocketBackend::Hybrid(s) => s.congestion_name(),
            SocketBackend::Virtual(s) => s.congestion_name(),
            _ => Err(NetError(92)),
        }
    }
    pub fn icmp6_filter(&self) -> Result<[u8; 32]> {
        let _operation = self.operation.read_recursive();
        match &self.backend {
            SocketBackend::Native(socket) => socket.icmp6_filter(),
            SocketBackend::Virtual(socket) => socket.icmp6_filter(),
            SocketBackend::Hybrid(socket) => socket.icmp6_filter(),
            _ => Err(NetError(95)),
        }
    }
    /// Full Linux SO_MAX_PACING_RATE value for a 64-bit getsockopt.
    pub fn max_pacing_rate(&self) -> Result<u64> {
        let _operation = self.operation.read_recursive();
        match &self.backend {
            SocketBackend::Virtual(socket) => socket.max_pacing_rate(),
            SocketBackend::Hybrid(socket) => socket.max_pacing_rate(),
            _ => Err(NetError(92)),
        }
    }
    pub fn tcp_info(&self) -> Result<[u8; 104]> {
        let _operation = self.operation.read_recursive();
        match &self.backend {
            SocketBackend::Native(socket) => socket.tcp_info(),
            SocketBackend::Virtual(socket) => socket.tcp_info(),
            SocketBackend::Hybrid(socket) => socket.tcp_info(),
            _ => Err(NetError(95)),
        }
    }
    /// Imported classic BPF only, never a guest sock_fprog pointer.
    pub fn attach_filter(&self, instructions: &[u8]) -> Result<()> {
        match &self.backend {
            SocketBackend::Virtual(s) => {
                let _operation = self.operation.write();
                s.set_filter(Some(instructions))
            }
            SocketBackend::Packet(s) => s.set_filter(Some(instructions)),
            SocketBackend::Netlink(s) => s.set_filter(Some(instructions)),
            _ => Err(NetError(92)),
        }
    }
    pub fn set_option_bytes(&self, level: u32, name: u32, value: &[u8]) -> Result<()> {
        if (level, name) == (1, 27) {
            if let SocketBackend::Netlink(s) = &self.backend {
                return s.set_filter(None);
            }
        }
        if let SocketBackend::Packet(s) = &self.backend {
            return s.set_option_bytes(level, name, value);
        }
        if let SocketBackend::Hybrid(s) = &self.backend {
            let _operation = self.operation.write();
            return s.set_option_bytes(level, name, value);
        }
        if let SocketBackend::Native(s) = &self.backend {
            let _operation = self.operation.write();
            return s.set_option_bytes(level, name, value);
        }
        if let SocketBackend::Virtual(s) = &self.backend {
            let _operation = self.operation.write();
            return s.set_option_bytes(level, name, value);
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
    pub fn send_packet(
        &self,
        bytes: &[u8],
        flags: u32,
        destination: Option<SocketAddr>,
        info: PacketInfo,
    ) -> Result<usize> {
        self.send_datagram(
            bytes,
            flags,
            destination,
            DatagramControl {
                packet_info: Some(info),
                ..Default::default()
            },
        )
    }
    /// Batching is local to an accepted call on the private Guest link.
    pub fn udp_send_batch(&self) -> Option<UdpSendBatch<'_>> {
        let SocketBackend::Virtual(guest) = &self.backend else {
            return None;
        };
        (self.kind == 2 && guest.can_batch_udp()).then_some(UdpSendBatch {
            socket: self,
            guest,
            pending: 0,
            bytes: 0,
        })
    }
    pub fn send_datagram(
        &self,
        bytes: &[u8],
        flags: u32,
        destination: Option<SocketAddr>,
        control: DatagramControl,
    ) -> Result<usize> {
        self.send_datagram_inner(bytes, flags, destination, control, false)
    }
    fn send_datagram_inner(
        &self,
        bytes: &[u8],
        flags: u32,
        destination: Option<SocketAddr>,
        mut control: DatagramControl,
        defer: bool,
    ) -> Result<usize> {
        self.with_send(|| {
            if let Some(info) = &mut control.packet_info {
                self.namespace.refresh_native();
                let graph = self.namespace.graph.read().unwrap();
                let owned_ip = match info.address {
                    core::net::IpAddr::V6(ip) => ip
                        .to_ipv4_mapped()
                        .map_or(info.address, core::net::IpAddr::V4),
                    ip => ip,
                };
                if info.interface != 0 {
                    let device = graph.device(self.namespace.id(), info.interface)?;
                    if info.address.is_unspecified() {
                        info.address = device
                            .addresses
                            .iter()
                            .find(|a| a.ip.is_ipv4() == info.address.is_ipv4())
                            .ok_or(NetError(99))?
                            .ip;
                    } else if !device.addresses.iter().any(|a| {
                        a.ip == owned_ip
                            || device.kind == DeviceKind::Loopback
                                && owned_ip.is_loopback()
                                && a.contains(owned_ip)
                    }) {
                        return Err(NetError(99));
                    }
                }
                if !owned_ip.is_unspecified() && !graph.own(self.namespace.id(), owned_ip) {
                    return Err(NetError(99));
                }
            }
            match &self.backend {
                SocketBackend::Native(s) => s.send_datagram(bytes, flags, destination, control),
                SocketBackend::Virtual(s) => {
                    s.send_control_inner(bytes, flags, destination, control, defer)
                }
                SocketBackend::Hybrid(s) => s.send_control(bytes, flags, destination, control),
                _ => Err(NetError(95)),
            }
        })
    }
    pub fn ancillary_hop(&self) -> Option<(u32, u32, u8)> {
        let _operation = self.operation.read_recursive();
        if let SocketBackend::Hybrid(s) = &self.backend {
            return s.ancillary_hop();
        }
        if let SocketBackend::Virtual(s) = &self.backend {
            s.ancillary_hop()
        } else if let SocketBackend::Native(s) = &self.backend {
            s.ancillary_hop()
        } else {
            None
        }
    }
    pub fn netlink_address(&self, bytes: &[u8], process: u32, connect: bool) -> Result<()> {
        let SocketBackend::Netlink(s) = &self.backend else {
            return Err(NetError(97));
        };
        let _operation = self.operation.write();
        if connect {
            s.connect_bytes(bytes, process)
        } else {
            s.bind_bytes(bytes, process)
        }
    }
    pub fn netlink_memberships(&self) -> Result<Option<u32>> {
        if let SocketBackend::Netlink(s) = &self.backend {
            let _operation = self.operation.read_recursive();
            Ok(s.memberships())
        } else {
            Err(NetError(92))
        }
    }
    pub fn bind_bytes(&self, bytes: &[u8]) -> Result<()> {
        if let SocketBackend::Packet(s) = &self.backend {
            return s.bind_bytes(bytes);
        }
        if let SocketBackend::Netlink(s) = &self.backend {
            {
                let _operation = self.operation.write();
                s.bind_bytes(bytes, 0)
            }
        } else {
            self.bind(decode_address(bytes)?)
        }
    }
    pub fn bind_authorized(&self, bytes: &[u8], can_bind_service: bool) -> Result<()> {
        let wildcard_family = bytes.starts_with(&[0, 0]);
        // Only service-port policy and the legacy wildcard ABI need socket
        // identification. Ordinary binds don't need a snapshot of live queues.
        let restricted = !can_bind_service
            && bytes.get(2..4).is_some_and(|p| {
                let port = u16::from_be_bytes([p[0], p[1]]);
                port != 0 && port < self.namespace.ip_settings.ports.unprivileged()
            });
        if !restricted && !wildcard_family {
            return self.bind_bytes(bytes);
        }
        if let Some(info) = self
            .info()
            .filter(|s| matches!(s.kind, 1 | 2) && matches!(s.protocol, 6 | 17))
        {
            let address = if wildcard_family
                && info.family == 2
                && bytes.len() >= 16
                && bytes[4..8] == [0; 4]
            {
                // Linux accepts AF_UNSPEC as AF_INET for a wildcard bind.
                SocketAddr::from(([0; 4], u16::from_be_bytes([bytes[2], bytes[3]])))
            } else {
                decode_address(bytes)?
            };
            if restricted {
                return Err(NetError(13));
            }
            return self.bind(address);
        }
        self.bind_bytes(bytes)
    }
    pub fn connect_bytes(&self, bytes: &[u8]) -> Result<()> {
        if matches!(self.backend, SocketBackend::Packet(_)) {
            return Err(NetError(95));
        }
        if self.kind == 2 && bytes.starts_with(&[0, 0]) {
            if let SocketBackend::Virtual(s) = &self.backend {
                let _operation = self.operation.write();
                return s.disconnect_udp();
            }
        }
        if let SocketBackend::Netlink(s) = &self.backend {
            {
                let _operation = self.operation.write();
                s.connect_bytes(bytes, 0)
            }
        } else {
            self.connect(decode_address(bytes)?)
        }
    }
    pub fn local_bytes(&self) -> Result<Vec<u8>> {
        if let SocketBackend::Packet(s) = &self.backend {
            return s.local_bytes();
        }
        if let SocketBackend::Netlink(s) = &self.backend {
            {
                let _operation = self.operation.read_recursive();
                s.local_bytes()
            }
        } else {
            self.local_addr().map(encode_address)
        }
    }
    pub fn peer_bytes(&self) -> Result<Vec<u8>> {
        if let SocketBackend::Netlink(s) = &self.backend {
            {
                let _operation = self.operation.read_recursive();
                s.peer_bytes()
            }
        } else {
            self.peer_addr().map(encode_address)
        }
    }
    pub fn received_address(&self, received: &Received) -> Vec<u8> {
        self.received_address_bytes(received, &mut [0; 28]).to_vec()
    }

    pub fn received_address_bytes<'a>(
        &self,
        received: &'a Received,
        storage: &'a mut [u8; 28],
    ) -> &'a [u8] {
        if let Some(address) = &received.packet_address {
            return address;
        }
        if matches!(self.backend, SocketBackend::Netlink(_)) {
            return received
                .netlink_address
                .as_ref()
                .unwrap_or(&netlink::KERNEL_ADDRESS);
        }
        match received.address {
            Some(addr) => address_bytes(addr, storage),
            None => &[],
        }
    }
    pub fn send_bytes(
        &self,
        bytes: &[u8],
        flags: u32,
        destination: Option<&[u8]>,
    ) -> Result<usize> {
        self.send_bytes_authorized(bytes, flags, destination, false)
    }
    pub fn send_bytes_authorized(
        &self,
        bytes: &[u8],
        flags: u32,
        destination: Option<&[u8]>,
        net_admin: bool,
    ) -> Result<usize> {
        self.send_bytes_with_namespace(bytes, flags, destination, net_admin, &|_| Err(NetError(9)))
    }
    pub fn send_bytes_with_namespace(
        &self,
        bytes: &[u8],
        flags: u32,
        destination: Option<&[u8]>,
        net_admin: bool,
        resolve: &dyn Fn(u32) -> Result<Network>,
    ) -> Result<usize> {
        self.send_bytes_from(bytes, flags, destination, net_admin, resolve, || {
            (0, [0; 3])
        })
    }
    /// Resolve the sender only for Netlink. The port uses the caller's local
    /// process ID; queued SCM credentials retain global IDs until receipt.
    pub fn send_bytes_from(
        &self,
        bytes: &[u8],
        flags: u32,
        destination: Option<&[u8]>,
        net_admin: bool,
        resolve: &dyn Fn(u32) -> Result<Network>,
        sender: impl FnOnce() -> (u32, [u32; 3]),
    ) -> Result<usize> {
        if let SocketBackend::Packet(s) = &self.backend {
            return s.send_bytes(bytes, flags, destination);
        }
        if let SocketBackend::Netlink(s) = &self.backend {
            let mut wakes = netlink::Notifications::default();
            let result = {
                let _operation = self.operation.write();
                s.send_deferred(
                    bytes,
                    flags,
                    destination,
                    net_admin,
                    resolve,
                    sender(),
                    &mut wakes,
                )
            };
            wakes.flush();
            result
        } else {
            self.send(bytes, flags, destination.map(decode_address).transpose()?)
        }
    }
    // Family is fixed at socket creation, even for hybrid endpoints. ABI
    // decoding precedes transport admission and never reads mutable state.
    pub fn address_size(&self) -> usize {
        match &self.backend {
            SocketBackend::Packet(s) => s.address_size(),
            SocketBackend::Hybrid(s) => s.address_size(),
            SocketBackend::Native(s) => s.address_size(),
            SocketBackend::Virtual(s) => s.address_size(),
            SocketBackend::Netlink(s) => s.address_size(),
        }
    }
    delegate!(write, bind(address: SocketAddr) -> Result<()>);
    pub fn listen(&self, requested: u32) -> Result<()> {
        let _operation = self.operation.write();
        let backlog = self.namespace.ip_settings.listen_backlog(requested);
        match &self.backend {
            SocketBackend::Packet(s) => s.listen(backlog),
            SocketBackend::Hybrid(s) => s.listen(backlog),
            SocketBackend::Native(s) => s.listen(backlog),
            SocketBackend::Virtual(s) => s.listen(backlog),
            SocketBackend::Netlink(s) => s.listen(backlog),
        }
    }
    delegate!(write, connect(address: SocketAddr) -> Result<()>);
    delegate!(read_recursive, connect_complete() -> Result<bool>);
    delegate!(write, resume_connect() -> Result<bool>);
    delegate!(read_recursive, local_addr() -> Result<SocketAddr>);
    delegate!(read_recursive, peer_addr() -> Result<SocketAddr>);
    delegate!(write, shutdown(how: u32) -> Result<()>);
    pub fn packet_ring_source(
        &self,
        owner: Arc<dyn Send + Sync>,
        offset: u64,
        len: u64,
        shared: bool,
    ) -> Result<Arc<dyn trames_memory::PageBacking>> {
        let SocketBackend::Packet(s) = &self.backend else {
            return Err(NetError(19));
        };
        s.ring_source(owner, offset, len, shared)
    }
    pub fn packet_statistics(&self) -> Result<[u8; 8]> {
        let SocketBackend::Packet(s) = &self.backend else {
            return Err(NetError(92));
        };
        Ok(s.statistics(8, 8)?.0[..8].try_into().unwrap())
    }
    pub fn take_packet_statistics(
        &self,
        capacity: usize,
        writable: usize,
    ) -> Result<([u8; 12], usize)> {
        let SocketBackend::Packet(s) = &self.backend else {
            return Err(NetError(92));
        };
        s.statistics(capacity, writable)
    }
    /// IP_MSFILTER and MCAST_MSFILTER take the group and source capacity
    /// as input, unlike scalar getsockopt calls.
    pub fn multicast_filter(&self, level: u32, name: u32, query: &[u8]) -> Result<Vec<u8>> {
        let _operation = self.operation.observe();
        match &self.backend {
            SocketBackend::Virtual(s) => s.multicast_filter(level, name, query),
            SocketBackend::Hybrid(s) => s.multicast_filter(level, name, query),
            _ => Err(NetError(92)),
        }
    }
    pub fn packet_header_size(&self, version: u32) -> Result<u32> {
        if !matches!(self.backend, SocketBackend::Packet(_)) {
            return Err(NetError(92));
        }
        match version {
            0 | 1 => Ok(32),
            2 => Ok(48),
            _ => Err(NetError(22)),
        }
    }
    pub fn is_netlink(&self) -> bool {
        matches!(self.backend, SocketBackend::Netlink(_))
    }
    pub fn subscribe(
        &self,
        signal: &Arc<trames_shared::IoSignal>,
    ) -> Option<trames_shared::IoSubscription> {
        match &self.backend {
            SocketBackend::Packet(socket) => Some(socket.subscribe(signal)),
            SocketBackend::Netlink(socket) => Some(socket.subscribe(signal)),
            _ => None,
        }
    }
    pub fn send(&self, bytes: &[u8], flags: u32, address: Option<SocketAddr>) -> Result<usize> {
        if self.is_netlink() || matches!(self.backend, SocketBackend::Packet(_)) {
            if address.is_some() {
                return Err(NetError(97));
            }
            return self.send_bytes(bytes, flags, None);
        }
        self.with_send(|| match &self.backend {
            SocketBackend::Native(socket) => socket.send(bytes, flags, address),
            SocketBackend::Hybrid(socket) => socket.send(bytes, flags, address),
            SocketBackend::Virtual(socket) => socket.send(bytes, flags, address),
            SocketBackend::Packet(_) | SocketBackend::Netlink(_) => unreachable!(),
        })
    }
    delegate!(
        read_recursive,
        recv(count: usize, flags: u32) -> Result<Received>
    );
    delegate!(observe, poll(events: u16) -> Result<u16>);
    delegate!(
        write,
        set_option(level: u32, name: u32, value: i32) -> Result<()>
    );
    delegate!(
        read_recursive,
        get_option(level: u32, name: u32) -> Result<i32>
    );
    pub fn accept(&self) -> Result<(Arc<Self>, SocketAddr)> {
        let _operation = self.operation.read_recursive();
        let reservation = self.namespace.socket_count.reserve()?;
        let (backend, peer) = match &self.backend {
            SocketBackend::Hybrid(s) => s.accept()?,
            SocketBackend::Packet(_) | SocketBackend::Netlink(_) => return Err(NetError(95)),
            SocketBackend::Native(s) => {
                let (s, peer) = s.accept()?;
                (SocketBackend::Native(s), peer)
            }
            SocketBackend::Virtual(s) => {
                let (s, peer) = s.accept()?;
                (SocketBackend::Virtual(s), peer)
            }
        };
        let accepted = Self::wrap(
            backend,
            self.namespace.clone(),
            reservation,
            self.kind,
            self.ping,
        );
        for receive in [false, true] {
            accepted.set_io_timeout(receive, self.io_timeout(receive));
        }
        Ok((accepted, peer))
    }
}
#[cfg(test)]
mod routing_tests;

#[cfg(test)]
mod root_routing_tests;

#[cfg(test)]
mod shared_network_tests;

#[cfg(test)]
mod managed_network_tests;

#[cfg(test)]
mod packet_tests;

#[cfg(test)]
mod ethernet_tests;
#[cfg(test)]
mod multicast_tests;
#[cfg(test)]
mod qos_tests;
