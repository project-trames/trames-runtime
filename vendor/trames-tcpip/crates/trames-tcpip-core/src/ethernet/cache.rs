//! Active neighbor resolution and unreachability detection. Cache aging is
//! lazy. Only incomplete resolutions and probes have scheduled deadlines.
use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NeighborState {
    Incomplete,
    Reachable,
    Stale,
    Delay,
    Probe,
}
use NeighborState::*;

pub(super) struct Entry {
    mac: Option<Mac>,
    used: Instant,
    confirmed_until: Instant,
    probes: u8,
    due: Option<Instant>,
    queue: VecDeque<Vec<u8>>,
}
impl Entry {
    #[cfg(feature = "autoconf")]
    pub(super) fn queued(&self) -> usize {
        self.queue.len()
    }
    fn state(&self, now: Instant) -> NeighborState {
        if self.mac.is_none() {
            Incomplete
        } else if self.due.is_some() {
            if self.probes == 0 { Delay } else { Probe }
        } else if self.confirmed_until > now {
            Reachable
        } else {
            Stale
        }
    }
}

impl Port {
    #[cfg(feature = "autoconf")]
    pub(super) fn revalidate_neighbors(&mut self) {
        // Recheck only queued packets. Do not lose reachability knowledge
        // just because a different address or gateway was withdrawn.
        let mut cache = core::mem::take(&mut self.cache);
        cache.retain(|&ip, entry| {
            if !ip.is_ipv6() {
                return true;
            }
            let mut queue = core::mem::take(&mut entry.queue);
            while let Some(bytes) = queue.pop_front() {
                if let Ok(packet) = IpPacket::parse(&bytes)
                    && self.local(packet.header.source)
                    && bytes.len() <= self.link.mtu
                    && let Some(next) =
                        self.next_hop_from(packet.header.source, packet.header.destination)
                {
                    if next == ip {
                        entry.queue.push_back(bytes);
                    } else {
                        self.link
                            .retry
                            .push_back((Ipv6Addr::UNSPECIFIED.into(), bytes));
                    }
                } else {
                    self.pending -= 1;
                    self.stats.pending_drops += 1;
                }
            }
            if entry.queue.is_empty() && entry.mac.is_none() {
                if let Some(at) = entry.due {
                    self.deadlines.remove(&(at, ip));
                }
                return false;
            }
            true
        });
        self.cache = cache;
        self.ready
            .retain(|ip| self.cache.get(ip).is_some_and(|e| !e.queue.is_empty()));
    }
    pub fn neighbor(&self, ip: IpAddr) -> Option<(NeighborState, Option<Mac>)> {
        self.cache.get(&ip).map(|e| (e.state(self.now), e.mac))
    }
    /// Confirm forward progress, e.g. after a transport-level ACK.
    pub fn confirm(&mut self, ip: IpAddr) {
        if let Some(e) = self.cache.get_mut(&ip)
            && e.mac.is_some()
        {
            if let Some(at) = e.due.take() {
                self.deadlines.remove(&(at, ip));
            }
            e.used = self.now;
            e.probes = 0;
            // Spread the base reachable interval across hosts.
            let b = match ip {
                IpAddr::V4(v) => v.to_bits(),
                IpAddr::V6(v) => v.to_bits() as u32,
            };
            let seed = u32::from_be_bytes(self.mac[2..].try_into().unwrap())
                ^ b
                ^ self.now.total_millis() as u32;
            #[cfg(feature = "autoconf")]
            let base = if let IpAddr::V6(router) = ip {
                self.link.recover(router);
                self.link.reachable_ms
            } else {
                30_000
            };
            #[cfg(not(feature = "autoconf"))]
            let base = 30_000;
            let delay = u64::from((base / 2 + seed.wrapping_mul(2654435761) % (base + 1)).max(1));
            e.confirmed_until = self.now + Duration::from_millis(delay);
        }
    }
    #[cfg(feature = "autoconf")]
    pub(super) fn probe_router(&mut self, router: Ipv6Addr) {
        let ip = IpAddr::V6(router);
        if self.cache.get(&ip).is_some_and(|e| e.due.is_some()) || !self.reserve(ip) {
            return;
        }
        let _ = self.solicit(ip, self.cache[&ip].mac);
    }
    fn reserve(&mut self, ip: IpAddr) -> bool {
        if self.cache.contains_key(&ip) {
            return true;
        }
        if self.cache.len() >= self.limit {
            // Keep active resolutions. Evict the oldest idle stale entry first.
            let Some((&old, _)) = self
                .cache
                .iter()
                .filter(|(_, e)| e.queue.is_empty() && e.due.is_none())
                .min_by_key(|(_, e)| (e.confirmed_until > self.now, e.used))
            else {
                return false;
            };
            self.cache.remove(&old);
        }
        self.cache.insert(
            ip,
            Entry {
                mac: None,
                used: self.now,
                confirmed_until: Instant::ZERO,
                probes: 0,
                due: None,
                queue: VecDeque::new(),
            },
        );
        true
    }

