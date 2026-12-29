//! Merge only *consecutive* packets whose original headers are recoverable.
//! All constituent checksums are verified before any bytes are modified.
use super::{Packet, PacketMeta, UDP_MAX_SEGMENTS};
use crate::wire::{
    ip::{IpHeader, IpPacket, TCP, UDP},
    transport::{self, ACK, PSH, Tcp, Udp},
};
use alloc::{collections::VecDeque, vec::Vec};

const TCP_MAX_SEGMENTS: usize = 64;
const MAX_BYTES: usize = u16::MAX as usize;

fn mergeable(t: Tcp<'_>, header: &[u8]) -> bool {
    t.has(ACK) && t.flags & !(ACK | PSH) == 0 && t.urgent == 0 && header[12] & 15 == 0
}

struct Segment<'a> {
    ip: IpHeader,
    header: &'a [u8],
    data: usize,
    seq: u32,
    push: bool,
}

impl<'a> Segment<'a> {
    fn parse(
        (bytes, meta): &'a Packet,
        accept: impl FnOnce(IpHeader, u16, u16, u32) -> bool,
    ) -> Option<Self> {
        Self::checked(bytes, *meta, accept)
    }
    fn checked(
        bytes: &'a [u8],
        meta: PacketMeta,
        accept: impl FnOnce(IpHeader, u16, u16, u32) -> bool,
    ) -> Option<Self> {
        if meta.tcp_segment_size != 0 || meta.udp_segment_size != 0 || meta.omit_udp_checksum {
            return None;
        }
        let p = IpPacket::parse(bytes).ok()?;
        let ip = p.header;
        if p.fragment.is_some()
            || ip.source.is_ipv4() && p.prefix[6] & 128 != 0
            || ip.size() != p.prefix.len()
            || bytes.len() != ip.size() + p.payload.len()
            || !p.valid_checksum()
        {
            return None;
        }
        let &[a, b, c, d, ..] = p.payload else {
            return None;
        };
        if !accept(
            ip,
            u16::from_be_bytes([a, b]),
            u16::from_be_bytes([c, d]),
            meta.ingress_index,
        ) {
            return None;
        }
        let (data, seq, push) = match ip.protocol {
            TCP => {
                let t = Tcp::parse(p.payload).ok()?;
                if !mergeable(t, p.payload) {
                    return None;
                }
                (t.payload.len(), t.seq, t.has(PSH))
            }
            UDP => {
                let u = Udp::parse(p.payload).ok()?;
                if p.payload.len() != 8 + u.payload.len() || p.payload[6..8] == [0, 0] {
                    return None;
                }
                (u.payload.len(), 0, false)
            }
            _ => return None,
        };
        if data == 0
            || !transport::valid_checksum(ip.source, ip.destination, ip.protocol, p.payload)
        {
            return None;
        }
        Some(Self {
            ip,
            header: &p.payload[..p.payload.len() - data],
            data,
            seq,
            push,
        })
    }
    fn follows(&self, first: &Segment<'_>, count: usize) -> bool {
        let mut ip = first.ip;
        if ip.source.is_ipv4() {
            ip.id = ip.id.wrapping_add(count as u16);
        }
        if self.ip != ip || self.data > first.data || self.header[..4] != first.header[..4] {
            return false;
        }
        ip.protocol == UDP
            || (self.seq == first.seq.wrapping_add((count * first.data) as u32)
                && self.header[8..13] == first.header[8..13]
                && self.header[14..16] == first.header[14..16]
                && self.header[18..] == first.header[18..])
    }
}

fn run(
    packets: &VecDeque<Packet>,
    available: usize,
    accept: &impl Fn(IpHeader, u16, u16, u32) -> bool,
) -> Option<(IpHeader, usize, usize, usize, bool)> {
    let first = Segment::parse(&packets[0], accept)?;
    if first.push {
        return None;
    }
    let limit = if first.ip.protocol == UDP {
        UDP_MAX_SEGMENTS
    } else {
        TCP_MAX_SEGMENTS
    };
    let mut count = 1;
    let mut bytes = packets[0].0.len();
    let mut push = false;
    for packet in packets.iter().take(available.min(limit)).skip(1) {
        if packet.1 != packets[0].1 {
            break;
        }
        let Some(next) = Segment::parse(packet, |_, _, _, _| true) else {
            break;
        };
        if !next.follows(&first, count) || bytes + next.data > MAX_BYTES {
            break;
        }
        bytes += next.data;
        count += 1;
        push = next.push;
        if push || next.data != first.data {
            break;
        }
    }
    (count > 1).then_some((first.ip, count, first.data, bytes, push))
}

