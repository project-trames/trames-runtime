// SPDX-License-Identifier: GPL-3.0-or-later
//! Dynamic ARP/NDP entries. Publish a destination, its pending packets and
//! its next probe together. Frame construction and delivery follow commit.
use super::Mac;
use crate::netdev::NeighborEntry;
use alloc::{sync::Arc, vec::Vec};
use core::{
    net::IpAddr,
    sync::atomic::{AtomicBool, Ordering::Relaxed},
    time::Duration,
};
use trames_shared::{collections::CatalogMap, state::Catalog, time::Instant};

const REACHABLE: Duration = Duration::from_secs(30);
const RETRY: Duration = Duration::from_secs(1);
// Linux default gc_thresh1/2/3. These apply to dynamic entries of
// one protocol family, not to permanent RTM_NEWNEIGH entries.
const GC_MIN: usize = 128;
const GC_SOFT: usize = 512;
const GC_HARD: usize = 1024;
const GC_INTERVAL: Duration = Duration::from_secs(5);
const STALE: Duration = Duration::from_secs(60);
const UNRESOLVED_BYTES: usize = trames_kernel_net::DEFAULT_SOCKET_BUFFER as usize;
type Key = (u32, IpAddr);
type Packet = (Vec<u8>, u32);

#[derive(Default, Clone)]
struct Pending {
    packets: CatalogMap<u64, Arc<Packet>>,
    bytes: usize,
}
impl Pending {
    // Charge actual retained packet storage. Linux evicts oldest datagrams
    // on this neighbor alone and keeps the newest even across the threshold.
    fn charge(packet: &Packet) -> usize {
        packet.0.capacity() + core::mem::size_of::<Packet>()
    }
    fn push(&mut self, packet: &Arc<Packet>) {
        let charge = Self::charge(packet);
        while self.bytes.saturating_add(charge) > UNRESOLVED_BYTES {
            let Some((&first, _)) = self.packets.first_key_value() else {
                break;
            };
            let old = self.packets.remove(&first).unwrap();
            self.bytes -= Self::charge(&old);
        }
        let next = self.packets.last_key_value().map_or(0, |(&i, _)| i + 1);
        self.packets.insert(next, packet.clone());
        self.bytes += charge;
    }
    fn into_packets(mut self) -> impl Iterator<Item = Packet> {
        core::iter::from_fn(move || {
            let (&first, _) = self.packets.first_key_value()?;
            Some(Arc::unwrap_or_clone(self.packets.remove(&first).unwrap()))
        })
    }
}

