// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use trames_tcpip_core::{
    device::{Device, PacketMeta},
    wire::{ip, transport},
};
/// Build the IPv4 envelope for a transport payload supplied by a raw socket.
pub(super) fn raw_ipv4(
    source: core::net::Ipv4Addr,
    destination: core::net::Ipv4Addr,
    protocol: u8,
    ttl: u8,
    payload: &[u8],
) -> Vec<u8> {
    let size = 20 + payload.len();
    let mut packet = Vec::with_capacity(size);
    packet.resize(20, 0);
    packet[0] = 0x45;
    packet[2..4].copy_from_slice(&(size as u16).to_be_bytes());
    packet[8] = ttl;
    packet[9] = protocol;
    packet[12..16].copy_from_slice(&source.octets());
    packet[16..20].copy_from_slice(&destination.octets());
    packet.extend_from_slice(payload);
    packet
}
pub(super) fn raw_v6_checksum(src: Ipv6Addr, dst: Ipv6Addr, protocol: u8, payload: &[u8]) -> u16 {
    trames_tcpip_core::wire::checksum::transport(src.into(), dst.into(), protocol, payload)
        .expect("IPv6 transport length")
}
pub(super) const MTU: usize = 1500;
const QUEUE: usize = 96;
pub(crate) mod reassembly;
use reassembly::{Fragment, Reassembly};
pub(super) struct Outgoing {
    pub bytes: Vec<u8>,
    pub route: Option<IpAddr>,
    pub mark: u32,
    pub segment_size: u16,
}
#[derive(Default)]
pub(crate) struct Port {
    pub rx: VecDeque<(Vec<u8>, u32, u32, u16)>,
    pub(super) tx: VecDeque<Outgoing>,
    pub(super) offload: Option<super::gso::Device>,
    // Benchmark-only propagation, absent from production builds. The caller
    // drives the existing fabric; no timer or background thread is introduced.
    #[cfg(test)]
    pub(super) propagation: Duration,
    #[cfg(test)]
    delayed: VecDeque<(Instant, Vec<u8>, u32, u32)>,
    next_raw_id: u16,
    pub(super) fragments: Reassembly,
    pub(super) ip_settings: Option<Arc<crate::IpSettings>>,
}
impl Port {
    /// Linux fills IPv4 length and checksum, and supplies a zero source or ID.
    /// IPv6 callers supply the complete header, including its source address.
    pub(super) fn complete_raw_header(
        &mut self,
        bytes: &[u8],
        source: IpAddr,
    ) -> Result<(Vec<u8>, IpAddr)> {
        let IpAddr::V4(source) = source else {
            if bytes.len() < 40 || bytes[0] >> 4 != 6 {
                return Err(NetError(22));
            }
            return Ok((
                bytes.to_vec(),
                Ipv6Addr::from(<[u8; 16]>::try_from(&bytes[24..40]).unwrap()).into(),
            ));
        };
        let len = u16::try_from(bytes.len()).map_err(|_| NetError(90))?;
        if bytes.len() < 20
            || bytes[0] >> 4 != 4
            || !(20..=bytes.len()).contains(&(usize::from(bytes[0] & 15) * 4))
        {
            return Err(NetError(22));
        }
        let mut packet = bytes.to_vec();
        packet[2..4].copy_from_slice(&len.to_be_bytes());
        if packet[12..16] == [0; 4] {
            packet[12..16].copy_from_slice(&source.octets());
        }
        if packet[4..6] == [0; 2] {
            self.next_raw_id = self.next_raw_id.wrapping_add(1).max(1);
            packet[4..6].copy_from_slice(&self.next_raw_id.to_be_bytes());
        }
        trames_tcpip_core::wire::ip::fill_v4_checksum(&mut packet).expect("IPv4 header");
        let destination = Ipv4Addr::new(packet[16], packet[17], packet[18], packet[19]);
        Ok((packet, destination.into()))
    }
    /// Queue an already formed IP datagram on the same egress path as the interface.
    pub(super) fn send_raw(
        &mut self,
        packet: Vec<u8>,
        route: Option<IpAddr>,
        mark: u32,
    ) -> Result<()> {
        if self.tx.len() >= QUEUE {
            return Err(NetError(11));
        }
        self.tx.push_back(Outgoing {
            bytes: packet,
            route,
            mark,
            segment_size: 0,
        });
        Ok(())
    }
    pub(super) fn receive_batch(&mut self, p: Vec<u8>, ingress: u32, mss: u16) -> bool {
        if self.rx.len() >= QUEUE {
            return false;
        }
        self.rx.push_back((p, ingress, 0, mss));
        true
    }
    pub fn receive_packet(&mut self, p: Vec<u8>) -> bool {
        self.receive_on(p, 0)
    }
    pub(super) fn receive_on(&mut self, p: Vec<u8>, ingress: u32) -> bool {
        self.receive_marked(p, ingress, 0, None)
    }
    pub(crate) fn receive_marked(
        &mut self,
        p: Vec<u8>,
        ingress: u32,
        mark: u32,
        batch_time: Option<Instant>,
    ) -> bool {
        if p.len() > 65575 || self.rx.len() == QUEUE {
            return false;
        }
        let packet = match Fragment::parse(&p, ingress, mark) {
            Err(()) => return false,
            Ok(None) => (p, mark),
            Ok(Some(fragment)) => {
                let timeout = self
                    .ip_settings
                    .as_ref()
                    .map_or(60, |s| s.get(crate::IpSysctl::Ipv6FragmentTime) as u64);
                match self.fragments.push(
                    &fragment,
                    batch_time.unwrap_or_else(Instant::now),
                    timeout,
                ) {
                    Err(()) => return false,
                    Ok(None) => return true,
                    Ok(Some(complete)) => complete.finish(),
                }
            }
        };
        self.rx.push_back((packet.0, ingress, packet.1, 0));
        true
    }
}
impl Device for Port {
    fn mtu(&self) -> usize {
        MTU
    }
    fn tcp_gso_max_size(&self, local: SocketAddr, peer: SocketAddr) -> usize {
        self.offload.map_or(0, |link| link.limit(local, peer))
    }
    fn fragments_at_egress(&self) -> bool {
        // L3 policy and NAT consume whole datagrams. The selected Ethernet,
        // packet or guest link owns actual MTU fragmentation.
        true
    }
    fn receive(&mut self) -> Option<(Vec<u8>, PacketMeta)> {
        if self.tx.len() >= QUEUE {
            return None;
        }
        #[cfg(test)]
        if !self.propagation.is_zero() {
            let now = Instant::now();
            while let Some((packet, index, mark, _)) = self.rx.pop_front() {
                self.delayed
                    .push_back((now + self.propagation, packet, index, mark));
            }
            if self.delayed.front().is_none_or(|(due, ..)| *due > now) {
                return None;
            }
            let (_, packet, ingress_index, mark) = self.delayed.pop_front()?;
            return Some((
                packet,
                PacketMeta {
                    ingress_index,
                    mark,
                    ..Default::default()
                },
            ));
        }
        let (p, ingress_index, mark, tcp_segment_size) = self.rx.pop_front()?;
        Some((
            p,
            PacketMeta {
                ingress_index,
                tcp_segment_size,
                mark,
                ..Default::default()
            },
        ))
    }
    fn transmit(&mut self, mut p: Vec<u8>, meta: PacketMeta) -> core::result::Result<(), Vec<u8>> {
        if self.tx.len() >= QUEUE {
            return Err(p);
        }
        if p.len() >= 44
            && p[0] >> 4 == 6
            && matches!(p[6], 6 | 17)
            && self.ip_settings.as_ref().is_some_and(|settings| {
                matches!(settings.get(crate::IpSysctl::AutoFlowLabels), 1 | 3)
            })
            && p[1] & 0xf == 0
            && p[2..4] == [0, 0]
        {
            let label = trames_shared::flows::ipv6_label(p[6], &p[8..44]);
            ip::set_flow_label(&mut p, label).expect("IPv6 header");
        }
        self.tx.push_back(Outgoing {
            bytes: p,
            route: None,
            mark: meta.mark,
            segment_size: meta.tcp_segment_size,
        });
        Ok(())
    }
}
pub(crate) use trames_shared::flows::Tuple;
pub(crate) struct Header {
    pub tuple: Tuple,
    pub protocol: u8,
    pub offset: usize,
    pub first: bool,
    pub fragmented: bool,
}
pub(crate) fn header(p: &[u8]) -> Option<Header> {
    parse_header(p, true)
}
// A rule can repair the IPv4 checksum in a subsequent expression.
pub(crate) fn header_after_write(p: &[u8]) -> Option<Header> {
    parse_header(p, false)
}
fn parse_header(p: &[u8], verify_checksum: bool) -> Option<Header> {
    let (src, dst, proto, offset, first, fragmented) = match p.first()? >> 4 {
        4 => {
            if p.len() < 20 {
                return None;
            }
            let n = ((p[0] & 15) * 4) as usize;
            if n < 20 || p.len() < n || p.len() != u16::from_be_bytes([p[2], p[3]]) as usize {
                return None;
            }
            if verify_checksum && !ip::valid_v4_checksum(p) {
                return None;
            }
            (
                IpAddr::V4(Ipv4Addr::new(p[12], p[13], p[14], p[15])),
                IpAddr::V4(Ipv4Addr::new(p[16], p[17], p[18], p[19])),
                p[9],
                n,
                u16::from_be_bytes([p[6], p[7]]) & 0x1fff == 0,
                u16::from_be_bytes([p[6], p[7]]) & 0x3fff != 0,
            )
        }
        6 => {
            if p.len() < 40 || p.len() != 40 + u16::from_be_bytes([p[4], p[5]]) as usize {
                return None;
            }
            let (proto, n, first) = if p[6] == 44 {
                if p.len() < 48 {
                    return None;
                }
                (p[40], 48, u16::from_be_bytes([p[42], p[43]]) & 0xfff8 == 0)
            } else {
                (p[6], 40, true)
            };
            (
                IpAddr::V6(Ipv6Addr::from(<[u8; 16]>::try_from(&p[8..24]).ok()?)),
                IpAddr::V6(Ipv6Addr::from(<[u8; 16]>::try_from(&p[24..40]).ok()?)),
                proto,
                n,
                first,
                p[6] == 44,
            )
        }
        _ => return None,
    };
    let (sp, dp) = if first && matches!(proto, 6 | 17) && p.len() >= offset + 4 {
        (
            u16::from_be_bytes([p[offset], p[offset + 1]]),
            u16::from_be_bytes([p[offset + 2], p[offset + 3]]),
        )
    } else {
        (0, 0)
    };
    Some(Header {
        tuple: Tuple {
            source: SocketAddr::new(src, sp),
            destination: SocketAddr::new(dst, dp),
        },
        protocol: proto,
        offset,
        first,
        fragmented,
    })
}
pub(crate) fn valid_transport(p: &[u8]) -> bool {
    header(p).is_some_and(|h| valid_transport_after_header(p, &h))
}
pub(super) fn valid_transport_after_header(p: &[u8], h: &Header) -> bool {
    if !h.first {
        return false;
    }
    let src = h.tuple.source.ip();
    let dst = h.tuple.destination.ip();
    let b = &p[h.offset..];
    match h.protocol {
        6 | 17 => transport::valid_checksum(src, dst, h.protocol, b),
        1 if src.is_ipv4() && b.len() >= 8 => {
            trames_tcpip_core::wire::icmp::valid_checksum(src, dst, b)
        }
        58 if src.is_ipv6() => trames_tcpip_core::wire::icmp::valid_checksum(src, dst, b),
        _ => false,
    }
}
/// L3 filtering uses reassembled datagrams; Ethernet egress restores real MTU fragments.
pub(crate) fn fragment_link(packet: Vec<u8>, mtu: usize, serial: u32) -> Option<Vec<Vec<u8>>> {
    if packet.len() <= mtu {
        return Some(vec![packet]);
    }
    let h = header(&packet)?;
    let mut out = Vec::new();
    if packet[0] >> 4 == 4 {
        if packet[6] & 0x40 != 0 {
            return None;
        }
        let chunk = (mtu.checked_sub(h.offset)? / 8) * 8;
        if chunk == 0 {
            return None;
        }
        let chunks = packet[h.offset..].chunks(chunk);
        let total = chunks.len();
        for (n, data) in chunks.enumerate() {
            let mut p = packet[..h.offset].to_vec();
            p[2..4].copy_from_slice(&((h.offset + data.len()) as u16).to_be_bytes());
            p[4..6].copy_from_slice(&(serial as u16).to_be_bytes());
            p[6..8].copy_from_slice(
                &(((n * chunk / 8) as u16) | if n + 1 < total { 0x2000 } else { 0 }).to_be_bytes(),
            );
            trames_tcpip_core::wire::ip::fill_v4_checksum(&mut p).expect("IPv4 header");
            p.extend_from_slice(data);
            out.push(p);
        }
    } else {
        let chunk = (mtu.checked_sub(48)? / 8) * 8;
        if chunk == 0 {
            return None;
        }
        let chunks = packet[40..].chunks(chunk);
        let total = chunks.len();
        for (n, data) in chunks.enumerate() {
            let mut p = packet[..40].to_vec();
            p[6] = 44;
            p[4..6].copy_from_slice(&((8 + data.len()) as u16).to_be_bytes());
            p.extend_from_slice(&[packet[6], 0]);
            p.extend_from_slice(&(((n * chunk) as u16) | u16::from(n + 1 < total)).to_be_bytes());
            p.extend_from_slice(&serial.to_be_bytes());
            p.extend_from_slice(data);
            out.push(p);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fragments(v6: bool) -> (Vec<u8>, Vec<Vec<u8>>) {
        if v6 {
            let mut original = vec![0; 3040];
            original[0] = 0x60;
            original[4..6].copy_from_slice(&3000u16.to_be_bytes());
            original[6] = 17;
            original[7] = 64;
            original[8..24].copy_from_slice(&super::super::v6(2).octets());
            original[24..40].copy_from_slice(&super::super::v6(3).octets());
            for (i, b) in original[40..].iter_mut().enumerate() {
                *b = (i % 251) as u8;
            }
            let parts = fragment_link(original.clone(), MTU, 1).unwrap();
            (original, parts)
        } else {
            let mut original = vec![0; 3020];
            original[0] = 0x45;
            original[2..4].copy_from_slice(&3020u16.to_be_bytes());
            original[4..6].copy_from_slice(&123u16.to_be_bytes());
            original[8] = 64;
            original[9] = 17;
            original[12..16].copy_from_slice(&super::super::v4(2).octets());
            original[16..20].copy_from_slice(&super::super::v4(3).octets());
            for (i, b) in original[20..].iter_mut().enumerate() {
                *b = (i % 251) as u8;
            }
            trames_tcpip_core::wire::ip::fill_v4_checksum(&mut original).expect("IPv4 header");
            let mut frames = Vec::new();
            for (i, chunk) in original[20..].chunks(1480).enumerate() {
                let mut p = original[..20].to_vec();
                p[2..4].copy_from_slice(&((chunk.len() + 20) as u16).to_be_bytes());
                let bits = (i * 1480 / 8) as u16 | if (i + 1) * 1480 < 3000 { 0x2000 } else { 0 };
                p[6..8].copy_from_slice(&bits.to_be_bytes());
                p.extend_from_slice(chunk);
                trames_tcpip_core::wire::ip::fill_v4_checksum(&mut p).expect("IPv4 header");
                frames.push(p);
            }
            (original, frames)
        }
    }
    #[test]
    fn fabric_tracks_idle_filter_and_gateway_reassembly() {
        let fabric = Fabric::new().unwrap();
        let network = fabric.environment(2, crate::NetworkMode::Full).unwrap();
        let mut inner = fabric.0.borrow_mut();
        let id = network.0.key;
        let (_, frames) = fragments(false);
        let node = inner.nodes.get_mut(&id).unwrap();
        node.dirty = false;
        assert!(node.filter_rx.receive_packet(frames[0].clone()));
        let deadline = node.fragment_deadline().unwrap();
        let (_, frames) = fragments(true);
        assert!(node.gateway_rx.receive_packet(frames[0].clone()));
        assert!(Fabric::protocol_delay(&mut inner).is_some_and(|d| d <= Duration::from_secs(30)));
        let node = inner.nodes.get_mut(&id).unwrap();
        node.expire_fragments(deadline);
        let later = node.fragment_deadline().unwrap();
        assert!(later > deadline);
        node.expire_fragments(later);
        assert!(node.fragment_deadline().is_none());
    }
    #[test]
    fn bridge_deadline_uses_namespace_ipv6_timeout_and_retires_idle_fragments() {
        let settings = Arc::new(crate::IpSettings::new());
        let bridge = crate::ethernet::BridgeFragments::new(settings.clone());
        settings.set(crate::IpSysctl::Ipv6FragmentTime, 3).unwrap();
        let now = Instant::now();
        for v6 in [true, false] {
            let (_, frags) = fragments(v6);
            let packet = crate::ethernet::Frame::build(
                [2; 6],
                [4; 6],
                if v6 { 0x86dd } else { 0x0800 },
                &frags[0],
            );
            assert!(bridge.defragment(1, packet).is_none());
        }
        let deadline = bridge.deadline().unwrap();
        assert!(deadline >= now + Duration::from_secs(3));
        assert!(deadline <= Instant::now() + Duration::from_secs(3));
        bridge.expire(deadline);
        let later = bridge.deadline().unwrap();
        assert!(later >= now + Duration::from_secs(30));
        bridge.expire(later);
        assert!(bridge.deadline().is_none());
    }
    #[test]
    fn bridge_reassembly_isolated_by_ingress_and_forgets_only_the_retired_link() {
        use crate::ethernet::{BridgeFragments, Frame};
        for v6 in [false, true] {
            let (original, frames) = fragments(v6);
            let switch = BridgeFragments::default();
            let make = |i: usize| {
                Frame::build([2; 6], [4; 6], if v6 { 0x86dd } else { 0x0800 }, &frames[i])
                    .with_mark(i as u32 + 42)
            };
            assert!(switch.defragment(1, make(0)).is_none());
            assert!(switch.defragment(2, make(0)).is_none());
            switch.forget(1);
            for i in (1..frames.len()).rev() {
                assert!(switch.defragment(1, make(i)).is_none());
                let result = switch.defragment(2, make(i));
                if i == 1 {
                    let (frame, was_fragmented) = result.unwrap();
                    assert!(was_fragmented);
                    assert_eq!(frame.1, 42);
                    assert_eq!(frame.payload(), original);
                } else {
                    assert!(result.is_none());
                }
            }
            assert_eq!(switch.defragment(1, make(0)).unwrap().0.payload(), original);
        }
    }
    #[test]
    fn reordered_fragments_complete_and_overlap_poisons_datagram() {
        for v6 in [false, true] {
            let (original, frames) = fragments(v6);
            let mut port = Port::default();
            for f in frames.iter().rev() {
                assert!(port.receive_packet(f.clone()));
            }
            assert_eq!(port.rx.pop_front().unwrap().0, original);
            assert_eq!(port.fragments.len(), 0);
            let mut port = Port::default();
            assert!(port.receive_packet(frames[0].clone()));
            assert!(!port.receive_packet(frames[0].clone()));
            for f in &frames[1..] {
                assert!(!port.receive_packet(f.clone()));
            }
            assert!(port.rx.is_empty());
            assert!(port.fragments.poisoned());
        }
    }
    #[test]
    fn ipv6_atomic_fragment_does_not_replace_an_incomplete_datagram() {
        let (original, frames) = fragments(true);
        let mut port = Port::default();
        let start = Instant::now();
        assert!(port.receive_marked(frames[0].clone(), 5, 17, Some(start)));
        let deadline = port.fragments.deadline();
        let mut atomic = frames[0].clone();
        atomic[42..44].fill(0);
        atomic[48..].fill(0x5a);
        assert!(port.receive_marked(atomic, 5, 33, Some(start)));
        let (packet, ingress, mark, _) = port.rx.pop_front().unwrap();
        assert_eq!((ingress, mark), (5, 33));
        assert_eq!(packet[6], 17);
        assert_eq!(packet.len(), frames[0].len() - 8);
        assert!(packet[40..].iter().all(|b| *b == 0x5a));
        assert_eq!(port.fragments.deadline(), deadline);
        for part in &frames[1..] {
            assert!(port.receive_marked(part.clone(), 5, 42, Some(start)));
        }
        assert_eq!(port.rx.pop_front().unwrap(), (original, 5, 17, 0));
        assert_eq!(port.fragments.deadline(), None);
    }

    #[test]
    fn updating_spans_preserves_the_first_deadline_and_charges_just_once() {
        for v6 in [false, true] {
            let (_, frames) = fragments(v6);
            let mut port = Port::default();
            let start = Instant::now();
            let later = start + Duration::from_secs(2);
            assert!(port.receive_marked(frames[1].clone(), 3, 13, Some(start)));
            let first = port.fragments.deadline().unwrap();
            assert!(port.receive_marked(frames[0].clone(), 3, 11, Some(later)));
            assert!(port.receive_marked(frames[0].clone(), 4, 12, Some(later)));
            assert_eq!(port.fragments.deadline(), Some(first));
            port.fragments.assert_accounting();
            port.fragments.expire(first);
            assert_eq!(port.fragments.len(), 1);
            assert_eq!(
                port.fragments.deadline(),
                Some(first + Duration::from_secs(2))
            );
            port.fragments.assert_accounting();
            for part in &frames[1..] {
                assert!(port.receive_marked(part.clone(), 4, 33, Some(first)));
            }
            assert_eq!(port.rx.pop_front().unwrap().2, 12);
            port.fragments.assert_accounting();
            assert!(port.fragments.deadline().is_none());
        }
    }

    #[test]
    fn fragment_pressure_evicts_incomplete_datagrams_and_recovers() {
        for v6 in [false, true] {
            let (original, frames) = fragments(v6);
            let mut port = Port::default();
            let set_id = |mut p: Vec<u8>, id: u32| {
                if v6 {
                    p[44..48].copy_from_slice(&id.to_be_bytes());
                } else {
                    p[4..6].copy_from_slice(&(id as u16).to_be_bytes());
                    trames_tcpip_core::wire::ip::fill_v4_checksum(&mut p).expect("IPv4 header");
                }
                p
            };
            // Lose the last fragment of many unrelated datagrams. Neither
            // pressure nor an overlap-poisoned entry may close admission.
            for id in 0..4096 {
                assert!(port.receive_packet(set_id(frames[0].clone(), id)));
                assert!(!port.receive_packet(set_id(frames[0].clone(), id)));
                assert!(port.fragments.within_budget());
            }
            assert!(port.fragments.len() < 4096);
            port.fragments.assert_accounting();
            for frame in &frames {
                assert!(port.receive_packet(set_id(frame.clone(), 5000)));
            }
            let mut expected = original;
            if !v6 {
                expected[4..6].copy_from_slice(&5000u16.to_be_bytes());
                trames_tcpip_core::wire::ip::fill_v4_checksum(&mut expected).expect("IPv4 header");
            }
            assert_eq!(port.rx.pop_front().unwrap().0, expected);
        }
    }
    #[test]
    fn incomplete_fragments_expire_and_queues_are_bounded() {
        for v6 in [false, true] {
            let (_, frames) = fragments(v6);
            let mut port = Port::default();
            assert!(port.receive_packet(frames[0].clone()));
            let now = Instant::now();
            port.fragments.expire(now + Duration::from_secs(31));
            assert_eq!(port.fragments.len(), usize::from(v6));
            port.fragments.expire(now + Duration::from_secs(61));
            assert_eq!(port.fragments.len(), 0);
            assert!(port.receive_packet(frames[1].clone()));
            assert!(port.rx.is_empty());
            assert_eq!(port.fragments.len(), 1);
            let (original, _) = fragments(false);
            let small = original[..20].to_vec();
            let mut small = small;
            small[2..4].copy_from_slice(&20u16.to_be_bytes());
            trames_tcpip_core::wire::ip::fill_v4_checksum(&mut small).expect("IPv4 header");
            for _ in 0..QUEUE {
                assert!(port.receive_packet(small.clone()));
            }
            assert!(!port.receive_packet(small));
        }
    }
}
