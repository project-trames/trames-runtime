//! Event-driven DNS resolution. No global cache, clock, threads or host sockets.
//!
//! Use one resolver per network. `lookup` submits an absolute name. `search`
//! can apply DHCP/RA suffixes. Drive `advance`, `dispatch` and `receive`, or
//! use [Sockets] on the stack's own UDP and TCP transports. A [Connect] can
//! race address families while the second DNS answer is still pending.
//!
//! ```
//! use trames_tcpip_core::{dns::{Config, Resolver, Transport, rr}, time::Instant};
//! let now = Instant::ZERO;
//! let cfg = Config::from_servers(&["192.0.2.53".parse().unwrap()]);
//! let mut r = Resolver::new(cfg).unwrap();
//! let token = r.lookup(now, "example.org".parse().unwrap(), rr::AAAA).unwrap();
//! // Illustrative ID. Use fresh randomness from your platform.
//! assert!(r.dispatch(now, 17, |tx| {
//!     assert_eq!(tx.transport, Transport::Udp);
//!     assert_eq!(tx.server.port(), 53);
//!     true // accepted by the application transport
//! }));
//! assert!(r.poll_at(now).unwrap() > now);
//! assert!(r.cancel(token));
//! assert_eq!(r.poll_at(now), None);
//! ```
mod cache;
mod connect;
mod sockets;
pub use crate::wire::dns::{Data, Name, Question, Record, rr};
use crate::{
    time::{Duration, Instant},
    wire::dns::{self as wire, IN, Message},
};
use alloc::{
    collections::{BTreeMap, VecDeque},
    vec,
    vec::Vec,
};
use cache::Cache;
pub use connect::{Connect, ConnectError, Timing};
use core::net::{IpAddr, SocketAddr};
pub use sockets::Sockets;

