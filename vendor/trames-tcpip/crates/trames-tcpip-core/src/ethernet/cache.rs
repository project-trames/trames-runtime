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
            // Spread the 30 second base reachable interval across hosts.
            let b = match ip {
                IpAddr::V4(v) => v.to_bits(),
                IpAddr::V6(v) => v.to_bits() as u32,
            };
            let seed = u32::from_be_bytes(self.mac[2..].try_into().unwrap())
                ^ b
                ^ self.now.total_millis() as u32;
            let delay = 15_000 + u64::from(seed.wrapping_mul(2654435761) % 30_001);
            e.confirmed_until = self.now + Duration::from_millis(delay);
        }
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
                self.stats.pending_drops += e.queue.len() as u64;
                self.pending -= e.queue.len();
                continue;
            }
            let next = self.now + Duration::from_secs(1);
            let e = self.cache.get_mut(&ip).unwrap();
            e.probes += 1;
            e.due = Some(next);
            self.deadlines.insert((next, ip));
        }
        self.drain_ready();
    }
}
