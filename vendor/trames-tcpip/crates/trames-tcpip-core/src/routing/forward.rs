//! Unicast forwarding operates on IP fragments. Reassembly is local only.
use super::{
    Driver, Error, Query, Router,
    io::Pending,
    table::{group, link_local, unicast},
};
use crate::{
    device::{Packet, PacketMeta},
    time::Instant,
    wire::{
        icmp,
        ip::{self, IpHeader, IpPacket},
    },
};
use alloc::vec;
use core::net::IpAddr;

// Per ingress, burst ten and one additional diagnostic per 100 ms.
// Refill lazily so a quiet router needs no housekeeping timer.
pub(super) struct Limiter {
    last: Instant,
    tokens: u64,
}
impl Default for Limiter {
    fn default() -> Self {
        Self {
            last: Instant::ZERO,
            tokens: 10,
        }
    }
}
impl Limiter {
    fn allow(&mut self, now: Instant) -> bool {
        let units = now.total_micros().saturating_sub(self.last.total_micros()) / 100_000;
        self.tokens = (self.tokens + units).min(10);
        self.last = Instant::from_micros(self.last.total_micros() + units * 100_000);
        if self.tokens == 0 {
            return false;
        }
        self.tokens -= 1;
        true
    }
}

enum Failure {
    NoRoute,
    Prohibited,
    Expired,
    TooBig(usize),
}
impl Failure {
    fn fields(self, v6: bool) -> (u8, u8, u32) {
        match (v6, self) {
            (false, Self::NoRoute) => (3, 0, 0),
            (true, Self::NoRoute) => (1, 0, 0),
            (false, Self::Prohibited) => (3, 13, 0),
            (true, Self::Prohibited) => (1, 1, 0),
            (false, Self::Expired) => (11, 0, 0),
            (true, Self::Expired) => (3, 0, 0),
            (false, Self::TooBig(n)) => (3, 4, n as u32),
            (true, Self::TooBig(n)) => (2, 0, n as u32),
        }
    }
}

fn valid_transit(p: IpPacket<'_>) -> bool {
    if let Some(f) = p.fragment {
        let header = if p.header.source.is_ipv4() {
            20
        } else {
            p.prefix.len() - 48
        };
        if p.payload.is_empty()
            || f.more && p.payload.len() % 8 != 0
            || header + usize::from(f.offset) + p.payload.len() > 65535
        {
            return false;
        }
    }
    if p.header.source.is_ipv4() {
        if p.prefix[6] & 0x80 != 0 {
            return false;
        }
        let mut opts = &p.prefix[20..];
        while let Some(&kind) = opts.first() {
            match kind {
                0 => break,
                1 => opts = &opts[1..],
                // No loose or strict source routing.
                131 | 137 => return false,
                _ => {
                    let Some(&n) = opts.get(1) else {
                        return false;
                    };
                    if n < 2 || usize::from(n) > opts.len() {
                        return false;
                    }
                    opts = &opts[usize::from(n)..];
                }
            }
        }
    }
    true
}

fn may_report(p: IpPacket<'_>) -> bool {
    if p.fragment.is_some_and(|f| f.offset != 0) {
        return false;
    }
    match (p.header.source, p.header.protocol) {
        (IpAddr::V4(_), ip::ICMP) => {
            p.payload.len() >= 8 && !matches!(p.payload[0], 3 | 4 | 5 | 11 | 12)
        }
        (IpAddr::V6(_), ip::ICMPV6) => {
            p.payload.len() >= 8 && p.payload[0] >= 128 && p.payload[0] != 137
        }
        // An unparsed extension chain following a fragment may hide an error.
        (IpAddr::V6(_), 0 | 43 | 44 | 60) => false,
        _ => true,
    }
}

