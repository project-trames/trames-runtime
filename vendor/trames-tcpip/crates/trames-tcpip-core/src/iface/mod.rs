//! IP interface driven by packets, endpoint operations and protocol deadlines.
mod cookies;
mod fast_open;
pub(crate) use fast_open::Path as FastOpenPath;
pub(crate) use protection::tuple_hash;
mod forwarder;
mod fragment;
mod protection;
mod queues;
pub(crate) use protection::Bucket;
pub use protection::ProtectionStats;
mod source;
#[cfg(feature = "routing")]
pub(crate) use fragment::Transmit as Fragments;
pub use fragment::fragment_ip;
pub use queues::{FragmentQueue, QueueMap};
pub use source::{Ipv6Source, select_ipv6_source};
mod tcp_ingress;
pub use tcp_ingress::TcpIngress;
mod tcp_queue;
pub use tcp_queue::{QueueError, TcpQueue};
mod virtual_tcp;
pub use forwarder::{Decision, Flow, Forwarder};
pub use virtual_tcp::{VirtualTcp, VirtualTransfer};
mod input;
#[cfg(feature = "multicast")]
mod multicast;
mod resources;
mod table;
use crate::{
    device::{Device, PacketMeta},
    socket::Socket,
    time::Instant,
    wire::ip::{self, IpHeader, IpPacket},
};
use alloc::{vec, vec::Vec};
use core::net::{IpAddr, SocketAddr};
pub use resources::{SocketResources, TcpBufferUsage};
pub use table::{SocketHandle, SocketSet, SocketStorage};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TransportCounters {
    pub active_opens: u64,
    pub passive_opens: u64,
    pub attempt_fails: u64,
    pub estab_resets: u64,
    pub in_segs: u64,
    pub out_segs: u64,
    pub out_rsts: u64,
    pub retrans_segs: u64,
    pub orig_data_sent: u64,
    pub syn_retrans: u64,
    pub dsack_recv: u64,
    pub dsack_ofo_recv: u64,
    pub udp_in: u64,
    pub udp_out: u64,
    pub udp_no_ports: u64,
    pub udp_rcvbuf_errors: u64,
    pub udp_invalid: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IpCidr {
    addr: IpAddr,
    prefix: u8,
}
impl IpCidr {
    pub fn new(addr: IpAddr, prefix: u8) -> Self {
        Self::try_new(addr, prefix).expect("invalid IP prefix length")
    }
    /// Validate a prefix supplied at run time without panicking.
    pub fn try_new(addr: IpAddr, prefix: u8) -> Option<Self> {
        (prefix <= if addr.is_ipv4() { 32 } else { 128 }).then_some(Self { addr, prefix })
    }
    pub fn address(&self) -> IpAddr {
        self.addr
    }
    pub fn prefix_len(&self) -> u8 {
        self.prefix
    }
    /// Canonical prefix with all host bits cleared, including for a /0.
    pub fn network(self) -> Self {
        let n = u32::from(self.prefix);
        let addr = match self.addr {
            IpAddr::V4(a) => {
                IpAddr::V4((a.to_bits() & u32::MAX.checked_shl(32 - n).unwrap_or(0)).into())
            }
            IpAddr::V6(a) => {
                IpAddr::V6((a.to_bits() & u128::MAX.checked_shl(128 - n).unwrap_or(0)).into())
            }
        };
        Self { addr, ..self }
    }
    /// IPv4 directed broadcast on this subnet. Both ends of a /31
    /// point-to-point link are usable unicast addresses.
    pub fn is_broadcast(self, ip: IpAddr) -> bool {
        matches!(ip, IpAddr::V4(v) if self.prefix < 31 && self.contains(ip)
            && v.to_bits().trailing_ones() >= 32 - u32::from(self.prefix))
    }
    pub fn contains(self, ip: IpAddr) -> bool {
        let same = match (self.addr, ip) {
            (IpAddr::V4(a), IpAddr::V4(b)) => (a.to_bits() ^ b.to_bits()).leading_zeros(),
            (IpAddr::V6(a), IpAddr::V6(b)) => (a.to_bits() ^ b.to_bits()).leading_zeros(),
            _ => return false,
        };
        same >= u32::from(self.prefix)
    }
}
/// Independent monotonic and civil clocks keep timeout processing stable
/// across wall-clock changes. Supply a distinct random seed per interface.
#[derive(Clone, Copy)]
pub struct Config {
    pub receive_clock: fn() -> u64,
    pub random_seed: u64,
    /// Lower bound after an RTT sample. Controlled local links can opt into
    /// a shorter timer than the general-purpose default.
    pub tcp_min_rto: core::time::Duration,
    pub reassembly_bytes: usize,
    /// Maximum device operations per poll, including memory loopbacks.
    pub batch: usize,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            receive_clock: || 0,
            random_seed: 0,
            tcp_min_rto: core::time::Duration::from_millis(200),
            reassembly_bytes: 4 * 1024 * 1024,
            batch: 256,
        }
    }
}
pub struct Context {
    pub(crate) now: Instant,
    pub(crate) config: Config,
    pub(crate) sack: bool,
    pub(crate) mtu: usize,
    pub(crate) ipv6_mtu: usize,
    seq: u32,
    isn_key: [u8; 16],
    fast_open: fast_open::Cache,
    resets: Bucket<64, 10_000>,
    errors: Bucket<32, 100_000>,
    echoes: Bucket<32, 10_000>,
    pub(crate) protection: ProtectionStats,
    next_id: tcp_queue::IpIds,
    pub(crate) counters: TransportCounters,
    addresses: Vec<IpCidr>,
    #[cfg(feature = "autoconf")]
    pub(crate) ipv6: crate::ethernet::autoconf::Policy,
    pub(crate) udp_ready: Vec<u64>,
    udp_pressure: bool,
    tcp_ready: Vec<SocketHandle>,
    filled: Vec<SocketAddr>,
}
impl Context {
    #[cfg(feature = "routing")]
    pub(crate) fn addresses(&self) -> &[IpCidr] {
        &self.addresses
    }
    // Reserve a consecutive run for packets that will be segmented later.
    pub(crate) fn ipv4_id(&mut self, count: usize) -> u16 {
        self.next_id.reserve(count)
    }
    pub(crate) fn initial_sequence(&mut self, local: SocketAddr, peer: SocketAddr) -> u32 {
        self.seq = self.seq.wrapping_add(1);
        protection::sequence_offset(&self.isn_key, local, peer)
            .wrapping_add(self.seq)
            .wrapping_add((self.now.total_micros() / 4) as u32)
    }
    pub(crate) fn ready(&mut self, h: SocketHandle) {
        if self.tcp_ready.last() != Some(&h) {
            self.tcp_ready.push(h);
        }
    }
    pub(crate) fn listener_filled(&mut self, local: SocketAddr) {
        self.filled.push(local);
    }
    pub fn source_for(&self, peer: IpAddr) -> Option<IpAddr> {
        if let IpAddr::V6(dst) = peer {
            #[cfg(feature = "autoconf")]
            return self.ipv6.source(&self.addresses, dst).map(IpAddr::V6);
            #[cfg(not(feature = "autoconf"))]
            {
                let sources = self.addresses.iter().filter_map(|c| {
                    let IpAddr::V6(ip) = c.addr else { return None };
                    Some(Ipv6Source::new(ip, c.prefix))
                });
                return select_ipv6_source(dst, sources, true).map(IpAddr::V6);
            }
        }
        self.addresses
            .iter()
            .filter(|c| {
                c.addr.is_ipv4() == peer.is_ipv4() && c.addr.is_loopback() == peer.is_loopback()
            })
            .max_by_key(|c| {
                if c.contains(peer) {
                    u16::from(c.prefix) + 1
                } else {
                    0
                }
            })
            .map(|c| c.addr)
    }
    fn local(&self, ip: IpAddr) -> bool {
        self.addresses
            .iter()
            .any(|a| a.addr == ip || a.addr.is_loopback() && ip.is_loopback() && a.contains(ip))
    }
}
type Output = (Vec<u8>, PacketMeta);
pub(crate) type Segments = (alloc::vec::IntoIter<Vec<u8>>, PacketMeta);

