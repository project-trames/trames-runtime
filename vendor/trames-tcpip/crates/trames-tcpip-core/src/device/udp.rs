//! UDP segmentation offload. A tagged aggregate is one checksummed IP/UDP
//! packet. Each logical datagram has an independent length and checksum.
use super::Device;
use crate::wire::{
    Error, Result,
    ip::{IpPacket, UDP},
    transport::{self, Udp},
};
use alloc::{vec, vec::Vec};
use core::net::SocketAddr;

/// Linux UDP_MAX_SEGMENTS. This is an offload bound, independent of
/// receive queue accounting and path MTU.
pub const UDP_MAX_SEGMENTS: usize = 128;

pub(crate) fn valid_shape(p: IpPacket<'_>, len: usize, size: u16) -> bool {
    let n = usize::from(size);
    n != 0
        && p.header.protocol == UDP
        && p.fragment.is_none()
        && p.header.size() == p.prefix.len()
        && p.prefix.len() + p.payload.len() == len
        && Udp::parse(p.payload).is_ok_and(|u| {
            u.payload.len() + 8 == p.payload.len()
                && u.payload.len() > n
                && u.payload.len() <= n * UDP_MAX_SEGMENTS
                && p.payload[6..8] != [0, 0]
        })
}

/// Materialize UDP datagrams on a link without a current offload grant.
/// No datagram (including a short last one) is an IP fragment.
pub fn segment_udp(packet: &[u8], segment_size: u16) -> Result<Vec<Vec<u8>>> {
    let p = IpPacket::parse(packet)?;
    let mut h = p.header;
    if !valid_shape(p, packet.len(), segment_size)
        || !p.valid_checksum()
        || !transport::valid_checksum(h.source, h.destination, UDP, p.payload)
    {
        return Err(Error::Invalid);
    }
    let u = Udp::parse(p.payload)?;
    let chunks = u.payload.chunks(usize::from(segment_size));
    let mut out = Vec::with_capacity(chunks.len());
    for payload in chunks {
        let mut part = vec![0; h.size() + 8 + payload.len()];
        h.emit(&mut part, 8 + payload.len())?;
        Udp { payload, ..u }.emit(h.source, h.destination, &mut part[h.size()..])?;
        h.id = h.id.wrapping_add(1);
        out.push(part);
    }
    Ok(out)
}
pub(crate) fn accepts(device: &impl Device, packet: &[u8], size: u16) -> bool {
    let Ok(p) = IpPacket::parse(packet) else {
        return false;
    };
    let Ok(u) = Udp::parse(p.payload) else {
        return false;
    };
    let local = SocketAddr::new(p.header.source, u.src_port);
    let peer = SocketAddr::new(p.header.destination, u.dst_port);
    usize::from(size) + 8 + p.header.size() <= device.mtu()
        && device.udp_gso_max_size(local, peer) >= packet.len()
}