#[derive(Clone)]
struct Neighbor {
    mac: Option<Mac>,
    state: u16,
    updated: Instant,
    retry: Instant,
    probes: u8,
    pending: Pending,
}
impl Neighbor {
    fn entry(&self, (index, address): Key, now: Instant) -> NeighborEntry {
        NeighborEntry {
            index,
            address,
            mac: self.mac,
            state: if self.state == 2 && now.saturating_duration_since(self.updated) >= REACHABLE {
                4
            } else {
                self.state
            },
        }
    }
    fn reachable(&self, now: Instant) -> Option<Mac> {
        self.mac
            .filter(|_| self.state == 2 && now.saturating_duration_since(self.updated) < REACHABLE)
    }
}
#[derive(Default, Clone)]
struct Table {
    entries: CatalogMap<Key, Neighbor>,
    // Only live probes participate in scheduler deadlines.
    probes: CatalogMap<(Instant, Key), ()>,
    stale: CatalogMap<(Instant, Key), ()>,
    last_flush: Option<Instant>,
}
impl Table {
    fn remove(&mut self, key: Key) -> Option<Neighbor> {
        let old = self.entries.remove(&key)?;
        let deadlines = if old.probes == 0 {
            &mut self.stale
        } else {
            &mut self.probes
        };
        deadlines.remove(&(old.retry, key));
        Some(old)
    }
    fn admit(&mut self, key: Key, now: Instant) -> bool {
        if self.entries.contains_key(&key) {
            return true;
        }
        if self.entries.len() >= GC_MIN {
            while let Some((&(at, key), _)) = self.stale.first_key_value() {
                if at > now {
                    break;
                }
                self.remove(key);
            }
        }
        let count = self.entries.len();
        if count < GC_HARD
            && (count < GC_SOFT
                || self
                    .last_flush
                    .is_some_and(|last| now.saturating_duration_since(last) <= GC_INTERVAL))
        {
            return true;
        }
        self.last_flush = Some(now);
        // In-flight probes own their timers and queued bytes. Prefer
        // failed and old idle mappings before declining a new allocation.
        let victims: Vec<_> = self
            .stale
            .iter()
            .filter_map(|(&(_, k), _)| {
                let n = self.entries.get(&k)?;
                (n.state == 32 || now.saturating_duration_since(n.updated) > GC_INTERVAL)
                    .then_some(k)
            })
            .take(count + 1 - GC_SOFT)
            .collect();
        for key in victims {
            self.remove(key);
        }
        self.entries.len() < GC_HARD
    }
    fn insert(&mut self, key: Key, entry: Neighbor) {
        let deadlines = if entry.probes == 0 {
            &mut self.stale
        } else {
            &mut self.probes
        };
        deadlines.insert((entry.retry, key), ());
        self.entries.insert(key, entry);
    }
}
#[derive(Default)]
pub(crate) struct NeighborCache([Family; 2]);
#[derive(Default)]
struct Family {
    probing: AtomicBool,
    table: Catalog<Table>,
}
pub(crate) enum Event {
    Probe(u32, IpAddr),
    Failed(Vec<u8>),
}
impl Family {
    fn edit<R>(&self, f: impl Fn(&mut Table) -> R) -> R {
        self.table
            .edit_and_publish(f, |t| self.probing.store(!t.probes.is_empty(), Relaxed))
    }
    pub fn entries(&self) -> Vec<NeighborEntry> {
        let now = Instant::now();
        self.table
            .inspect(|t| t.entries.iter().map(|(&k, n)| n.entry(k, now)).collect())
    }
    pub fn remove(&self, key: Key) -> Option<NeighborEntry> {
        let now = Instant::now();
        self.edit(|t| t.remove(key)).map(|n| n.entry(key, now))
    }
    pub fn forget(&self, index: u32) {
        self.edit(|t| {
            let keys: Vec<_> = t
                .entries
                .iter()
                .filter_map(|(&k, _)| (k.0 == index).then_some(k))
                .collect();
            for k in keys {
                t.remove(k);
            }
        });
    }
    pub fn learn(&self, index: u32, ip: IpAddr, mac: Mac) -> impl Iterator<Item = Packet> {
        let key = (index, ip);
        let now = Instant::now();
        let pending = if ip.is_unspecified() || ip.is_multicast() || mac == [0; 6] {
            Pending::default()
        } else {
            self.edit(|t| {
                // A group MAC may answer an outstanding IPv4 ARP query.
                if mac[0] & 1 != 0
                    && !(ip.is_ipv4()
                        && t.entries
                            .get(&key)
                            .is_some_and(|e| e.probes != 0 || e.mac == Some(mac)))
                {
                    return Pending::default();
                }
                if !t.admit(key, now) {
                    return Pending::default();
                }
                let previous = t.remove(key);
                t.insert(
                    key,
                    Neighbor {
                        mac: Some(mac),
                        state: 2,
                        updated: now,
                        retry: now + STALE,
                        probes: 0,
                        pending: Pending::default(),
                    },
                );
                previous.map_or_else(Pending::default, |n| n.pending)
            })
        };
        pending.into_packets()
    }
    /// A stale mapping may still transmit while probing. Check again in
    /// the edit so a racing reply can never strand a new queued datagram.
    pub fn resolve(&self, key: Key, packet: Packet, now: Instant) -> (Option<(Mac, Packet)>, bool) {
        if let Some(mac) = self
            .table
            .inspect(|t| t.entries.get(&key).and_then(|e| e.reachable(now)))
        {
            return (Some((mac, packet)), false);
        }
        let packet = Arc::new(packet);
        let (output, probe) = self.edit(|t| {
            if !t.admit(key, now) {
                return (None, false);
            }
            if let Some(e) = t.entries.get_mut(&key) {
                if let Some(mac) = e.reachable(now) {
                    return (Some(mac), false);
                }
                if e.state == 32 && now.saturating_duration_since(e.updated) < RETRY {
                    return (None, false);
                }
                if e.probes != 0 {
                    if e.mac.is_none() {
                        e.pending.push(&packet);
                    }
                    return (e.mac, false);
                }
            }
            let mac = t.remove(key).and_then(|e| e.mac);
            let mut pending = Pending::default();
            if mac.is_none() {
                pending.push(&packet);
            }
            t.insert(
                key,
                Neighbor {
                    mac,
                    state: if mac.is_some() { 16 } else { 1 },
                    updated: now,
                    retry: now + RETRY,
                    probes: 1,
                    pending,
                },
            );
            (mac, true)
        });
        (output.map(|mac| (mac, Arc::unwrap_or_clone(packet))), probe)
    }
    fn deadline(&self) -> Option<Instant> {
        if !self.probing.load(Relaxed) {
            return None;
        }
        self.table
            .inspect(|t| t.probes.first_key_value().map(|(&(at, _), _)| at))
    }
    pub fn due(&self, now: Instant) -> Vec<Event> {
        if self.deadline().is_none_or(|d| d > now) {
            return Vec::new();
        }
        let (mut events, failed) = self.edit(|t| {
            let mut events = Vec::new();
            let mut failed = Vec::new();
            while let Some((&(at, key), _)) = t.probes.first_key_value() {
                if at > now {
                    break;
                }
                let mut e = t.remove(key).unwrap();
                if e.probes >= 3 {
                    failed.push(core::mem::take(&mut e.pending));
                    e.mac = None;
                    e.state = 32;
                    e.updated = now;
                    e.retry = now + STALE;
                    e.probes = 0;
                } else {
                    events.push(Event::Probe(key.0, key.1));
                    e.probes += 1;
                    e.retry = now + RETRY;
                }
                t.insert(key, e);
            }
            (events, failed)
        });
        events.extend(
            failed
                .into_iter()
                .flat_map(Pending::into_packets)
                .map(|(p, _)| Event::Failed(p)),
        );
        events
    }
}

