// SPDX-License-Identifier: GPL-3.0-or-later
//! Stable flow slots with constant-time tuple lookup and slot reclamation.
use crate::{collections::HashMap, hash::DefaultHasher};
use alloc::vec::Vec;
use core::net::SocketAddr;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Tuple {
    pub source: SocketAddr,
    pub destination: SocketAddr,
}

impl Tuple {
    /// Select a binding from an ordered range in one address family.
    pub fn nat_address(
        &self,
        low: core::net::IpAddr,
        high: core::net::IpAddr,
    ) -> core::net::IpAddr {
        use core::{hash::Hash, hash::Hasher, net::IpAddr, net::Ipv4Addr, net::Ipv6Addr};

        if low == high {
            return low;
        }
        // Choose on first binding only. Subsequent packets use the stored tuple.
        let mut hasher = DefaultHasher::new();
        self.source.hash(&mut hasher);
        let upper = hasher.finish();
        self.destination.hash(&mut hasher);
        let sample = (u128::from(upper) << 64) | u128::from(hasher.finish());
        match (low, high) {
            (IpAddr::V4(a), IpAddr::V4(b)) => {
                let start = u32::from(a);
                let span = u128::from(u32::from(b) - start) + 1;
                Ipv4Addr::from(start + (sample % span) as u32).into()
            }
            (IpAddr::V6(a), IpAddr::V6(b)) => {
                let start = u128::from(a);
                let span = (u128::from(b) - start).checked_add(1);
                Ipv6Addr::from(start + span.map_or(sample, |n| sample % n)).into()
            }
            _ => unreachable!("NAT range endpoints share the rule family"),
        }
    }
}

/// Hash the protocol followed by the IPv6 addresses and transport ports.
pub fn ipv6_label(protocol: u8, endpoints: &[u8]) -> u32 {
    use core::hash::{Hash, Hasher};
    let mut hash = DefaultHasher::new();
    protocol.hash(&mut hash);
    endpoints.hash(&mut hash);
    (hash.finish() as u32 & 0x7ffff) | 0x80000
}

