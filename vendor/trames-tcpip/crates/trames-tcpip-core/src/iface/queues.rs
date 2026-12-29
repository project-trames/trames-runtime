//! Symmetric receive steering. An owner runs its own interface, socket
//! set, timeouts and device. No socket or progress lock is shared.
use super::{Instant, SocketAddr, fragment::Reassembly};
use crate::{
    device::Packet,
    socket::affinity,
    wire::{
        Error, Result, icmp,
        ip::{self, IpPacket},
    },
};
use core::num::NonZeroUsize;

/// Fixed for the lifetime of the affected flows. Use per-owner listeners
/// and place active opens with [Self::flow], or keep admission centralized
/// and lend established streams to a [super::TcpQueue] on each owner.
/// The index is independent of packet direction and IPv6 flow labels.
#[derive(Clone, Copy, Debug)]
pub struct QueueMap {
    count: NonZeroUsize,
    seed: u64,
    stripe: bool,
}
impl QueueMap {
    pub fn new(count: NonZeroUsize, seed: u64) -> Self {
        Self {
            count,
            seed,
            stripe: false,
        }
    }
    /// Distribute consecutive ports across consecutive queues. Useful on
    /// point-to-point links whose ephemeral port allocator advances by one.
    /// Within a 256-port block the high bytes, IPs, protocol and seed pick
    /// the starting queue, and both low bytes advance it symmetrically.
    /// Keep the default full-tuple hash for arbitrary port strides.
    /// Both ends must use the same policy for the lifetime of a flow.
    pub fn with_port_striping(mut self) -> Self {
        self.stripe = true;
        self
    }
    pub fn flow(&self, protocol: u8, a: SocketAddr, b: SocketAddr) -> usize {
        // Ports and IP addresses are the wire identity, without scope IDs.
        let mask = if self.stripe { 0xff00 } else { 0xffff };
        let offset = u64::from(a.port() & !mask) + u64::from(b.port() & !mask);
        let a = SocketAddr::new(a.ip(), a.port() & mask);
        let b = SocketAddr::new(b.ip(), b.port() & mask);
        let mut n = affinity(a.min(b), a.max(b), self.seed ^ u64::from(protocol));
        if self.stripe {
            n = (n >> 1) + offset;
        }
        (n % self.count.get() as u64) as usize
    }
    fn owner(&self, mut p: IpPacket<'_>) -> Result<usize> {
        if matches!(p.header.protocol, ip::ICMP | ip::ICMPV6)
            && let Ok(msg) = icmp::Message::parse(p.payload)
            && let Ok((_, quote)) = msg.report(p.header.source.is_ipv6())
        {
            p = quote;
        }
        let h = p.header;
        let (a, b) = match h.protocol {
            ip::TCP | ip::UDP => {
                let &[a, b, c, d, ..] = p.payload else {
                    return Err(Error::Short);
                };
                (u16::from_be_bytes([a, b]), u16::from_be_bytes([c, d]))
            }
            _ => (0, 0),
        };
        Ok(self.flow(
            h.protocol,
            SocketAddr::new(h.source, a),
            SocketAddr::new(h.destination, b),
        ))
    }
    /// Stateless fast path for complete datagrams. ICMP errors follow
    /// the original flow. The selected interface still validates input.
    /// Use [FragmentQueue] for fragmented traffic.
    pub fn packet(&self, bytes: &[u8]) -> Result<usize> {
        let p = IpPacket::parse(bytes)?;
        if p.fragment.is_some() {
            return Err(Error::Unsupported);
        }
        self.owner(p)
    }
    /// Direct each fragment to a staging queue without needing ports on
    /// noninitial fragments. IPv6's ID space spans upper-layer protocols.
    pub fn fragment(&self, bytes: &[u8]) -> Result<usize> {
        let p = IpPacket::parse(bytes)?;
        let f = p.fragment.ok_or(Error::Invalid)?;
        let h = p.header;
        Ok(self.flow(
            if h.source.is_ipv6() { 0 } else { h.protocol },
            SocketAddr::new(h.source, (f.id >> 16) as u16),
            SocketAddr::new(h.destination, f.id as u16),
        ))
    }
}

/// One independently budgeted reassembler per staging queue. Dispatch
/// the result to its transport owner even when the last fragment arrived
/// on a different hardware queue. This path is only needed for fragments.
pub struct FragmentQueue {
    map: QueueMap,
    budget: usize,
    pending: Reassembly,
}
impl FragmentQueue {
    pub fn new(map: QueueMap, budget: usize) -> Self {
        Self {
            map,
            budget,
            pending: Reassembly::default(),
        }
    }
    pub fn poll_at(&self) -> Option<Instant> {
        self.pending.deadline()
    }
    pub fn expire(&mut self, now: Instant) {
        self.pending.expire(now);
    }
    /// An incomplete or rejected packet produces no delivery. Only the
    /// first fragment supplies the reconstructed packet's metadata.
    pub fn receive(&mut self, now: Instant, packet: Packet) -> Option<(usize, Packet)> {
        self.expire(now);
        let p = IpPacket::parse(&packet.0).ok()?;
        let meta = packet.1;
        if !p.valid_checksum() {
            return None;
        }
        if p.fragment.is_none() {
            return Some((self.map.owner(p).ok()?, packet));
        }
        if meta.tcp_segment_size != 0 || meta.udp_segment_size != 0 {
            return None;
        }
        let whole = self.pending.receive(p, meta, now, self.budget)?;
        Some((self.map.packet(&whole.0).ok()?, whole))
    }
}
