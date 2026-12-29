//! DHCPv4, IPv6 router discovery, SLAAC, temporary addresses, DHCPv6 and
//! duplicate detection. All timers use the caller's clock. The client owns the
//! interface's address list, including any initial static configuration.
//!
//! Call [`Client::advance`] before receiving, and again after input to
//! publish configuration changes. Drive [`Client::poll_at`] alongside the
//! interface. The client is itself a [`Device`]. Reported name servers are
//! data for the embedding resolver, never changes to the host OS.
//!
//! [`Client::new`] keeps DHCPv6 and temporary addresses disabled. To opt in,
//! supply a stable DUID and interface ID, a per-acquisition seed and fresh
//! random values for each DHCPv6 exchange and temporary address.
//!
//! ```
//! use trames_tcpip_core::{
//!     ethernet::{Port, autoconf::*},
//!     wire::Result,
//! };
//!
//! fn attach(
//!     port: Port,
//!     duid: Vec<u8>,
//!     interface_id: [u8; 8],
//!     seed: u64,
//!     transaction_id: fn() -> [u8; 3],
//!     random_iid: fn() -> Option<[u8; 8]>,
//! ) -> Result<Client> {
//!     Client::with_ipv6(
//!         port,
//!         Settings { dhcp_v4: false, interface_id: Some(interface_id), seed },
//!         Ipv6Options {
//!             dhcp: Some(Dhcpv6Config {
//!                 mode: Dhcpv6Mode::Auto, duid, iaid: 1, transaction_id,
//!             }),
//!             temporary: Some(TemporaryAddresses {
//!                 random_iid, prefer_temporary: true,
//!             }),
//!         },
//!     )
//! }
//! ```
use super::*;
mod address;
use address::Address;
mod dhcp;
mod dhcpv6;
pub use dhcpv6::{Dhcpv6Config, Dhcpv6Lease, Dhcpv6Mode, Dhcpv6State};
mod discovery;
mod privacy;
pub use privacy::TemporaryAddresses;
mod routes;
mod slaac;
use crate::wire::{
    ip::UDP,
    transport::{self, Udp},
};
use alloc::string::String;
pub use dhcp::{DhcpState, Lease};
pub(super) use routes::Link;
pub(crate) use routes::Policy;

// Only control frames whose timers depend on driver acceptance need a
// callback. Raw packets, including application-generated NDP, have none.
#[derive(Clone, Copy)]
pub(super) enum Completion {
    None,
    Probe(Ipv6Addr),
    Dhcpv6,
}

struct Published {
    config: Config,
    dns: Vec<IpAddr>,
    search: Vec<String>,
    policy: Policy,
    mtu: usize,
}

#[derive(Clone, Copy, Debug)]
pub struct Settings {
    pub dhcp_v4: bool,
    /// Caller-chosen, nonzero interface identifier for /64 SLAAC. None
    /// disables IPv6 autoconfiguration. Do not derive it from a global MAC.
    pub interface_id: Option<[u8; 8]>,
    /// Supply a fresh random seed for each independent link acquisition.
    pub seed: u64,
}

/// Opt-in IPv6 services. The interface identifier in [`Settings`] is
/// required for link-local addressing even on DHCPv6-only networks.
#[derive(Clone, Default)]
pub struct Ipv6Options {
    pub dhcp: Option<Dhcpv6Config>,
    pub temporary: Option<TemporaryAddresses>,
}
struct Jitter(u64);
impl Jitter {
    fn next(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 32) as u32
    }
    fn delay(&mut self, ms: u32) -> Duration {
        Duration::from_millis(u64::from(self.next() % ms))
    }
}
const NEVER: Instant = Instant::from_millis(u64::MAX);
fn until(now: Instant, secs: u32) -> Instant {
    if secs == u32::MAX {
        NEVER
    } else {
        now + Duration::from_secs(u64::from(secs))
    }
}
fn valid(ip: Ipv4Addr) -> bool {
    !ip.is_broadcast() && !ip.is_multicast() && !ip.is_loopback() && ip.octets()[0] != 0
}

