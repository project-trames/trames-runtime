//! Optional Ethernet II endpoint. One caller owns the clock and all queues.
//!
//! Call [`Port::advance`] on entry to an event loop turn, pass received
//! frames to [`Port::ingest`], then use the port as a layer-three [`Device`].
//! Drain [`Port::front`] with [`Port::complete`] only after driver acceptance.
//! Combine [`Port::poll_at`] with the interface's next deadline. A full
//! driver ring needs writable readiness. Ingest control frames even if IP
//! output is blocked so that address resolution can make progress.
#[cfg(feature = "autoconf")]
pub mod autoconf;
mod cache;
mod control;
#[cfg(feature = "routing")]
mod routing;
use crate::{
    device::{Device, Packet, PacketMeta},
    iface::{Interface, IpCidr},
    time::{Duration, Instant},
    wire::{
        Error, Result,
        ip::{ICMPV6, IpHeader, IpPacket},
        link::{Arp, Ethernet},
        ndp,
    },
};
use alloc::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    vec,
    vec::Vec,
};
pub use cache::NeighborState;
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr};

pub type Mac = [u8; 6];
const BROADCAST: Mac = [255; 6];
const ARP: u16 = 0x806;
const V4: u16 = 0x800;
const V6: u16 = 0x86dd;

fn unicast(mac: Mac) -> bool {
    mac[0] & 1 == 0 && mac != [0; 6]
}
fn multicast(ip: IpAddr) -> Option<Mac> {
    match ip {
        IpAddr::V4(v) if v.is_multicast() => {
            let b = v.octets();
            Some([1, 0, 0x5e, b[1] & 0x7f, b[2], b[3]])
        }
        IpAddr::V6(v) if v.is_multicast() => {
            let b = v.octets();
            Some([0x33, 0x33, b[12], b[13], b[14], b[15]])
        }
        IpAddr::V4(Ipv4Addr::BROADCAST) => Some(BROADCAST),
        _ => None,
    }
}

/// A single host's addresses and default next hops. Use separate ports for
/// distinct links. The embedding driver strips and filters VLAN tags.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Config {
    pub addresses: Vec<IpCidr>,
    pub gateway_v4: Option<Ipv4Addr>,
    pub gateway_v6: Option<Ipv6Addr>,
    /// Additional on-link prefixes, including prefixes announced without
    /// an autonomous address.
    pub on_link: Vec<IpCidr>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    pub no_route: u64,
    pub resolution_failures: u64,
    pub pending_drops: u64,
    pub control_drops: u64,
}

struct Frame {
    bytes: Vec<u8>,
    #[cfg(feature = "autoconf")]
    completion: autoconf::Completion,
}
impl Frame {
    fn new(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            #[cfg(feature = "autoconf")]
            completion: autoconf::Completion::None,
        }
    }
}