impl<D: Driver> Router<'_, D> {
    fn report(
        &mut self,
        now: Instant,
        index: u32,
        packet: &[u8],
        p: IpPacket<'_>,
        mark: u32,
        failure: Failure,
    ) {
        if !may_report(p) {
            return;
        }
        let dst = p.header.source;
        let Ok(path) = self.lookup(now, Query::new(dst).marked(mark)) else {
            return;
        };
        let input = self.links.get_mut(&index).unwrap();
        if !input.limiter.allow(now) {
            input.stats.errors_limited += 1;
            return;
        }
        let v6 = dst.is_ipv6();
        let (kind, code, info) = failure.fields(v6);
        let mut h = IpHeader::new(path.source, dst, if v6 { ip::ICMPV6 } else { ip::ICMP });
        let limit = path.mtu.min(if v6 { 1280 } else { 576 });
        let quote = packet.len().min(limit - h.size() - 8);
        if quote < p.prefix.len() + p.payload.len().min(8) {
            return;
        }
        let out = self.links.get_mut(&path.index).unwrap();
        if out.transit.len() >= self.capacity {
            out.stats.queue_drops += 1;
            return;
        }
        if !v6 {
            h.id = out.interface.context().ipv4_id(1);
        }
        let mut bytes = vec![0; h.size() + 8 + quote];
        h.emit(&mut bytes, 8 + quote).unwrap();
        icmp::Message {
            kind,
            code,
            parameter: info.to_be_bytes(),
            data: &packet[..quote],
        }
        .emit(path.source, dst, &mut bytes[h.size()..])
        .unwrap();
        let meta = PacketMeta {
            mark,
            ..Default::default()
        };
        out.transit
            .push_back(Pending::diagnostic((bytes, meta), index));
        out.stats.errors_sent += 1;
    }

    /// True for an admitted transit datagram, including one awaiting ARP.
    pub(super) fn ingest(
        &mut self,
        now: Instant,
        index: u32,
        (mut bytes, mut meta): Packet,
        link_group: bool,
    ) -> bool {
        let input = self.links.get_mut(&index).unwrap();
        input.stats.received += 1;
        meta.ingress_index = index;
        let Ok(p) = IpPacket::parse(&bytes) else {
            input.stats.invalid += 1;
            return false;
        };
        if !p.valid_checksum() || bytes.len() != p.prefix.len() + p.payload.len() {
            input.stats.invalid += 1;
            return false;
        }
        let h = p.header;
        let dst = h.destination;
        if input.owns(dst) || group(dst) || input.broadcast(dst) {
            if input.input.len() < self.capacity {
                input.input.push_back((bytes, meta));
                input.stats.local += 1;
            } else {
                input.stats.queue_drops += 1;
            }
            return false;
        }
        if !input.forwarding.permits(dst)
            || link_group
            || !unicast(dst)
            || !unicast(h.source)
            || link_local(dst)
            || link_local(h.source)
            || input.broadcast(h.source)
        {
            input.stats.filtered += 1;
            return false;
        }
        if meta.tcp_segment_size != 0 || meta.udp_segment_size != 0 || !valid_transit(p) {
            input.stats.invalid += 1;
            return false;
        }
        // Strong host model. Never route to a different interface's local
        // address or forward traffic claiming our IP.
        if self
            .links
            .values()
            .any(|l| l.up && (l.owns(dst) || l.owns(h.source)))
        {
            self.links.get_mut(&index).unwrap().stats.filtered += 1;
            return false;
        }
        let query = Query {
            ingress: Some(index),
            ..Query::new(dst).from(h.source).marked(meta.mark)
        };
        let path = match self.lookup(now, query) {
            Ok(path) => path,
            Err(Error::Blackhole) => {
                self.links.get_mut(&index).unwrap().stats.filtered += 1;
                return false;
            }
            Err(e) => {
                self.links.get_mut(&index).unwrap().stats.no_route += 1;
                let failure = if e == Error::Prohibited {
                    Failure::Prohibited
                } else {
                    Failure::NoRoute
                };
                self.report(now, index, &bytes, p, meta.mark, failure);
                return false;
            }
        };
        // A /31 peer can be a broadcast address on an unrelated subnet.
        if self.links[&path.index].broadcast(dst) {
            self.links.get_mut(&index).unwrap().stats.filtered += 1;
            return false;
        }
        if h.hop_limit <= 1 {
            self.links.get_mut(&index).unwrap().stats.time_exceeded += 1;
            self.report(now, index, &bytes, p, meta.mark, Failure::Expired);
            return false;
        }
        if bytes.len() > path.mtu && (dst.is_ipv6() || h.dont_fragment) {
            self.links.get_mut(&index).unwrap().stats.too_big += 1;
            self.report(now, index, &bytes, p, meta.mark, Failure::TooBig(path.mtu));
            return false;
        }
        let output = self.links.get_mut(&path.index).unwrap();
        if output.transit.len() >= self.capacity {
            output.stats.queue_drops += 1;
            return false;
        }
        ip::decrement_hop_limit(&mut bytes).unwrap();
        meta.hop_limit = Some(h.hop_limit - 1);
        meta.traffic_class = h.traffic_class;
        meta.dont_fragment = h.dont_fragment;
        output
            .transit
            .push_back(Pending::transit((bytes, meta), index));
        self.links.get_mut(&index).unwrap().stats.forwarded += 1;
        true
    }
}
