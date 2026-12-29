//! Layer-three packet I/O. No blocking or implicit worker threads.
use alloc::{collections::VecDeque, vec::Vec};
mod batch;
pub mod fq_codel;
pub(crate) mod gro;
pub use batch::Batch;
pub use fq_codel::FqCodel;
pub use gro::{UdpBurst, coalesce};
pub(crate) mod udp;
pub use udp::{UDP_MAX_SEGMENTS, UdpSegments, segment_udp};

/// One owned IP packet and its link metadata.
pub type Packet = (Vec<u8>, PacketMeta);

/// Ingress identity is independent of the socket's packet mark.
#[derive(Clone, Copy, Default, Debug, Eq, PartialEq)]
pub struct PacketMeta {
    pub ingress_index: u32,
    pub mark: u32,
    pub hop_limit: Option<u8>,
    pub traffic_class: u8,
    pub dont_fragment: bool,
    pub omit_udp_checksum: bool,
    /// Logical TCP payload per segment of a negotiated aggregate, or zero.
    /// The IP and transport checksums still cover the complete packet.
    /// This never authorizes skipping validation of received bytes.
    pub tcp_segment_size: u16,
    /// Payload size of each UDP datagram except the last, or zero.
    /// Mutually exclusive with TCP segmentation. Always checksummed.
    pub udp_segment_size: u16,
}

/// A device transfers ownership of datagrams. A failed transmit must return
/// the original packet without consuming it. Retry after writable readiness.
pub trait Device {
    /// Path MTU used for transport sizing and IP fragmentation.
    fn mtu(&self) -> usize;
    /// IPv6 may learn a smaller link MTU from router advertisements.
    fn ipv6_mtu(&self) -> usize {
        self.mtu()
    }
    /// Optional bound-link route for source selection and transport sizing.
    #[cfg(feature = "routing")]
    fn local_route(
        &self,
        _cx: &crate::iface::Context,
        _source: Option<core::net::IpAddr>,
        _destination: core::net::IpAddr,
        _mark: u32,
    ) -> Option<crate::routing::Path> {
        None
    }
    /// A router can accept whole datagrams and fragment them after selecting
    /// the actual egress link. Ordinary IP devices (including TUN) receive
    /// MTU-sized packets. This does not change MSS or clear IPv4 DF.
    fn fragments_at_egress(&self) -> bool {
        false
    }
    /// Largest complete IP packet this device can segment for this route.
    /// Zero keeps ordinary MTU sized output. An opt-in device must segment
    /// before any wire or observer, including after a queued TX retry.
    fn tcp_gso_max_size(
        &self,
        _local: core::net::SocketAddr,
        _remote: core::net::SocketAddr,
    ) -> usize {
        0
    }
    /// Largest checksummed UDP aggregate this route can deliver. A zero
    /// grant causes software segmentation before the first driver call.
    fn udp_gso_max_size(
        &self,
        _local: core::net::SocketAddr,
        _remote: core::net::SocketAddr,
    ) -> usize {
        0
    }
    fn receive(&mut self) -> Option<Packet>;
    fn transmit(&mut self, bytes: Vec<u8>, meta: PacketMeta) -> Result<(), Vec<u8>>;
}

/// An in-memory FIFO, useful for local endpoints and deterministic tests.
pub struct Loopback {
    mtu: usize,
    queue: VecDeque<(Vec<u8>, PacketMeta)>,
}
impl Loopback {
    #[cfg(feature = "routing")]
    pub(crate) fn clear_link(&mut self) {
        self.queue.clear();
    }
    pub fn new(mtu: usize) -> Self {
        Self {
            mtu,
            queue: VecDeque::new(),
        }
    }
}
impl Device for Loopback {
    fn mtu(&self) -> usize {
        self.mtu
    }
    fn receive(&mut self) -> Option<(Vec<u8>, PacketMeta)> {
        self.queue.pop_front()
    }
    fn transmit(&mut self, bytes: Vec<u8>, meta: PacketMeta) -> Result<(), Vec<u8>> {
        self.queue.push_back((bytes, meta));
        Ok(())
    }
}

pub(crate) fn valid_tcp_shape(t: &crate::wire::transport::Tcp<'_>, segment_size: u16) -> bool {
    use crate::wire::transport::{ACK, PSH};
    let mss = usize::from(segment_size);
    mss != 0
        && t.payload.len() > mss
        && t.payload.len() <= 64 * mss
        && t.has(ACK)
        && t.flags & !(ACK | PSH) == 0
        && t.urgent == 0
}

/// Materialize a locally emitted TCP aggregate before handing it to a packet
/// observer or a device that lost its offload capability. Only the data format
/// emitted by this stack is accepted. Preserve TCP options byte for byte.
/// Reject corrupt input rather than repairing it during segmentation.
pub fn segment_tcp(packet: &[u8], segment_size: u16) -> crate::wire::Result<Vec<Vec<u8>>> {
    use crate::wire::{
        Error,
        ip::{IpPacket, TCP},
        transport::{self, PSH, Tcp},
    };
    let p = IpPacket::parse(packet)?;
    let mut h = p.header;
    if h.protocol != TCP
        || !p.valid_checksum()
        || p.fragment.is_some()
        || h.size() != p.prefix.len()
        || p.prefix.len() + p.payload.len() != packet.len()
        || !transport::valid_checksum(h.source, h.destination, TCP, p.payload)
    {
        return Err(Error::Invalid);
    }
    let t = Tcp::parse(p.payload)?;
    let mss = usize::from(segment_size);
    if !valid_tcp_shape(&t, segment_size) {
        return Err(Error::Invalid);
    }
    let header = &p.payload[..p.payload.len() - t.payload.len()];
    let count = t.payload.len().div_ceil(mss);
    let mut packets = Vec::with_capacity(count);
    for (i, data) in t.payload.chunks(mss).enumerate() {
        let mut part = alloc::vec![0; h.size()+header.len()+data.len()];
        h.emit(&mut part, header.len() + data.len())?;
        h.id = h.id.wrapping_add(1);
        let tcp = &mut part[h.size()..];
        tcp[..header.len()].copy_from_slice(header);
        tcp[4..8].copy_from_slice(&t.seq.wrapping_add((i * mss) as u32).to_be_bytes());
        if i + 1 != count {
            tcp[13] &= !PSH;
        }
        tcp[header.len()..].copy_from_slice(data);
        transport::fill_checksum(h.source, h.destination, TCP, tcp)?;
        packets.push(part);
    }
    Ok(packets)
}

/// Recheck the egress grant for a queued TCP transmission after a turn.
pub(crate) fn accepts_tcp_batch(device: &impl Device, packet: &[u8]) -> bool {
    use core::net::SocketAddr;
    let Ok(ip) = crate::wire::ip::IpPacket::parse(packet) else {
        return false;
    };
    let Ok(t) = crate::wire::transport::Tcp::parse(ip.payload) else {
        return false;
    };
    let local = SocketAddr::new(ip.header.source, t.src_port);
    let peer = SocketAddr::new(ip.header.destination, t.dst_port);
    device.tcp_gso_max_size(local, peer) >= packet.len()
}