pub struct Port {
    now: Instant,
    mac: Mac,
    mtu: usize,
    limit: usize,
    config: Config,
    stats: Stats,
    rx: VecDeque<Received>,
    #[cfg(feature = "routing")]
    router_v6: bool,
    tx: VecDeque<Frame>,
    cache: BTreeMap<IpAddr, cache::Entry>,
    deadlines: BTreeSet<(Instant, IpAddr)>,
    ready: VecDeque<IpAddr>,
    pending: usize,
    #[cfg(feature = "autoconf")]
    link: autoconf::Link,
}
struct Received {
    packet: Packet,
    #[cfg(feature = "routing")]
    group: bool,
}
impl Port {
    /// MTU excludes Ethernet headers and FCS. The record limit bounds each
    /// of ingress, egress, unresolved packets and neighbor records separately.
    /// Memory is committed on demand.
    pub fn new(mac: Mac, mtu: usize, limit: usize) -> Result<Self> {
        if !unicast(mac) || !(68..=65535).contains(&mtu) || limit == 0 {
            return Err(Error::Invalid);
        }
        Ok(Self {
            now: Instant::ZERO,
            mac,
            mtu,
            limit,
            config: Config::default(),
            stats: Stats::default(),
            rx: VecDeque::new(),
            #[cfg(feature = "routing")]
            router_v6: false,
            tx: VecDeque::new(),
            cache: BTreeMap::new(),
            deadlines: BTreeSet::new(),
            ready: VecDeque::new(),
            pending: 0,
            #[cfg(feature = "autoconf")]
            link: autoconf::Link::new(mtu),
        })
    }
    pub fn mac(&self) -> Mac {
        self.mac
    }
    pub fn config(&self) -> &Config {
        &self.config
    }
    pub fn stats(&self) -> Stats {
        self.stats
    }
    /// Replace the host configuration in both layers. A change invalidates
    /// old next hops and any queued packets using the old addresses.
    pub fn configure(&mut self, iface: &mut Interface, config: Config) -> Result<()> {
        if config.addresses.iter().any(|a| {
            let ip = a.address();
            ip.is_unspecified()
                || ip.is_multicast()
                || ip.is_loopback()
                || ip == IpAddr::V4(Ipv4Addr::BROADCAST)
                || ip.is_ipv6() && self.mtu < 1280
        }) || config.gateway_v4.is_some_and(|ip| {
            ip.is_unspecified() || ip.is_loopback() || ip.is_multicast() || ip.is_broadcast()
        }) || config
            .gateway_v6
            .is_some_and(|ip| ip.is_unspecified() || ip.is_loopback() || ip.is_multicast())
        {
            return Err(Error::Invalid);
        }
        if self.config != config {
            self.flush();
            let seed = iface.context().config.random_seed;
            iface.reset_link(seed);
            self.config = config;
        }
        iface.update_ip_addrs(|v| v.clone_from(&self.config.addresses));
        Ok(())
    }
    /// Invalidate address resolution and queued frames after a link change.
    pub fn flush(&mut self) {
        #[cfg(feature = "autoconf")]
        {
            self.link = autoconf::Link::new(self.mtu);
        }
        self.cache.clear();
        self.deadlines.clear();
        self.ready.clear();
        self.pending = 0;
        self.rx.clear();
        self.tx.clear();
    }
    pub fn front(&self) -> Option<&[u8]> {
        self.tx.front().map(|f| f.bytes.as_slice())
    }
    /// Remove the first frame only after a complete write.
    pub fn complete(&mut self) -> Option<Vec<u8>> {
        self.pop_frame().map(|f| f.bytes)
    }
    fn pop_frame(&mut self) -> Option<Frame> {
        let frame = self.tx.pop_front()?;
        self.service();
        Some(frame)
    }
    pub fn pending_packets(&self) -> usize {
        self.pending
    }
    pub fn advance(&mut self, now: Instant) {
        self.now = self.now.max(now);
        self.service();
    }
    /// No housekeeping timer for idle reachable or stale entries. When
    /// output is full, complete() runs any outstanding control work.
    pub fn poll_at(&self) -> Option<Instant> {
        if !self.rx.is_empty() {
            return Some(self.now);
        }
        if self.tx.len() == self.limit {
            return None;
        }
        self.deadlines.first().map(|&(at, _)| at)
    }
    fn local(&self, addr: IpAddr) -> bool {
        self.config.addresses.iter().any(|a| a.address() == addr)
    }
    fn broadcast(&self, addr: Ipv4Addr) -> bool {
        self.config
            .addresses
            .iter()
            .any(|a| a.is_broadcast(addr.into()))
    }
    /// Unicast neighbor selected for this destination. Multicast and
    /// broadcast delivery do not use a gateway.
    pub fn next_hop(&self, addr: IpAddr) -> Option<IpAddr> {
        self.lookup(addr, None)
    }
    /// Resolve a packet with an already selected source. IPv6 can prefer
    /// that source's upstream over an otherwise preferred default router.
    pub fn next_hop_from(&self, source: IpAddr, addr: IpAddr) -> Option<IpAddr> {
        match (source, addr) {
            (IpAddr::V6(ip), IpAddr::V6(_)) => self.lookup(addr, Some(ip)),
            (IpAddr::V4(_), IpAddr::V4(_)) => self.lookup(addr, None),
            _ => None,
        }
    }
    fn lookup(&self, addr: IpAddr, _source: Option<Ipv6Addr>) -> Option<IpAddr> {
        if addr.is_multicast() || addr == IpAddr::V4(Ipv4Addr::BROADCAST) {
            return None;
        }
        #[cfg(feature = "autoconf")]
        if let IpAddr::V6(dst) = addr
            && let Some(via) = self.link.policy.via(&self.config.addresses, _source, dst)
        {
            return Some(via.into());
        }
        if self
            .config
            .addresses
            .iter()
            .chain(&self.config.on_link)
            .any(|a| a.contains(addr))
            || matches!(addr,IpAddr::V6(a) if a.is_unicast_link_local())
        {
            return Some(addr);
        }
        match addr {
            IpAddr::V4(_) => self.config.gateway_v4.map(IpAddr::from),
            IpAddr::V6(_) => self.config.gateway_v6.map(IpAddr::from),
        }
    }
    /// Driver supplies an Ethernet II frame without FCS. A filtered frame
    /// returns Ok(false). Errors never consume ingress record credit.
    pub fn ingest(&mut self, frame: &[u8], meta: PacketMeta) -> Result<bool> {
        self.ingest_with(frame, meta, |_, _, _| Ok(false))
    }
    fn ingest_with(
        &mut self,
        frame: &[u8],
        meta: PacketMeta,
        mut control: impl FnMut(&mut Self, Ethernet<'_>, Option<IpPacket<'_>>) -> Result<bool>,
    ) -> Result<bool> {
        let f = Ethernet::parse(frame)?;
        if !f.tags.is_empty()
            || !unicast(f.source)
            || f.source == self.mac
            || f.destination != self.mac && f.destination[0] & 1 == 0
        {
            return Ok(false);
        }
        if meta.tcp_segment_size != 0 || meta.udp_segment_size != 0 {
            return Err(Error::Unsupported);
        }
        if f.ether_type == ARP {
            if f.destination != self.mac && f.destination != BROADCAST {
                return Ok(false);
            }
            if control(self, f, None)? {
                return Ok(true);
            }
            return self.arp_input(f);
        }
        if !matches!(f.ether_type, V4 | V6) {
            return Ok(false);
        }
        let ip = IpPacket::parse(f.payload)?;
        let dst = ip.header.destination;
        if (f.ether_type == V4) != dst.is_ipv4() {
            return Err(Error::Invalid);
        }
        let n = ip.prefix.len() + ip.payload.len();
        if n > self.mtu {
            return Err(Error::TooLarge);
        }
        if dst.is_multicast() {
            if multicast(dst) != Some(f.destination) {
                return Ok(false);
            }
        } else if f.destination != self.mac && !(f.destination == BROADCAST && dst.is_ipv4()) {
            return Ok(false);
        }
        if control(self, f, Some(ip))? {
            return Ok(true);
        }
        if ip.header.protocol == ICMPV6
            && dst.is_ipv6()
            && matches!(ip.payload.first(), Some(135 | 136))
        {
            return self.neighbor_input(f, &ip);
        }
        if self.rx.len() >= self.limit {
            return Err(Error::Exhausted);
        }
        self.rx.push_back(Received {
            packet: (f.payload[..n].to_vec(), meta),
            #[cfg(feature = "routing")]
            group: f.destination[0] & 1 != 0,
        });
        Ok(true)
    }