impl NeighborCache {
    pub(crate) fn reachable(&self, key: Key, now: Instant) -> Option<Mac> {
        self.family(key.1)
            .table
            .inspect(|t| t.entries.get(&key).and_then(|e| e.reachable(now)))
    }
    fn family(&self, ip: IpAddr) -> &Family {
        &self.0[usize::from(ip.is_ipv6())]
    }
    pub fn entries(&self) -> impl Iterator<Item = NeighborEntry> + '_ {
        self.0.iter().flat_map(Family::entries)
    }
    pub fn remove(&self, key: Key) -> Option<NeighborEntry> {
        self.family(key.1).remove(key)
    }
    pub fn forget(&self, index: u32) {
        for f in &self.0 {
            f.forget(index);
        }
    }
    pub fn learn(&self, index: u32, ip: IpAddr, mac: Mac) -> impl Iterator<Item = Packet> {
        self.family(ip).learn(index, ip, mac)
    }
    pub fn resolve(&self, key: Key, packet: Packet, now: Instant) -> (Option<(Mac, Packet)>, bool) {
        self.family(key.1).resolve(key, packet, now)
    }
    pub fn delay(&self) -> Option<Duration> {
        self.0
            .iter()
            .filter_map(Family::deadline)
            .min()
            .map(|at| at.saturating_duration_since(Instant::now()))
    }
    pub fn due(&self, now: Instant) -> impl Iterator<Item = Event> + '_ {
        self.0
            .iter()
            .filter(|f| f.probing.load(Relaxed))
            .flat_map(move |f| f.due(now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use core::net::{Ipv4Addr, Ipv6Addr};
    fn ip(n: u32) -> IpAddr {
        Ipv4Addr::from(0xc0000000 + n).into()
    }
    const MAC: Mac = [2, 3, 4, 5, 6, 7];

    #[test]
    fn neighbor_queues_charge_each_destination_and_keep_the_latest_packets_in_order() {
        let cache = NeighborCache::default();
        let now = Instant::now();
        for id in 0..256 {
            let (delivery, probe) = cache.resolve((2, ip(1)), (vec![0; 100], id), now);
            assert!(delivery.is_none());
            assert_eq!(probe, id == 0);
        }
        for id in 0..5 {
            cache.resolve((2, ip(2)), (vec![0; 60000], id), now);
        }
        assert!(cache.learn(2, ip(1), MAC).map(|(_, m)| m).eq(0..256));
        assert!(cache.learn(2, ip(2), MAC).map(|(_, m)| m).eq(2..5));
        assert!(cache.delay().is_none());
        let (delivery, probe) = cache.resolve((2, ip(1)), (vec![77], 3), Instant::now());
        assert_eq!(delivery, Some((MAC, (vec![77], 3))));
        assert!(!probe);
    }
    #[test]
    fn neighbor_pressure_is_per_family_and_reclaims_old_entries_before_new_admission() {
        let cache = NeighborCache::default();
        for i in 1..=GC_HARD {
            assert!(cache.learn(1, ip(i as u32), MAC).next().is_none());
        }
        let now = Instant::now();
        assert_eq!(cache.entries().count(), GC_HARD);
        let key = (1, ip(4000));
        assert!(!cache.resolve(key, (vec![0], 0), now).1);
        assert!(
            cache
                .resolve((1, Ipv6Addr::LOCALHOST.into()), (vec![1], 0), now)
                .1
        );
        assert!(
            cache
                .resolve(key, (vec![2], 0), now + Duration::from_secs(6))
                .1
        );
        assert_eq!(cache.entries().count(), GC_SOFT + 1);
        cache.forget(1);
        assert!(cache.delay().is_none());
        assert_eq!(cache.entries().count(), 0);
    }
    #[test]
    fn neighbor_timers_fire_once_and_retire_queued_bytes() {
        let f = Family::default();
        let now = Instant::now();
        let key = (1, ip(2));
        assert!(f.resolve(key, (vec![1], 1), now).1);
        assert!(!f.resolve(key, (vec![2], 2), now).1);
        for i in 1..=2 {
            let at = now + RETRY * i;
            assert_eq!(f.deadline(), Some(at));
            assert!(matches!(&f.due(at)[..],[Event::Probe(1,target)] if *target==key.1));
            assert!(f.due(at).is_empty());
        }
        let at = now + RETRY * 3;
        assert!(matches!(&f.due(at)[..],[Event::Failed(a),Event::Failed(b)] if a==&[1] && b==&[2]));
        assert!(f.deadline().is_none());
        assert_eq!(f.entries()[0].state, 32);
        assert!(!f.resolve(key, (vec![3], 3), at).1);
        assert!(f.resolve(key, (vec![4], 4), at + RETRY).1);
        assert_eq!(f.remove(key).unwrap().state, 1);
        assert!(f.due(at + RETRY * 2).is_empty());
    }
    #[test]
    fn neighbor_reply_racing_admission_delivers_each_packet_once() {
        let cache = NeighborCache::default();
        for id in 1..65 {
            let key = (1, ip(id));
            let start = std::sync::Barrier::new(2);
            let (immediate, queued) = std::thread::scope(|scope| {
                let job = scope.spawn(|| {
                    start.wait();
                    cache.learn(key.0, key.1, MAC).collect::<Vec<_>>()
                });
                start.wait();
                let (direct, _) = cache.resolve(key, (vec![id as u8], id), Instant::now());
                (direct, job.join().unwrap())
            });
            let mut packets = immediate.map(|(_, p)| p).into_iter().chain(queued);
            assert_eq!(packets.next(), Some((vec![id as u8], id)));
            assert!(packets.next().is_none());
            assert!(cache.delay().is_none());
        }
    }
}
