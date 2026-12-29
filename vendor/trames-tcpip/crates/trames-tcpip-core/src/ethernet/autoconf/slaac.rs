//! Router solicitations, RFC 4862 lifetimes and duplicate address detection.
//! Track the on-link and autonomous flags independently.
use super::*;
use crate::wire::icmp;
use discovery::{Discovery, PrefixInfo};
const ALL_ROUTERS: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 2);
const TWO_HOURS: Duration = Duration::from_secs(7200);
pub(super) struct State {
    pub options: Ipv6Options,
    pub privacy: privacy::Privacy,
    pub link: Ipv6Addr,
    pub dhcp: Option<dhcpv6::State>,
    router_solicitations: u8,
    rs_at: Instant,
    addresses: BTreeMap<Ipv6Addr, Address>,
    discovery: Discovery,
    limit: usize,
}
impl State {
    pub fn new(now: Instant, id: [u8; 8], seed: u64, limit: usize, options: Ipv6Options) -> Self {
        let link = Ipv6Addr::from_bits(0xfe80u128 << 112 | u128::from(u64::from_be_bytes(id)));
        let mut jitter = Jitter(seed);
        let mut addresses = BTreeMap::new();
        addresses.insert(link, Address::new(now + jitter.delay(1001), NEVER, NEVER));
        Self {
            dhcp: options
                .dhcp
                .clone()
                .map(|config| dhcpv6::State::new(config, seed, limit)),
            options,
            privacy: privacy::Privacy::new(seed),
            link,
            router_solicitations: 0,
            rs_at: NEVER,
            addresses,
            discovery: Discovery::default(),
            limit,
        }
    }
    pub fn identifier(&self) -> [u8; 8] {
        (self.link.to_bits() as u64).to_be_bytes()
    }
    #[cfg(feature = "multicast")]
    pub fn tentative(&self) -> impl Iterator<Item = Ipv6Addr> + '_ {
        self.addresses
            .iter()
            .filter_map(|(&ip, a)| a.tentative().then_some(ip))
            .chain(self.privacy.tentative())
            .chain(self.dhcp.iter().flat_map(dhcpv6::State::tentative))
    }
    pub fn owns(&self, addr: IpAddr) -> bool {
        matches!(addr,IpAddr::V6(ip) if self.addresses.get(&ip).is_some_and(Address::usable) || self.privacy.owns(ip) || self.dhcp.as_ref().is_some_and(|d| d.owns(ip)))
    }
    pub fn conflict(&mut self, now: Instant, target: Ipv6Addr) -> bool {
        let declined = self.dhcp.as_mut().is_some_and(|d| d.conflict(now, target));
        if self
            .addresses
            .get_mut(&target)
            .is_some_and(Address::conflict)
        {
            if target == self.link {
                self.rs_at = NEVER;
            }
            return true;
        }
        self.privacy.conflict(target) || declined
    }
    // None checks a queued probe is still needed. Some acknowledges
    // transmission and starts the quiet interval for this target.
    pub fn probe(&mut self, target: Ipv6Addr, sent_until: Option<Instant>) -> bool {
        self.addresses
            .get_mut(&target)
            .is_some_and(|a| a.probe(sent_until))
            || self.privacy.probe(target, sent_until)
            || self
                .dhcp
                .as_mut()
                .is_some_and(|d| d.probe(target, sent_until))
    }
    pub fn deadline(&self, writable: bool) -> Instant {
        let mut at = if writable { self.rs_at } else { NEVER };
        for a in self.addresses.values() {
            at = at.min(a.deadline(writable));
        }
        at.min(self.discovery.deadline())
            .min(self.privacy.deadline(writable))
            .min(self.dhcp.as_ref().map_or(NEVER, |d| d.deadline(writable)))
    }
    fn prefix(
        addresses: &mut BTreeMap<Ipv6Addr, Address>,
        link: Ipv6Addr,
        limit: usize,
        now: Instant,
        info: PrefixInfo,
    ) {
        let PrefixInfo {
            prefix,
            preferred,
            valid,
        } = info;
        let ip = Ipv6Addr::from_bits(prefix.to_bits() | (link.to_bits() & u128::from(u64::MAX)));
        let until_valid = until(now, valid);
        if let Some(a) = addresses.get_mut(&ip) {
            // RFC 4862 section 5.5.3(e) for an unauthenticated advertisement.
            if until_valid > a.valid || valid > 7200 {
                a.valid = until_valid;
            } else if a.valid - now > TWO_HOURS {
                a.valid = now + TWO_HOURS;
            }
            a.preferred = until(now, preferred);
            a.deprecated = preferred == 0;
        } else if valid != 0 && addresses.len() <= limit {
            addresses.insert(ip, Address::new(now, until(now, preferred), until_valid));
        }
    }
    fn solicit_if_needed(&mut self, now: Instant, had_default: bool) {
        if had_default && !self.discovery.has_default() {
            self.router_solicitations = 0;
            if self.addresses[&self.link].usable() {
                self.rs_at = now;
            }
        }
    }
    pub fn withdraw(&mut self, now: Instant, router: Ipv6Addr) -> bool {
        let had = self.discovery.has_default();
        let changed = self.discovery.withdraw(router);
        self.solicit_if_needed(now, had);
        changed
    }
    pub fn advertise(&mut self, p: &mut Port, ra: ndp::RouterAdvertisement<'_>) {
        if self.addresses[&self.link].duplicate() {
            return;
        }
        let had = self.discovery.has_default();
        let now = p.now;
        if let Some(d) = &mut self.dhcp {
            d.observe(ra);
        }
        self.discovery.receive(p, ra, |info| {
            Self::prefix(&mut self.addresses, self.link, self.limit, now, info)
        });
        if self.discovery.has_default() {
            self.rs_at = NEVER;
            self.router_solicitations = 3;
        }
        self.solicit_if_needed(now, had);
    }
    pub fn advance(&mut self, p: &mut Port) -> bool {
        let now = p.now;
        let count = self.addresses.len();
        let had = self.discovery.has_default();
        let mut changed = self.discovery.expire(now);
        self.addresses
            .retain(|ip, a| *ip == self.link || a.valid > now);
        changed |= count != self.addresses.len();
        if self.addresses[&self.link].duplicate() {
            self.addresses.retain(|ip, _| *ip == self.link);
            p.tx.retain(|f| matches!(f.completion, Completion::None));
            self.discovery = Discovery::default();
            self.privacy = privacy::Privacy::new(0);
            self.dhcp = None;
            return changed;
        }
        self.solicit_if_needed(now, had);
        for (&ip, a) in &mut self.addresses {
            if a.advance(p, ip) {
                if ip == self.link && self.router_solicitations < 3 {
                    self.rs_at = now;
                }
                changed = true;
            }
        }
        if let Some(settings) = self.options.temporary
            && self.addresses[&self.link].usable()
        {
            changed |= self.privacy.advance(p, &self.addresses, settings);
        }
        if self.addresses[&self.link].usable()
            && let Some(d) = &mut self.dhcp
        {
            changed |= d.advance(p, self.link);
        }
        p.tx.retain(|f| match f.completion {
            Completion::Probe(ip) => self.probe(ip, None),
            _ => true,
        });
        if self.rs_at <= now && self.router_solicitations < 3 && p.tx.len() < p.limit {
            let mut option = [1u8; 8];
            option[2..].copy_from_slice(&p.mac);
            let rs = icmp::Message {
                kind: 133,
                code: 0,
                parameter: [0; 4],
                data: &option,
            };
            let mut h = IpHeader::new(self.link.into(), ALL_ROUTERS.into(), ICMPV6);
            h.hop_limit = 255;
            let mut frame = [0u8; 56];
            let n = rs.emit(h.source, h.destination, &mut frame[40..]).unwrap();
            h.emit(&mut frame, n).unwrap();
            p.frame(multicast(h.destination).unwrap(), V6, &frame);
            self.router_solicitations += 1;
            self.rs_at = if self.router_solicitations < 3 {
                now + Duration::from_secs(4)
            } else {
                NEVER
            };
        }
        changed
    }
    pub fn publish(&self, link: &Link, out: &mut Published) {
        if !self.addresses[&self.link].usable() {
            return;
        }
        if let Some(d) = &self.dhcp {
            d.publish(out);
        }
        self.discovery.publish(link, out);
        for (&ip, a) in &self.addresses {
            a.publish(out, ip, 64, false);
        }
        if let Some(settings) = self.options.temporary {
            self.privacy.publish(out, settings);
        }
    }
}
