//! Router solicitations, RFC 4862 lifetimes and duplicate address detection.
//! Track the on-link and autonomous flags independently.
use super::*;
use crate::wire::icmp;
const ALL_ROUTERS: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 2);
const TWO_HOURS: Duration = Duration::from_secs(7200);
#[derive(Clone, Copy, PartialEq, Eq)]
enum Dad {
    Unsent(Instant),
    Waiting(Instant),
    Usable,
    Duplicate,
}
struct Address {
    dad: Dad,
    preferred: Instant,
    valid: Instant,
    deprecated: bool,
}
pub(super) struct State {
    link: Ipv6Addr,
    router_solicitations: u8,
    rs_at: Instant,
    addresses: BTreeMap<Ipv6Addr, Address>,
    routes: BTreeMap<(Ipv6Addr, u8), Instant>,
    routers: BTreeMap<Ipv6Addr, Instant>,
    dns: BTreeMap<Ipv6Addr, Instant>,
    limit: usize,
}
fn update<K: Ord>(map: &mut BTreeMap<K, Instant>, key: K, limit: usize, now: Instant, secs: u32) {
    if secs == 0 {
        map.remove(&key);
    } else if map.len() < limit || map.contains_key(&key) {
        map.insert(key, until(now, secs));
    }
}
fn number(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes.try_into().unwrap())
}

