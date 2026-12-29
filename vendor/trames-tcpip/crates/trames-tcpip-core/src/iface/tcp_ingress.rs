//! Validate a borrowed IP record once and keep the checks attached to the
//! immutable bytes. Socket ownership and observer policy are checked separately.
use super::{
    Instant, Interface, IpPacket, PacketMeta, SocketAddr, SocketSet, input, ip, table::Key,
};
use crate::{
    device,
    socket::tcp,
    wire::{
        Error, Result, checksum,
        transport::{self, Tcp},
    },
};

/// A checked, borrowed TCP data or ACK record, including an optional
/// negotiated TCP segment size. The view is valid only for these bytes.
/// A driver can inspect both endpoints before choosing a receive queue.
pub struct TcpIngress<'a> {
    pub(super) bytes: &'a [u8],
    pub(super) meta: PacketMeta,
    pub(super) ip: IpPacket<'a>,
    pub(super) tcp: Tcp<'a>,
}

impl<'a> TcpIngress<'a> {
    /// Verify IP framing, the IP and TCP checksums and any segmentation
    /// metadata. Keep other traffic (including FIN) for ordinary polling.
    /// A segment size must come from the negotiated link, never packet length.
    pub fn parse(bytes: &'a [u8], meta: PacketMeta) -> Result<Self> {
        let (ip, tcp) = Self::headers(bytes, meta)?;
        let h = ip.header;
        if !ip.valid_checksum()
            || checksum::transport(h.source, h.destination, ip::TCP, ip.payload)? != 0
        {
            return Err(Error::Invalid);
        }
        Ok(Self {
            bytes,
            meta,
            ip,
            tcp,
        })
    }

    pub(super) fn headers(bytes: &'a [u8], meta: PacketMeta) -> Result<(IpPacket<'a>, Tcp<'a>)> {
        let ip = IpPacket::parse(bytes)?;
        let h = ip.header;
        if h.protocol != ip::TCP
            || ip.fragment.is_some()
            || ip.prefix.len() != h.size()
            || ip.prefix.len() + ip.payload.len() != bytes.len()
            || meta.udp_segment_size != 0
        {
            return Err(Error::Unsupported);
        }
        let tcp = Tcp::parse(ip.payload)?;
        if !tcp.has(transport::ACK)
            || tcp.has(transport::SYN | transport::FIN | transport::RST | transport::URG)
        {
            return Err(Error::Unsupported);
        }
        if meta.tcp_segment_size != 0 && !device::valid_tcp_shape(&tcp, meta.tcp_segment_size) {
            return Err(Error::Invalid);
        }
        Ok((ip, tcp))
    }

    pub fn source(&self) -> SocketAddr {
        SocketAddr::new(self.ip.header.source, self.tcp.src_port)
    }
    pub fn destination(&self) -> SocketAddr {
        SocketAddr::new(self.ip.header.destination, self.tcp.dst_port)
    }
    /// Number of original segments to charge for this record.
    pub fn segments(&self) -> usize {
        match self.meta.tcp_segment_size {
            0 => 1,
            mss => self.tcp.payload.len().div_ceil(usize::from(mss)),
        }
    }
    /// IP bytes after segmentation, counting the IP and TCP headers of
    /// each original packet. This excludes any device or Ethernet header.
    pub fn ip_bytes(&self) -> usize {
        let payload = self.tcp.payload.len();
        payload + (self.bytes.len() - payload) * self.segments()
    }
}

impl Interface {
    /// Deliver one borrowed record directly to an established stream.
    /// The caller must finish earlier input and run its routing and observation
    /// hooks first. Bound the number of calls per turn and poll for output and
    /// timers afterwards. No part of the record is retained by reference.
    ///
    /// On `false`, enqueue the original packet and all later records for
    /// ordered polling. This covers new raw listeners, filters, stale routes
    /// and control state. A `true` result means TCP consumed the record,
    /// including when sequence or timestamp checks discard its payload.
    pub fn receive_tcp(
        &mut self,
        now: Instant,
        sockets: &mut SocketSet<'_>,
        record: TcpIngress<'_>,
    ) -> bool {
        let h = record.ip.header;
        if self.ingress.is_some()
            || !input::valid_source(h.source)
            || !input::valid_source(h.destination)
            || record.tcp.src_port == 0
            || !self.any_ip && !self.cx.local(h.destination)
        {
            return false;
        }
        let (peer, local) = (record.source(), record.destination());
        let Some(id) = sockets.tcp_flow(now, local, peer, record.meta.ingress_index) else {
            return false;
        };
        if sockets
            .candidates(Key::Raw(h.source.is_ipv6(), ip::TCP))
            .next()
            .is_some()
            || !sockets.get::<tcp::Socket>(id).can_aggregate()
        {
            return false;
        }
        self.cx.now = now;
        self.prefer_output = true;
        let count = record.segments();
        self.cx.counters.in_segs += count as u64;
        let socket = sockets.get_mut::<tcp::Socket>(id);
        socket.input(
            &mut self.cx,
            local,
            peer,
            record.tcp,
            record.ip.payload,
            h.traffic_class,
        );
        socket.received_segments(count);
        true
    }
}
