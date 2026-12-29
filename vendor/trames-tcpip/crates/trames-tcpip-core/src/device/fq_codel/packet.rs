use super::{Packet, PacketMeta, QueueMap};
use crate::{
    device::UdpSegments,
    iface::TcpIngress,
    wire::ip::{self, IpPacket},
};

/// A queued item can keep the embedding link's original storage and
/// tagging. Return an empty IP slice and charge the full frame as link
/// overhead for non-IP control frames. Offload fields must come from a
/// trusted link negotiation, never from a guess based on packet size.
pub trait QueuePacket {
    /// The IP packet, its metadata, and link overhead per wire packet.
    fn network_packet(&self) -> (&[u8], PacketMeta, usize);
    /// Return true if this item can carry a congestion indication.
    /// For a read-only link the default requests a drop.
    fn mark_ce(&mut self) -> bool {
        false
    }
}

impl QueuePacket for Packet {
    fn network_packet(&self) -> (&[u8], PacketMeta, usize) {
        (&self.0, self.1, 0)
    }
    fn mark_ce(&mut self) -> bool {
        if !mark_ce(&mut self.0) {
            return false;
        }
        self.1.traffic_class |= 3;
        true
    }
}

/// Mark an ECN-capable IP packet, preserving DSCP, IPv6 flow label and
/// transport bytes. An already CE-marked packet stays marked. Invalid IP
/// headers and Not-ECT packets return false and are left untouched.
pub fn mark_ce(bytes: &mut [u8]) -> bool {
    let Ok(packet) = IpPacket::parse(bytes) else {
        return false;
    };
    if !packet.valid_checksum() || packet.header.traffic_class & 3 == 0 {
        return false;
    }
    if packet.header.source.is_ipv4() {
        bytes[1] |= 3;
        ip::fill_v4_checksum(bytes).expect("validated IPv4 header");
    } else {
        bytes[1] |= 0x30;
    }
    true
}

pub(super) fn classify(map: QueueMap, item: &impl QueuePacket) -> Option<(u16, u32, u32)> {
    let (ip, meta, overhead) = item.network_packet();
    // Occupancy and deficit include repeated headers even when a link
    // retains a whole offload record for one atomic device handoff.
    let (bytes, packets) = match (meta.tcp_segment_size, meta.udp_segment_size) {
        (0, 0) => (ip.len(), 1),
        (_, 0) => {
            let segment = TcpIngress::parse(ip, meta).ok()?;
            (segment.ip_bytes(), segment.segments())
        }
        (0, size) if !meta.omit_udp_checksum => {
            let group = UdpSegments::parse(ip, size).ok()?;
            (group.ip_bytes(), group.payloads().len())
        }
        _ => return None,
    };
    let charge = bytes.checked_add(overhead.checked_mul(packets)?)?;
    if charge == 0 {
        return None;
    }
    let index = map.packet(ip).or_else(|_| map.fragment(ip)).unwrap_or(0);
    Some((index as u16, u32::try_from(charge).ok()?, packets as u32))
}
