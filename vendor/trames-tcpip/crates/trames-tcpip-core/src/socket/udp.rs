//! Message-preserving UDP with peer filtering, shared binds and ancillary data.
use super::{Binding, ReceiveFilter, Shared};
use crate::{
    device::PacketMeta,
    storage::PacketQueue,
    wire::{self, Error, Result, ip, transport::Udp},
};
use crate::{time::Instant, wire::icmp::Report};
use alloc::vec::Vec;
use core::net::{IpAddr, SocketAddr};
#[cfg(feature = "multicast")]
mod multicast;
#[cfg(feature = "multicast")]
pub use multicast::Fanout;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendError {
    BufferFull,
    NoAddress,
    TooLarge,
    InvalidSegment,
}
pub trait ErrorReceiver: core::fmt::Debug + Send + Sync {
    /// A queued DF datagram no longer fits at transmit time.
    fn too_big(&self, _peer: SocketAddr, _mtu: usize) -> bool {
        false
    }
    fn report(
        &self,
        connected: bool,
        reporter: IpAddr,
        peer: SocketAddr,
        error: Report,
        quote: &[u8],
    ) -> bool {
        error.unreachable(reporter.is_ipv6())
            && self.unreachable(connected, reporter, peer, error.code, quote)
    }
    fn unreachable(
        &self,
        connected: bool,
        reporter: IpAddr,
        peer: SocketAddr,
        code: u8,
        quote: &[u8],
    ) -> bool;
}
#[derive(Debug, Clone, Copy)]
pub struct UdpMetadata {
    pub endpoint: SocketAddr,
    pub local_address: Option<IpAddr>,
    pub local_port: u16,
    pub meta: PacketMeta,
    pub received_ns: u64,
}
impl From<SocketAddr> for UdpMetadata {
    fn from(endpoint: SocketAddr) -> Self {
        Self {
            endpoint,
            local_address: None,
            local_port: 0,
            meta: PacketMeta::default(),
            received_ns: 0,
        }
    }
}
impl From<(IpAddr, u16)> for UdpMetadata {
    fn from((ip, port): (IpAddr, u16)) -> Self {
        SocketAddr::new(ip, port).into()
    }
}
#[derive(Debug)]
pub struct Socket {
    #[cfg(feature = "multicast")]
    pub(crate) multicast: Option<alloc::boxed::Box<multicast::Options>>,
    local: Binding,
    peer: Option<SocketAddr>,
    rx: PacketQueue<UdpMetadata>,
    tx: PacketQueue<UdpMetadata>,
    filter: Option<Shared<dyn ReceiveFilter>>,
    errors: Option<Shared<dyn ErrorReceiver>>,
    hops: u8,
    order: u64,
    specific: bool,
    allow_oversized_receive: bool,
    gro: bool,
    device: u32,
    group: Option<u64>,
    learned_mtu: Option<(IpAddr, usize, Instant)>,
    pub(crate) reader: Option<u64>,
}
impl Socket {
    pub fn new(rx: PacketQueue<UdpMetadata>, tx: PacketQueue<UdpMetadata>) -> Self {
        Self {
            #[cfg(feature = "multicast")]
            multicast: None,
            local: Binding::default(),
            peer: None,
            rx,
            tx,
            filter: None,
            errors: None,
            hops: 64,
            order: 0,
            specific: true,
            allow_oversized_receive: false,
            gro: false,
            device: 0,
            group: None,
            learned_mtu: None,
            reader: None,
        }
    }
    pub fn bind(&mut self, local: impl Into<Binding>) -> Result<()> {
        let binding = local.into();
        if self.local.port != 0 || binding.port == 0 {
            return Err(Error::Invalid);
        }
        #[cfg(feature = "multicast")]
        if let Some(a) = binding.addr
            && self
                .multicast
                .as_ref()
                .is_some_and(|o| o.groups.keys().any(|g| g.is_ipv4() != a.is_ipv4()))
        {
            return Err(Error::Invalid);
        }
        self.local = binding;
        Ok(())
    }
    pub fn release_binding(&mut self) {
        #[cfg(feature = "multicast")]
        if let Some(o) = self.multicast.as_mut() {
            o.groups.clear();
            o.changed();
        }
        self.local = Binding::default();
        self.peer = None;
        self.reader = None;
        self.learned_mtu = None;
        self.device = 0;
    }
    pub fn endpoint(&self) -> Binding {
        self.local
    }
    pub fn set_receive_peer(&mut self, peer: Option<SocketAddr>) {
        self.peer = peer
    }
    pub fn set_ingress_device(&mut self, device: u32) {
        #[cfg(feature = "multicast")]
        if let Some(o) = self.multicast.as_mut()
            && self.device != device
        {
            o.changed();
        }
        self.device = device
    }
    pub fn set_bind_priority(&mut self, order: u64, specific: bool) {
        self.order = order;
        self.specific = specific;
    }
    pub fn set_reuse_port_group(&mut self, g: Option<u64>) {
        self.group = g;
    }
    pub fn observe_errors(&mut self, sink: Shared<dyn ErrorReceiver>) {
        self.errors = Some(sink)
    }
    pub fn observe_readable(&mut self, id: u64) {
        self.reader = Some(id);
    }
    pub fn set_receive_filter(&mut self, f: Option<Shared<dyn ReceiveFilter>>) {
        self.filter = f;
    }
    pub fn set_hop_limit(&mut self, hops: Option<u8>) {
        self.hops = hops.unwrap_or(64);
    }
    /// Accept validated UDP aggregates as one receive record. The
    /// segment size is returned in UdpMetadata::meta.udp_segment_size.
    /// Filters continue to see one datagram at a time.
    pub fn set_gro(&mut self, enabled: bool) {
        self.gro = enabled;
    }
    pub fn gro(&self) -> bool {
        self.gro
    }
    pub(crate) fn accepts_gro(&self) -> bool {
        self.gro && self.filter.is_none()
    }
    pub fn can_recv(&self) -> bool {
        !self.rx.is_empty()
    }
    pub fn can_send(&self) -> bool {
        self.tx.admits(1)
    }
    pub fn recv_queue(&self) -> usize {
        self.rx.bytes()
    }
    pub fn send_queue(&self) -> usize {
        self.tx.bytes()
    }
    pub fn packet_send_capacity(&self) -> usize {
        self.tx.packet_capacity()
    }
    pub fn payload_recv_capacity(&self) -> usize {
        self.rx.payload_capacity()
    }
    pub fn payload_send_capacity(&self) -> usize {
        self.tx.payload_capacity()
    }
    /// Allow one complete UDP datagram to exceed the byte budget of an
    /// empty, nonzero receive queue. The full length stays charged until
    /// dequeue. The default enforces the strict byte limit.
    pub fn set_allow_oversized_receive(&mut self, allow: bool) {
        self.allow_oversized_receive = allow;
    }
    pub fn resize_receive_buffer(&mut self, records: usize, bytes: usize) {
        self.rx.resize(records, bytes);
    }
    pub fn resize_send_buffer(&mut self, records: usize, bytes: usize) {
        self.tx.resize(records, bytes);
    }
    pub fn peek(&self) -> Result<(&[u8], UdpMetadata)> {
        let (meta, data) = self.rx.peek()?;
        Ok((data, *meta))
    }
    pub fn recv(&mut self) -> Result<(Vec<u8>, UdpMetadata)> {
        let (meta, data) = self.rx.dequeue()?;
        Ok((data, meta))
    }
    pub fn next_datagram_len(&self, peer: Option<SocketAddr>) -> Option<usize> {
        let (data, meta) = self.peek().ok()?;
        peer.is_none_or(|p| p == meta.endpoint)
            .then_some(data.len())
    }
    /// Check a DF send against the current device and learned path limit
    /// before consuming queue space. Output checks again on route changes.
    pub fn send_slice_at(
        &mut self,
        bytes: &[u8],
        meta: impl Into<UdpMetadata>,
        now: Instant,
        link_mtu: usize,
    ) -> core::result::Result<(), SendError> {
        let meta = meta.into();
        let ip = meta.endpoint.ip();
        if meta.meta.dont_fragment
            && bytes
                .len()
                .saturating_add(if ip.is_ipv4() { 28 } else { 48 })
                > self.path_mtu(ip, now).unwrap_or(link_mtu).min(link_mtu)
        {
            return Err(SendError::TooLarge);
        }
        self.send_slice(bytes, meta)
    }
    pub fn send_slice(
        &mut self,
        bytes: &[u8],
        meta: impl Into<UdpMetadata>,
    ) -> core::result::Result<(), SendError> {
        self.enqueue(bytes, meta.into(), 0)
    }
    /// Queue a group atomically. The driver may segment it or the interface
    /// will emit ordinary datagrams. Size zero selects an ordinary send.
    pub fn send_segmented_at(
        &mut self,
        bytes: &[u8],
        meta: impl Into<UdpMetadata>,
        segment_size: u16,
        now: Instant,
        link_mtu: usize,
    ) -> core::result::Result<(), SendError> {
        let meta = meta.into();
        let ip = meta.endpoint.ip();
        if segment_size == 0 {
            return self.send_slice_at(bytes, meta, now, link_mtu);
        }
        let n = usize::from(segment_size);
        let overhead = if ip.is_ipv4() { 28 } else { 48 };
        if bytes.len().min(n) + overhead > self.path_mtu(ip, now).unwrap_or(link_mtu).min(link_mtu)
        {
            return Err(SendError::TooLarge);
        }
        if meta.meta.omit_udp_checksum || bytes.len() > n * crate::device::UDP_MAX_SEGMENTS {
            return Err(SendError::InvalidSegment);
        }
        self.enqueue(bytes, meta, if bytes.len() > n { segment_size } else { 0 })
    }
    fn enqueue(
        &mut self,
        bytes: &[u8],
        mut meta: UdpMetadata,
        segment_size: u16,
    ) -> core::result::Result<(), SendError> {
        // Received metadata can be reused for a reply. Only the explicit
        // segmented send API can request a new offload.
        meta.meta.tcp_segment_size = 0;
        meta.meta.udp_segment_size = segment_size;
        let target = meta.endpoint;
        if self.local.port == 0
            || target.port() == 0
            || target.ip().is_unspecified()
            || meta
                .local_address
                .or(self.local.addr)
                .is_some_and(|a| a.is_ipv4() != target.is_ipv4())
        {
            return Err(SendError::NoAddress);
        }
        if bytes.len() > if target.is_ipv4() { 65507 } else { 65527 } {
            return Err(SendError::TooLarge);
        }
        meta.local_port = self.local.port;
        #[cfg(feature = "multicast")]
        {
            // A group bind or received destination is never a valid source.
            meta.local_address = meta.local_address.filter(|a| !a.is_multicast());
            if target.ip().is_multicast() {
                meta.meta.hop_limit.get_or_insert(self.multicast_hops());
                meta.local_address = meta
                    .local_address
                    .filter(|a| !a.is_unspecified())
                    .or_else(|| self.multicast_source(target.is_ipv6()));
            }
        }
        meta.local_address = meta.local_address.or(self.local.addr);
        meta.meta.hop_limit.get_or_insert(self.hops);
        let prefix = if target.is_ipv4() { 28 } else { 48 };
        self.tx
            .enqueue_packet(bytes.len(), meta, prefix)
            .map_err(|_| SendError::BufferFull)?
            .copy_from_slice(bytes);
        Ok(())
    }
    pub(crate) fn rank(
        &self,
        local: SocketAddr,
        peer: SocketAddr,
        device: u32,
    ) -> Option<(u8, u64, Option<u64>)> {
        if (!self.local.matches(local)
            && !(self.local.port == local.port()
                && !self.specific
                && local.ip().is_loopback()
                && self
                    .local
                    .addr
                    .is_some_and(|a| a.is_loopback() && a.is_ipv4() == local.is_ipv4())))
            || self.device != 0 && self.device != device
            || self.peer.is_some_and(|p| p != peer)
        {
            return None;
        }
        let rank = 4 * u8::from(self.peer.is_some())
            + 2 * u8::from(self.specific)
            + u8::from(self.device != 0);
        Some((rank, self.order, self.group))
    }
    /// The most recent PMTU learned for this endpoint. A different
    /// destination cannot inherit the previous destination's limit.
    pub fn path_mtu(&self, peer: IpAddr, now: Instant) -> Option<usize> {
        self.learned_mtu
            .filter(|&(ip, _, until)| ip == peer && now < until)
            .map(|(_, mtu, _)| mtu)
    }
    pub(crate) fn report(
        &mut self,
        now: Instant,
        reporter: IpAddr,
        peer: SocketAddr,
        error: Report,
        quote: &[u8],
    ) -> bool {
        if let Some(mtu) = error.mtu(peer.is_ipv6())
            && self.path_mtu(peer.ip(), now).is_none_or(|old| mtu < old)
        {
            self.learned_mtu = Some((peer.ip(), mtu, now + super::PMTU_LIFETIME));
        }
        self.errors
            .as_ref()
            .is_some_and(|sink| sink.report(self.peer.is_some(), reporter, peer, error, quote))
    }
    /// Queue a validated datagram, including any link or group policy selected
    /// by the caller. The filter sees the original UDP header and payload.
    pub fn deliver(
        &mut self,
        src: SocketAddr,
        dst: SocketAddr,
        meta: PacketMeta,
        bytes: &[u8],
        stamp: u64,
    ) -> Result<bool> {
        let data = Udp::parse(bytes)?.payload;
        let mut count = data.len();
        if let Some(filter) = &self.filter {
            let keep = filter.keep(&bytes[..8 + count]);
            if keep == 0 {
                return Ok(false);
            }
            count = count.min(keep.saturating_sub(8));
        }
        self.rx.push_datagram(
            UdpMetadata {
                endpoint: src,
                local_address: Some(dst.ip()),
                local_port: dst.port(),
                received_ns: stamp,
                meta,
            },
            &data[..count],
            self.allow_oversized_receive,
        )?;
        Ok(true)
    }
    pub(crate) fn deliver_packet(
        &mut self,
        metadata: UdpMetadata,
        packet: Vec<u8>,
        payload: core::ops::Range<usize>,
    ) -> Result<bool> {
        // Filters see the complete wire UDP header before truncation.
        if self.filter.is_some() {
            return self.deliver(
                metadata.endpoint,
                SocketAddr::new(metadata.local_address.unwrap(), metadata.local_port),
                metadata.meta,
                &packet[payload.start - 8..payload.end],
                metadata.received_ns,
            );
        }
        self.rx
            .push_packet(metadata, packet, payload, self.allow_oversized_receive)?;
        Ok(true)
    }
    pub(crate) fn receive_pressure(&self, n: usize) -> bool {
        self.rx.under_pressure(n)
    }
    pub(crate) fn pending(&self) -> bool {
        !self.tx.is_empty()
    }
    pub(crate) fn output(
        &mut self,
        cx: &mut crate::iface::Context,
        mtu: &mut usize,
        device: &impl crate::device::Device,
    ) -> Option<(Vec<u8>, PacketMeta)> {
        let (m, mut packet, start) = self.tx.dequeue_packet().ok()?;
        let dst = m.endpoint.ip();
        let src = m
            .local_address
            .filter(|a| !a.is_unspecified() && !a.is_multicast());
        #[cfg(feature = "routing")]
        let route = device.local_route(cx, src, dst, m.meta.mark);
        #[cfg(feature = "routing")]
        let src = src.or_else(|| route.map(|p| p.source));
        if !device.fragments_at_egress() {
            #[cfg(feature = "routing")]
            if let Some(path) = route {
                *mtu = (*mtu).min(path.mtu);
            }
            if dst.is_ipv6() {
                *mtu = (*mtu).min(cx.ipv6_mtu);
            }
            if let Some(limit) = self.path_mtu(dst, cx.now) {
                *mtu = (*mtu).min(limit);
            }
            let segment = usize::from(m.meta.udp_segment_size);
            let size = if segment == 0 {
                packet.len() - start
            } else {
                segment
            } + if dst.is_ipv4() { 28 } else { 48 };
            if (m.meta.dont_fragment || segment != 0) && size > *mtu {
                if self
                    .errors
                    .as_ref()
                    .is_some_and(|sink| sink.too_big(m.endpoint, *mtu))
                    && let Some(id) = self.reader
                {
                    cx.udp_ready.push(id);
                }
                return None;
            }
        }
        let src = src.or_else(|| cx.source_for(dst))?;
        let mut h = ip::IpHeader::new(src, dst, ip::UDP);
        h.hop_limit = m.meta.hop_limit.unwrap_or(self.hops);
        h.traffic_class = m.meta.traffic_class;
        h.dont_fragment = src.is_ipv4() && m.meta.dont_fragment;
        let n = h.size();
        let payload = packet.len() - start;
        // Validate a pre-populated transmit queue as well.
        let size = usize::from(m.meta.udp_segment_size);
        if size != 0
            && (payload <= size
                || payload > size * crate::device::UDP_MAX_SEGMENTS
                || m.meta.omit_udp_checksum)
        {
            return None;
        }
        if src.is_ipv4() {
            h.id = cx.ipv4_id(if size == 0 { 1 } else { payload.div_ceil(size) });
        }
        if start != n + 8 {
            // PacketQueue may be populated before it is given to Socket::new.
            debug_assert_eq!(start, 0);
            packet.resize(n + 8 + payload, 0);
            packet.copy_within(..payload, n + 8);
        }
        h.emit(&mut packet, 8 + payload).ok()?;
        Udp::emit_header(m.local_port, m.endpoint.port(), &mut packet[n..]).ok()?;
        if !m.meta.omit_udp_checksum || !src.is_ipv4() {
            wire::transport::fill_checksum(src, dst, ip::UDP, &mut packet[n..]).ok()?;
        }
        let mut meta = m.meta;
        meta.tcp_segment_size = 0;
        Some((packet, meta))
    }
}