fn finish(ip: IpHeader, bytes: &mut [u8], meta: &mut PacketMeta, size: usize, push: bool) {
    let len = bytes.len() - ip.size();
    ip.emit(bytes, len).expect("bounded IP aggregate");
    let payload = &mut bytes[ip.size()..];
    if ip.protocol == UDP {
        payload[4..6].copy_from_slice(&(len as u16).to_be_bytes());
        meta.udp_segment_size = size as u16;
    } else {
        if push {
            payload[13] |= PSH;
        }
        meta.tcp_segment_size = size as u16;
    }
    transport::fill_checksum(ip.source, ip.destination, ip.protocol, payload)
        .expect("validated transport header");
}

/// One bounded run of consecutive, checksummed UDP packets for a device
/// that negotiated segmentation. Keep the first packet in its original
/// storage until a second packet can join it. The caller must check link
/// metadata, MTU and route eligibility for each packet before appending.
pub struct UdpBurst {
    bytes: Vec<u8>,
    ip: IpHeader,
    size: usize,
    count: usize,
    limit: usize,
}

impl UdpBurst {
    /// Try to join two complete ordinary IP packets. `limit` includes the
    /// IP and UDP headers and excludes any link header. Failure consumes
    /// neither packet. Empty datagrams must travel separately.
    pub fn from_pair(first: &[u8], second: &[u8], limit: usize) -> Option<Self> {
        let limit = limit.min(MAX_BYTES);
        let a = Self::parse(first)?;
        let b = Self::parse(second)?;
        let total = first.len() + b.data;
        if total > limit || !b.follows(&a, 1) {
            return None;
        }
        let mut bytes = Vec::with_capacity(total);
        bytes.extend_from_slice(first);
        bytes.extend_from_slice(&second[second.len() - b.data..]);
        Some(Self {
            bytes,
            ip: a.ip,
            size: a.data,
            count: 2,
            limit,
        })
    }
    fn parse(bytes: &[u8]) -> Option<Segment<'_>> {
        Segment::checked(bytes, PacketMeta::default(), |h, _, _, _| h.protocol == UDP)
    }
    /// On failure, finish the existing run before processing `packet`.
    /// A short final datagram seals the run immediately.
    pub fn try_push(&mut self, packet: &[u8]) -> bool {
        let offset = self.ip.size() + 8;
        if self.count == UDP_MAX_SEGMENTS || self.bytes.len() != offset + self.count * self.size {
            return false;
        }
        let Some(next) = Self::parse(packet) else {
            return false;
        };
        let first = Segment {
            ip: self.ip,
            header: &self.bytes[self.ip.size()..offset],
            data: self.size,
            seq: 0,
            push: false,
        };
        let end = self.bytes.len() + next.data;
        if end > self.limit || !next.follows(&first, self.count) {
            return false;
        }
        if end > self.bytes.capacity() {
            let target = if next.data == self.size {
                (offset + (2 * self.count).min(UDP_MAX_SEGMENTS) * self.size).min(self.limit)
            } else {
                end
            };
            self.bytes.reserve_exact(target - self.bytes.len());
        }
        self.bytes
            .extend_from_slice(&packet[packet.len() - next.data..]);
        self.count += 1;
        true
    }
    /// Number of original datagrams to charge against packet budgets.
    pub fn segments(&self) -> usize {
        self.count
    }
    /// Return the checksummed IP aggregate and its mandatory UDP segment size.
    pub fn finish(mut self) -> (Vec<u8>, u16) {
        let mut meta = PacketMeta::default();
        finish(self.ip, &mut self.bytes, &mut meta, self.size, false);
        (self.bytes, meta.udp_segment_size)
    }
}

