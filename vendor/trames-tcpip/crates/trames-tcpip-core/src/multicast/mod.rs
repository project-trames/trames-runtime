//! Per-link group membership. The caller drives timers, address changes,
//! control input and output. No socket or background worker is created.
//! Use one [Host] per layer-three link when the embedding application owns
//! routing, or use the integrated [Interface](crate::iface::Interface) API.
mod filter;
mod group;
use crate::{
    time::{Duration, Instant},
    wire::{
        Result,
        multicast::{self as wire, Kind, Message, Query, Sources, Version},
    },
};
use alloc::{
    collections::{BTreeMap, BTreeSet},
    vec::Vec,
};
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr};
pub use filter::{Filter, Mode, SsmPolicy, source_specific};
use group::Group;

/// Groups listened to permanently, with no membership reports.
pub fn permanent(group: IpAddr) -> bool {
    group == wire::ALL_HOSTS
        || group == wire::ALL_NODES
        || group == Ipv6Addr::new(0xff01, 0, 0, 0, 0, 0, 0, 1)
}

fn advertised(group: IpAddr) -> bool {
    !permanent(group) && !matches!(group,IpAddr::V6(a) if a.octets()[1]&15<=1)
}

struct Family {
    mode: Version,
    source: IpAddr,
    v1: Option<Instant>,
    v2: Option<Instant>,
    robustness: u8,
    interval: Duration,
    response: Duration,
}

impl Family {
    fn new(v6: bool) -> Self {
        Self {
            mode: if v6 { Version::MldV2 } else { Version::IgmpV3 },
            source: if v6 {
                Ipv6Addr::UNSPECIFIED.into()
            } else {
                Ipv4Addr::UNSPECIFIED.into()
            },
            v1: None,
            v2: None,
            robustness: 2,
            interval: Duration::from_secs(125),
            response: Duration::from_secs(10),
        }
    }
    fn learn(&mut self, now: Instant, q: Query<'_>) {
        if q.version.modern() {
            self.robustness = if q.robustness == 0 { 2 } else { q.robustness };
            self.interval = if q.interval.is_zero() {
                Duration::from_secs(125)
            } else {
                q.interval
            };
            if q.group.is_unspecified() {
                self.response = q.max_response
            }
        } else if q.group.is_unspecified() {
            let until = now + self.interval * u32::from(self.robustness) + self.response;
            if q.version == Version::IgmpV2 {
                self.v2 = Some(until)
            } else {
                self.v1 = Some(until)
            }
        }
    }
    fn refresh(&mut self, now: Instant) -> bool {
        self.v1 = self.v1.filter(|&at| at > now);
        self.v2 = self.v2.filter(|&at| at > now);
        let next = match (self.source.is_ipv6(), self.v1.is_some(), self.v2.is_some()) {
            (true, true, _) => Version::MldV1,
            (true, false, _) => Version::MldV2,
            (false, true, _) => Version::IgmpV1,
            (false, false, true) => Version::IgmpV2,
            (false, false, false) => Version::IgmpV3,
        };
        core::mem::replace(&mut self.mode, next) != next
    }
    fn deadline(&self) -> Option<Instant> {
        self.v1.into_iter().chain(self.v2).min()
    }
}

// Only used for protocol timer jitter. No identifiers depend on it.
pub(crate) fn jitter(seed: &mut u64, millis: u64) -> Duration {
    *seed = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    Duration::from_millis(if millis == 0 {
        0
    } else {
        1 + (*seed >> 16) % millis
    })
}

struct Transmission<'a> {
    now: Instant,
    group: IpAddr,
    source: IpAddr,
    mode: Version,
    mtu: usize,
    seed: &'a mut u64,
}
impl Transmission<'_> {
    fn delay(&mut self, max_ms: u64) -> Duration {
        jitter(self.seed, max_ms)
    }
}