pub struct Client {
    pub(super) port: Port,
    base: Config,
    dhcp: Option<dhcp::State>,
    v6: Option<slaac::State>,
    // Expirations can still run with a blocked transmitter. Cache both
    // deadlines so a regular data packet never walks the prefix tables.
    v6_at: [Instant; 2],
    dirty: bool,
    dns: Vec<IpAddr>,
    search: Vec<String>,
    conflicts: u64,
}
impl Client {
    pub fn new(port: Port, settings: Settings) -> Result<Self> {
        Self::with_ipv6(port, settings, Ipv6Options::default())
    }
    pub fn with_ipv6(port: Port, settings: Settings, options: Ipv6Options) -> Result<Self> {
        if settings.dhcp_v4 && port.mtu < 576
            || settings.interface_id.is_some() && port.mtu < 1280
            || settings.interface_id == Some([0; 8])
            || settings.interface_id.is_none()
                && (options.temporary.is_some() || options.dhcp.is_some())
            || options.dhcp.as_ref().is_some_and(|d| !d.valid())
        {
            return Err(Error::Invalid);
        }
        let now = port.now;
        let base = port.config.clone();
        Ok(Self {
            dhcp: settings
                .dhcp_v4
                .then(|| dhcp::State::new(now, settings.seed)),
            v6: settings
                .interface_id
                .map(|id| slaac::State::new(now, id, settings.seed, port.limit, options)),
            port,
            base,
            v6_at: [NEVER; 2],
            dirty: true,
            dns: Vec::new(),
            search: Vec::new(),
            conflicts: 0,
        })
    }
    /// Reset dynamic state after a link change. Drop all old link queues and
    /// make only static addresses usable until acquisition succeeds again.
    pub fn restart(&mut self, now: Instant, iface: &mut Interface, seed: u64) {
        self.port.flush();
        iface.reset_link(seed);
        self.port.now = self.port.now.max(now);
        self.port.config.clone_from(&self.base);
        if let Some(d) = &mut self.dhcp {
            *d = dhcp::State::new(self.port.now, seed);
        }
        if let Some(s) = &mut self.v6 {
            *s = slaac::State::new(
                self.port.now,
                s.identifier(),
                seed,
                self.port.limit,
                s.options.clone(),
            );
        }
        self.dirty = true;
        self.advance(self.port.now, iface);
    }
    pub fn port(&self) -> &Port {
        &self.port
    }
    pub fn front(&self) -> Option<&[u8]> {
        self.port.front()
    }
    /// Acknowledge a successful write at the last clock supplied to `advance`.
    /// Duplicate detection and DHCPv6 retry intervals start at this point.
    pub fn complete(&mut self) -> Option<Vec<u8>> {
        let frame = self.port.pop_frame()?;
        if let Some(s) = &mut self.v6 {
            match frame.completion {
                Completion::None => return Some(frame.bytes),
                Completion::Probe(ip) => {
                    s.probe(ip, Some(self.port.now + self.port.link.retransmit));
                }
                Completion::Dhcpv6 => {
                    if let Some(d) = &mut s.dhcp {
                        d.sent(self.port.now);
                    }
                }
            }
            self.v6_at = [s.deadline(false), s.deadline(true)];
        }
        Some(frame.bytes)
    }
    pub fn dhcp_state(&self) -> Option<DhcpState> {
        self.dhcp.as_ref().map(|d| d.phase)
    }
    pub fn dhcpv6_state(&self) -> Option<Dhcpv6State> {
        self.v6.as_ref()?.dhcp.as_ref().map(|d| d.phase)
    }
    /// Assigned IA_NA addresses which have completed duplicate detection.
    pub fn dhcpv6_leases(&self) -> impl Iterator<Item = Dhcpv6Lease> + '_ {
        self.v6
            .iter()
            .filter_map(|s| s.dhcp.as_ref())
            .flat_map(|d| d.leases())
    }
    /// Returns a lease only after IPv4 address conflict checks.
    pub fn lease(&self) -> Option<&Lease> {
        self.dhcp.as_ref()?.active()
    }
    pub fn dns_servers(&self) -> &[IpAddr] {
        &self.dns
    }
    /// Search suffixes in DNS presentation format, without a trailing dot.
    pub fn search_domains(&self) -> &[String] {
        &self.search
    }
    /// Confirm progress to a next hop (not the remote endpoint).
    pub fn confirm(&mut self, neighbor: IpAddr) {
        self.port.confirm(neighbor);
    }
    pub fn conflicts(&self) -> u64 {
        self.conflicts
    }
    /// Number of prefixes where temporary address generation stopped
    /// after repeated identifier or duplicate detection failures.
    pub fn temporary_failures(&self) -> usize {
        self.v6.as_ref().map_or(0, |s| s.privacy.failures())
    }
    pub fn is_temporary(&self, address: Ipv6Addr) -> bool {
        self.port
            .link
            .policy
            .sources
            .iter()
            .any(|s| s.address == address && s.temporary)
    }
    pub fn poll_at(&self) -> Option<Instant> {
        let writable = self.port.tx.len() < self.port.limit;
        [
            self.port.poll_at(),
            (writable && !self.port.link.retry.is_empty()).then_some(self.port.now),
            (self.dirty || self.port.link.changed).then_some(self.port.now),
            self.dhcp.as_ref().map(|d| d.deadline(writable)),
            Some(self.v6_at[usize::from(writable)]),
        ]
        .into_iter()
        .flatten()
        .filter(|t| *t != NEVER)
        .min()
    }
    pub fn ingest(&mut self, frame: &[u8], meta: PacketMeta) -> Result<bool> {
        let now = self.port.now;
        let mac = self.port.mac;
        self.port.ingest_with(frame, meta, |port, f, ip| {
            let Some(ip) = ip else {
                if let Some(d) = &mut self.dhcp {
                    let arp = Arp::parse(f.payload)?;
                    if arp.sender_mac == f.source && d.conflict(now, arp) {
                        self.conflicts += 1;
                        self.dirty = true;
                        return Ok(true);
                    }
                }
                return Ok(false);
            };
            let h = ip.header;
            if h.protocol == UDP
                && h.source.is_ipv4()
                && ip.fragment.is_none()
                && ip.payload.starts_with(&[0, 67, 0, 68])
                && let Some(d) = &mut self.dhcp
            {
                if !ip.valid_checksum()
                    || !transport::valid_checksum(h.source, h.destination, UDP, ip.payload)
                {
                    return Err(Error::Invalid);
                }
                self.dirty |= d.reply(now, mac, h.destination, Udp::parse(ip.payload)?.payload)?;
                return Ok(true);
            }
            if h.protocol == UDP
                && let IpAddr::V6(src) = h.source
                && ip.fragment.is_none()
                && ip.payload.starts_with(&[2, 35, 2, 34])
                && let Some(s) = &mut self.v6
                && let Some(d) = &mut s.dhcp
            {
                if h.destination != s.link || !discovery::server(src) {
                    return Ok(false);
                }
                if !transport::valid_checksum(h.source, h.destination, UDP, ip.payload) {
                    return Err(Error::Invalid);
                }
                self.dirty |= d.reply(now, Udp::parse(ip.payload)?.payload)?;
                return Ok(true);
            }
            if h.protocol == ICMPV6
                && h.source.is_ipv6()
                && let Some(s) = &mut self.v6
            {
                if ip.payload.first() == Some(&134) {
                    if h.destination == IpAddr::V6(control::ALL_NODES) || s.owns(h.destination) {
                        let ra = ndp::RouterAdvertisement::parse(&ip)?;
                        if ra.options.source_mac().is_some_and(|m| m != f.source) {
                            return Err(Error::Invalid);
                        }
                        s.advertise(port, ra);
                        self.dirty = true;
                    }
                    return Ok(true);
                }
                if matches!(ip.payload.first(), Some(135 | 136))
                    && ip.fragment.is_none()
                    && (h.source.is_unspecified() || ip.payload[0] == 136)
                {
                    let nd = ndp::Neighbor::parse(&ip)?;
                    if (h.destination == IpAddr::V6(control::ALL_NODES)
                        || h.destination == IpAddr::V6(ndp::solicited_node(nd.target))
                        || port.local(h.destination))
                        && s.conflict(now, nd.target)
                    {
                        self.conflicts += 1;
                        self.dirty = true;
                        return Ok(true);
                    }
                    if let Some(flags) = nd.advertisement {
                        let accepted = port.neighbor_input(f, &ip)?;
                        if accepted
                            && !flags.router
                            && port.neighbor(nd.target.into()).is_some_and(|(_, m)| {
                                m.is_some() && nd.mac.is_none_or(|mac| Some(mac) == m)
                            })
                        {
                            self.dirty |= s.withdraw(port.now, nd.target);
                        }
                        return Ok(accepted);
                    }
                }
            }
            Ok(false)
        })
    }
    /// The return value reports address, route, DNS or preference changes.
    pub fn advance(&mut self, now: Instant, iface: &mut Interface) -> bool {
        self.port.advance(now);
        self.dirty |= core::mem::take(&mut self.port.link.changed);
        if let Some(d) = &mut self.dhcp {
            self.dirty |= d.advance(&mut self.port);
        }
        if let Some(s) = &mut self.v6
            && (self.dirty
                || self.v6_at[usize::from(self.port.tx.len() < self.port.limit)] <= self.port.now)
        {
            self.dirty |= s.advance(&mut self.port);
            #[cfg(feature = "multicast")]
            iface.tentative_addresses(s.tentative());
            self.v6_at = [s.deadline(false), s.deadline(true)];
        }
        if !core::mem::take(&mut self.dirty) {
            self.port.retry_routers();
            return false;
        }
        let mut out = Published {
            config: self.base.clone(),
            dns: Vec::new(),
            search: Vec::new(),
            policy: Policy::default(),
            mtu: self.port.mtu,
        };
        if let Some(lease) = self.lease() {
            out.config
                .addresses
                .push(IpCidr::new(lease.address.into(), lease.prefix));
            out.config.gateway_v4 = lease.router.or(out.config.gateway_v4);
            out.dns.extend(lease.dns.iter().copied().map(IpAddr::from));
        }
        if let Some(s) = &self.v6 {
            s.publish(&self.port.link, &mut out);
        }
        let Published {
            config,
            dns,
            search,
            policy,
            mtu,
        } = out;
        let changed = self.port.config != config
            || self.dns != dns
            || self.search != search
            || self.port.link.mtu != mtu
            || iface.context().ipv6 != policy
            || iface.ip_addrs() != config.addresses;
        if changed {
            self.dns = dns;
            self.search = search;
            self.port.install(config, &policy, mtu);
            iface.update_ip_addrs(|a| a.clone_from(&self.port.config.addresses));
            iface.context().ipv6 = policy;
        }
        self.port.retry_routers();
        changed
    }
}
impl Device for Client {
    fn mtu(&self) -> usize {
        self.port.mtu()
    }
    fn ipv6_mtu(&self) -> usize {
        self.port.ipv6_mtu()
    }
    fn receive(&mut self) -> Option<Packet> {
        self.port.receive()
    }
    fn transmit(&mut self, b: Vec<u8>, meta: PacketMeta) -> core::result::Result<(), Vec<u8>> {
        self.port.send_ip(b, meta, self.v6.is_some(), None)
    }
}

