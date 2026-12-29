//! UDP segmentation offload. A tagged aggregate is one checksummed IP/UDP
//! packet. Each logical datagram has an independent length and checksum.
use super::Device;
use crate::wire::{
    Error, Result,
    ip::{IpHeader, IpPacket, UDP},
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
        && (p.header.source.is_ipv6() || p.prefix[6] & 128 == 0)
        && p.header.size() == p.prefix.len()
        && p.prefix.len() + p.payload.len() == len
        && Udp::parse(p.payload).is_ok_and(|u| {
            u.payload.len() + 8 == p.payload.len()
                && u.payload.len() > n
                && u.payload.len() <= n * UDP_MAX_SEGMENTS
                && p.payload[6..8] != [0, 0]
        })
}

/// A borrowed, validated UDP aggregate. The segment size must come from
/// explicit device metadata. No payload is copied by parsing or by
/// iterating over the logical UDP payloads.
pub struct UdpSegments<'a> {
    ip: IpHeader,
    udp: Udp<'a>,
    size: u16,
}

impl<'a> UdpSegments<'a> {
    /// Verify complete IP and UDP checksums, lengths and segment count.
    pub fn parse(packet: &'a [u8], segment_size: u16) -> Result<Self> {
        let p = IpPacket::parse(packet)?;
        let h = p.header;
        if !valid_shape(p, packet.len(), segment_size)
            || !p.valid_checksum()
            || !transport::valid_checksum(h.source, h.destination, UDP, p.payload)
        {
            return Err(Error::Invalid);
        }
        Ok(Self {
            ip: h,
            udp: Udp::parse(p.payload)?,
            size: segment_size,
        })
    }
    pub fn source(&self) -> SocketAddr {
        SocketAddr::new(self.ip.source, self.udp.src_port)
    }
    pub fn destination(&self) -> SocketAddr {
        SocketAddr::new(self.ip.destination, self.udp.dst_port)
    }
    /// Length of a full-sized logical IP packet including both headers.
    pub fn packet_size(&self) -> usize {
        self.ip.size() + 8 + usize::from(self.size)
    }
    /// Total IP bytes on the wire, including each datagram's headers.
    pub fn ip_bytes(&self) -> usize {
        self.udp.payload.len() + self.payloads().len() * (self.ip.size() + 8)
    }
    /// Individual payload slices in wire order, including a possible short tail.
    pub fn payloads(&self) -> core::slice::Chunks<'a, u8> {
        self.udp.payload.chunks(usize::from(self.size))
    }
    /// Materialize only the requested logical IP packets, with independent
    /// lengths, IPv4 IDs and checksums. Skipping packets preserves their IDs.
    pub fn packets(&self) -> impl ExactSizeIterator<Item = Vec<u8>> + DoubleEndedIterator + '_ {
        self.payloads().enumerate().map(|(index, payload)| {
            let mut h = self.ip;
            h.id = h.id.wrapping_add(index as u16);
            let mut part = vec![0; h.size() + 8 + payload.len()];
            h.emit(&mut part, 8 + payload.len())
                .expect("validated IP length");
            Udp {
                payload,
                ..self.udp
            }
            .emit(h.source, h.destination, &mut part[h.size()..])
            .expect("validated UDP length");
            part
        })
    }
}

/// Materialize UDP datagrams on a link without a current offload grant.
/// No datagram (including a short last one) is an IP fragment.
pub fn segment_udp(packet: &[u8], segment_size: u16) -> Result<Vec<Vec<u8>>> {
    Ok(UdpSegments::parse(packet, segment_size)?
        .packets()
        .collect())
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
