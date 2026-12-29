//! Multicast DNS and DNS-SD for one network link. All I/O, timers, link
//! selection and publication policy stay with the caller. Use [Endpoint::socket]
//! and [Endpoint::drive] or deliver datagrams directly via [Endpoint::receive]
//! and [Endpoint::dispatch]. Use a fresh endpoint and socket on a new link.
//!
//! ```
//! use trames_tcpip_core::{mdns::Endpoint, time::Instant};
//! let mut endpoint = Endpoint::new(Default::default(), 42).unwrap();
//! let browse = endpoint.browse(Instant::ZERO, "_http._tcp.local.".parse().unwrap()).unwrap();
//! let mut socket = endpoint.socket();
//! let due = endpoint.poll_at().unwrap();
//! endpoint.drive(due, &mut socket);
//! // Add the socket to the interface's SocketSet to transmit and receive.
//! assert!(endpoint.stop(due, &browse));
//! assert_eq!(endpoint.poll_at(), None);
//! ```
mod browser;
mod cache;
mod claim;
mod reply;
mod service;
pub use crate::wire::dns::{Data, Name, Question, Record, rr};
use crate::{
    multicast::jitter,
    socket::udp,
    storage::PacketQueue,
    time::{Duration, Instant},
    wire::{
        dns::{AA, ANY_CLASS, HIGH_BIT, IN, Message, Nsec, OPCODE, QR, TC},
        multicast::valid_source,
    },
};
use alloc::{vec, vec::Vec};
use browser::Browser;
use claim::Claim;
pub use claim::Status;
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
pub use service::{Publication, Resolved, Service, enumeration};

pub const PORT: u16 = 5353;
pub const V4_GROUP: IpAddr = IpAddr::V4(Ipv4Addr::new(224, 0, 0, 251));
pub const V6_GROUP: IpAddr = IpAddr::V6(Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0xfb));
const GROUPS: [IpAddr; 2] = [V4_GROUP, V6_GROUP];
/// Outgoing multicast payload fits an IPv6 minimum-MTU datagram.
const MAX_OUT: usize = 1232;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Families {
    V4,
    V6,
    Dual,
}
impl Families {
    fn mask(self) -> u8 {
        match self {
            Self::V4 => 1,
            Self::V6 => 2,
            Self::Dual => 3,
        }
    }
    fn accepts(self, ip: IpAddr) -> bool {
        self.mask() & (1 << usize::from(ip.is_ipv6())) != 0
    }
}
fn send_one(mask: &mut u8, bytes: &[u8], send: impl FnOnce(SocketAddr, &[u8]) -> bool) -> bool {
    let n = mask.trailing_zeros() as usize;
    if !send(SocketAddr::new(GROUPS[n], PORT), bytes) {
        return false;
    }
    *mask &= !(1 << n);
    true
}
fn delay(seed: &mut u64) -> Duration {
    Duration::from_millis(19) + jitter(seed, 101)
}
fn local(n: &Name) -> bool {
    n.labels()
        .last()
        .is_some_and(|l| l.eq_ignore_ascii_case(b"local"))
}
fn permitted(n: &Name, kind: u16) -> bool {
    if local(n) {
        return matches!(
            kind,
            rr::A | rr::AAAA | rr::ANY | rr::PTR | rr::SRV | rr::TXT | rr::CNAME | rr::NSEC
        );
    }
    if !matches!(kind, rr::PTR | rr::ANY | rr::NSEC) {
        return false;
    }
    let mut labels = n.labels();
    let Some((a, b)) = labels.next().zip(labels.next()) else {
        return false;
    };
    let (last, rest) = labels.fold((a, b), |(_, b), c| (b, c));
    (last.eq_ignore_ascii_case(b"in-addr") || last.eq_ignore_ascii_case(b"ip6"))
        && rest.eq_ignore_ascii_case(b"arpa")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Configuration,
    Full,
    Busy,
    InvalidName,
    InvalidRecord,
    TooLarge,
}
pub type Result<T> = core::result::Result<T, Error>;

#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub families: Families,
    pub cache_entries: usize,
    /// Bounds explicit and automatically derived questions together.
    pub questions: usize,
    /// Maximum number of delayed answers or replies waiting on the device.
    pub replies: usize,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            families: Families::Dual,
            cache_entries: 256,
            questions: 64,
            replies: 16,
        }
    }
}