#[derive(Clone, Debug)]
pub struct Config {
    /// An empty list suspends new requests until the next network reset.
    pub servers: Vec<SocketAddr>,
    pub search: Vec<Name>,
    /// Try the absolute name first if this many dots were present.
    pub ndots: usize,
    /// Passes through the server list. Each additional pass doubles the timeout.
    pub rounds: u8,
    pub timeout: Duration,
    pub capacity: usize,
    pub cache_entries: usize,
    pub max_ttl: u32,
    /// Explicit opt-in for private unicast zones under .local. By default
    /// such names, including alias targets, stay on the multicast link.
    pub allow_local: bool,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            servers: Vec::new(),
            search: Vec::new(),
            ndots: 1,
            rounds: 2,
            timeout: Duration::from_secs(2),
            capacity: 32,
            cache_entries: 128,
            max_ttl: 86400,
            allow_local: false,
        }
    }
}
impl Config {
    fn permits(&self, name: &Name) -> bool {
        self.allow_local
            || !name
                .labels()
                .last()
                .is_some_and(|l| l.eq_ignore_ascii_case(b"local"))
    }
    /// DNS servers learned on this link, in preference order.
    pub fn from_servers(ips: &[IpAddr]) -> Self {
        Self {
            servers: ips
                .iter()
                .copied()
                .map(|a| SocketAddr::new(a, 53))
                .collect(),
            ..Self::default()
        }
    }
    #[cfg(feature = "autoconf")]
    pub fn from_client(client: &crate::ethernet::autoconf::Client) -> Self {
        let mut config = Self::from_servers(client.dns_servers());
        config.search = client
            .search_domains()
            .iter()
            .filter_map(|d| d.parse().ok())
            .collect();
        config
    }
    fn validate(&self) -> Result<()> {
        if self
            .servers
            .iter()
            .any(|a| a.port() == 0 || !crate::wire::multicast::valid_source(a.ip()))
            || self.rounds == 0
            || self.capacity == 0
            || self.capacity > 65535
            || self.timeout.is_zero()
        {
            return Err(Error::Configuration);
        }
        Ok(())
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Configuration,
    NoServers,
    InvalidQuestion,
    Full,
    NameError,
    NoData,
    AliasLoop,
    Timeout,
    Server(u8),
    Transport,
    NetworkChanged,
}
pub type Result<T> = core::result::Result<T, Error>;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct Token(u64);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answer {
    pub canonical: Name,
    /// Matching records only, with TTLs limited by any alias chain.
    pub records: Vec<Record>,
}
impl Answer {
    pub fn addresses(&self) -> impl Iterator<Item = IpAddr> + '_ {
        self.records.iter().filter_map(|r| r.data.address())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Transport {
    Udp,
    Tcp,
}

/// The body is a single DNS message. TCP callers add the length prefix
/// with [wire::frame] and strip it with [wire::stream_message].
pub struct Transmission<'a> {
    pub token: Token,
    pub transport: Transport,
    pub server: SocketAddr,
    pub body: &'a [u8],
}
#[derive(Debug)]
enum Phase {
    Ready,
    Waiting { id: u16, deadline: Instant },
    Done(Result<Answer>),
}
struct Job {
    question: Question,
    candidates: VecDeque<Name>,
    aliases: Vec<Name>,
    alias_until: Option<Instant>,
    server: usize,
    round: u8,
    transport: Transport,
    phase: Phase,
}
impl Job {
    fn restart(&mut self) {
        self.server = 0;
        self.round = 0;
        self.transport = Transport::Udp;
        self.phase = Phase::Ready;
    }
    fn retry(&mut self, cfg: &Config, why: Error) {
        self.transport = Transport::Udp;
        self.server += 1;
        if self.server == cfg.servers.len() {
            self.server = 0;
            self.round += 1;
        }
        self.phase = if self.round >= cfg.rounds {
            Phase::Done(Err(why))
        } else {
            Phase::Ready
        };
    }
}

pub struct Resolver {
    config: Config,
    next: u64,
    network: u64,
    jobs: BTreeMap<Token, Job>,
    ids: BTreeMap<u16, Token>,
    cache: Cache,
}
impl Resolver {
    pub fn new(config: Config) -> Result<Self> {
        config.validate()?;
        Ok(Self {
            config,
            next: 0,
            network: 0,
            jobs: BTreeMap::new(),
            ids: BTreeMap::new(),
            cache: Cache::default(),
        })
    }
    pub fn config(&self) -> &Config {
        &self.config
    }
    /// Invalidate all results when moving to a different link, even when
    /// its server has the same address. Outstanding handles stay consumable.
    pub fn reset(&mut self, config: Config) -> Result<()> {
        config.validate()?;
        self.config = config;
        self.network = self.network.wrapping_add(1);
        self.cache = Cache::default();
        self.ids.clear();
        for job in self.jobs.values_mut() {
            job.phase = Phase::Done(Err(Error::NetworkChanged))
        }
        Ok(())
    }
    pub fn clear_cache(&mut self) {
        self.cache = Cache::default()
    }
    pub fn lookup(&mut self, now: Instant, name: Name, kind: u16) -> Result<Token> {
        self.begin(now, vec![name].into(), kind)
    }
    /// Apply search suffixes only on definite negative answers. A final
    /// unescaped dot forces an absolute query.
    pub fn search(&mut self, now: Instant, text: &str, kind: u16) -> Result<Token> {
        let name: Name = text.parse().map_err(|_| Error::InvalidQuestion)?;
        let absolute = text.ends_with('.')
            && text[..text.len() - 1]
                .bytes()
                .rev()
                .take_while(|b| *b == b'\\')
                .count()
                % 2
                == 0;
        if absolute || !self.config.permits(&name) {
            return self.lookup(now, name, kind);
        }
        let mut candidates = VecDeque::new();
        if name.labels().count() > self.config.ndots {
            candidates.push_back(name.clone());
        }
        for suffix in &self.config.search {
            if let Ok(full) = name.with_suffix(suffix)
                && self.config.permits(&full)
                && !candidates.contains(&full)
            {
                candidates.push_back(full)
            }
        }
        if !candidates.contains(&name) {
            candidates.push_back(name)
        }
        self.begin(now, candidates, kind)
    }
    fn begin(&mut self, now: Instant, mut candidates: VecDeque<Name>, kind: u16) -> Result<Token> {
        if matches!(kind, 0 | rr::OPT | 251..=255) {
            return Err(Error::InvalidQuestion);
        }
        if self.config.servers.is_empty() {
            return Err(Error::NoServers);
        }
        if self.jobs.len() >= self.config.capacity {
            return Err(Error::Full);
        }
        let name = candidates.pop_front().ok_or(Error::InvalidQuestion)?;
        if !self.config.permits(&name) {
            return Err(Error::InvalidQuestion);
        }
        let mut job = Job {
            question: Question::new(name, kind),
            candidates,
            aliases: Vec::new(),
            alias_until: None,
            server: 0,
            round: 0,
            transport: Transport::Udp,
            phase: Phase::Ready,
        };
        self.cache.resume(&mut job, now);
        self.next = self.next.wrapping_add(1);
        let key = Token(self.next);
        self.jobs.insert(key, job);
        Ok(key)
    }
    pub fn cancel(&mut self, key: Token) -> bool {
        let Some(job) = self.jobs.remove(&key) else {
            return false;
        };
        if let Phase::Waiting { id, .. } = job.phase {
            self.ids.remove(&id);
        }
        true
    }
    pub fn ready(&self, key: Token) -> bool {
        matches!(self.jobs.get(&key).map(|j| &j.phase), Some(Phase::Done(_)))
    }
    /// A terminal result, including a negative one, releases its query slot.
    pub fn take(&mut self, key: Token) -> Option<Result<Answer>> {
        if !self.ready(key) {
            return None;
        }
        let Phase::Done(value) = self.jobs.remove(&key)?.phase else {
            unreachable!()
        };
        Some(value)
    }
    pub fn poll_at(&self, now: Instant) -> Option<Instant> {
        self.jobs
            .values()
            .filter_map(|j| match j.phase {
                Phase::Ready => Some(now),
                Phase::Waiting { deadline, .. } => Some(deadline),
                Phase::Done(_) => None,
            })
            .min()
    }
    pub fn advance(&mut self, now: Instant) {
        for job in self.jobs.values_mut() {
            if let Phase::Waiting { id, deadline } = job.phase
                && deadline <= now
            {
                self.ids.remove(&id);
                job.retry(&self.config, Error::Timeout);
            }
        }
    }
    /// Submit one ready question. Supply a fresh random transaction ID
    /// for each send. Returning false retains the work without charging
    /// a retry or starting its timeout. Wait for writable readiness then.
    pub fn dispatch(
        &mut self,
        now: Instant,
        mut id: u16,
        accept: impl FnOnce(Transmission<'_>) -> bool,
    ) -> bool {
        let Some((&token, job)) = self
            .jobs
            .iter_mut()
            .find(|(_, j)| matches!(j.phase, Phase::Ready))
        else {
            return false;
        };
        while self.ids.contains_key(&id) {
            id = id.wrapping_add(1)
        }
        let body = Message::query(id, job.question.clone())
            .encode()
            .expect("one bounded question");
        let server = self.config.servers[job.server];
        if !accept(Transmission {
            token,
            transport: job.transport,
            server,
            body: &body,
        }) {
            return false;
        }
        let timeout = self.config.timeout.saturating_mul(1 << job.round.min(16));
        job.phase = Phase::Waiting {
            id,
            deadline: now + timeout,
        };
        self.ids.insert(id, token);
        true
    }
    /// Report a failed attempt, matching its transaction ID as well as
    /// its logical query to ignore a late completion from another server.
    pub fn failed(&mut self, token: Token, id: u16) -> bool {
        if self.ids.get(&id) != Some(&token) {
            return false;
        }
        self.ids.remove(&id);
        self.jobs
            .get_mut(&token)
            .unwrap()
            .retry(&self.config, Error::Transport);
        true
    }
    /// Receive a complete message without the TCP length prefix. A reply
    /// from a different server, transport or question cannot finish this job.
    pub fn receive(
        &mut self,
        now: Instant,
        from: SocketAddr,
        transport: Transport,
        body: &[u8],
    ) -> bool {
        let Some(bytes) = body.first_chunk::<2>() else {
            return false;
        };
        let id = u16::from_be_bytes(*bytes);
        let Some(&key) = self.ids.get(&id) else {
            return false;
        };
        let job = self.jobs.get_mut(&key).unwrap();
        if job.transport != transport || from != self.config.servers[job.server] {
            return false;
        }
        if !job.question.matches_reply(id, body) {
            return false;
        }
        let flags = u16::from_be_bytes([body[2], body[3]]);
        if flags & wire::TC != 0 {
            self.ids.remove(&id);
            if transport == Transport::Tcp {
                job.retry(&self.config, Error::Transport);
            } else {
                job.phase = Phase::Ready;
                job.transport = Transport::Tcp;
            }
            return true;
        }
        let Ok(msg) = Message::parse(body) else {
            return false;
        };
        self.ids.remove(&id);
        let code = (flags & 15) as u8;
        if !matches!(code, 0 | 3) {
            job.retry(&self.config, Error::Server(code));
        } else {
            self.cache.answer(job, now, &self.config, msg, code == 3);
        }
        true
    }
}
