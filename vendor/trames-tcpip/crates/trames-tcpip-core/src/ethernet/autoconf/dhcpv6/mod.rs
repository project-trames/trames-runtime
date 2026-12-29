//! One IA_NA per link, or information-only DHCPv6. The link-local
//! address is shared with SLAAC; DHCP never installs a default route.
use super::*;
use crate::wire::dhcpv6 as d;
use message::{Assigned, Resolver, number};
mod message;
mod reply;
mod timer;
use timer::Timer;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Dhcpv6Mode {
    /// Start on an RA with M (addresses) or O (other information).
    /// A managed advertisement can upgrade an information-only exchange.
    Auto,
    /// Request addresses even without an RA. A route is still needed to
    /// reach off-link destinations.
    Stateful,
    /// Request DNS and search domains only.
    Stateless,
}
#[derive(Clone)]
pub struct Dhcpv6Config {
    pub mode: Dhcpv6Mode,
    /// Persistent client identifier, including its two-byte DUID type.
    pub duid: Vec<u8>,
    /// Stable per-interface identity association ID.
    pub iaid: u32,
    /// Fresh random transaction identifier for each new exchange.
    pub transaction_id: fn() -> [u8; 3],
}
impl Dhcpv6Config {
    pub(super) fn valid(&self) -> bool {
        (3..=130).contains(&self.duid.len()) && self.duid[..2] != [0, 0]
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Dhcpv6State {
    Waiting,
    Soliciting,
    Requesting,
    Bound,
    Renewing,
    Rebinding,
    Declining,
    InformationRequest,
    Configured,
}
use Dhcpv6State::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Dhcpv6Lease {
    pub address: Ipv6Addr,
    pub preferred_until: Instant,
    pub expires_at: Instant,
    pub renew_at: Instant,
    pub rebind_at: Instant,
}

struct Offer {
    preference: u8,
    server: Vec<u8>,
    addresses: Vec<Ipv6Addr>,
}

pub(super) struct State {
    config: Dhcpv6Config,
    pub phase: Dhcpv6State,
    mode: Dhcpv6Mode,
    timer: Timer,
    queued: Option<(Dhcpv6State, [u8; 3])>,
    offer: Option<Offer>,
    server: Vec<u8>,
    hints: Vec<Ipv6Addr>,
    addresses: BTreeMap<Ipv6Addr, Address>,
    resolver: Resolver,
    renew: Instant,
    rebind: Instant,
    refresh: Instant,
    limit: usize,
}
impl State {
    pub fn new(config: Dhcpv6Config, seed: u64, limit: usize) -> Self {
        Self {
            mode: config.mode,
            config,
            phase: Waiting,
            timer: Timer::new(seed),
            queued: None,
            offer: None,
            server: Vec::new(),
            hints: Vec::new(),
            addresses: BTreeMap::new(),
            resolver: Resolver::default(),
            renew: NEVER,
            rebind: NEVER,
            refresh: NEVER,
            limit,
        }
    }
    fn capacity(&self) -> usize {
        // All managed addresses must fit together in a Renew even after a
        // link shrinks to 1280. Reserve room for the largest server DUID.
        let fixed = 48 + 4 + 4 + self.config.duid.len() + 134 + 6 + 10 + 16;
        self.limit.min((1280 - fixed) / 28)
    }
    #[cfg(feature = "multicast")]
    pub fn tentative(&self) -> impl Iterator<Item = Ipv6Addr> + '_ {
        self.addresses
            .iter()
            .filter_map(|(&ip, a)| a.tentative().then_some(ip))
    }
    pub fn leases(&self) -> impl Iterator<Item = Dhcpv6Lease> + '_ {
        self.addresses
            .iter()
            .filter(|(_, a)| a.usable())
            .map(|(&address, a)| Dhcpv6Lease {
                address,
                preferred_until: a.preferred,
                expires_at: a.valid,
                renew_at: self.renew,
                rebind_at: self.rebind,
            })
    }
    pub fn owns(&self, ip: Ipv6Addr) -> bool {
        self.addresses.get(&ip).is_some_and(Address::usable)
    }
    pub fn probe(&mut self, ip: Ipv6Addr, sent_until: Option<Instant>) -> bool {
        self.addresses
            .get_mut(&ip)
            .is_some_and(|a| a.probe(sent_until))
    }
    pub fn sent(&mut self, now: Instant) {
        if self.queued.take() == Some((self.phase, self.timer.xid)) {
            self.timer.sent(self.phase, now);
        }
    }
    pub fn observe(&mut self, ra: ndp::RouterAdvertisement<'_>) {
        if self.config.mode != Dhcpv6Mode::Auto {
            return;
        }
        if ra.managed() {
            self.mode = Dhcpv6Mode::Stateful;
        } else if ra.other_config() && self.mode == Dhcpv6Mode::Auto {
            self.mode = Dhcpv6Mode::Stateless;
        }
    }
    fn begin(&mut self, phase: Dhcpv6State, now: Instant) {
        self.phase = phase;
        self.timer.start(phase, now, (self.config.transaction_id)());
        self.offer = None;
        if phase == Soliciting {
            self.hints.clear();
            self.server.clear();
        }
    }
    fn solicit_again(&mut self, now: Instant) {
        self.resolver = Resolver::default();
        self.renew = NEVER;
        self.rebind = NEVER;
        self.begin(Soliciting, now);
    }
    fn declined(&mut self, now: Instant) {
        self.hints.clear();
        if self.addresses.is_empty() {
            self.solicit_again(now);
        } else {
            self.phase = Bound;
        }
    }
    pub fn conflict(&mut self, now: Instant, target: Ipv6Addr) -> bool {
        if !self
            .addresses
            .get_mut(&target)
            .is_some_and(Address::conflict)
        {
            return false;
        }
        self.addresses.remove(&target);
        if self.phase != Declining {
            self.hints.clear();
        }
        self.hints.push(target);
        self.begin(Declining, now);
        if self.addresses.is_empty() {
            self.resolver = Resolver::default();
        }
        true
    }
    pub fn deadline(&self, writable: bool) -> Instant {
        let can_send = writable && self.queued.is_none();
        let at = match self.phase {
            Waiting => NEVER,
            Bound => self.renew.min(self.rebind),
            Configured => self.refresh,
            Renewing => {
                if can_send {
                    self.rebind.min(self.timer.ready_at())
                } else {
                    self.rebind
                }
            }
            _ if can_send => self.timer.ready_at(),
            _ => NEVER,
        };
        self.addresses
            .values()
            .map(|a| a.deadline(writable))
            .fold(at, Instant::min)
    }
    pub fn advance(&mut self, p: &mut Port, link: Ipv6Addr) -> bool {
        let now = p.now;
        let count = self.addresses.len();
        self.addresses.retain(|_, a| a.valid > now);
        let mut changed = self.addresses.len() != count;
        if count != 0 && self.addresses.is_empty() {
            self.resolver = Resolver::default();
            if self.phase != Declining {
                self.solicit_again(now);
            }
        }
        for (&ip, a) in &mut self.addresses {
            changed |= a.advance(p, ip);
        }
        match self.phase {
            Waiting | Configured | InformationRequest if self.mode == Dhcpv6Mode::Stateful => {
                self.begin(Soliciting, now);
            }
            Waiting if self.mode == Dhcpv6Mode::Stateless => self.begin(InformationRequest, now),
            Configured if self.refresh <= now => self.begin(InformationRequest, now),
            Bound | Renewing if self.rebind <= now => self.begin(Rebinding, now),
            Bound if self.renew <= now => self.begin(Renewing, now),
            Soliciting if self.timer.next <= now && self.offer.is_some() => {
                let offer = self.offer.take().unwrap();
                self.server = offer.server;
                self.hints = offer.addresses;
                self.begin(Requesting, now);
            }
            Requesting if self.timer.attempts >= 10 && self.timer.next <= now => {
                if self.addresses.is_empty() {
                    self.solicit_again(now);
                } else {
                    self.begin(Rebinding, now);
                }
            }
            Declining if self.timer.attempts >= 4 && self.timer.next <= now => self.declined(now),
            _ => {}
        }
        // T2, lease expiry or a late reply can supersede a blocked frame.
        // Never hand a previous exchange to the driver once that happens.
        let exchange = (self.phase, self.timer.xid);
        if self.queued.is_some_and(|queued| queued != exchange) {
            p.tx.retain(|f| !matches!(f.completion, Completion::Dhcpv6));
            self.queued = None;
        }
        if self.queued.is_none()
            && !matches!(self.phase, Waiting | Bound | Configured)
            && self.timer.ready_at() <= now
            && p.tx.len() < p.limit
        {
            if self.send(p, link).is_err() {
                p.stats.control_drops += 1;
                self.timer.sent(self.phase, now);
            } else {
                p.tx.back_mut().unwrap().completion = Completion::Dhcpv6;
                self.queued = Some(exchange);
            }
        }
        changed
    }
    pub fn publish(&self, out: &mut Published) {
        for (&ip, a) in &self.addresses {
            a.publish(out, ip, 128, false);
        }
        out.dns
            .extend(self.resolver.servers.iter().copied().map(IpAddr::V6));
        out.search.extend(self.resolver.search.iter().cloned());
    }
}
