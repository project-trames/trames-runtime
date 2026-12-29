//! Per-interface IP fragmentation. The transmit side retains a single
//! unsent suffix; reassembly stores only bytes that have actually arrived.
use crate::{
    device::PacketMeta,
    time::{Duration, Instant},
    wire::ip::{IpPacket, complete_first_fragment, fill_v4_checksum},
};
use alloc::{collections::BTreeMap, vec::Vec};
use core::net::IpAddr;

pub(crate) struct Transmit {
    packet: Vec<u8>,
    pos: usize,
    id: u32,
    prefix: usize,
    next_header: usize,
    chunk: usize,
    meta: PacketMeta,
    #[cfg(feature = "routing")]
    forwarded: Option<Forwarded>,
}
#[cfg(feature = "routing")]
struct Forwarded {
    offset: usize,
    more: bool,
    copied: Vec<u8>,
}
impl Transmit {
    pub fn new(packet: Vec<u8>, meta: PacketMeta, mtu: usize, id: u32) -> Option<Self> {
        let h = IpPacket::parse(&packet).ok()?;
        let v6 = h.header.source.is_ipv6();
        if h.fragment.is_some() || h.header.dont_fragment {
            return None;
        }
        let (prefix, next_header) = if v6 {
            let layout = h.fragment_layout().ok()?;
            (layout.prefix_len, layout.next_header)
        } else {
            (h.prefix.len(), 9)
        };
        let chunk = mtu.checked_sub(prefix + if v6 { 8 } else { 0 })? & !7;
        if chunk == 0
            || v6
                && !complete_first_fragment(
                    packet[next_header],
                    &packet[prefix..packet.len().min(prefix + chunk)],
                )
        {
            return None;
        }
        Some(Self {
            packet,
            meta,
            pos: 0,
            id,
            prefix,
            next_header,
            chunk,
            #[cfg(feature = "routing")]
            forwarded: None,
        })
    }
    /// Preserve the original ID, fragment offset and MF when splitting a
    /// transit datagram. Only copy options with the copy bit on later parts.
    #[cfg(feature = "routing")]
    pub(crate) fn forward_v4(packet: Vec<u8>, meta: PacketMeta, mtu: usize) -> Option<Self> {
        let p = IpPacket::parse(&packet).ok()?;
        if p.header.source.is_ipv6() || p.header.dont_fragment {
            return None;
        }
        let prefix = p.prefix.len();
        let chunk = mtu.checked_sub(prefix)? & !7;
        let offset = p.fragment.map_or(0, |f| usize::from(f.offset));
        let more = p.fragment.is_some_and(|f| f.more);
        if chunk == 0 || offset + p.payload.len() > 65535 - 20 || more && p.payload.len() % 8 != 0 {
            return None;
        }
        let id = u32::from(p.header.id);
        let mut copied = Vec::new();
        let mut options = &p.prefix[20..];
        while let Some(&kind) = options.first() {
            match kind {
                0 => break,
                1 => options = &options[1..],
                _ => {
                    let len = usize::from(*options.get(1)?);
                    if len < 2 {
                        return None;
                    }
                    let (data, rest) = options.split_at_checked(len)?;
                    if kind & 0x80 != 0 {
                        copied.extend_from_slice(data);
                    }
                    options = rest;
                }
            }
        }
        copied.resize(copied.len().next_multiple_of(4), 0);
        Some(Self {
            packet,
            pos: 0,
            id,
            prefix,
            next_header: 9,
            chunk,
            meta,
            forwarded: Some(Forwarded {
                offset,
                more,
                copied,
            }),
        })
    }
    pub fn done(&self) -> bool {
        self.prefix + self.pos == self.packet.len()
    }
    /// A blocked fragment was prepared but never accepted. Rewind just
    /// its payload, keeping the ID and all preceding fragment offsets.
    pub fn reduce_ipv6(&mut self, mtu: usize, pending: &mut Option<(Vec<u8>, PacketMeta)>) -> bool {
        if self.packet[0] >> 4 != 6 {
            return true;
        }
        if let Some((part, _)) = pending.take() {
            self.pos -= part.len() - self.prefix - 8;
        }
        self.chunk = self.chunk.min(mtu.saturating_sub(self.prefix + 8) & !7);
        self.chunk != 0
            && (self.pos != 0
                || complete_first_fragment(
                    self.packet[self.next_header],
                    &self.packet[self.prefix..self.packet.len().min(self.prefix + self.chunk)],
                ))
    }
    pub fn next(&mut self) -> (Vec<u8>, PacketMeta, bool) {
        let start = self.prefix + self.pos;
        let end = (start + self.chunk).min(self.packet.len());
        let more = end < self.packet.len();
        let mut part = Vec::with_capacity(self.prefix + 8 + end - start);
        part.extend_from_slice(&self.packet[..self.prefix]);
        if part[0] >> 4 == 6 {
            let protocol = part[self.next_header];
            part[self.next_header] = 44;
            part[4..6]
                .copy_from_slice(&((self.prefix - 40 + 8 + end - start) as u16).to_be_bytes());
            part.extend_from_slice(&[protocol, 0]);
            part.extend_from_slice(&(self.pos as u16 | u16::from(more)).to_be_bytes());
            part.extend_from_slice(&self.id.to_be_bytes());
        } else {
            #[cfg(feature = "routing")]
            let (pos, mf) = if let Some(f) = &self.forwarded {
                if self.pos + f.offset != 0 {
                    part.truncate(20);
                    part.extend_from_slice(&f.copied);
                    part[0] = 0x40 | (part.len() / 4) as u8;
                }
                (self.pos + f.offset, more || f.more)
            } else {
                (self.pos, more)
            };
            #[cfg(not(feature = "routing"))]
            let (pos, mf) = (self.pos, more);
            let length = part.len() + (end - start);
            part[2..4].copy_from_slice(&(length as u16).to_be_bytes());
            part[4..6].copy_from_slice(&(self.id as u16).to_be_bytes());
            let offset = (pos / 8) as u16 | if mf { 0x2000 } else { 0 };
            part[6..8].copy_from_slice(&offset.to_be_bytes());
            fill_v4_checksum(&mut part).unwrap();
        }
        part.extend_from_slice(&self.packet[start..end]);
        self.pos += end - start;
        (part, self.meta, more)
    }
}