// Only the last entry of a private TCP ring can still grow. Its original
// header remains intact until the run ends, so comparisons never use a
// synthesized header. Seal it before the interface can see the ring.
struct Run {
    ip: IpHeader,
    seq: u32,
    offset: usize,
    size: usize,
    count: usize,
}

#[derive(Default)]
pub(crate) struct TcpGro {
    run: Option<Run>,
    // Charge every original packet against input capacity until poll.
    pub extra: usize,
}

impl TcpGro {
    pub fn seal(&mut self, packets: &mut VecDeque<Packet>, push: bool) {
        if let Some(r) = self.run.take()
            && r.count > 1
        {
            let (bytes, meta) = packets.back_mut().unwrap();
            finish(r.ip, bytes, meta, r.size, push);
        }
    }

    /// The queue has checked the complete plain IP/TCP packet, socket
    /// ownership and both checksums. Keep only bytes owned by the queue.
    pub fn append(
        &mut self,
        packets: &mut VecDeque<Packet>,
        bytes: &[u8],
        meta: PacketMeta,
        p: IpPacket<'_>,
        t: Tcp<'_>,
    ) {
        let ip = p.header;
        let size = t.payload.len();
        let eligible = size != 0
            && !meta.omit_udp_checksum
            && (ip.source.is_ipv6() || p.prefix[6] & 128 == 0)
            && mergeable(t, p.payload);
        let push = t.has(PSH);
        if eligible && let Some(r) = &mut self.run {
            let (buffer, tag) = packets.back_mut().unwrap();
            let first = Segment {
                ip: r.ip,
                header: &buffer[r.ip.size()..r.offset],
                data: r.size,
                seq: r.seq,
                push: false,
            };
            let next = Segment {
                ip,
                header: &p.payload[..p.payload.len() - size],
                data: size,
                seq: t.seq,
                push,
            };
            let end = buffer.len() + size;
            if meta == *tag && end <= MAX_BYTES && next.follows(&first, r.count) {
                let last = push || size != r.size || r.count + 1 == TCP_MAX_SEGMENTS;
                if end > buffer.capacity() {
                    // Grow in whole payloads, with just one copy of the
                    // headers. Never reserve past either aggregation limit.
                    let target = if last {
                        end
                    } else {
                        let count = (2 * r.count).min(TCP_MAX_SEGMENTS);
                        (r.offset + count * r.size).min(MAX_BYTES)
                    };
                    buffer.reserve_exact(target - buffer.len());
                }
                buffer.extend_from_slice(t.payload);
                r.count += 1;
                self.extra += 1;
                if last {
                    self.seal(packets, push);
                }
                return;
            }
        }
        self.seal(packets, false);
        packets.push_back((bytes.to_vec(), meta));
        if eligible && !push {
            self.run = Some(Run {
                ip,
                seq: t.seq,
                offset: bytes.len() - size,
                size,
                count: 1,
            });
        }
    }
}

/// Coalesce ordinary wire packets in place. Returns the number of queue
/// entries saved. The receiver can still restore every original packet.
/// A gap, short tail, push flag, header change, tag or invalid packet ends
/// a run. The original relative order is retained even for mixed flows.
pub fn coalesce(packets: &mut VecDeque<Packet>) -> usize {
    coalesce_if(packets, |_, _, _, _| true)
}

pub(crate) fn coalesce_if(
    packets: &mut VecDeque<Packet>,
    accept: impl Fn(IpHeader, u16, u16, u32) -> bool,
) -> usize {
    let initial = packets.len();
    let mut remaining = initial;
    while remaining != 0 {
        let group = if remaining > 1 {
            run(packets, remaining, &accept)
        } else {
            None
        };
        let (mut bytes, mut meta) = packets.pop_front().unwrap();
        remaining -= 1;
        if let Some((ip, count, size, total, push)) = group {
            let offset = bytes.len() - size;
            bytes.reserve_exact(total - bytes.len());
            for _ in 1..count {
                let (next, _) = packets.pop_front().unwrap();
                bytes.extend_from_slice(&next[offset..]);
            }
            remaining -= count - 1;
            finish(ip, &mut bytes, &mut meta, size, push);
        }
        packets.push_back((bytes, meta));
    }
    initial - packets.len()
}