/// Outcome of one bounded protocol turn. Handle device backpressure before
/// scheduling another turn, even if [`Interface::poll_at`] says work is due.
#[derive(Default, Debug, Clone, Copy)]
pub struct Progress {
    /// Packets taken from the device.
    pub received: usize,
    /// Packets accepted by the device.
    pub transmitted: usize,
    /// Output could not proceed. Resume when the device can accept it.
    /// An immediate timer alone cannot clear device backpressure.
    pub blocked: bool,
    /// The work budget ran out. Give other work a turn, then poll again.
    pub budget_exhausted: bool,
    /// A delivered UDP datagram left at least three quarters of the byte
    /// or record budget in use, or no room for another of the same size.
    /// A caller can give readers a turn. Drops do not request a handoff.
    pub udp_pressure: bool,
}
/// Scheduling decision after a bounded protocol turn. UDP pressure is an
/// independent hint to run readers and may accompany any decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum NextPoll {
    /// Resume on device writability. An immediate retry timer alone can spin.
    WaitForDevice,
    /// Schedule another turn after other runnable work.
    Yield,
    /// Consult [Interface::poll_at] after applying application changes.
    CheckDeadline,
}

impl Progress {
    /// Device backpressure takes precedence over a spent turn budget.
    #[must_use]
    pub fn next_poll(&self) -> NextPoll {
        if self.blocked {
            NextPoll::WaitForDevice
        } else if self.budget_exhausted {
            NextPoll::Yield
        } else {
            NextPoll::CheckDeadline
        }
    }
}