struct Entry<T> {
    key: (u64, Tuple),
    value: T,
}
pub struct Flows<T> {
    slots: Vec<Option<Entry<T>>>,
    free: Vec<usize>,
    index: HashMap<(u64, Tuple), usize>,
}
impl<T> Default for Flows<T> {
    fn default() -> Self {
        Self {
            slots: Vec::new(),
            free: Vec::new(),
            index: HashMap::default(),
        }
    }
}
impl<T> Flows<T> {
    /// Reserve both lookup and lifetime bookkeeping before accepting a
    /// transport. Returning a slot must never need another allocation.
    pub fn try_reserve_one(&mut self) -> bool {
        self.index.try_reserve(1).is_ok()
            && (!self.free.is_empty()
                || (self.slots.try_reserve(1).is_ok()
                    && self.free.try_reserve(self.slots.len() + 1).is_ok()))
    }
    pub fn insert(&mut self, node: u64, tuple: Tuple, value: T) -> usize {
        let key = (node, tuple);
        debug_assert!(!self.index.contains_key(&key));
        let slot = self.free.pop().unwrap_or_else(|| {
            self.slots.push(None);
            self.slots.len() - 1
        });
        self.slots[slot] = Some(Entry { key, value });
        self.index.insert(key, slot);
        slot
    }
    pub fn find(&self, node: u64, tuple: Tuple) -> Option<usize> {
        self.index.get(&(node, tuple)).copied()
    }
    pub fn len(&self) -> usize {
        self.index.len()
    }
    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }
    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.slots
            .iter()
            .filter_map(|e| e.as_ref().map(|e| &e.value))
    }
    pub fn entries_mut(&mut self) -> impl Iterator<Item = (usize, &mut T)> {
        self.slots
            .iter_mut()
            .enumerate()
            .filter_map(|(i, e)| e.as_mut().map(|e| (i, &mut e.value)))
    }
    pub fn remove(&mut self, slot: usize) -> T {
        let entry = self.slots[slot].take().unwrap();
        self.index.remove(&entry.key);
        self.free.push(slot);
        entry.value
    }
    pub fn retain_mut(&mut self, mut keep: impl FnMut(&mut T) -> bool) {
        for (i, entry) in self.slots.iter_mut().enumerate() {
            if entry.as_mut().is_some_and(|e| !keep(&mut e.value)) {
                let entry = entry.take().unwrap();
                self.index.remove(&entry.key);
                self.free.push(i);
            }
        }
    }
}
impl<T> core::ops::Index<usize> for Flows<T> {
    type Output = T;
    fn index(&self, i: usize) -> &T {
        &self.slots[i].as_ref().unwrap().value
    }
}
impl<T> core::ops::IndexMut<usize> for Flows<T> {
    fn index_mut(&mut self, i: usize) -> &mut T {
        &mut self.slots[i].as_mut().unwrap().value
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // Independent oracle from the original Hosted call sites. Keep the
    // incremental finish between source and destination in the NAT sample.
    #[test]
    fn packet_hashes_preserve_hosted_bindings_and_labels() {
        use crate::hash::HostHash;
        use core::{
            hash::{Hash, Hasher},
            net::{Ipv4Addr, Ipv6Addr},
        };
        for port in [0, 1, 53, 443, u16::MAX] {
            for tuple in [
                Tuple {
                    source: SocketAddr::from(([10, 0, 0, 2], port)),
                    destination: SocketAddr::from(([192, 0, 2, 1], 80)),
                },
                Tuple {
                    source: SocketAddr::from((Ipv6Addr::LOCALHOST, port)),
                    destination: SocketAddr::from((Ipv6Addr::from(u128::MAX), 80)),
                },
            ] {
                let mut h = HostHash::new();
                tuple.source.hash(&mut h);
                let hi = h.finish();
                tuple.destination.hash(&mut h);
                let sample = (u128::from(hi) << 64) | u128::from(h.finish());
                let v4 = |n: u32| core::net::IpAddr::from(Ipv4Addr::from(n));
                let v6 = |n: u128| core::net::IpAddr::from(Ipv6Addr::from(n));
                assert_eq!(tuple.nat_address(v4(0), v4(u32::MAX)), v4(sample as u32));
                assert_eq!(
                    tuple.nat_address(v4(100), v4(112)),
                    v4(100 + (sample % 13) as u32)
                );
                assert_eq!(tuple.nat_address(v6(0), v6(u128::MAX)), v6(sample));
                assert_eq!(tuple.nat_address(v6(99), v6(99)), v6(99));
            }
            let mut endpoints = [0x5a; 36];
            endpoints[32..34].copy_from_slice(&port.to_be_bytes());
            for protocol in [6u8, 17] {
                let mut h = HostHash::new();
                protocol.hash(&mut h);
                endpoints[..].hash(&mut h);
                assert_eq!(
                    ipv6_label(protocol, &endpoints),
                    (h.finish() as u32 & 0x7ffff) | 0x80000
                );
            }
        }
    }

    #[test]
    fn reclaiming_slots_keeps_other_handles_and_tuple_indexes_stable() {
        #[cfg(not(feature = "hosted"))]
        assert!(crate::hash::initialize([93; 16]));
        let mut table = Flows::default();
        let tuple = |port| Tuple {
            source: SocketAddr::from(([10, 0, 0, 2], port)),
            destination: SocketAddr::from(([198, 18, 0, 1], 80)),
        };
        for i in 0..4096 {
            assert_eq!(table.insert(2, tuple(i), i), usize::from(i));
        }
        for i in (0..4096).step_by(2) {
            assert_eq!(table.remove(i), i as u16);
        }
        for i in (1..4096).step_by(2) {
            assert_eq!(table.find(2, tuple(i)), Some(usize::from(i)));
        }
        for i in (0..4096).step_by(2) {
            table.insert(3, tuple(i), i);
        }
        assert_eq!(table.slots.len(), 4096);
        assert_eq!(table.len(), 4096);
        for i in 0..4096 {
            assert_eq!(
                table[table
                    .find(if i % 2 == 0 { 3 } else { 2 }, tuple(i))
                    .unwrap()],
                i
            );
        }
        table.retain_mut(|i| *i % 2 == 0);
        assert_eq!(table.len(), 2048);
        assert!(table.find(2, tuple(1)).is_none());
    }
}