impl State {
    pub fn new(now: Instant, id: [u8; 8], seed: u64, limit: usize) -> Self {
        let link = Ipv6Addr::from_bits(0xfe80u128 << 112 | u128::from(u64::from_be_bytes(id)));
        let mut jitter = Jitter(seed);
        let mut addresses = BTreeMap::new();
        addresses.insert(
            link,
            Address {
                dad: Dad::Unsent(now + jitter.delay(1001)),
                preferred: NEVER,
                valid: NEVER,
                deprecated: false,
            },
        );
        Self {
            link,
            router_solicitations: 0,
            rs_at: NEVER,
            addresses,
            routes: BTreeMap::new(),
            routers: BTreeMap::new(),
            dns: BTreeMap::new(),
            limit,
        }
    }
    pub fn identifier(&self) -> [u8; 8] {
        (self.link.to_bits() as u64).to_be_bytes()
    }
    pub fn owns(&self, addr: IpAddr) -> bool {
        matches!(addr,IpAddr::V6(ip) if self.addresses.get(&ip).is_some_and(|a|a.dad==Dad::Usable))
    }
    pub fn conflict(&mut self, target: Ipv6Addr) -> bool {
        if let Some(a) = self.addresses.get_mut(&target)
            && matches!(a.dad, Dad::Waiting(_) | Dad::Unsent(_))
        {
            a.dad = Dad::Duplicate;
            if target == self.link {
                self.rs_at = NEVER;
            }
            return true;
        }
        false
    }
    pub fn deadline(&self, writable: bool) -> Instant {
        let mut at = if writable { self.rs_at } else { NEVER };
        for a in self.addresses.values() {
            let probe = match a.dad {
                Dad::Waiting(t) => t,
                Dad::Unsent(t) if writable => t,
                _ => NEVER,
            };
            at = at.min(a.valid).min(probe);
            if !a.deprecated {
                at = at.min(a.preferred);
            }
        }
        self.routes
            .values()
            .chain(self.routers.values())
            .chain(self.dns.values())
            .copied()
            .fold(at, Instant::min)
    }
    fn prefix(&mut self, now: Instant, o: &[u8]) {
        let len = o[2];
        if len > 128 {
            return;
        }
        let prefix = Ipv6Addr::from(<[u8; 16]>::try_from(&o[16..]).unwrap());
        if prefix.is_unicast_link_local() || prefix.is_multicast() {
            return;
        }
        let valid = number(&o[4..8]);
        let preferred = number(&o[8..12]);
        let bits = prefix.to_bits() & u128::MAX.checked_shl(128 - u32::from(len)).unwrap_or(0);
        if o[3] & 0x80 != 0 {
            update(
                &mut self.routes,
                (Ipv6Addr::from_bits(bits), len),
                self.limit,
                now,
                valid,
            );
        }
        if len != 64 || o[3] & 0x40 == 0 || preferred > valid || bits == 0 {
            return;
        }
        let ip = Ipv6Addr::from_bits(bits | (self.link.to_bits() & u128::from(u64::MAX)));
        let until_valid = until(now, valid);
        if let Some(a) = self.addresses.get_mut(&ip) {
            // RFC 4862 §5.5.3(e) for an unauthenticated advertisement.
            if until_valid > a.valid || valid > 7200 {
                a.valid = until_valid;
            } else if a.valid - now > TWO_HOURS {
                a.valid = now + TWO_HOURS;
            }
            a.preferred = until(now, preferred);
            a.deprecated = preferred == 0;
        } else if valid != 0 && self.addresses.len() <= self.limit {
            self.addresses.insert(
                ip,
                Address {
                    dad: Dad::Unsent(now),
                    valid: until_valid,
                    preferred: until(now, preferred),
                    deprecated: preferred == 0,
                },
            );
        }
    }
    pub fn advertise(&mut self, now: Instant, ra: ndp::RouterAdvertisement<'_>) {
        if self.addresses[&self.link].dad == Dad::Duplicate {
            return;
        }
        if ra.lifetime_secs > 0 {
            self.rs_at = NEVER;
            self.router_solicitations = 3;
        }
        update(
            &mut self.routers,
            ra.router,
            self.limit,
            now,
            u32::from(ra.lifetime_secs),
        );
        for opt in ra.options {
            match opt[0] {
                3 if opt.len() == 32 => self.prefix(now, opt),
                25 if opt.len() >= 24 && opt[1] % 2 == 1 => {
                    let secs = number(&opt[4..8]);
                    for octets in opt[8..].as_chunks::<16>().0 {
                        let server = Ipv6Addr::from(*octets);
                        if !server.is_unspecified()
                            && !server.is_multicast()
                            && !server.is_loopback()
                        {
                            update(&mut self.dns, server, self.limit, now, secs);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    pub fn advance(&mut self, p: &mut Port) -> bool {
        let now = p.now;
        let counts = (
            self.dns.len(),
            self.routers.len(),
            self.routes.len(),
            self.addresses.len(),
        );
        self.dns.retain(|_, t| *t > now);
        self.routers.retain(|_, t| *t > now);
        self.routes.retain(|_, t| *t > now);
        self.addresses
            .retain(|ip, a| *ip == self.link || a.valid > now);
        let mut changed = counts
            != (
                self.dns.len(),
                self.routers.len(),
                self.routes.len(),
                self.addresses.len(),
            );
        let link_duplicate = self.addresses[&self.link].dad == Dad::Duplicate;
        if link_duplicate {
            self.addresses.retain(|ip, _| *ip == self.link);
            self.routers.clear();
            self.routes.clear();
            self.dns.clear();
            return changed;
        }
        if counts.1 > 0 && self.routers.is_empty() && self.addresses[&self.link].dad == Dad::Usable
        {
            self.router_solicitations = 0;
            self.rs_at = now;
        }
        for (&ip, a) in &mut self.addresses {
            if a.preferred <= now && !a.deprecated {
                a.deprecated = true;
                changed = true;
            }
            match a.dad {
                Dad::Unsent(t) if t <= now && p.tx.len() < p.limit => {
                    let ns = ndp::Neighbor {
                        target: ip,
                        mac: None,
                        advertisement: None,
                    };
                    p.send_nd(Ipv6Addr::UNSPECIFIED, ndp::solicited_node(ip), None, ns);
                    a.dad = Dad::Waiting(now + Duration::from_secs(1));
                }
                Dad::Waiting(t) if t <= now => {
                    a.dad = Dad::Usable;
                    if ip == self.link && self.router_solicitations < 3 {
                        self.rs_at = now;
                    }
                    changed = true;
                }
                _ => {}
            }
        }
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
    pub fn publish(
        &self,
        config: &mut Config,
        dns: &mut Vec<IpAddr>,
        deprecated: &mut Vec<IpAddr>,
    ) {
        if self.addresses[&self.link].dad != Dad::Usable {
            return;
        }
        config.gateway_v6 = self.routers.keys().next().copied().or(config.gateway_v6);
        config.on_link.extend(
            self.routes
                .keys()
                .map(|(addr, len)| IpCidr::new((*addr).into(), *len)),
        );
        for (&ip, a) in &self.addresses {
            if a.dad != Dad::Usable {
                continue;
            }
            let prefix = if ip == self.link
                || self
                    .routes
                    .contains_key(&(Ipv6Addr::from_bits(ip.to_bits() & (u128::MAX << 64)), 64))
            {
                64
            } else {
                128
            };
            config.addresses.push(IpCidr::new(ip.into(), prefix));
            if a.deprecated {
                deprecated.push(ip.into());
            }
        }
        dns.extend(self.dns.keys().copied().map(IpAddr::from));
    }
}