pub struct Interface {
    cx: Context,
    cookies: Option<cookies::Cookies>,
    #[cfg(feature = "multicast")]
    multicast: Option<alloc::boxed::Box<multicast::Link>>,
    #[cfg(all(feature = "routing", feature = "multicast"))]
    route_index: Option<u32>,
    #[cfg(all(feature = "multicast", feature = "autoconf"))]
    tentative: Vec<core::net::Ipv6Addr>,
    any_ip: bool,
    retry: Option<Output>,
    fragments: Option<fragment::Transmit>,
    // The interface retains the ordered suffix after a partial turn.
    ingress: Option<(alloc::vec::IntoIter<Vec<u8>>, PacketMeta)>,
    segments: Option<Segments>,
    reassembly: fragment::Reassembly,
    serial: u32,
    more: bool,
    prefer_output: bool,
}
impl Interface {
    /// Compatibility constructor. Its sequence key is deterministic given
    /// the seed, which is also used for non-secret protocol state.
    /// SYN cookies are disabled. Use [Self::new_with_isn_key] on live networks.
    pub fn new(config: Config, now: Instant) -> Self {
        let mut key = [0; 16];
        key[..8].copy_from_slice(&config.random_seed.to_le_bytes());
        Self::build(config, now, key, None)
    }
    /// Supply a fresh, secret 128-bit key from a cryptographic random
    /// source, independent of Config::random_seed. Keep it out of logs.
    /// Enables stateless SYN cookies on passive backlog pressure.
    pub fn new_with_isn_key(config: Config, now: Instant, isn_key: [u8; 16]) -> Self {
        Self::build(config, now, isn_key, Some(cookies::Cookies::default()))
    }
    fn build(
        config: Config,
        now: Instant,
        isn_key: [u8; 16],
        cookies: Option<cookies::Cookies>,
    ) -> Self {
        let serial = config.random_seed as u32;
        Self {
            cookies,
            cx: Context {
                sack: true,
                mtu: 1500,
                ipv6_mtu: 1500,
                seq: 0,
                isn_key,
                fast_open: Default::default(),
                resets: Default::default(),
                errors: Default::default(),
                echoes: Default::default(),
                protection: Default::default(),
                next_id: tcp_queue::IpIds::Local(serial as u16),
                now,
                config,
                counters: TransportCounters::default(),
                addresses: Vec::new(),
                #[cfg(feature = "autoconf")]
                ipv6: Default::default(),
                udp_ready: Vec::new(),
                udp_pressure: false,
                tcp_ready: Vec::new(),
                filled: Vec::new(),
            },
            any_ip: false,
            #[cfg(feature = "multicast")]
            multicast: None,
            #[cfg(all(feature = "routing", feature = "multicast"))]
            route_index: None,
            #[cfg(all(feature = "multicast", feature = "autoconf"))]
            tentative: Vec::new(),
            retry: None,
            fragments: None,
            segments: None,
            ingress: None,
            serial,
            reassembly: fragment::Reassembly::default(),
            more: false,
            prefer_output: false,
        }
    }
    pub fn tcp_sack(&self) -> bool {
        self.cx.sack
    }
    pub fn set_tcp_sack(&mut self, enabled: bool) {
        self.cx.sack = enabled;
    }
    pub fn context(&mut self) -> &mut Context {
        &mut self.cx
    }
    #[cfg(feature = "routing")]
    pub(crate) fn view(&self) -> &Context {
        &self.cx
    }
    #[cfg(feature = "routing")]
    pub(crate) fn next_fragment_id(&mut self) -> u32 {
        self.serial = self.serial.wrapping_add(1);
        self.serial
    }
    pub fn set_any_ip(&mut self, enabled: bool) {
        self.any_ip = enabled;
    }
    /// Discard link-local queues without altering socket ownership. A
    /// packet stalled at the device boundary must not cross onto a new
    /// network, nor may fragments from different links be reassembled.
    #[cfg(any(feature = "ethernet", feature = "routing"))]
    pub(crate) fn reset_link(&mut self, _seed: u64) {
        self.clear_fast_open_cache();
        if let Some(cookies) = &mut self.cookies {
            cookies.reset_link();
        }
        #[cfg(feature = "multicast")]
        self.restart_multicast(_seed);
        #[cfg(all(feature = "multicast", feature = "autoconf"))]
        self.tentative.clear();
        self.retry = None;
        self.fragments = None;
        self.segments = None;
        self.ingress = None;
        self.reassembly = fragment::Reassembly::default();
        self.more = false;
        self.prefer_output = false;
    }
    pub fn ip_addrs(&self) -> &[IpCidr] {
        &self.cx.addresses
    }
    pub fn update_ip_addrs(&mut self, f: impl FnOnce(&mut Vec<IpCidr>)) {
        f(&mut self.cx.addresses);
        #[cfg(feature = "multicast")]
        if let Some(link) = &mut self.multicast {
            link.addresses_dirty = true;
        }
        #[cfg(feature = "autoconf")]
        {
            self.cx.ipv6 = Default::default();
        }
    }
    /// Retire only the active open named by the failed neighbor probe.
    pub fn fail_unresolved_syn(
        &mut self,
        sockets: &mut SocketSet<'_>,
        local: SocketAddr,
        peer: SocketAddr,
        sequence: u32,
    ) -> bool {
        sockets.reconcile(self.cx.now);
        let handle = sockets
            .candidates(table::Key::Stream(local, peer))
            .find(|&h| {
                sockets
                    .get::<crate::socket::tcp::Socket>(h)
                    .awaiting_syn(sequence)
            });
        handle.is_some_and(|h| {
            sockets
                .get_mut::<crate::socket::tcp::Socket>(h)
                .fail_unresolved_syn(&mut self.cx, local, peer, sequence)
        })
    }
    pub fn protection_stats(&self) -> ProtectionStats {
        self.cx.protection
    }
    pub fn transport_counters(&self) -> TransportCounters {
        self.cx.counters
    }
    pub fn record_udp_read_v4(&mut self) {
        self.cx.counters.udp_in += 1;
    }
    pub fn drain_udp_readable(&mut self) -> impl Iterator<Item = u64> + '_ {
        self.cx.udp_ready.drain(..)
    }
    pub fn drain_tcp_ready(&mut self) -> impl Iterator<Item = SocketHandle> + '_ {
        self.cx.tcp_ready.drain(..)
    }
    pub fn pop_filled_listener(&mut self) -> Option<SocketAddr> {
        self.cx.filled.pop()
    }
    /// Reconcile touched sockets and return the earliest pending deadline.
    /// `None` lets the caller disarm its timer until new input, application
    /// I/O or a configuration change. A retained transmission reports
    /// `Some(now)` even while the device is blocked. In that case wait for
    /// the device instead of repeatedly arming a timer for the current tick.
    pub fn poll_at(&mut self, now: Instant, sockets: &mut SocketSet<'_>) -> Option<Instant> {
        sockets.reconcile(now);
        #[cfg(feature = "multicast")]
        self.sync_multicast(now, sockets);
        if self.more
            || self.retry.is_some()
            || self.fragments.is_some()
            || self.segments.is_some()
            || self.ingress.is_some()
        {
            return Some(now);
        }
        let deadlines = sockets
            .deadline()
            .into_iter()
            .chain(self.reassembly.deadline());
        #[cfg(feature = "multicast")]
        let deadlines = deadlines.chain(self.multicast_deadline());
        deadlines.min()
    }

    /// Exchange a bounded batch. On backpressure the interface owns exactly
    /// one pending transmission. Resume when the device is writable.
    pub fn poll(
        &mut self,
        now: Instant,
        device: &mut impl Device,
        sockets: &mut SocketSet<'_>,
    ) -> Progress {
        self.exchange(now, device, sockets, None, usize::MAX, 0)
    }
    /// Offer unmatched TCP SYNs and UDP datagrams to caller-controlled
    /// admission. Nonlocal destinations still require explicit set_any_ip.
    pub fn poll_with_forwarder(
        &mut self,
        now: Instant,
        device: &mut impl Device,
        sockets: &mut SocketSet<'_>,
        forwarder: &mut dyn Forwarder,
    ) -> Progress {
        self.exchange(now, device, sockets, Some(forwarder), usize::MAX, 0)
    }
    fn queue_output(
        &mut self,
        device: &impl Device,
        packet: Vec<u8>,
        meta: PacketMeta,
        mtu: usize,
    ) {
        if meta.udp_segment_size != 0 {
            if crate::device::udp::accepts(device, &packet, meta.udp_segment_size) {
                self.retry = Some((packet, meta));
            } else {
                self.split_udp(packet, meta);
            }
            return;
        }
        // Only inspect the header when the packet exceeds a link limit.
        // The common path includes transports with pre-segmented output.
        if meta.tcp_segment_size == 0
            && packet.len() > mtu.min(self.cx.ipv6_mtu)
            && !device.fragments_at_egress()
        {
            let limit = if packet[0] >> 4 == 6 {
                mtu.min(self.cx.ipv6_mtu)
            } else {
                mtu
            };
            if packet.len() > limit {
                self.serial = self.serial.wrapping_add(1);
                self.fragments = fragment::Transmit::new(packet, meta, limit, self.serial);
                return;
            }
        }
        self.retry = Some((packet, meta));
    }
    fn split_udp(&mut self, packet: Vec<u8>, mut meta: PacketMeta) {
        let size = core::mem::take(&mut meta.udp_segment_size);
        self.segments = crate::device::segment_udp(&packet, size)
            .ok()
            .map(|parts| (parts.into_iter(), meta));
    }
    fn reduce_ipv6_mtu(&mut self) {
        let mtu = self.cx.ipv6_mtu;
        if let Some(f) = &mut self.fragments {
            if !f.reduce_ipv6(mtu, &mut self.retry) {
                self.fragments = None;
            }
        } else if let Some((p, meta)) = &self.retry
            && p.len() > mtu
            && p.first().is_some_and(|b| b >> 4 == 6)
            && meta.tcp_segment_size == 0
            && meta.udp_segment_size == 0
        {
            let (p, meta) = self.retry.take().unwrap();
            if !meta.dont_fragment {
                self.serial = self.serial.wrapping_add(1);
                self.fragments = fragment::Transmit::new(p, meta, mtu, self.serial);
            }
        }
    }
    fn exchange(
        &mut self,
        now: Instant,
        device: &mut impl Device,
        sockets: &mut SocketSet<'_>,
        mut forwarder: Option<&mut dyn Forwarder>,
        tx_credit: usize,
        burst_room: usize,
    ) -> Progress {
        self.cx.now = now;
        self.cx.udp_pressure = false;
        self.cx.mtu = device.mtu().min(65535);
        let previous = self.cx.ipv6_mtu;
        self.cx.ipv6_mtu = device.ipv6_mtu().min(self.cx.mtu);
        if self.cx.ipv6_mtu < previous && !device.fragments_at_egress() {
            self.reduce_ipv6_mtu();
        }
        self.reassembly.expire(now);
        let mut progress = Progress::default();
        let limit = self.cx.config.batch.max(1);
        self.more = false;
        sockets.reconcile(now);
        #[cfg(feature = "multicast")]
        self.sync_multicast(now, sockets);
        // A blocked descriptor or expired work budget may span a route
        // change. Never hand a retained aggregate to an ordinary device.
        if let Some((p, meta)) = &self.retry
            && meta.tcp_segment_size != 0
            && !crate::device::accepts_tcp_batch(device, p)
        {
            let (p, mut meta) = self.retry.take().unwrap();
            let mss = core::mem::take(&mut meta.tcp_segment_size);
            self.segments = crate::device::segment_tcp(&p, mss)
                .ok()
                .map(|parts| (parts.into_iter(), meta));
        }
        if let Some((p, meta)) = &self.retry
            && meta.udp_segment_size != 0
            && !crate::device::udp::accepts(device, p, meta.udp_segment_size)
        {
            let (p, meta) = self.retry.take().unwrap();
            self.split_udp(p, meta);
        }
        // Alternate eligible egress with ingress. A perpetual receive
        // stream must not starve ACKs, retransmissions or another writer.
        for turn in 0..limit {
            let writable = progress.transmitted < tx_credit;
            if let Some((bytes, meta)) = self.retry.take() {
                if !writable {
                    self.retry = Some((bytes, meta));
                    progress.blocked = true;
                    return progress;
                }
                match device.transmit(bytes, meta) {
                    Ok(()) => progress.transmitted += 1,
                    Err(p) => {
                        self.retry = Some((p, meta));
                        progress.blocked = true;
                        return progress;
                    }
                }
                continue;
            }
            if let Some(f) = &mut self.fragments {
                // No pending retry means the previous part reached the
                // device. Keep the last part rewindable until then.
                if !f.done() {
                    let (p, meta, _) = f.next();
                    self.retry = Some((p, meta));
                    continue;
                }
                self.fragments = None;
            }
            if let Some((parts, meta)) = &mut self.segments {
                let meta = *meta;
                let packet = parts.next().unwrap();
                if parts.len() == 0 {
                    self.segments = None;
                }
                self.queue_output(device, packet, meta, self.cx.mtu);
                continue;
            }
            let due = sockets.deadline().is_some_and(|at| at <= now);
            #[cfg(feature = "multicast")]
            let (control, can_send) = {
                let control = self.multicast_deadline().is_some_and(|at| at <= now);
                (control, due || control)
            };
            #[cfg(not(feature = "multicast"))]
            let can_send = due;
            let from_device = self.ingress.is_none();
            let incoming = if writable && self.prefer_output && can_send {
                None
            } else if let Some((parts, meta)) = &mut self.ingress {
                let next = parts.next().map(|packet| (packet, *meta));
                if parts.len() == 0 {
                    self.ingress = None;
                }
                next
            } else {
                device.receive()
            };
            self.prefer_output = incoming.is_some();
            #[cfg(feature = "multicast")]
            if incoming.is_none() && writable && control && self.control_turn(due) {
                use crate::multicast::Dispatch;
                match self.dispatch_multicast(now, device) {
                    Dispatch::Sent => progress.transmitted += 1,
                    Dispatch::Blocked | Dispatch::SmallMtu => {
                        progress.blocked = true;
                        return progress;
                    }
                    Dispatch::Skipped | Dispatch::Idle => {}
                }
                continue;
            }
            let mut mtu = self.cx.mtu;
            #[cfg(feature = "multicast")]
            let mut udp_loop = None;
            let output = if let Some((p, meta)) = incoming {
                progress.received += usize::from(from_device);
                let result = self.input(sockets, p, meta, &mut forwarder);
                progress.udp_pressure = self.cx.udp_pressure;
                result
            } else if !writable {
                // TCP queues can still consume ACKs and receive data while
                // output is stopped. Never advance a blocked sender's state.
                progress.blocked = can_send;
                return progress;
            } else if let Some((_handle, s)) = sockets.pop_due(now) {
                match s {
                    Socket::Tcp(s) => {
                        let burst = burst_room
                            .saturating_sub(progress.transmitted)
                            .min((limit - turn) / 2);
                        s.output(&mut self.cx, device, burst, &mut self.segments)
                    }
                    Socket::Udp(u) => {
                        #[cfg(feature = "multicast")]
                        {
                            udp_loop = Some(u.multicast_loop());
                        }
                        let output = u.output(&mut self.cx, &mut mtu, device);
                        if let Some((packet, meta)) = &output
                            && packet[0] >> 4 == 4
                        {
                            let size = usize::from(meta.udp_segment_size);
                            self.cx.counters.udp_out += if size == 0 {
                                1
                            } else {
                                (packet.len() - 28).div_ceil(size) as u64
                            };
                        }
                        output
                    }
                    Socket::Raw(r) => r.output().map(|(mark, p)| {
                        (
                            p,
                            PacketMeta {
                                mark,
                                ..Default::default()
                            },
                        )
                    }),
                    Socket::Icmp(i) => i.output(|peer, _mark| {
                        #[cfg(feature = "routing")]
                        if let Some(path) = device.local_route(&self.cx, None, peer, _mark) {
                            return Some(path.source);
                        }
                        self.cx.source_for(peer)
                    }),
                }
            } else {
                return progress;
            };
            sockets.reconcile(now);
            if let Some((packet, meta)) = output {
                #[cfg(feature = "multicast")]
                if let Some(enabled) = udp_loop {
                    let local_only = self.loop_multicast(sockets, &packet, meta, enabled);
                    progress.udp_pressure = self.cx.udp_pressure;
                    if local_only {
                        continue;
                    }
                }
                self.queue_output(device, packet, meta, mtu);
            }
        }
        self.more = true;
        progress.budget_exhausted = true;
        progress
    }

    fn input(
        &mut self,
        sockets: &mut SocketSet<'_>,
        mut bytes: Vec<u8>,
        mut meta: PacketMeta,
        forwarder: &mut Option<&mut dyn Forwarder>,
    ) -> Option<Output> {
        let mut p = IpPacket::parse(&bytes).ok()?;
        if !p.valid_checksum() {
            return None;
        }
        #[cfg(feature = "multicast")]
        let managed = self.multicast.is_some() && p.header.destination.is_multicast();
        #[cfg(not(feature = "multicast"))]
        let managed = false;
        if !managed && !self.any_ip && !self.cx.local(p.header.destination) {
            return None;
        }
        #[cfg(feature = "multicast")]
        if self.multicast.is_some() && !self.multicast_admit(sockets, &bytes, p, &mut meta) {
            return None;
        }
        if (meta.tcp_segment_size != 0 || meta.udp_segment_size != 0)
            && self.unpack(sockets, &bytes, p, meta)?
        {
            return None;
        }
        if p.fragment.is_some() {
            (bytes, meta) =
                self.reassembly
                    .receive(p, meta, self.cx.now, self.cx.config.reassembly_bytes)?;
            p = IpPacket::parse(&bytes).ok()?;
            if p.fragment.is_some() {
                return None;
            }
        }
        meta.traffic_class = p.header.traffic_class;
        meta.hop_limit = Some(p.header.hop_limit);
        let raw = self.raw_input(sockets, &bytes, p.header, meta);
        if managed && p.header.protocol == ip::TCP {
            return None;
        }
        match p.header.protocol {
            ip::TCP => self.tcp_input(sockets, p, meta, forwarder),
            ip::UDP => {
                let start = p.prefix.len();
                self.udp_input(
                    sockets,
                    (p.header, start..start + p.payload.len(), bytes),
                    meta,
                    raw,
                    forwarder,
                )
            }
            ip::ICMP if p.header.source.is_ipv4() => self.icmp_input(sockets, p, meta),
            ip::ICMPV6 if p.header.source.is_ipv6() => self.icmp_input(sockets, p, meta),
            _ => None,
        }
    }
}