    fn frame(&mut self, dst: Mac, kind: u16, payload: &[u8]) {
        debug_assert!(self.tx.len() < self.limit);
        let mut out = vec![0u8; (14 + payload.len()).max(60)];
        Ethernet {
            destination: dst,
            source: self.mac,
            ether_type: kind,
            tags: &[],
            payload,
        }
        .emit(&mut out)
        .expect("sized Ethernet frame");
        self.tx.push_back(Frame::new(out));
    }

    fn data(&mut self, dst: Mac, mut bytes: Vec<u8>) {
        let kind = if bytes[0] >> 4 == 4 { V4 } else { V6 };
        let n = bytes.len();
        bytes.resize((n + 14).max(60), 0);
        bytes.copy_within(..n, 14);
        bytes[..6].copy_from_slice(&dst);
        bytes[6..12].copy_from_slice(&self.mac);
        bytes[12..14].copy_from_slice(&kind.to_be_bytes());
        self.tx.push_back(Frame::new(bytes));
    }
}
impl Device for Port {
    fn mtu(&self) -> usize {
        self.mtu
    }
    #[cfg(feature = "autoconf")]
    fn ipv6_mtu(&self) -> usize {
        self.link.mtu
    }
    fn receive(&mut self) -> Option<Packet> {
        self.rx.pop_front().map(|r| r.packet)
    }
    fn transmit(&mut self, bytes: Vec<u8>, meta: PacketMeta) -> core::result::Result<(), Vec<u8>> {
        self.send_ip(bytes, meta, false, None)
    }
}
impl Port {
    fn send_ip(
        &mut self,
        bytes: Vec<u8>,
        meta: PacketMeta,
        managed_v6: bool,
        next_hop: Option<IpAddr>,
    ) -> core::result::Result<(), Vec<u8>> {
        if self.tx.len() >= self.limit {
            return Err(bytes);
        }
        let Ok(ip) = IpPacket::parse(&bytes) else {
            self.stats.no_route += 1;
            return Ok(());
        };
        let source = ip.header.source;
        let destination = ip.header.destination;
        let foreign = managed_v6 && destination.is_ipv6() && !self.local(source);
        // Before link-local DAD completes, MLD listeners use the unspecified
        // source. This exception never applies to ordinary IPv6 traffic.
        #[cfg(feature = "multicast")]
        let foreign = foreign
            && !(source.is_unspecified()
                && destination.is_multicast()
                && crate::wire::multicast::parse(&bytes).is_ok());
        if bytes.len() > self.mtu
            || destination.is_ipv6() && bytes.len() > self.ipv6_mtu()
            || foreign
            || meta.udp_segment_size != 0
            || meta.tcp_segment_size != 0
            || ip.prefix.len() + ip.payload.len() != bytes.len()
        {
            self.stats.no_route += 1;
        } else if let Some(mac) = multicast(destination) {
            self.data(mac, bytes);
        } else if matches!(destination,IpAddr::V4(v) if self.broadcast(v)) {
            self.data(BROADCAST, bytes);
        } else if let Some(next) = next_hop.or_else(|| self.next_hop_from(source, destination)) {
            self.forward(next, bytes);
            #[cfg(feature = "autoconf")]
            if let IpAddr::V6(src) = source
                && self.tx.len() < self.limit
                && let Some(router) = self.link.probe(src, destination, next, self.now)
            {
                self.probe_router(router);
            }
        } else {
            self.stats.no_route += 1;
        }
        Ok(())
    }
}