type Key = (u32, IpAddr, IpAddr, u8, u32);
struct Assembly {
    expires: Instant,
    first: Option<(Vec<u8>, PacketMeta)>,
    parts: BTreeMap<usize, Vec<u8>>,
    end: Option<usize>,
    filled: usize,
    charged: usize,
    invalid: bool,
}
#[derive(Default)]
pub(super) struct Reassembly {
    active: BTreeMap<Key, Assembly>,
    times: BTreeMap<(Instant, Key), ()>,
    used: usize,
}
impl Reassembly {
    fn remove(&mut self, key: Key) -> Option<Assembly> {
        let a = self.active.remove(&key)?;
        self.used -= a.charged;
        self.times.remove(&(a.expires, key));
        Some(a)
    }
    pub fn deadline(&self) -> Option<Instant> {
        self.times.first_key_value().map(|((d, _), _)| *d)
    }
    pub fn expire(&mut self, now: Instant) {
        while let Some((&(d, k), _)) = self.times.first_key_value() {
            if d > now {
                break;
            }
            self.remove(k);
        }
    }
    pub fn receive(
        &mut self,
        p: IpPacket<'_>,
        meta: PacketMeta,
        now: Instant,
        budget: usize,
    ) -> Option<(Vec<u8>, PacketMeta)> {
        let f = p.fragment?;
        let h = p.header;
        let v6 = h.source.is_ipv6();
        let (header, next_header) = if v6 {
            let layout = p.fragment_layout().ok()?;
            if f.offset == 0 && !complete_first_fragment(h.protocol, p.payload) {
                return None;
            }
            (layout.prefix_len, layout.next_header)
        } else {
            (p.prefix.len(), 9)
        };
        // IPv6's identification space is shared across upper-layer protocols.
        // The offset-zero fragment supplies the reassembled Next Header.
        let key = (
            meta.ingress_index,
            h.source,
            h.destination,
            if v6 { 0 } else { h.protocol },
            f.id,
        );
        let start = usize::from(f.offset);
        let end = start + p.payload.len();
        if p.payload.is_empty()
            || f.more && !p.payload.len().is_multiple_of(8)
            || end
                > if v6 {
                    65535 - (header - 40)
                } else {
                    65535 - header
                }
        {
            return None;
        }
        if v6 && !f.more && start == 0 {
            // Atomic fragments never interact with an incomplete datagram.
            let mut bytes = p.prefix[..header].to_vec();
            bytes[next_header] = h.protocol;
            bytes[4..6].copy_from_slice(&((header - 40 + end) as u16).to_be_bytes());
            bytes.extend_from_slice(p.payload);
            return Some((bytes, meta));
        }
        let charge = p.payload.len() + 64 + if start == 0 { header } else { 0 };
        let saved = self.active.get(&key);
        if saved.is_some_and(|a| a.invalid)
            || saved.map_or(256, |a| a.charged).saturating_add(charge) > budget
        {
            return None;
        }
        let extra = charge + if saved.is_some() { 0 } else { 256 };
        // Evict by deadline under pressure. Do not strand every new flow
        // for an entire IP timeout, or charge the base again on each part.
        while self.used.saturating_add(extra) > budget {
            let &(_, victim) = self.times.keys().find(|(_, k)| *k != key)?;
            self.remove(victim)?;
        }
        let a = self.active.entry(key).or_insert_with(|| {
            let expires = now + Duration::from_secs(if v6 { 60 } else { 30 });
            self.times.insert((expires, key), ());
            self.used += 256;
            Assembly {
                expires,
                first: None,
                parts: BTreeMap::new(),
                end: None,
                filled: 0,
                charged: 256,
                invalid: false,
            }
        });
        if a.parts
            .range(..end)
            .next_back()
            .is_some_and(|(k, v)| *k + v.len() > start)
            || a.end.is_some_and(|n| !f.more || end >= n)
            || !f.more && a.parts.last_key_value().is_some_and(|(s, _)| *s >= end)
        {
            // Retain only a tombstone until the original deadline.
            self.used -= a.charged - 256;
            a.charged = 256;
            a.invalid = true;
            a.parts.clear();
            a.first = None;
            return None;
        }
        if !f.more {
            a.end = Some(end);
        }
        if start == 0 {
            let mut prefix = p.prefix[..header].to_vec();
            prefix[next_header] = h.protocol;
            a.first = Some((prefix, meta));
        }
        self.used += charge;
        a.charged += charge;
        a.filled += p.payload.len();
        a.parts.insert(start, p.payload.to_vec());
        if a.end != Some(a.filled) {
            return None;
        }
        let a = self.remove(key)?;
        let (mut packet, first) = a.first?;
        if v6 {
            let len = u16::try_from(packet.len() - 40 + a.filled).ok()?;
            packet[4..6].copy_from_slice(&len.to_be_bytes());
        } else {
            let total = u16::try_from(packet.len() + a.filled).ok()?;
            packet[2..4].copy_from_slice(&total.to_be_bytes());
            packet[6..8].fill(0);
            fill_v4_checksum(&mut packet).ok()?;
        }
        packet.reserve(a.filled);
        for part in a.parts.into_values() {
            packet.extend_from_slice(&part);
        }
        Some((packet, first))
    }
}

/// Materialize a complete, locally originated datagram for a selected
/// egress link. Honors IPv4 DF and the IPv6 per-fragment header chain.
/// Devices that need backpressure should use the streaming Interface path.
pub fn fragment_ip(packet: Vec<u8>, mtu: usize, id: u32) -> Option<Vec<Vec<u8>>> {
    if packet.len() <= mtu {
        return Some(alloc::vec![packet]);
    }
    let mut parts = Transmit::new(packet, PacketMeta::default(), mtu, id)?;
    let mut out = Vec::new();
    loop {
        let (part, _, more) = parts.next();
        out.push(part);
        if !more {
            return Some(out);
        }
    }
}
