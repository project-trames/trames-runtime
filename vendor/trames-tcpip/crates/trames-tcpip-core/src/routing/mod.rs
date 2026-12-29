//! Caller-driven, multi-interface IP routing.
//!
//! Each [`Link`] owns its driver, interface, sockets and bounded queues.
//! Use [`Router::outbound`] before a local open. A socket stays on the
//! selected link, even if another default route later becomes preferable.
//! Forwarding is off by default and can be enabled per ingress and family.
//!
//! Drive [`Router::poll`] on input, application work, writable events and
//! [`Router::poll_at`] deadlines. Drain driver output on each link separately.
//! The router does not open host sockets or configure host networking.
//!
//! ```
//! use trames_tcpip_core::{
//!     device::Batch,
//!     iface::{Config, Interface, IpCidr, SocketSet},
//!     routing::{Link, Query, Route, Router},
//!     socket::tcp,
//!     time::Instant,
//! };
//! use core::net::SocketAddr;
//!
//! let now = Instant::ZERO;
//! let mut router = Router::new();
//! for (id, cost) in [(1, 20), (2, 10)] {
//!     let mut iface = Interface::new(Config {
//!         random_seed: u64::from(id), // supply independent entropy in production
//!         ..Default::default()
//!     }, now);
//!     let ip = format!("10.{id}.0.2").parse().unwrap();
//!     iface.update_ip_addrs(|a| a.push(IpCidr::new(ip, 24)));
//!     let link = Link::new(Batch::new(1500, 32), iface, SocketSet::new(vec![]));
//!     router.attach(id, link).unwrap();
//!     let gateway = format!("10.{id}.0.1").parse().unwrap();
//!     router.add_route(Route::default_via(id, gateway, cost)).unwrap();
//! }
//! let peer: SocketAddr = "192.0.2.9:443".parse().unwrap();
//! let query = Query::new(peer.ip());
//! let (path, owner) = router.outbound(now, query).unwrap();
//! assert_eq!(path.index, 2);
//! let mut socket = tcp::Socket::new(8192, 8192);
//! socket.connect(owner.interface.context(), peer, SocketAddr::new(path.source, 45001)).unwrap();
//! let handle = owner.sockets.add(socket);
//! router.poll(now);
//! assert_eq!(router.link(2).unwrap().device.pending().0.len(), 1);
//! router.down(2).unwrap();
//! assert_eq!(router.lookup(now, query).unwrap().index, 1);
//! assert!(router.link(2).unwrap().sockets.contains(handle));
//! ```
mod driver;
mod forward;
mod io;
mod table;
use crate::{
    device::Packet,
    iface::{Interface, SocketSet},
    time::Instant,
};
use alloc::{
    collections::{BTreeMap, VecDeque},
    vec::Vec,
};
use core::net::IpAddr;
pub use driver::Driver;
use io::Pending;
use table::Policy;
pub use table::{Action, Error, MAIN, Path, Query, Route, Rule};

