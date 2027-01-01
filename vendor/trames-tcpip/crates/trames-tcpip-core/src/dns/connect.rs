//! Happy Eyeballs using one interface's TCP sockets. Preserve server order
//! within each address family and incorporate later answers into the race.
use super::*;
use crate::{
    iface::{Interface, SocketHandle, SocketSet},
    socket::tcp,
};

#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// How long an A answer waits for an outstanding AAAA answer.
    pub resolution_delay: Duration,
    /// Spacing when an earlier connection is still outstanding.
    pub attempt_delay: Duration,
    /// Limit a silent TCP handshake so later addresses get a turn even
    /// when all parallel slots are occupied. Driven by the interface timer.
    pub attempt_timeout: Duration,
    /// Overall deadline including DNS.
    pub timeout: Duration,
    pub parallel: usize,
}
impl Default for Timing {
    fn default() -> Self {
        Self {
            resolution_delay: Duration::from_millis(50),
            attempt_delay: Duration::from_millis(250),
            attempt_timeout: Duration::from_secs(5),
            timeout: Duration::from_secs(30),
            parallel: 2,
        }
    }
}
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum ConnectError {
    Dns(Error),
    Unreachable,
    Timeout,
    NoSocket,
}

/// Start AAAA and A together. `poll` transfers exactly one established
/// socket to the caller. Call `cancel` if abandoning the race before then.
pub struct Connect {
    network: u64,
    blocked: bool,
    pending: [Option<Token>; 2],
    endpoints: [VecDeque<SocketAddr>; 2],
    next: usize,
    port: u16,
    active: Vec<SocketHandle>,
    timing: Timing,
    pub(crate) buffers: [tcp::BufferBudget; 2],
    deadline: Instant,
    wait_v6: Option<Instant>,
    started: Option<Instant>,
    error: Option<Error>,
    done: bool,
}
impl Connect {
    pub fn start(
        resolver: &mut Resolver,
        now: Instant,
        name: Name,
        port: u16,
        timing: Timing,
    ) -> Result<Self> {
        if port == 0
            || timing.parallel == 0
            || timing.timeout.is_zero()
            || timing.attempt_timeout.is_zero()
        {
            return Err(Error::Configuration);
        }
        let v6 = resolver.lookup(now, name.clone(), rr::AAAA)?;
        let v4 = resolver.lookup(now, name, rr::A).inspect_err(|_| {
            resolver.cancel(v6);
        })?;
        Ok(Self {
            network: resolver.network,
            blocked: false,
            pending: [Some(v6), Some(v4)],
            endpoints: Default::default(),
            next: 0,
            port,
            active: Vec::new(),
            timing,
            buffers: [tcp::BufferBudget::fixed(65536); 2],
            deadline: now + timing.timeout,
            wait_v6: None,
            started: None,
            error: None,
            done: false,
        })
    }
    fn collect(&mut self, now: Instant, resolver: &mut Resolver) {
        for i in 0..2 {
            let Some(key) = self.pending[i] else { continue };
            let Some(result) = resolver.take(key) else {
                continue;
            };
            self.pending[i] = None;
            match result {
                Ok(answer) => {
                    for ip in answer.addresses() {
                        let addr = SocketAddr::new(ip, self.port);
                        if crate::wire::multicast::valid_source(ip)
                            && !self.endpoints[i].contains(&addr)
                        {
                            self.endpoints[i].push_back(addr)
                        }
                    }
                }
                Err(err) => self.error = Some(err),
            }
        }
        if self.pending[0].is_none() {
            self.wait_v6 = None;
        } else if !self.endpoints[1].is_empty() && self.started.is_none() {
            self.wait_v6
                .get_or_insert(now + self.timing.resolution_delay);
        }
    }
    fn attempt_at(&self, now: Instant) -> Option<Instant> {
        if self.active.len() >= self.timing.parallel
            || self.endpoints.iter().all(VecDeque::is_empty)
        {
            return None;
        }
        let min = Duration::from_millis(10);
        let spacing = if self.active.is_empty() {
            min
        } else {
            self.timing.attempt_delay.max(min)
        };
        Some(
            self.started
                .map_or_else(|| self.wait_v6.unwrap_or(now), |at| at + spacing),
        )
    }
    /// Also poll on DNS completion and TCP readiness. The DNS transport
    /// and interface retain their own deadlines.
    pub fn poll_at(&self, now: Instant, resolver: &Resolver) -> Option<Instant> {
        if self.done {
            return None;
        }
        if self.network != resolver.network
            || self.pending.iter().flatten().any(|&k| resolver.ready(k))
        {
            return Some(now);
        }
        if self.blocked {
            return Some(self.deadline);
        }
        Some(
            self.attempt_at(now)
                .map_or(self.deadline, |t| t.min(self.deadline)),
        )
    }
    pub fn cancel(&mut self, resolver: &mut Resolver, set: &mut SocketSet<'_>) {
        for slot in &mut self.pending {
            if let Some(key) = slot.take() {
                resolver.cancel(key);
            }
        }
        for h in self.active.drain(..) {
            if set.try_get::<tcp::Socket>(h).is_some() {
                set.remove(h);
            }
        }
        self.done = true;
    }
    /// Try one connection when due. Supply a fresh random port offset for
    /// each attempt. The winning socket remains in `set` with its data intact.
    pub fn poll(
        &mut self,
        now: Instant,
        resolver: &mut Resolver,
        iface: &mut Interface,
        set: &mut SocketSet<'_>,
        seed: u16,
    ) -> Option<core::result::Result<SocketHandle, ConnectError>> {
        if self.done {
            return None;
        }
        if self.network != resolver.network {
            self.cancel(resolver, set);
            return Some(Err(ConnectError::Dns(Error::NetworkChanged)));
        }
        self.blocked = false;
        let mut winner = None;
        self.active.retain(|&h| {
            let Some(s) = set.try_get::<tcp::Socket>(h) else {
                return false;
            };
            if s.may_send() && winner.is_none() {
                winner = Some(h);
                return false;
            }
            if !s.is_active() {
                set.remove(h);
                return false;
            }
            true
        });
        if let Some(h) = winner {
            self.cancel(resolver, set);
            return Some(Ok(h));
        }
        if now >= self.deadline {
            self.cancel(resolver, set);
            return Some(Err(ConnectError::Timeout));
        }
        self.collect(now, resolver);
        if self.attempt_at(now).is_some_and(|at| at <= now) {
            if !set.has_room() {
                if !self.active.is_empty() {
                    self.blocked = true;
                    return None;
                }
                self.cancel(resolver, set);
                return Some(Err(ConnectError::NoSocket));
            }
            let family = if self.endpoints[self.next].is_empty() {
                1 - self.next
            } else {
                self.next
            };
            let dest = self.endpoints[family].pop_front().unwrap();
            self.next = 1 - family;
            self.started = Some(now);
            let mut s = tcp::Socket::with_buffer_budgets(self.buffers[0], self.buffers[1]);
            s.set_handshake_timeout(self.timing.attempt_timeout);
            if let Some(p) = set.ephemeral_port(true, seed)
                && s.connect(iface.context(), dest, p).is_ok()
            {
                self.active.push(set.add(s))
            }
        }
        if self.pending == [None, None]
            && self.endpoints.iter().all(VecDeque::is_empty)
            && self.active.is_empty()
        {
            self.done = true;
            let err = if self.started.is_none() {
                ConnectError::Dns(self.error.unwrap_or(Error::NoData))
            } else {
                ConnectError::Unreachable
            };
            return Some(Err(err));
        }
        None
    }
}