/// Each call processes at most one packet, including a split source list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dispatch {
    Idle,
    Sent,
    /// No asked-for source is currently wanted, so no packet was sent.
    Skipped,
    /// The callback declined the packet. The same work remains due.
    Blocked,
    /// The device cannot hold even the minimum membership packet.
    /// Retry with an adequate MTU.
    SmallMtu,
}

/// Independent IGMP and MLD host state for one network link.
pub struct Host {
    policy: SsmPolicy,
    families: [Family; 2],
    groups: BTreeMap<IpAddr, Group>,
    due: BTreeSet<(Instant, IpAddr)>,
    seed: u64,
    legacy: bool,
}
impl Host {
    /// Supply a distinct timer seed for each link.
    pub fn new(seed: u64) -> Self {
        Self::with_ssm_policy(seed, SsmPolicy::RequireSources)
    }
    /// Select how the embedding API treats any-source joins in SSM ranges.
    pub fn with_ssm_policy(seed: u64, policy: SsmPolicy) -> Self {
        Self {
            policy,
            families: [Family::new(false), Family::new(true)],
            groups: BTreeMap::new(),
            due: BTreeSet::new(),
            seed,
            legacy: true,
        }
    }
    /// Older queriers cannot express source-specific subscriptions.
    /// Local filters always apply, including in compatibility mode.
    pub fn set_compatibility(&mut self, enabled: bool, now: Instant) {
        self.legacy = enabled;
        if !enabled {
            for family in &mut self.families {
                family.v1 = None;
                family.v2 = None
            }
            self.advance(now);
        }
    }
    pub fn version(&self, ipv6: bool) -> Version {
        self.families[usize::from(ipv6)].mode
    }
    pub fn deadline(&self) -> Option<Instant> {
        self.due
            .first()
            .map(|p| p.0)
            .into_iter()
            .chain(self.families.iter().filter_map(Family::deadline))
            .min()
    }
    /// Whether group traffic from this source may reach local listeners.
    pub fn accepts(&self, group: IpAddr, source: IpAddr) -> bool {
        group.is_ipv6() == source.is_ipv6()
            && !source.is_multicast()
            && !matches!(source,IpAddr::V4(a) if a.is_broadcast())
            && (permanent(group)
                || self
                    .groups
                    .get(&group)
                    .is_some_and(|g| g.implicit || g.explicit.accepts(source)))
    }
    pub fn listening(&self, group: IpAddr) -> bool {
        permanent(group) || self.groups.get(&group).is_some_and(Group::active)
    }
    /// Active groups, excluding the permanent all-hosts groups.
    pub fn groups(&self) -> impl Iterator<Item = IpAddr> + '_ {
        self.groups
            .iter()
            .filter_map(|(&ip, g)| g.active().then_some(ip))
    }

    fn refresh(&mut self, addr: IpAddr, previous: Option<Instant>) {
        if let Some(at) = previous {
            self.due.remove(&(at, addr));
        }
        let g = &self.groups[&addr];
        if let Some(at) = g.deadline() {
            self.due.insert((at, addr));
        } else if !g.active() {
            self.groups.remove(&addr);
        }
    }
    fn update(&mut self, now: Instant, addr: IpAddr, change: impl FnOnce(&mut Group)) {
        let family = &self.families[usize::from(addr.is_ipv6())];
        let g = self.groups.entry(addr).or_default();
        let previous = g.deadline();
        let old = g.filter();
        change(g);
        if advertised(addr) {
            g.transition(now, &old, &g.filter(), family)
        }
        self.refresh(addr, previous);
    }
    /// Replace the aggregate interest of all explicit listeners. Empty
    /// INCLUDE leaves the group. Implicit solicited-node listeners survive.
    pub fn set_filter(&mut self, now: Instant, group: IpAddr, filter: Filter) -> Result<()> {
        filter.validate_with_policy(group, self.policy)?;
        self.advance(now);
        if permanent(group) {
            return Ok(());
        }
        if self
            .groups
            .get(&group)
            .map_or_else(|| filter.inactive(), |g| g.explicit == filter)
        {
            return Ok(());
        }
        self.update(now, group, |g| g.explicit = filter);
        Ok(())
    }
    /// Apply an entire link's aggregated subscriptions in one step. Validate
    /// before replacing any state. Groups absent from the new set are left.
    pub fn replace_filters(
        &mut self,
        now: Instant,
        filters: BTreeMap<IpAddr, Filter>,
    ) -> Result<()> {
        for (&ip, filter) in &filters {
            filter.validate_with_policy(ip, self.policy)?;
        }
        self.advance(now);
        let gone: Vec<_> = self
            .groups
            .iter()
            .filter_map(|(&ip, g)| {
                (!g.explicit.inactive() && !filters.contains_key(&ip)).then_some(ip)
            })
            .collect();
        for ip in gone {
            self.update(now, ip, |g| g.explicit = Filter::default());
        }
        for (ip, filter) in filters {
            self.set_filter(now, ip, filter)?;
        }
        Ok(())
    }
    /// Update report sources and implicit solicited-node listeners. Include
    /// tentative addresses via [Self::configure_with_tentative] during DAD.
    pub fn configure(&mut self, now: Instant, addresses: impl IntoIterator<Item = IpAddr>) {
        self.configure_with_tentative(now, addresses, [])
    }
    pub fn configure_with_tentative(
        &mut self,
        now: Instant,
        addresses: impl IntoIterator<Item = IpAddr>,
        tentative: impl IntoIterator<Item = Ipv6Addr>,
    ) {
        self.advance(now);
        let mut sources = [
            Ipv4Addr::UNSPECIFIED.into(),
            IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        ];
        let mut nodes = BTreeSet::new();
        for a in addresses {
            if a.is_loopback() || !wire::valid_source(a) {
                continue;
            }
            match a {
                IpAddr::V4(_) if sources[0].is_unspecified() => sources[0] = a,
                IpAddr::V6(ip) => {
                    if ip.is_unicast_link_local() && sources[1].is_unspecified() {
                        sources[1] = a
                    }
                    nodes.insert(IpAddr::V6(crate::wire::ndp::solicited_node(ip)));
                }
                _ => {}
            }
        }
        for ip in tentative {
            if !ip.is_multicast() && !ip.is_unspecified() && !ip.is_loopback() {
                nodes.insert(IpAddr::V6(crate::wire::ndp::solicited_node(ip)));
            }
        }
        let gone: Vec<_> = self
            .groups
            .iter()
            .filter_map(|(&a, g)| (g.implicit && !nodes.contains(&a)).then_some(a))
            .collect();
        for a in gone {
            self.update(now, a, |g| g.implicit = false)
        }
        for (i, a) in sources.into_iter().enumerate() {
            if core::mem::replace(&mut self.families[i].source, a) != a && !a.is_unspecified() {
                self.reannounce(now, i == 1);
            }
        }
        for a in nodes {
            if !self.groups.get(&a).is_some_and(|g| g.implicit) {
                self.update(now, a, |g| g.implicit = true)
            }
        }
    }
    fn reannounce(&mut self, now: Instant, v6: bool) {
        let family = &self.families[usize::from(v6)];
        for (&a, g) in &mut self.groups {
            if a.is_ipv6() != v6 || !advertised(a) || !g.active() {
                continue;
            }
            if let Some(at) = g.deadline() {
                self.due.remove(&(at, a));
            }
            // Preserve outstanding BLOCK retransmissions on source address
            // changes. A new link or compatibility mode clears them first.
            g.transition(now, &Filter::default(), &g.filter(), family);
            self.due.insert((now, a));
        }
    }
    pub(crate) fn reset(&mut self, seed: u64) {
        let legacy = self.legacy;
        *self = Self::with_ssm_policy(seed, self.policy);
        self.legacy = legacy;
    }
    /// Move to a different link. Retain explicit subscriptions, discard
    /// previous addresses, querier state, pending leaves and query timers.
    pub fn restart(&mut self, now: Instant, seed: u64) {
        self.seed = seed;
        self.families = [Family::new(false), Family::new(true)];
        self.groups.retain(|_, g| {
            g.implicit = false;
            g.clear();
            g.active()
        });
        self.due.clear();
        self.reannounce(now, false);
        self.reannounce(now, true);
    }
    fn refresh_mode(&mut self, now: Instant, v6: bool) {
        if self.families[usize::from(v6)].refresh(now) {
            self.groups.retain(|&a, g| {
                if a.is_ipv6() == v6 {
                    if let Some(at) = g.deadline() {
                        self.due.remove(&(at, a));
                    }
                    g.clear();
                }
                g.active() || g.deadline().is_some()
            });
            if self.version(v6).modern() {
                self.reannounce(now, v6)
            }
        }
    }
    pub fn advance(&mut self, now: Instant) {
        for v6 in [false, true] {
            if self.families[usize::from(v6)]
                .deadline()
                .is_some_and(|at| at <= now)
            {
                self.refresh_mode(now, v6);
            }
        }
    }

    /// Consume a control packet accepted on this link. Invalid messages
    /// cannot alter membership, compatibility mode or timers.
    pub fn ingest(&mut self, now: Instant, packet: &[u8]) -> Result<()> {
        let msg = wire::parse(packet)?;
        self.advance(now);
        match msg {
            Message::Query(query) if query.version.modern() || self.legacy => {
                self.query(now, query)
            }
            Message::Legacy {
                version,
                group,
                leave: false,
            } if !self.version(group.is_ipv6()).modern()
                && (version == self.version(group.is_ipv6()) || version == Version::IgmpV1) =>
            {
                if let Some(g) = self.groups.get_mut(&group) {
                    let prev = g.deadline();
                    g.suppress();
                    self.refresh(group, prev);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn query(&mut self, now: Instant, q: Query<'_>) {
        let v6 = q.version.ipv6();
        self.families[usize::from(v6)].learn(now, q);
        self.refresh_mode(now, v6);
        let mode = self.version(v6);
        let general = q.group.is_unspecified();
        let sources = (mode.modern() && q.sources.len() != 0).then_some(q.sources);
        // Spread general responses over the response interval. Never
        // postpone an earlier response to a query for the same group.
        let mut schedule = |ip: IpAddr, g: &mut Group| {
            if !g.active() || !advertised(ip) {
                return;
            }
            let prev = g.deadline();
            let at = now + jitter(&mut self.seed, q.max_response.as_millis() as u64);
            g.query(at, sources);
            if let Some(t) = prev {
                self.due.remove(&(t, ip));
            }
            self.due.insert((g.deadline().unwrap(), ip));
        };
        if general {
            for (&ip, g) in &mut self.groups {
                if ip.is_ipv6() == v6 {
                    schedule(ip, g)
                }
            }
        } else if let Some(g) = self.groups.get_mut(&q.group) {
            schedule(q.group, g)
        }
    }
    /// Submit one due IP packet. A false return from `submit` preserves
    /// the unsent work, including progress through a split source list.
    pub fn dispatch(
        &mut self,
        now: Instant,
        mtu: usize,
        ipv6_mtu: usize,
        submit: impl FnOnce(Vec<u8>) -> bool,
    ) -> Dispatch {
        self.advance(now);
        let Some(&(at, group)) = self.due.first().filter(|(at, _)| *at <= now) else {
            return Dispatch::Idle;
        };
        let v6 = group.is_ipv6();
        let family = &self.families[usize::from(v6)];
        let mut tx = Transmission {
            now,
            group,
            source: family.source,
            mode: family.mode,
            mtu: mtu.min(if v6 { ipv6_mtu } else { mtu }).min(65535),
            seed: &mut self.seed,
        };
        let result = self.groups.get_mut(&group).unwrap().send(&mut tx, submit);
        self.refresh(group, Some(at));
        result
    }
}