/// Permission to forward unicast received on this link.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Forwarding {
    pub ipv4: bool,
    pub ipv6: bool,
}
impl Forwarding {
    pub const BOTH: Self = Self {
        ipv4: true,
        ipv6: true,
    };
    fn permits(self, dst: IpAddr) -> bool {
        if dst.is_ipv4() { self.ipv4 } else { self.ipv6 }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Stats {
    pub received: u64,
    pub local: u64,
    /// Transit datagrams accepted into an egress queue.
    pub forwarded: u64,
    /// Individual IP packets accepted by this driver, including fragments.
    pub transmitted: u64,
    pub invalid: u64,
    pub filtered: u64,
    pub no_route: u64,
    pub time_exceeded: u64,
    pub too_big: u64,
    pub queue_drops: u64,
    pub stale_drops: u64,
    pub errors_sent: u64,
    pub errors_limited: u64,
}

/// Work across all active links in a single bounded turn.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Progress {
    pub received: usize,
    pub transmitted: usize,
    pub forwarded: usize,
    pub blocked: bool,
    pub budget_exhausted: bool,
    pub udp_pressure: bool,
}

/// Configure addresses on `interface` (or via the matching Ethernet port).
/// Keep socket handles paired with this link. Different socket sets can
/// issue identical slot and generation numbers.
pub struct Link<'a, D> {
    pub device: D,
    pub interface: Interface,
    pub sockets: SocketSet<'a>,
    /// Cost of connected and driver-provided routes on this link.
    pub metric: u32,
    pub forwarding: Forwarding,
    up: bool,
    stats: Stats,
    input: VecDeque<Packet>,
    local: VecDeque<Pending>,
    transit: VecDeque<Pending>,
    prefer_transit: bool,
    blocked: bool,
    stalled: bool,
    more: bool,
    limiter: forward::Limiter,
}
impl<'a, D> Link<'a, D> {
    pub fn new(device: D, interface: Interface, sockets: SocketSet<'a>) -> Self {
        Self {
            device,
            interface,
            sockets,
            metric: 0,
            forwarding: Forwarding::default(),
            up: true,
            stats: Stats::default(),
            input: VecDeque::new(),
            local: VecDeque::new(),
            transit: VecDeque::new(),
            prefer_transit: false,
            blocked: false,
            stalled: false,
            more: false,
            limiter: Default::default(),
        }
    }
    pub fn is_up(&self) -> bool {
        self.up
    }
    pub fn stats(&self) -> Stats {
        self.stats
    }
    /// Wait for this driver to become writable before retrying a blocked send.
    pub fn blocked(&self) -> bool {
        self.blocked
    }
    pub fn pending(&self) -> usize {
        self.local.len() + self.transit.len()
    }
    fn owns(&self, ip: IpAddr) -> bool {
        self.interface.ip_addrs().iter().any(|a| a.address() == ip)
    }
    fn broadcast(&self, ip: IpAddr) -> bool {
        self.interface.ip_addrs().iter().any(|a| a.is_broadcast(ip))
    }
}

