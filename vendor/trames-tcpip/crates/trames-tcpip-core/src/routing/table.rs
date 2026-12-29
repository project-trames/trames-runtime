//! Static routes and ordered policy rules. Lookup borrows the current link
//! state so address removal and carrier changes take effect immediately.
use super::{Driver, Link};
use crate::{
    iface::{Context, IpCidr},
    time::Instant,
};
use alloc::{
    collections::{BTreeMap, BTreeSet},
    vec::Vec,
};
use core::{
    cmp::Reverse,
    net::{IpAddr, Ipv4Addr},
};

/// Connected prefixes, device routes and the implicit final lookup use this table.
pub const MAIN: u32 = 254;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Invalid,
    Duplicate,
    UnknownInterface,
    InvalidGateway,
    InvalidSource,
    ScopeRequired,
    Unreachable,
    Prohibited,
    Blackhole,
}

/// A local lookup unless `ingress` names a receiving link. An explicit
/// output binding is a constraint, including when a different link is up.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Query {
    pub destination: IpAddr,
    pub source: Option<IpAddr>,
    pub ingress: Option<u32>,
    pub output: Option<u32>,
    pub mark: u32,
}
impl Query {
    pub fn new(destination: IpAddr) -> Self {
        Self {
            destination,
            source: None,
            ingress: None,
            output: None,
            mark: 0,
        }
    }
    pub fn on(mut self, index: u32) -> Self {
        self.output = Some(index);
        self
    }
    pub fn from(mut self, source: IpAddr) -> Self {
        self.source = Some(source);
        self
    }
    pub fn marked(mut self, mark: u32) -> Self {
        self.mark = mark;
        self
    }
}

/// For transit packets `source` is the original sender. A direct route
/// has `next_hop` equal to the destination. All MTUs exclude link headers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Path {
    pub table: u32,
    pub index: u32,
    pub prefix: IpCidr,
    pub metric: u32,
    pub next_hop: IpAddr,
    pub source: IpAddr,
    pub mtu: usize,
}

/// The table, canonical prefix, metric and interface identify one static
/// route. Use `Router::replace_route` to atomically update its attributes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Route {
    pub table: u32,
    pub prefix: IpCidr,
    pub index: u32,
    pub metric: u32,
    pub gateway: Option<IpAddr>,
    /// Permit a gateway outside the configured subnets (e.g. a point-to-point peer).
    pub on_link: bool,
    pub preferred_source: Option<IpAddr>,
    pub mtu: Option<usize>,
    pub expires: Option<Instant>,
}
impl Route {
    pub fn direct(prefix: IpCidr, index: u32) -> Self {
        Self {
            table: MAIN,
            prefix: prefix.network(),
            index,
            metric: 0,
            gateway: None,
            on_link: false,
            preferred_source: None,
            mtu: None,
            expires: None,
        }
    }
    pub fn via(prefix: IpCidr, index: u32, gateway: IpAddr) -> Self {
        Self {
            gateway: Some(gateway),
            ..Self::direct(prefix, index)
        }
    }
    pub fn default_via(index: u32, gateway: IpAddr, metric: u32) -> Self {
        Self {
            metric,
            ..Self::via(IpCidr::new(gateway, 0), index, gateway)
        }
    }
    fn key(&self) -> (u32, u32) {
        (self.metric, self.index)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    /// A miss continues to the next matching rule.
    Lookup(u32),
    Unreachable,
    Prohibit,
    Blackhole,
}

/// Rules run in increasing priority order. Match fields are ANDed. Source
/// and input selectors need an explicit source or an actual input interface.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Rule {
    pub priority: u32,
    pub action: Action,
    pub source: Option<IpCidr>,
    pub destination: Option<IpCidr>,
    pub ingress: Option<u32>,
    pub output: Option<u32>,
    pub mark: u32,
    pub mask: u32,
}
impl Rule {
    pub fn new(priority: u32, action: Action) -> Self {
        Self {
            priority,
            action,
            source: None,
            destination: None,
            ingress: None,
            output: None,
            mark: 0,
            mask: 0,
        }
    }
    fn matches(&self, q: Query) -> bool {
        (self.mark ^ q.mark) & self.mask == 0
            && self.ingress.is_none_or(|i| q.ingress == Some(i))
            && self.output.is_none_or(|i| q.output == Some(i))
            && self.destination.is_none_or(|p| p.contains(q.destination))
            && self
                .source
                .is_none_or(|p| q.source.is_some_and(|ip| p.contains(ip)))
    }
}