impl Port {
    fn retry_routers(&mut self) {
        while self.tx.len() < self.limit
            && let Some((failed, bytes)) = self.link.retry.pop_front()
        {
            self.pending -= 1;
            if let Ok(ip) = IpPacket::parse(&bytes)
                && bytes.len() <= self.link.mtu
                && self.local(ip.header.source)
                && let Some(next) = self.next_hop_from(ip.header.source, ip.header.destination)
                && next != failed
            {
                self.forward(next, bytes);
            } else {
                self.stats.pending_drops += 1;
            }
        }
    }
    fn install(&mut self, config: Config, policy: &Policy, mtu: usize) {
        let old = core::mem::replace(&mut self.config, config);
        let moved = old.gateway_v4.is_some() && old.gateway_v4 != self.config.gateway_v4;
        let lost = old
            .addresses
            .iter()
            .any(|a| a.address().is_ipv4() && !self.config.addresses.contains(a));
        if lost || moved {
            self.deadlines.retain(|(_, ip)| ip.is_ipv6());
            self.ready.retain(IpAddr::is_ipv6);
            self.cache.retain(|ip, _| ip.is_ipv6());
            self.pending =
                self.cache.values().map(|e| e.queued()).sum::<usize>() + self.link.retry.len();
            self.tx.retain(|f| {
                let Ok(e) = Ethernet::parse(&f.bytes) else {
                    return false;
                };
                if e.ether_type == V6 {
                    return true;
                }
                let Ok(p) = IpPacket::parse(e.payload) else {
                    return false;
                };
                p.header.source.is_unspecified()
                    || !moved
                        && self
                            .config
                            .addresses
                            .iter()
                            .any(|a| a.address() == p.header.source)
            });
        }
        let reroute = self.link.policy.routes != policy.routes
            || self.link.policy.prefixes != policy.prefixes
            || old.gateway_v6 != self.config.gateway_v6
            || old.on_link != self.config.on_link
            || old
                .addresses
                .iter()
                .filter(|c| c.address().is_ipv6())
                .ne(self
                    .config
                    .addresses
                    .iter()
                    .filter(|c| c.address().is_ipv6()));
        let shrink = mtu < self.link.mtu;
        self.link.mtu = mtu;
        self.link.policy.clone_from(policy);
        self.link.prune();
        if !reroute && !shrink {
            return;
        }
        self.revalidate_neighbors();
        // Retain active neighbor state, including the backup router's MAC.
        // Already-framed unicast data must be resolved again after a change.
        let mut tx = core::mem::take(&mut self.tx);
        tx.retain(|f| {
            let Ok(e) = Ethernet::parse(&f.bytes) else {
                return false;
            };
            if e.ether_type != V6 {
                return true;
            }
            let Ok(ip) = IpPacket::parse(e.payload) else {
                return false;
            };
            if e.payload.len() > mtu
                || (!ip.header.source.is_unspecified() && !self.local(ip.header.source))
            {
                return false;
            }
            if !reroute
                || ip.header.destination.is_multicast()
                || ip.header.destination.is_loopback()
                || ip.header.protocol == ICMPV6 && matches!(ip.payload.first(), Some(135 | 136))
            {
                return true;
            }
            if let Some(next) = self.next_hop_from(ip.header.source, ip.header.destination)
                && self
                    .neighbor(next)
                    .is_some_and(|(_, m)| m == Some(e.destination))
            {
                return true;
            }
            if self.pending < self.limit {
                self.pending += 1;
                self.link
                    .retry
                    .push_back((Ipv6Addr::UNSPECIFIED.into(), e.payload.to_vec()));
            } else {
                self.stats.pending_drops += 1;
            }
            false
        });
        self.tx = tx;
    }
}