pub struct Router<'a, D> {
    links: BTreeMap<u32, Link<'a, D>>,
    indices: Vec<u32>,
    policy: Policy,
    capacity: usize,
    batch: usize,
    cursor: usize,
}
impl<D: Driver> Default for Router<'_, D> {
    fn default() -> Self {
        Self::new()
    }
}
impl<'a, D: Driver> Router<'a, D> {
    /// Up to 256 records per queue and 256 reads and writes per link per turn.
    pub fn new() -> Self {
        Self::with_limits(256, 256).unwrap()
    }
    /// Bound local input, local output and transit output independently per
    /// interface. The interface's own work budget still limits socket work.
    pub fn with_limits(capacity: usize, batch: usize) -> Result<Self, Error> {
        if capacity == 0 || batch == 0 {
            return Err(Error::Invalid);
        }
        Ok(Self {
            links: BTreeMap::new(),
            indices: Vec::new(),
            policy: Policy::default(),
            capacity,
            batch,
            cursor: 0,
        })
    }
    pub fn attach(&mut self, index: u32, link: Link<'a, D>) -> Result<(), Error> {
        if index == 0 || link.device.mtu() < 68 {
            return Err(Error::Invalid);
        }
        let Err(at) = self.indices.binary_search(&index) else {
            return Err(Error::Duplicate);
        };
        self.indices.insert(at, index);
        #[cfg(feature = "multicast")]
        let link = {
            let mut l = link;
            l.interface.set_route_index(Some(index));
            l
        };
        self.links.insert(index, link);
        Ok(())
    }
    pub fn indices(&self) -> &[u32] {
        &self.indices
    }
    pub fn link(&self, index: u32) -> Option<&Link<'a, D>> {
        self.links.get(&index)
    }
    pub fn link_mut(&mut self, index: u32) -> Option<&mut Link<'a, D>> {
        self.links.get_mut(&index)
    }
    /// Suspend socket timers and discard link queues, including transit
    /// packets from this network that are waiting on other interfaces.
    pub fn down(&mut self, index: u32) -> Result<(), Error> {
        let link = self.links.get_mut(&index).ok_or(Error::UnknownInterface)?;
        link.up = false;
        link.device.flush_link();
        let seed = link.interface.view().config.random_seed;
        link.interface.reset_link(seed);
        link.stats.stale_drops += (link.input.len() + link.pending()) as u64;
        link.input.clear();
        link.local.clear();
        link.transit.clear();
        link.blocked = false;
        link.stalled = false;
        link.more = false;
        for other in self.links.values_mut() {
            let before = other.transit.len();
            other.transit.retain(|p| p.ingress() != Some(index));
            other.stats.stale_drops += (before - other.transit.len()) as u64;
        }
        Ok(())
    }
    /// Restore a suspended link. Supply a fresh seed for address acquisition.
    pub fn up(&mut self, index: u32, now: Instant, seed: u64) -> Result<(), Error> {
        let link = self.links.get_mut(&index).ok_or(Error::UnknownInterface)?;
        if !link.up {
            link.interface.context().config.random_seed = seed;
            link.interface.reset_link(seed);
            link.device.restart_link(now, &mut link.interface, seed);
            link.up = true;
        }
        Ok(())
    }
    /// Remove routes and selectors that name the index before it can be reused.
    pub fn detach(&mut self, index: u32) -> Option<Link<'a, D>> {
        self.down(index).ok()?;
        self.policy.detach(index);
        #[cfg(feature = "multicast")]
        self.links.get_mut(&index)?.interface.set_route_index(None);
        self.indices
            .remove(self.indices.binary_search(&index).ok()?);
        self.links.remove(&index)
    }
    /// Explicit routes only. Connected and driver routes follow live link state.
    pub fn routes(&self) -> impl Iterator<Item = &Route> {
        self.policy.routes()
    }
    pub fn rules(&self) -> impl Iterator<Item = &Rule> {
        self.policy.rules()
    }
    pub fn add_route(&mut self, route: Route) -> Result<(), Error> {
        self.check(route)?;
        self.policy.install(route, false).map(|_| ())
    }
    /// Install or update one route without first discarding the old entry.
    pub fn replace_route(&mut self, route: Route) -> Result<Option<Route>, Error> {
        self.check(route)?;
        self.policy.install(route, true)
    }
    fn check(&self, r: Route) -> Result<(), Error> {
        self.link(r.index)
            .ok_or(Error::UnknownInterface)?
            .view(r.index)
            .validate(r)
    }
    pub fn remove_route(&mut self, route: Route) -> Option<Route> {
        self.policy.remove(route)
    }
    pub fn add_rule(&mut self, rule: Rule) -> Result<(), Error> {
        if [rule.ingress, rule.output]
            .into_iter()
            .flatten()
            .any(|i| !self.links.contains_key(&i))
        {
            return Err(Error::UnknownInterface);
        }
        self.policy.add_rule(rule)
    }
    pub fn remove_rule(&mut self, priority: u32) -> Option<Rule> {
        self.policy.remove_rule(priority)
    }
    pub fn lookup(&self, now: Instant, query: Query) -> Result<Path, Error> {
        for i in [query.ingress, query.output].into_iter().flatten() {
            if !self.link(i).ok_or(Error::UnknownInterface)?.up {
                return Err(Error::Unreachable);
            }
        }
        let range = query.output.map_or(1..=u32::MAX, |index| index..=index);
        let links = self
            .links
            .range(range)
            .filter(|(_, l)| l.up)
            .map(|(&i, l)| l.view(i));
        self.policy.lookup(now, query, links)
    }
    /// Select the owner before binding or opening a socket. Pass `path.source`
    /// as its local address and use the query's mark on transmitted packets.
    pub fn outbound(
        &mut self,
        now: Instant,
        query: Query,
    ) -> Result<(Path, &mut Link<'a, D>), Error> {
        if query.ingress.is_some() {
            return Err(Error::Invalid);
        }
        let path = self.lookup(now, query)?;
        Ok((path, self.links.get_mut(&path.index).unwrap()))
    }
    /// Publish all driver state before lookup, including leases and learned
    /// prefixes. `poll` also calls this after the caller has ingested frames.
    pub fn advance(&mut self, now: Instant) {
        self.policy.expire(now);
        for link in self.links.values_mut().filter(|l| l.up) {
            link.device
                .prepare(now, &mut link.interface, link.forwarding);
        }
    }
}
