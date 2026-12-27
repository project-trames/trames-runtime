//! Optional DHCPv4 and IPv6 router discovery, SLAAC and duplicate address
//! detection. All timers use the caller's clock. The client owns the
//! interface's address list, including any initial static configuration.
//!
//! Call [`Client::advance`] before receiving, and again after input to
//! publish configuration changes. Drive [`Client::poll_at`] alongside the
//! interface. The client is itself a [`Device`]. Reported name servers are
//! data for the embedding resolver, never changes to the host OS.
use super::*;
mod dhcp;
mod slaac;
use crate::wire::{
    ip::UDP,
    transport::{self, Udp},
};
pub use dhcp::{DhcpState, Lease};

#[derive(Clone, Copy, Debug)]
pub struct Settings {
    pub dhcp_v4: bool,
    /// Caller-chosen, nonzero interface identifier for /64 SLAAC. None
    /// disables IPv6 autoconfiguration. Do not derive it from a global MAC.
    pub interface_id: Option<[u8; 8]>,
    /// Supply a fresh random seed for each independent link acquisition.
    pub seed: u64,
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
    port: Port,
    base: Config,
    dhcp: Option<dhcp::State>,
    v6: Option<slaac::State>,
    // Expirations can still run with a blocked transmitter. Cache both
    // deadlines so a regular data packet never walks the prefix tables.
    v6_at: [Instant; 2],
    dirty: bool,
    dns: Vec<IpAddr>,
    conflicts: u64,
}
impl Client {
    pub fn new(port: Port, settings: Settings) -> Result<Self> {
        if settings.dhcp_v4 && port.mtu < 576
            || settings.interface_id.is_some() && port.mtu < 1280
            || settings.interface_id == Some([0; 8])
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
                .map(|id| slaac::State::new(now, id, settings.seed, port.limit)),
            port,
            base,
            v6_at: [NEVER; 2],
            dirty: true,
            dns: Vec::new(),
            conflicts: 0,
        })
    }
    /// Reset dynamic state after a link change. Drop all old link queues and
    /// make only static addresses usable until acquisition succeeds again.
    pub fn restart(&mut self, now: Instant, iface: &mut Interface, seed: u64) {
        self.port.flush();
        self.port.now = self.port.now.max(now);
        self.port.config.clone_from(&self.base);
        if let Some(d) = &mut self.dhcp {
            *d = dhcp::State::new(self.port.now, seed);
        }
        if let Some(s) = &mut self.v6 {
            *s = slaac::State::new(self.port.now, s.identifier(), seed, self.port.limit);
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
    pub fn complete(&mut self) -> Option<Vec<u8>> {
        self.port.complete()
    }
    pub fn dhcp_state(&self) -> Option<DhcpState> {
        self.dhcp.as_ref().map(|d| d.phase)
    }
    /// Returns a lease only after IPv4 address conflict checks.
    pub fn lease(&self) -> Option<&Lease> {
        self.dhcp.as_ref()?.active()
    }
    pub fn dns_servers(&self) -> &[IpAddr] {
        &self.dns
    }
    pub fn conflicts(&self) -> u64 {
        self.conflicts
    }
    pub fn poll_at(&self) -> Option<Instant> {
        let writable = self.port.tx.len() < self.port.limit;
        [
            self.port.poll_at(),
            self.dirty.then_some(self.port.now),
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
        self.port.ingest_with(frame, meta, |f, ip| {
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
                        s.advertise(now, ra);
                        self.dirty = true;
                    }
                    return Ok(true);
                }
                if matches!(ip.payload.first(), Some(135 | 136))
                    && ip.fragment.is_none()
                    && (h.source.is_unspecified() || ip.payload[0] == 136)
                {
                    let nd = ndp::Neighbor::parse(&ip)?;
                    if s.conflict(nd.target) {
                        self.conflicts += 1;
                        self.dirty = true;
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        })
    }
    /// The return value reports address, route, DNS or preference changes.
    pub fn advance(&mut self, now: Instant, iface: &mut Interface) -> bool {
        self.port.advance(now);
        if let Some(d) = &mut self.dhcp {
            self.dirty |= d.advance(&mut self.port);
        }
        if let Some(s) = &mut self.v6
            && (self.dirty
                || self.v6_at[usize::from(self.port.tx.len() < self.port.limit)] <= self.port.now)
        {
            self.dirty |= s.advance(&mut self.port);
            self.v6_at = [s.deadline(false), s.deadline(true)];
        }
        if !core::mem::take(&mut self.dirty) {
            return false;
        }
        let mut config = self.base.clone();
        let mut dns = Vec::new();
        let mut deprecated = Vec::new();
        if let Some(lease) = self.lease() {
            config
                .addresses
                .push(IpCidr::new(lease.address.into(), lease.prefix));
            config.gateway_v4 = lease.router.or(config.gateway_v4);
            dns.extend(lease.dns.iter().copied().map(IpAddr::from));
        }
        if let Some(s) = &self.v6 {
            s.publish(&mut config, &mut dns, &mut deprecated);
        }
        let changed = self.port.config != config
            || self.dns != dns
            || iface.context().deprecated != deprecated
            || iface.ip_addrs() != config.addresses;
        if changed {
            self.dns = dns;
            self.port.install(config);
            iface.update_ip_addrs(|a| a.clone_from(&self.port.config.addresses));
            iface.context().deprecated = deprecated;
        }
        changed
    }
}
impl Device for Client {
    fn mtu(&self) -> usize {
        self.port.mtu()
    }
    fn receive(&mut self) -> Option<Packet> {
        self.port.receive()
    }
    fn transmit(&mut self, b: Vec<u8>, meta: PacketMeta) -> core::result::Result<(), Vec<u8>> {
        self.port.transmit(b, meta)
    }
}
impl Port {
    fn install(&mut self, config: Config) {
        // Do not discard replies or other-family traffic when merely adding
        // an address. Invalidate stale next hops on withdrawal or rerouting.
        for v6 in [false, true] {
            let lost = self
                .config
                .addresses
                .iter()
                .any(|a| a.address().is_ipv6() == v6 && !config.addresses.contains(a))
                || self
                    .config
                    .on_link
                    .iter()
                    .any(|a| a.address().is_ipv6() == v6 && !config.on_link.contains(a));
            let moved = if v6 {
                self.config.gateway_v6.is_some() && self.config.gateway_v6 != config.gateway_v6
            } else {
                self.config.gateway_v4.is_some() && self.config.gateway_v4 != config.gateway_v4
            };
            if !lost && !moved {
                continue;
            }
            self.deadlines.retain(|(_, ip)| ip.is_ipv6() != v6);
            self.ready.retain(|ip| ip.is_ipv6() != v6);
            self.cache.retain(|ip, _| ip.is_ipv6() != v6);
            self.pending = self.cache.values().map(|e| e.queued()).sum();
            self.tx.retain(|f| {
                let Ok(e) = Ethernet::parse(f) else {
                    return false;
                };
                if (e.ether_type == V6) != v6 {
                    return true;
                }
                let Ok(p) = IpPacket::parse(e.payload) else {
                    return false;
                };
                p.header.source.is_unspecified()
                    || (!moved || p.header.destination.is_multicast())
                        && config
                            .addresses
                            .iter()
                            .any(|a| a.address() == p.header.source)
            });
        }
        self.config = config;
    }
}