pub(super) fn link_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => a.is_link_local(),
        IpAddr::V6(a) => a.is_unicast_link_local(),
    }
}
pub(super) fn unicast(ip: IpAddr) -> bool {
    !ip.is_unspecified()
        && !ip.is_multicast()
        && !ip.is_loopback()
        && !matches!(ip, IpAddr::V4(a) if a.octets()[0] == 0 || a.octets()[0] >= 240)
        && !matches!(ip, IpAddr::V6(a) if a.to_ipv4_mapped().is_some())
}
pub(super) fn group(ip: IpAddr) -> bool {
    ip.is_multicast() || ip == IpAddr::V4(Ipv4Addr::BROADCAST)
}

pub(super) struct View<'a, D> {
    pub index: u32,
    pub metric: u32,
    pub cx: &'a Context,
    pub device: &'a D,
}
impl<D> Copy for View<'_, D> {}
impl<D> Clone for View<'_, D> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<D: Driver> View<'_, D> {
    fn has(&self, ip: IpAddr) -> bool {
        self.cx.addresses().iter().any(|a| a.address() == ip)
    }
    fn gateway(&self, gateway: IpAddr, on_link: bool) -> bool {
        unicast(gateway)
            && !self.has(gateway)
            && !self.cx.addresses().iter().any(|a| a.is_broadcast(gateway))
            && (on_link
                || link_local(gateway)
                || self.cx.addresses().iter().any(|a| a.contains(gateway))
                || self
                    .device
                    .route_hint(None, gateway)
                    .is_some_and(|(_, hop)| hop == gateway))
    }
    pub fn validate(&self, r: Route) -> Result<(), Error> {
        let v4 = r.prefix.address().is_ipv4();
        if r.table == 0
            || r.prefix != r.prefix.network()
            || r.mtu
                .is_some_and(|n| !(if v4 { 68 } else { 1280 }..=65535).contains(&n))
            || r.on_link && r.gateway.is_none()
        {
            return Err(Error::Invalid);
        }
        if let Some(ip) = r.gateway
            && (ip.is_ipv4() != v4 || !self.gateway(ip, r.on_link))
        {
            return Err(Error::InvalidGateway);
        }
        if let Some(ip) = r.preferred_source
            && (ip.is_ipv4() != v4 || !unicast(ip) || !self.has(ip))
        {
            return Err(Error::InvalidSource);
        }
        Ok(())
    }
    fn candidate(&self, q: Query, r: Route) -> Option<Path> {
        let dst = q.destination;
        let source = q.source.or(r.preferred_source).or_else(|| {
            #[cfg(feature = "autoconf")]
            if let IpAddr::V6(dst) = dst {
                let via = match r.gateway {
                    Some(IpAddr::V6(a)) => Some(a),
                    _ => None,
                };
                return self
                    .cx
                    .ipv6
                    .source_via(self.cx.addresses(), dst, via)
                    .map(IpAddr::V6);
            }
            self.cx
                .source_for(r.gateway.filter(IpAddr::is_ipv4).unwrap_or(dst))
        })?;
        let hop = r.gateway.unwrap_or(dst);
        if !unicast(source)
            || q.ingress.is_none() && !self.has(source)
            || r.preferred_source.is_some_and(|a| !self.has(a))
            || r.gateway.is_some()
                && (!self.gateway(hop, r.on_link)
                    || link_local(dst)
                    || link_local(source)
                    || group(dst))
        {
            return None;
        }
        let mut mtu = self.device.mtu().min(r.mtu.unwrap_or(65535));
        if dst.is_ipv6() {
            mtu = mtu.min(self.device.ipv6_mtu());
        }
        if mtu < if dst.is_ipv4() { 68 } else { 1280 } {
            return None;
        }
        Some(Path {
            table: r.table,
            index: self.index,
            prefix: r.prefix,
            metric: r.metric,
            next_hop: hop,
            source,
            mtu,
        })
    }
    fn automatic(&self, q: Query) -> Option<Path> {
        let dst = q.destination;
        let direct = if group(dst) || self.has(dst) {
            Some(IpCidr::new(dst, if dst.is_ipv4() { 32 } else { 128 }))
        } else if link_local(dst) {
            Some(IpCidr::new(dst, if dst.is_ipv4() { 16 } else { 10 }).network())
        } else {
            self.cx
                .addresses()
                .iter()
                .copied()
                .filter(|p| p.contains(dst))
                .max_by_key(IpCidr::prefix_len)
                .map(IpCidr::network)
        };
        let mut route = if let Some(p) = direct {
            Route::direct(p, self.index)
        } else {
            let (prefix, hop) = self.device.route_hint(q.source, dst)?;
            if !prefix.contains(dst) || hop.is_ipv4() != dst.is_ipv4() {
                return None;
            }
            Route {
                gateway: (hop != dst).then_some(hop),
                on_link: hop != dst,
                ..Route::direct(prefix, self.index)
            }
        };
        route.metric = self.metric;
        self.candidate(q, route)
    }
}

