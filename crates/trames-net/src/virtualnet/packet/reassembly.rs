// SPDX-License-Identifier: GPL-3.0-or-later
//! IP fragment ownership shared by the packet device and bridge hooks.
//! Retain only received spans. No allocation is proportional to an offset
//! supplied by the wire. Materialize the datagram after exclusive removal.
use super::{header, Arc, Duration, Instant, IpAddr, Vec};
use trames_shared::collections::CatalogMap;

const HIGH_THRESH: usize = 4 * 1024 * 1024;
type Key = (IpAddr, IpAddr, u32, u8, u32);

pub(crate) struct Fragment<'a> {
    key: Key,
    mark: u32,
    offset: usize,
    more: bool,
    header: &'a [u8],
    data: &'a [u8],
}
impl<'a> Fragment<'a> {
    pub(crate) fn parse(
        p: &'a [u8],
        ingress: u32,
        mark: u32,
    ) -> core::result::Result<Option<Self>, ()> {
        let Some(h) = header(p) else {
            return Err(());
        };
        let version = p[0] >> 4;
        let descriptor = if version == 6 && p[6] == 44 {
            if p.len() < 48 || p[41] != 0 {
                return Err(());
            }
            let bits = u16::from_be_bytes([p[42], p[43]]);
            if bits & 6 != 0 {
                return Err(());
            }
            Some((
                u32::from_be_bytes(p[44..48].try_into().unwrap()),
                p[40],
                (bits & 0xfff8) as usize,
                bits & 1 != 0,
                40,
                48,
            ))
        } else if version == 4 {
            let bits = u16::from_be_bytes([p[6], p[7]]);
            if bits & 0x3fff == 0 {
                None
            } else {
                if bits & 0xc000 != 0 {
                    return Err(());
                }
                Some((
                    u16::from_be_bytes([p[4], p[5]]) as u32,
                    p[9],
                    ((bits & 0x1fff) as usize) * 8,
                    bits & 0x2000 != 0,
                    h.offset,
                    h.offset,
                ))
            }
        } else {
            None
        };
        let Some((id, proto, offset, more, header_len, data_offset)) = descriptor else {
            return Ok(None);
        };
        let key = (
            h.tuple.source.ip(),
            h.tuple.destination.ip(),
            id,
            proto,
            ingress,
        );
        let n = p.len() - data_offset;
        let maximum = if version == 4 {
            65535 - header_len
        } else {
            65535
        };
        if n == 0 || more && !n.is_multiple_of(8) || offset + n > maximum {
            return Err(());
        }

        Ok(Some(Self {
            key,
            mark,
            offset,
            more,
            header: &p[..header_len],
            data: &p[data_offset..],
        }))
    }
}
#[derive(Clone)]
pub(crate) struct Fragments {
    header: Arc<[u8]>,
    mark: u32,
    protocol: u8,
    spans: CatalogMap<usize, Arc<[u8]>>,
    end: Option<usize>,
    received: usize,
    poisoned: bool,
    expires: Instant,
    updated: Instant,
}
impl Fragments {
    fn bytes(&self) -> usize {
        core::mem::size_of::<Self>()
            + self.header.len()
            + self.received
            + self.spans.len() * core::mem::size_of::<(usize, Arc<[u8]>)>()
    }
    fn accept(&mut self, f: &Fragment<'_>, now: Instant) -> bool {
        if self.poisoned {
            return false;
        }
        let extent = f.offset + f.data.len();
        // Spans are disjoint. Only the last start before this end can
        // intersect the new span. A late final fragment must cover all
        // bytes already retained, including any spans to its right.
        let overlap = self
            .spans
            .range(..extent)
            .next_back()
            .is_some_and(|(&offset, data)| offset + data.len() > f.offset);
        if self.header.len() != f.header.len()
            || overlap
            || self
                .end
                .is_some_and(|end| extent > end || !f.more && end != extent)
            || !f.more
                && self
                    .spans
                    .last_key_value()
                    .is_some_and(|(&off, bytes)| off + bytes.len() > extent)
        {
            self.poisoned = true;
            return false;
        }
        if !f.more {
            self.end = Some(extent);
        }
        if f.offset == 0 && self.received != 0 {
            self.mark = f.mark;
            self.header = f.header.into();
        }
        self.spans.insert(f.offset, f.data.into());
        self.received += f.data.len();
        self.updated = now;
        true
    }
    pub(crate) fn finish(self) -> (Vec<u8>, u32) {
        let mut p = Vec::with_capacity(self.header.len() + self.received);
        p.extend_from_slice(&self.header);
        if p[0] >> 4 == 4 {
            let len = (p.len() + self.received) as u16;
            p[2..4].copy_from_slice(&len.to_be_bytes());
            p[6..8].fill(0);
            trames_tcpip_core::wire::ip::fill_v4_checksum(&mut p).expect("IPv4 header");
        } else {
            p[6] = self.protocol;
            p[4..6].copy_from_slice(&(self.received as u16).to_be_bytes());
        }
        for data in self.spans.values() {
            p.extend_from_slice(data);
        }
        (p, self.mark)
    }
}

