//! The Ethernet next hop and the IP source policy use the same published
//! route snapshot. Refresh only on control-plane changes, not per packet.
use super::*;
use crate::iface::{Ipv6Source, select_ipv6_source};
use core::cmp::Reverse;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Route {
    pub prefix: IpCidr,
    pub via: Ipv6Addr,
    pub preference: ndp::Preference,
    pub failed: bool,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct Policy {
    pub(super) routes: Vec<Route>,
    // Sorted, disjoint inclusive intervals per router. Rules are rebuilt
    // from the live PIOs on publication so overlapping lifetimes survive.
    pub(super) prefixes: Vec<(Ipv6Addr, Ipv6Addr, Ipv6Addr)>,
    pub(super) on_link: Vec<IpCidr>,
    pub(super) sources: Vec<Ipv6Source>,
    pub(super) prefer_stable: bool,
}
impl Policy {
    pub(super) fn append_prefix(&mut self, via: Ipv6Addr, network: Ipv6Addr, len: u8) {
        let end = Ipv6Addr::from_bits(
            network.to_bits() | u128::MAX.checked_shr(u32::from(len)).unwrap_or(0),
        );
        if let Some((router, _, previous)) = self.prefixes.last_mut()
            && *router == via
            && network <= *previous
        {
            *previous = (*previous).max(end);
        } else {
            self.prefixes.push((via, network, end));
        }
    }
    fn advertised(&self, via: Ipv6Addr, ip: Ipv6Addr) -> bool {
        let index = self
            .prefixes
            .partition_point(|&(r, start, _)| (r, start) <= (via, ip));
        self.prefixes[..index]
            .last()
            .is_some_and(|&(r, _, end)| r == via && ip <= end)
    }
    pub(super) fn sort(&mut self) {
        self.routes.sort_unstable_by_key(|r| {
            (
                Reverse(r.prefix.prefix_len()),
                Reverse(r.preference),
                r.via,
                r.prefix.address(),
            )
        });
    }
    pub(super) fn default_router(&self) -> Option<Ipv6Addr> {
        self.select(None, |r| r.prefix.prefix_len() == 0)
            .map(|r| r.via)
    }
    fn select(&self, source: Option<Ipv6Addr>, matches: impl Fn(&Route) -> bool) -> Option<Route> {
        self.ranked(source, |r| !r.failed && matches(r))
            .or_else(|| self.ranked(source, matches))
    }
    // A bound source can constrain the choice of upstream. Among equal
    // destination prefixes prefer its advertisers before comparing router
    // preferences (RFC 8028 section 3.2). Keep more-specific routes first.
    fn ranked(&self, source: Option<Ipv6Addr>, matches: impl Fn(&Route) -> bool) -> Option<Route> {
        let mut routes = self.routes.iter().filter(|r| matches(r));
        let first = routes.next()?;
        if let Some(ip) = source
            && !self.prefixes.is_empty()
            && !self.advertised(first.via, ip)
        {
            for route in routes.take_while(|r| r.prefix.prefix_len() == first.prefix.prefix_len()) {
                if self.advertised(route.via, ip) {
                    return Some(*route);
                }
            }
        }
        Some(*first)
    }
    pub(in crate::ethernet) fn via(
        &self,
        addrs: &[IpCidr],
        src: Option<Ipv6Addr>,
        dst: Ipv6Addr,
    ) -> Option<Ipv6Addr> {
        self.route(addrs, src, dst).map(|(_, hop)| hop)
    }
    pub(in crate::ethernet) fn route(
        &self,
        addrs: &[IpCidr],
        src: Option<Ipv6Addr>,
        dst: Ipv6Addr,
    ) -> Option<(IpCidr, Ipv6Addr)> {
        let dest = IpAddr::V6(dst);
        if self.routes.is_empty()
            || dst.is_unicast_link_local()
            || dst.is_multicast()
            || addrs.iter().chain(&self.on_link).any(|c| c.contains(dest))
        {
            return None;
        }
        self.select(src, |r| r.prefix.contains(dest))
            .map(|r| (r.prefix, r.via))
    }
    pub(crate) fn source(&self, addrs: &[IpCidr], dst: Ipv6Addr) -> Option<Ipv6Addr> {
        self.source_via(addrs, dst, self.via(addrs, None, dst))
    }
    pub(crate) fn source_via(
        &self,
        addrs: &[IpCidr],
        dst: Ipv6Addr,
        via: Option<Ipv6Addr>,
    ) -> Option<Ipv6Addr> {
        // Dynamic metadata is published in address order, after all
        // static addresses. Walk it once even with many assigned prefixes.
        let mut metadata = self.sources.iter().peekable();
        let sources = addrs.iter().filter_map(|c| {
            let IpAddr::V6(ip) = c.address() else {
                return None;
            };
            let mut source = metadata
                .next_if(|s| s.address == ip)
                .copied()
                .unwrap_or_else(|| Ipv6Source::new(ip, c.prefix_len()));
            source.advertised_by_next_hop = via.is_some_and(|router| self.advertised(router, ip));
            Some(source)
        });
        select_ipv6_source(dst, sources, !self.prefer_stable)
    }
}

pub(in crate::ethernet) struct Link {
    pub policy: Policy,
    pub mtu: usize,
    pub reachable_ms: u32,
    pub retransmit: Duration,
    failed: BTreeMap<Ipv6Addr, Instant>,
    pub changed: bool,
    pub retry: VecDeque<(IpAddr, Vec<u8>)>,
}
impl Link {
    pub fn new(mtu: usize) -> Self {
        Self {
            policy: Policy::default(),
            mtu,
            reachable_ms: 30_000,
            retransmit: Duration::from_secs(1),
            failed: BTreeMap::new(),
            changed: false,
            retry: VecDeque::new(),
        }
    }
    pub fn failed(&self, router: Ipv6Addr) -> bool {
        self.failed.contains_key(&router)
    }
    pub fn prune(&mut self) {
        self.failed
            .retain(|r, _| self.policy.routes.iter().any(|route| route.via == *r));
    }
    pub fn recover(&mut self, router: Ipv6Addr) {
        if self.failed.remove(&router).is_some() {
            self.changed = true;
        }
    }
    pub fn fail(&mut self, router: Ipv6Addr, now: Instant) -> bool {
        if !self.policy.routes.iter().any(|r| r.via == router) {
            return false;
        }
        self.failed.insert(router, now + Duration::from_secs(60));
        self.changed = true;
        true
    }

    // Probe a skipped higher-ranking router only in response to real
    // traffic, at most once a minute per router (RFC 4191 section 3.5).
    pub fn probe(
        &mut self,
        source: Ipv6Addr,
        dest: IpAddr,
        via: IpAddr,
        now: Instant,
    ) -> Option<Ipv6Addr> {
        if self.failed.is_empty() || dest == via {
            return None;
        }
        let best = self
            .policy
            .ranked(Some(source), |r| {
                r.prefix.contains(dest)
                    && (r.via == via || self.failed.get(&r.via).is_some_and(|&at| at <= now))
            })?
            .via;
        if best == via {
            return None;
        }
        self.failed.insert(best, now + Duration::from_secs(60));
        Some(best)
    }
}