impl<'a, D> Link<'a, D> {
    pub(super) fn view(&self, index: u32) -> View<'_, D> {
        View {
            index,
            metric: self.metric,
            cx: self.interface.view(),
            device: &self.device,
        }
    }
}

// Only populated prefix lengths are probed. Equal-prefix candidates are
// kept in metric/index order. Lookup never allocates or scans other networks.
type Prefixes = BTreeMap<u8, BTreeMap<IpAddr, Vec<Route>>>;
type Deadline = (Instant, u32, u8, IpAddr, u32, u32);
#[derive(Default)]
pub(super) struct Policy {
    tables: BTreeMap<(u32, bool), Prefixes>,
    rules: BTreeMap<u32, Rule>,
    deadlines: BTreeSet<Deadline>,
}
impl Route {
    fn deadline(&self) -> Option<Deadline> {
        Some((
            self.expires?,
            self.table,
            self.prefix.prefix_len(),
            self.prefix.address(),
            self.metric,
            self.index,
        ))
    }
}
impl Policy {
    pub fn routes(&self) -> impl Iterator<Item = &Route> {
        self.tables
            .values()
            .flat_map(|lengths| lengths.values())
            .flat_map(|nets| nets.values())
            .flatten()
    }
    pub fn rules(&self) -> impl Iterator<Item = &Rule> {
        self.rules.values()
    }
    pub fn add_rule(&mut self, rule: Rule) -> Result<(), Error> {
        if rule.action == Action::Lookup(0)
            || rule
                .source
                .zip(rule.destination)
                .is_some_and(|(s, d)| s.address().is_ipv4() != d.address().is_ipv4())
        {
            return Err(Error::Invalid);
        }
        if self.rules.contains_key(&rule.priority) {
            return Err(Error::Duplicate);
        }
        self.rules.insert(rule.priority, rule);
        Ok(())
    }
    pub fn remove_rule(&mut self, priority: u32) -> Option<Rule> {
        self.rules.remove(&priority)
    }
    pub fn install(&mut self, r: Route, replace: bool) -> Result<Option<Route>, Error> {
        let addr = r.prefix.address();
        let set = self
            .tables
            .entry((r.table, addr.is_ipv4()))
            .or_default()
            .entry(r.prefix.prefix_len())
            .or_default()
            .entry(addr)
            .or_default();
        let previous = match set.binary_search_by_key(&r.key(), Route::key) {
            Ok(i) if replace => Some(core::mem::replace(&mut set[i], r)),
            Ok(_) => return Err(Error::Duplicate),
            Err(i) => {
                set.insert(i, r);
                None
            }
        };
        if let Some(d) = previous.and_then(|p| p.deadline()) {
            self.deadlines.remove(&d);
        }
        if let Some(d) = r.deadline() {
            self.deadlines.insert(d);
        }
        Ok(previous)
    }
    pub fn remove(&mut self, r: Route) -> Option<Route> {
        let addr = r.prefix.address();
        let key = (r.table, addr.is_ipv4());
        let len = r.prefix.prefix_len();
        let lengths = self.tables.get_mut(&key)?;
        let nets = lengths.get_mut(&len)?;
        let set = nets.get_mut(&addr)?;
        let i = set.binary_search_by_key(&r.key(), Route::key).ok()?;
        let previous = set.remove(i);
        if set.is_empty() {
            nets.remove(&addr);
        }
        if nets.is_empty() {
            lengths.remove(&len);
        }
        if lengths.is_empty() {
            self.tables.remove(&key);
        }
        if let Some(d) = previous.deadline() {
            self.deadlines.remove(&d);
        }
        Some(previous)
    }
    pub fn detach(&mut self, index: u32) {
        self.rules
            .retain(|_, r| r.ingress != Some(index) && r.output != Some(index));
        self.deadlines.retain(|d| d.5 != index);
        self.tables.retain(|_, lengths| {
            lengths.retain(|_, nets| {
                nets.retain(|_, set| {
                    set.retain(|r| r.index != index);
                    !set.is_empty()
                });
                !nets.is_empty()
            });
            !lengths.is_empty()
        });
    }
    pub fn expire(&mut self, now: Instant) {
        while let Some(&(at, table, len, addr, metric, index)) = self.deadlines.first() {
            if at > now {
                break;
            }
            self.remove(Route {
                table,
                metric,
                ..Route::direct(IpCidr::new(addr, len), index)
            });
        }
    }
    pub fn deadline(&self) -> Option<Instant> {
        self.deadlines.first().map(|d| d.0)
    }
    pub fn lookup<'a, D: Driver + 'a>(
        &self,
        now: Instant,
        q: Query,
        links: impl Iterator<Item = View<'a, D>> + Clone,
    ) -> Result<Path, Error> {
        let dst = q.destination;
        if !unicast(dst) && !group(dst) {
            return Err(Error::Invalid);
        }
        if q.source
            .is_some_and(|s| s.is_ipv4() != dst.is_ipv4() || !unicast(s))
            || q.ingress.is_some() && q.source.is_none()
        {
            return Err(Error::InvalidSource);
        }
        if (link_local(dst) || group(dst) || q.source.is_some_and(link_local)) && q.output.is_none()
        {
            return Err(Error::ScopeRequired);
        }
        let links = links.filter(|l| q.output.is_none_or(|n| n == l.index));
        let actions = self
            .rules
            .values()
            .filter(|r| r.matches(q))
            .map(|r| r.action)
            .chain(core::iter::once(Action::Lookup(MAIN)));
        for action in actions {
            let table = match action {
                Action::Lookup(table) => table,
                Action::Blackhole => return Err(Error::Blackhole),
                Action::Unreachable => return Err(Error::Unreachable),
                Action::Prohibit => return Err(Error::Prohibited),
            };
            let rank = |p: &Path| (Reverse(p.prefix.prefix_len()), p.metric, p.index);
            let automatic = if table == MAIN {
                links
                    .clone()
                    .filter_map(|l| l.automatic(q))
                    .min_by_key(rank)
            } else {
                None
            };
            if let Some(lengths) = self.tables.get(&(table, dst.is_ipv4())) {
                for (&len, nets) in lengths.iter().rev() {
                    if automatic.is_some_and(|p| p.prefix.prefix_len() > len) {
                        break;
                    }
                    let network = IpCidr::new(dst, len).network().address();
                    let Some(set) = nets.get(&network) else {
                        continue;
                    };
                    for r in set {
                        if r.expires.is_some_and(|at| at <= now)
                            || q.output.is_some_and(|i| i != r.index)
                        {
                            continue;
                        }
                        if let Some(link) = links.clone().find(|l| l.index == r.index)
                            && let Some(path) = link.candidate(q, *r)
                        {
                            return Ok(automatic.filter(|a| rank(a) < rank(&path)).unwrap_or(path));
                        }
                    }
                }
            }
            if let Some(p) = automatic {
                return Ok(p);
            }
        }
        Err(Error::Unreachable)
    }
}