pub struct Endpoint {
    config: Config,
    seed: u64,
    browser: Browser,
    claim: Claim,
}
impl Endpoint {
    /// Seed controls timer jitter. Select the families configured on this link.
    pub fn new(config: Config, seed: u64) -> Result<Self> {
        if config.cache_entries == 0 || config.questions == 0 || config.replies == 0 {
            return Err(Error::Configuration);
        }
        Ok(Self {
            config,
            seed,
            browser: Browser::default(),
            claim: Claim::default(),
        })
    }
    /// Use one socket for all mDNS traffic on this link. Add the returned
    /// socket to the interface's SocketSet and pass it to [Self::drive].
    pub fn socket(&self) -> udp::Socket {
        let mut s = udp::Socket::new(PacketQueue::new(32, 65536), PacketQueue::new(32, 32768));
        s.bind(PORT).unwrap();
        s.set_multicast_all(false);
        s.set_multicast_loop(false);
        s.set_hop_limit(Some(255));
        s.set_multicast_hops(255);
        for group in GROUPS {
            if self.config.families.accepts(group) {
                s.join_multicast(group).unwrap()
            }
        }
        s
    }
    /// Repeating an existing subscription is idempotent.
    pub fn query(&mut self, now: Instant, q: Question) -> Result<()> {
        self.browser
            .start(now, q, self.config.questions, &mut self.seed)
    }
    /// Subscribe to instances, metadata and their host addresses. Pass the
    /// returned question to [Self::stop] to remove the entire subscription.
    pub fn browse(&mut self, now: Instant, kind: Name) -> Result<Question> {
        if !service::service_type(&kind) {
            return Err(Error::InvalidName);
        }
        let q = Question::new(kind, rr::PTR);
        self.query(now, q.clone())?;
        Ok(q)
    }
    pub fn stop(&mut self, now: Instant, q: &Question) -> bool {
        self.browser
            .stop(now, q, self.config.questions, &mut self.seed)
    }
    /// Matching live records, with remaining whole seconds and class IN.
    pub fn records(&self, now: Instant, q: &Question) -> Vec<Record> {
        self.browser
            .cache
            .entries
            .iter()
            .filter(|e| e.until > now && e.matches(q))
            .map(|e| e.remaining(now))
            .collect()
    }
    /// A live mDNS NSEC record rules out this type and no positive
    /// answer for it is still live.
    pub fn absent(&self, now: Instant, q: &Question) -> bool {
        let mut entries = self.browser.cache.entries.iter().filter(|e| e.until > now);
        entries.clone().any(|e| e.denies(q)) && !entries.any(|e| e.matches(q))
    }
    pub fn services(&self, now: Instant, kind: &Name) -> Vec<Resolved> {
        if service::service_type(kind) {
            self.browser.cache.services(now, kind)
        } else {
            Vec::new()
        }
    }
    /// Probe the host and instance names before unsolicited announcements.
    /// On conflict the caller chooses new names and publishes again.
    pub fn publish(&mut self, now: Instant, publication: Publication) -> Result<()> {
        self.claim.start(now, publication, &mut self.seed)
    }
    pub fn status(&self) -> &Status {
        &self.claim.status
    }
    /// Continue driving until idle to deliver TTL-zero goodbye records.
    pub fn withdraw(&mut self, now: Instant) {
        self.claim.withdraw(now)
    }
    pub fn poll_at(&self) -> Option<Instant> {
        self.browser
            .poll_at()
            .into_iter()
            .chain(self.claim.next)
            .chain(self.claim.replies.iter().map(|r| r.at))
            .min()
    }
    pub fn advance(&mut self, now: Instant) {
        if self.browser.cache.expire(now) {
            self.browser
                .sync(now, self.config.questions, &mut self.seed)
        }
    }
    /// Deliver UDP payloads addressed to port 5353 on this link. Pass
    /// the received IP destination and IP TTL or IPv6 hop limit. Replies
    /// and direct unicast requests require 255. Multicast queries may use 1.
    pub fn receive(
        &mut self,
        now: Instant,
        peer: SocketAddr,
        destination: IpAddr,
        hops: u8,
        bytes: &[u8],
    ) -> bool {
        if hops == 0
            || (hops != 255 && !destination.is_multicast())
            || peer.port() == 0
            || !valid_source(peer.ip())
            || !self.config.families.accepts(peer.ip())
            || peer.is_ipv4() != destination.is_ipv4()
            || bytes.len() > 9000
            || !(valid_source(destination) || GROUPS.contains(&destination))
        {
            return false;
        }
        let Ok(m) = Message::parse(bytes) else {
            return false;
        };
        if m.flags & (OPCODE | 15) != 0 {
            return false;
        }
        if m.flags & QR != 0 {
            if peer.port() != PORT
                || m.flags & AA == 0
                || hops != 255
                || (!destination.is_multicast() && !self.claim.expects(now, peer, &m))
            {
                return false;
            }
            self.claim
                .observe(now, &m, &mut self.seed, self.config.families);
            if destination.is_multicast() {
                self.claim.suppress(peer, &m.answers, false)
            }
            self.browser.cache.update(
                now,
                m.answers.into_iter().chain(m.additionals),
                self.config.cache_entries,
                &mut self.seed,
            );
            self.browser
                .sync(now, self.config.questions, &mut self.seed);
        } else {
            self.claim.question(
                now,
                peer,
                destination,
                &m,
                self.config.replies,
                &mut self.seed,
            );
        }
        true
    }
    /// Offer at most one UDP payload. Send from port 5353 with hop limit
    /// 255. A refused send preserves its deadline and unsent families.
    pub fn dispatch(&mut self, now: Instant, send: impl FnOnce(SocketAddr, &[u8]) -> bool) -> bool {
        self.advance(now);
        if self.claim.next.is_some_and(|t| t <= now) {
            return self.claim.dispatch(now, self.config.families, send);
        }
        if let Some(i) = self.claim.replies.iter().position(|r| r.at <= now) {
            return self.claim.reply(now, i, send);
        }
        self.browser.dispatch(now, self.config.families, send)
    }
    /// Process pending socket input and enqueue all currently writable work.
    /// Drive again on readiness and at [Self::poll_at].
    pub fn drive(&mut self, now: Instant, socket: &mut udp::Socket) {
        while let Ok((bytes, meta)) = socket.recv() {
            if let (Some(dst), Some(hops)) = (meta.local_address, meta.meta.hop_limit) {
                self.receive(now, meta.endpoint, dst, hops, &bytes);
            }
        }
        while self.dispatch(now, |dst, bytes| socket.send_slice(bytes, dst).is_ok()) {}
    }
}