#[derive(Clone, Default)]
struct Family {
    flows: CatalogMap<Key, Fragments>,
    expires: CatalogMap<(Instant, Key), ()>,
    oldest: CatalogMap<(Instant, Key), ()>,
    bytes: usize,
}
impl Family {
    fn remove(&mut self, key: Key) -> Option<Fragments> {
        let flow = self.flows.remove(&key)?;
        self.expires.remove(&(flow.expires, key));
        self.oldest.remove(&(flow.updated, key));
        self.bytes -= flow.bytes();
        Some(flow)
    }
    fn expire(&mut self, now: Instant) {
        while let Some((&(deadline, key), _)) = self.expires.first_key_value() {
            if deadline > now {
                break;
            }
            self.remove(key);
        }
    }
    fn push(
        &mut self,
        f: &Fragment<'_>,
        now: Instant,
        timeout: Duration,
    ) -> core::result::Result<Option<Fragments>, ()> {
        let key = f.key;
        self.expire(now);
        // IPv6 atomic fragments are complete in their own right. They
        // neither displace nor poison an incomplete set with the same ID.
        let atomic = f.offset == 0 && !f.more;
        let existing = if atomic {
            None
        } else {
            self.flows.get_mut(&key)
        };
        if let Some(flow) = existing {
            let previous = flow.bytes();
            let updated = flow.updated;
            if !flow.accept(f, now) {
                return Err(());
            }
            // Keep the original expiry. Fragments in one ingress batch
            // also share the same last-use timestamp.
            self.bytes += flow.bytes() - previous;
            if updated != now {
                self.oldest.remove(&(updated, key));
                self.oldest.insert((now, key), ());
            }
            if flow.end == Some(flow.received) {
                return Ok(self.remove(key));
            }
        } else {
            let mut flow = Fragments {
                header: f.header.into(),
                mark: f.mark,
                protocol: key.3,
                spans: Default::default(),
                end: None,
                received: 0,
                poisoned: false,
                expires: now + timeout,
                updated: now,
            };
            let accepted = flow.accept(f, now);
            debug_assert!(accepted);
            if atomic {
                return Ok(Some(flow));
            }
            self.bytes += flow.bytes();
            self.expires.insert((flow.expires, key), ());
            self.oldest.insert((now, key), ());
            self.flows.insert(key, flow);
        }
        while self.bytes > HIGH_THRESH {
            // Ties within a batch must not evict the span just admitted.
            let Some(&(_, victim)) = self.oldest.keys().find(|(_, k)| *k != key) else {
                self.remove(key);
                return Err(());
            };
            self.remove(victim);
        }
        Ok(None)
    }
}

#[derive(Default, Clone)]
pub(crate) struct Reassembly([Family; 2]);
impl Reassembly {
    pub(crate) fn push(
        &mut self,
        f: &Fragment<'_>,
        now: Instant,
        v6_timeout: u64,
    ) -> core::result::Result<Option<Fragments>, ()> {
        let v6 = f.key.0.is_ipv6();
        self.0[usize::from(v6)].push(
            f,
            now,
            Duration::from_secs(if v6 { v6_timeout } else { 30 }),
        )
    }
    pub(crate) fn forget(&mut self, input: u32) {
        for family in &mut self.0 {
            let keys: Vec<_> = family
                .flows
                .iter()
                .filter_map(|(&key, _)| (key.4 == input).then_some(key))
                .collect();
            for key in keys {
                family.remove(key);
            }
        }
    }
    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.0.iter().map(|t| t.flows.len()).sum()
    }
    #[cfg(test)]
    pub(super) fn poisoned(&self) -> bool {
        self.0
            .iter()
            .any(|t| t.flows.iter().any(|(_, f)| f.poisoned))
    }
    #[cfg(test)]
    pub(super) fn assert_accounting(&self) {
        for f in &self.0 {
            assert_eq!(f.flows.len(), f.expires.len());
            assert_eq!(f.flows.len(), f.oldest.len());
            assert_eq!(
                f.bytes,
                f.flows.values().map(Fragments::bytes).sum::<usize>()
            );
            assert!(f.bytes <= HIGH_THRESH);
            for (key, entry) in &f.flows {
                assert!(f.expires.contains_key(&(entry.expires, *key)));
                assert!(f.oldest.contains_key(&(entry.updated, *key)));
            }
        }
    }
    #[cfg(test)]
    pub(super) fn within_budget(&self) -> bool {
        self.0.iter().all(|t| t.bytes <= HIGH_THRESH)
    }
    pub(crate) fn active(&self) -> bool {
        self.0.iter().any(|f| !f.flows.is_empty())
    }
    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.0
            .iter()
            .filter_map(|f| f.expires.first_key_value().map(|(&(at, _), _)| at))
            .min()
    }
    pub(crate) fn expire(&mut self, now: Instant) {
        for t in &mut self.0 {
            t.expire(now);
        }
    }
}
