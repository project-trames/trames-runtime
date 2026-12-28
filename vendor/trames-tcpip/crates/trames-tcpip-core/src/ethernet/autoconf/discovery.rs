//! Router, route, prefix and resolver lifetimes are independent. In
//! particular a zero default-router lifetime does not withdraw a RIO,
//! on-link prefix or resolver learned from the same router.
use super::*;
use crate::wire::{domain::SearchList, ndp::Preference};
use alloc::string::ToString;

type Prefix = (Ipv6Addr, u8);
type Origin = (Ipv6Addr, Prefix);
type Learned<T> = Vec<(Ipv6Addr, T, Instant)>;

#[derive(Default)]
pub(super) struct Discovery {
    pub mtu: Option<usize>,
    defaults: BTreeMap<Ipv6Addr, (Instant, Preference)>,
    routes: BTreeMap<Origin, (Instant, Preference)>,
    on_link: BTreeMap<Origin, Instant>,
    advertised: BTreeMap<Origin, Instant>,
    servers: Learned<Ipv6Addr>,
    search: Learned<String>,
}

fn learn<T: Eq>(
    list: &mut Learned<T>,
    limit: usize,
    from: Ipv6Addr,
    value: T,
    now: Instant,
    secs: u32,
) {
    let existing = list.iter().position(|(r, t, _)| *r == from && *t == value);
    if let Some(i) = existing {
        if secs == 0 {
            list.remove(i);
        } else {
            list[i].2 = until(now, secs);
        }
    } else if secs != 0 && list.len() < limit {
        list.push((from, value, until(now, secs)));
    }
}
fn update<K: Ord, T>(map: &mut BTreeMap<K, T>, key: K, limit: usize, value: T, secs: u32) {
    if secs == 0 {
        map.remove(&key);
    } else if map.len() < limit || map.contains_key(&key) {
        map.insert(key, value);
    }
}
#[derive(Clone, Copy)]
pub(super) struct PrefixInfo {
    pub prefix: Ipv6Addr,
    pub valid: u32,
    pub preferred: u32,
}
pub(super) fn number(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes.try_into().unwrap())
}
pub(super) fn server(ip: Ipv6Addr) -> bool {
    !ip.is_unspecified() && !ip.is_multicast() && !ip.is_loopback() && ip.to_ipv4_mapped().is_none()
}