    pub(super) fn learn(&mut self, ip: IpAddr, mac: Mac, confirmed: bool, replace: bool) {
        if !unicast(mac)
            || mac == self.mac
            || ip.is_unspecified()
            || ip.is_multicast()
            || ip.is_loopback()
            || ip == IpAddr::V4(Ipv4Addr::BROADCAST)
            || self.local(ip)
            || !self.reserve(ip)
        {
            return;
        }
        let e = self.cache.get_mut(&ip).unwrap();
        if !replace && e.mac.is_some_and(|old| old != mac) {
            e.confirmed_until = Instant::ZERO;
            return;
        }
        if e.mac == Some(mac) && !confirmed {
            return;
        }
        if let Some(at) = e.due.take() {
            self.deadlines.remove(&(at, ip));
        }
        if e.mac.is_none() && !e.queue.is_empty() {
            self.ready.push_back(ip);
        }
        e.mac = Some(mac);
        e.used = self.now;
        e.probes = 0;
        e.confirmed_until = Instant::ZERO;
        if confirmed {
            self.confirm(ip);
        }
        self.drain_ready();
    }
    fn drain_ready(&mut self) {
        while self.tx.len() < self.limit
            && let Some(&ip) = self.ready.front()
        {
            let e = self.cache.get_mut(&ip).unwrap();
            let mac = e.mac.unwrap();
            let bytes = e.queue.pop_front().unwrap();
            if e.queue.is_empty() {
                self.ready.pop_front();
            }
            self.pending -= 1;
            self.data(mac, bytes);
        }
    }
    pub(super) fn forward(&mut self, ip: IpAddr, bytes: Vec<u8>) {
        if !self.reserve(ip) {
            self.stats.pending_drops += 1;
            return;
        }
        let e = self.cache.get_mut(&ip).unwrap();
        e.used = self.now;
        if let Some(mac) = e.mac {
            if e.state(self.now) == Stale {
                let at = self.now + Duration::from_secs(5);
                e.due = Some(at);
                self.deadlines.insert((at, ip));
            }
            self.data(mac, bytes);
            return;
        }
        // Waiting for one neighbor must not block ingress or other flows.
        // Under pressure retain the newest packet for this neighbor.
        if self.pending == self.limit {
            self.stats.pending_drops += 1;
            if e.queue.pop_front().is_none() {
                if e.due.is_none() {
                    self.cache.remove(&ip);
                }
                return;
            }
            self.pending -= 1;
        }
        e.queue.push_back(bytes);
        self.pending += 1;
        if e.due.is_none() {
            self.deadlines.insert((self.now, ip));
            e.due = Some(self.now);
            self.service();
        }
    }
    pub(super) fn service(&mut self) {
        while self.tx.len() < self.limit
            && let Some(&(at, ip)) = self.deadlines.first()
        {
            if at > self.now {
                break;
            }
            self.deadlines.pop_first();
            let entry = &self.cache[&ip];
            let mac = entry.mac;
            if entry.probes >= 3 || !self.solicit(ip, mac) {
                let e = self.cache.remove(&ip).unwrap();
                self.stats.resolution_failures += 1;
                #[cfg(feature = "autoconf")]
                if let IpAddr::V6(router) = ip
                    && self.link.fail(router, self.now)
                {
                    self.link
                        .retry
                        .extend(e.queue.into_iter().map(|packet| (ip, packet)));
                    continue;
                }
                self.stats.pending_drops += e.queue.len() as u64;
                self.pending -= e.queue.len();
                continue;
            }
            let interval = Duration::from_secs(1);
            #[cfg(feature = "autoconf")]
            let interval = if ip.is_ipv6() {
                self.link.retransmit
            } else {
                interval
            };
            let next = self.now + interval;
            let e = self.cache.get_mut(&ip).unwrap();
            e.probes += 1;
            e.due = Some(next);
            self.deadlines.insert((next, ip));
        }
        self.drain_ready();
    }
}