impl Discovery {
    pub fn deadline(&self) -> Instant {
        self.defaults
            .values()
            .chain(self.routes.values())
            .map(|e| e.0)
            .chain(
                self.on_link
                    .values()
                    .chain(self.advertised.values())
                    .copied(),
            )
            .chain(self.servers.iter().map(|e| e.2))
            .chain(self.search.iter().map(|e| e.2))
            .min()
            .unwrap_or(NEVER)
    }
    pub fn has_default(&self) -> bool {
        !self.defaults.is_empty()
    }
    pub fn withdraw(&mut self, router: Ipv6Addr) -> bool {
        let old = self.routes.len();
        self.routes.retain(|(r, _), _| *r != router);
        self.defaults.remove(&router).is_some() || old != self.routes.len()
    }
    pub fn expire(&mut self, now: Instant) -> bool {
        if self.deadline() > now {
            return false;
        }
        self.defaults.retain(|_, (at, _)| *at > now);
        self.routes.retain(|_, (at, _)| *at > now);
        self.on_link.retain(|_, at| *at > now);
        self.advertised.retain(|_, at| *at > now);
        self.servers.retain(|e| e.2 > now);
        self.search.retain(|e| e.2 > now);
        true
    }
    fn prefix(
        &mut self,
        now: Instant,
        from: Ipv6Addr,
        limit: usize,
        o: &[u8],
    ) -> Option<PrefixInfo> {
        let len = o[2];
        if len > 128 {
            return None;
        }
        let raw = Ipv6Addr::from(<[u8; 16]>::try_from(&o[16..]).unwrap());
        let bits = raw.to_bits() & u128::MAX.checked_shl(128 - u32::from(len)).unwrap_or(0);
        let prefix = Ipv6Addr::from_bits(bits);
        if prefix.is_unicast_link_local()
            || prefix.is_multicast()
            || prefix.to_ipv4_mapped().is_some()
        {
            return None;
        }
        let valid = number(&o[4..8]);
        let preferred = number(&o[8..12]);
        let key = (from, (prefix, len));
        // L=0 is no statement about on-link status.
        if o[3] & 0x80 != 0 {
            update(&mut self.on_link, key, limit, until(now, valid), valid);
        }
        // With both L and A clear a PIO can still advertise an upstream
        // for sources from this prefix (RFC 8028 section 3.1).
        if len != 0 {
            update(&mut self.advertised, key, limit, until(now, valid), valid);
        }
        (len == 64 && o[3] & 0x40 != 0 && preferred <= valid && bits != 0).then_some(PrefixInfo {
            prefix,
            valid,
            preferred,
        })
    }
    pub fn receive(
        &mut self,
        port: &mut Port,
        ra: ndp::RouterAdvertisement<'_>,
        mut autonomous: impl FnMut(PrefixInfo),
    ) {
        let (now, from, limit) = (port.now, ra.router, port.limit);
        let secs = u32::from(ra.lifetime_secs);
        update(
            &mut self.defaults,
            from,
            limit,
            (until(now, secs), ra.preference()),
            secs,
        );
        if (1..=3_600_000).contains(&ra.reachable_ms) {
            port.link.reachable_ms = ra.reachable_ms;
        }
        if ra.retransmit_ms != 0 {
            port.link.retransmit = Duration::from_millis(u64::from(ra.retransmit_ms));
        }
        port.link.recover(from);
        if let Some(mac) = ra.options.source_mac() {
            port.learn(from.into(), mac, false, true);
        }
        for o in ra.options {
            match o[0] {
                3 if o.len() == 32 => {
                    if let Some(prefix) = self.prefix(now, from, limit, o) {
                        autonomous(prefix);
                    }
                }
                5 if o.len() == 8 => {
                    let mtu = number(&o[4..8]) as usize;
                    if (1280..=port.mtu).contains(&mtu) {
                        self.mtu = Some(mtu);
                    }
                }
                24 => {
                    let Ok(r) = ndp::RouteInformation::parse(o) else {
                        continue;
                    };
                    if r.prefix.is_multicast() || r.prefix.is_unicast_link_local() {
                        continue;
                    }
                    let value = (until(now, r.lifetime_secs), r.preference);
                    if r.prefix_len == 0 {
                        update(&mut self.defaults, from, limit, value, r.lifetime_secs);
                    } else {
                        update(
                            &mut self.routes,
                            (from, (r.prefix, r.prefix_len)),
                            limit,
                            value,
                            r.lifetime_secs,
                        );
                    }
                }
                25 if o.len() >= 24 && o[1] % 2 == 1 => {
                    let secs = number(&o[4..8]);
                    for octets in o[8..].as_chunks::<16>().0 {
                        let ip = Ipv6Addr::from(*octets);
                        if server(ip) {
                            learn(&mut self.servers, limit, from, ip, now, secs);
                        }
                    }
                }
                31 if o.len() >= 16 => {
                    let Ok(list) = SearchList::parse(&o[8..], true) else {
                        continue;
                    };
                    let secs = number(&o[4..8]);
                    for name in list {
                        learn(&mut self.search, limit, from, name.to_string(), now, secs);
                    }
                }
                _ => {}
            }
        }
    }
    pub fn publish(&self, link: &Link, out: &mut Published) {
        let policy = &mut out.policy;
        let mut add = |via, (prefix, len): Prefix, preference| {
            policy.routes.push(routes::Route {
                prefix: IpCidr::new(prefix.into(), len),
                via,
                preference,
                failed: link.failed(via),
            });
        };
        for (&via, &(_, preference)) in &self.defaults {
            add(via, (Ipv6Addr::UNSPECIFIED, 0), preference);
        }
        for (&(via, prefix), &(_, preference)) in &self.routes {
            add(via, prefix, preference);
        }
        policy.sort();
        out.config.gateway_v6 = policy.default_router().or(out.config.gateway_v6);
        for &(_, (ip, len)) in self.on_link.keys() {
            let cidr = IpCidr::new(ip.into(), len);
            if !out.config.on_link.contains(&cidr) {
                out.config.on_link.push(cidr);
            }
        }
        policy.on_link.clone_from(&out.config.on_link);
        for &(via, (ip, len)) in self.advertised.keys() {
            policy.append_prefix(via, ip, len);
        }
        for &(_, ip, _) in &self.servers {
            if !out.dns.contains(&ip.into()) {
                out.dns.push(ip.into());
            }
        }
        for (_, domain, _) in &self.search {
            if !out.search.contains(domain) {
                out.search.push(domain.clone());
            }
        }
        if let Some(mtu) = self.mtu {
            out.mtu = mtu;
        }
    }
}
