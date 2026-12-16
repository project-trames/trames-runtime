// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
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
    use smoltcp::wire::checksum;
    !checksum::combine(&[
        checksum::pseudo_header_v6(&src, &dst, protocol.into(), payload.len() as u32),
        checksum::data(payload),
    ])
}
pub(super) const MTU: usize = 1500;
const QUEUE: usize = 96;
pub(crate) mod reassembly;
use reassembly::{Fragment, Reassembly};
#[derive(Default)]
pub(crate) struct Port {
    pub rx: VecDeque<(Vec<u8>, u32, u32)>,
    pub tx: VecDeque<(Vec<u8>, Option<IpAddr>, u32)>,
    // Benchmark-only propagation, absent from production builds. The caller
    // drives the existing fabric; no timer or background thread is introduced.
    #[cfg(test)]
    pub(super) propagation: Duration,
    #[cfg(test)]
    delayed: VecDeque<(Instant, Vec<u8>, u32)>,
    next_raw_id: u16,
    serial: u32,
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
        smoltcp::wire::Ipv4Packet::new_unchecked(&mut packet).fill_checksum();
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
        self.tx.push_back((packet, route, mark));
        Ok(())
    }
    pub fn receive_packet(&mut self, p: Vec<u8>) -> bool {
        self.receive_on(p, 0)
    }
    pub(super) fn receive_on(&mut self, p: Vec<u8>, ingress: u32) -> bool {
        self.receive_marked(p, ingress, 0)
    }
    pub(crate) fn receive_marked(&mut self, p: Vec<u8>, ingress: u32, mark: u32) -> bool {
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
                match self.fragments.push(&fragment, Instant::now(), timeout) {
                    Err(()) => return false,
                    Ok(None) => return true,
                    Ok(Some(complete)) => complete.finish(),
                }
            }
        };
        self.rx.push_back((packet.0, ingress, packet.1));
        true
    }
}
pub(crate) struct Rx(Vec<u8>, u32);
pub(crate) struct Tx<'a>(&'a mut Port, u32);
impl RxToken for Rx {
    fn meta(&self) -> smoltcp::phy::PacketMeta {
        let mut meta = smoltcp::phy::PacketMeta::default();
        meta.ingress_index = self.1;
        meta
    }
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(&self.0)
    }
}
impl TxToken for Tx<'_> {
    fn set_meta(&mut self, meta: smoltcp::phy::PacketMeta) {
        self.1 = meta.mark;
    }
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut p = vec![0; len];
        let r = f(&mut p);
        if p.len() >= 44
            && p[0] >> 4 == 6
            && matches!(p[6], 6 | 17)
            && self.0.ip_settings.as_ref().is_some_and(|settings| {
                matches!(settings.get(crate::IpSysctl::AutoFlowLabels), 1 | 3)
            })
            && p[1] & 0x0f == 0
            && p[2..4] == [0, 0]
        {
            let label = trames_shared::flows::ipv6_label(p[6], &p[8..44]);
            smoltcp::wire::Ipv6Packet::new_unchecked(&mut p).set_flow_label(label);
        }
        // smoltcp implements IPv4 fragmentation; supply the missing IPv6 adapter.
        if len > MTU && p.first().is_some_and(|b| b >> 4 == 6) && len <= 65575 {
            let chunks = (len - 40).div_ceil(1448);
            if self.0.tx.len() + chunks <= QUEUE {
                self.0.serial = self.0.serial.wrapping_add(1);
                let id = self.0.serial;
                for (i, chunk) in p[40..].chunks(1448).enumerate() {
                    let mut fragment = p[..40].to_vec();
                    fragment[6] = 44;
                    fragment[4..6].copy_from_slice(&((chunk.len() + 8) as u16).to_be_bytes());
                    fragment.extend_from_slice(&[p[6], 0]);
                    let bits = (i * 1448) as u16 | u16::from(i + 1 < chunks);
                    fragment.extend_from_slice(&bits.to_be_bytes());
                    fragment.extend_from_slice(&id.to_be_bytes());
                    fragment.extend_from_slice(chunk);
                    self.0.tx.push_back((fragment, None, self.1));
                }
            }
        } else if (len <= MTU || len <= 65535 && p.first().is_some_and(|b| b >> 4 == 4))
            && self.0.tx.len() < QUEUE
        {
            self.0.tx.push_back((p, None, self.1));
        }
        r
    }
}
impl Device for Port {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx<'a>;
    fn receive(&mut self, _: smoltcp::time::Instant) -> Option<(Rx, Tx<'_>)> {
        if self.tx.len() == QUEUE {
            return None;
        }
        #[cfg(test)]
        if !self.propagation.is_zero() {
            let now = Instant::now();
            while let Some((packet, index, _)) = self.rx.pop_front() {
                self.delayed
                    .push_back((now + self.propagation, packet, index));
            }
            if !self.delayed.front().is_some_and(|(due, _, _)| *due <= now) {
                return None;
            }
            let (_, packet, index) = self.delayed.pop_front().unwrap();
            return Some((Rx(packet, index), Tx(self, 0)));
        }
        let (p, index, _) = self.rx.pop_front()?;
        Some((Rx(p, index), Tx(self, 0)))
    }
    fn transmit(&mut self, _: smoltcp::time::Instant) -> Option<Tx<'_>> {
        (self.tx.len() < QUEUE).then_some(Tx(self, 0))
    }
    fn capabilities(&self) -> DeviceCapabilities {
        let mut c = DeviceCapabilities::default();
        c.medium = Medium::Ip;
        c.max_transmission_unit = MTU;
        c
    }
}
pub(crate) use trames_shared::flows::Tuple;
pub(crate) struct Header {
    pub tuple: Tuple,
    pub protocol: u8,
    pub offset: usize,
    pub first: bool,
}
pub(crate) fn header(p: &[u8]) -> Option<Header> {
    parse_header(p, true)
}
// A rule can repair the IPv4 checksum in a subsequent expression.
pub(crate) fn header_after_write(p: &[u8]) -> Option<Header> {
    parse_header(p, false)
}
fn parse_header(p: &[u8], verify_checksum: bool) -> Option<Header> {
    let (src, dst, proto, offset, first) = match p.first()? >> 4 {
        4 => {
            if p.len() < 20 {
                return None;
            }
            let n = ((p[0] & 15) * 4) as usize;
            if n < 20 || p.len() < n || p.len() != u16::from_be_bytes([p[2], p[3]]) as usize {
                return None;
            }
            let packet = smoltcp::wire::Ipv4Packet::new_checked(p).ok()?;
            if verify_checksum && !packet.verify_checksum() {
                return None;
            }
            (
                IpAddr::V4(Ipv4Addr::new(p[12], p[13], p[14], p[15])),
                IpAddr::V4(Ipv4Addr::new(p[16], p[17], p[18], p[19])),
                p[9],
                n,
                u16::from_be_bytes([p[6], p[7]]) & 0x1fff == 0,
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
    })
}
pub(crate) fn valid_transport(p: &[u8]) -> bool {
    let Some(h) = header(p) else {
        return false;
    };
    if !h.first {
        return false;
    }
    let (source, dest) = (
        smoltcp::wire::IpAddress::from(h.tuple.source.ip()),
        smoltcp::wire::IpAddress::from(h.tuple.destination.ip()),
    );
    let b = &p[h.offset..];
    match h.protocol {
        6 => smoltcp::wire::TcpPacket::new_checked(b)
            .is_ok_and(|p| p.verify_checksum(&source, &dest)),
        17 => smoltcp::wire::UdpPacket::new_checked(b)
            .is_ok_and(|p| p.verify_checksum(&source, &dest)),
        1 => smoltcp::wire::Icmpv4Packet::new_checked(b).is_ok_and(|p| p.verify_checksum()),
        58 => {
            if let (IpAddr::V6(s), IpAddr::V6(d)) = (h.tuple.source.ip(), h.tuple.destination.ip())
            {
                b.len() >= 4 && raw_v6_checksum(s, d, 58, b) == 0
            } else {
                false
            }
        }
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
            smoltcp::wire::Ipv4Packet::new_unchecked(&mut p).fill_checksum();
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
            let mut port = Port::default();
            Tx(&mut port, 0).consume(original.len(), |b| b.copy_from_slice(&original));
            (
                original,
                port.tx.into_iter().map(|(packet, _, _)| packet).collect(),
            )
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
            smoltcp::wire::Ipv4Packet::new_unchecked(&mut original).fill_checksum();
            let mut frames = Vec::new();
            for (i, chunk) in original[20..].chunks(1480).enumerate() {
                let mut p = original[..20].to_vec();
                p[2..4].copy_from_slice(&((chunk.len() + 20) as u16).to_be_bytes());
                let bits = (i * 1480 / 8) as u16 | if (i + 1) * 1480 < 3000 { 0x2000 } else { 0 };
                p[6..8].copy_from_slice(&bits.to_be_bytes());
                p.extend_from_slice(chunk);
                smoltcp::wire::Ipv4Packet::new_unchecked(&mut p).fill_checksum();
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
    fn fragment_pressure_evicts_incomplete_datagrams_and_recovers() {
        for v6 in [false, true] {
            let (original, frames) = fragments(v6);
            let mut port = Port::default();
            let set_id = |mut p: Vec<u8>, id: u32| {
                if v6 {
                    p[44..48].copy_from_slice(&id.to_be_bytes());
                } else {
                    p[4..6].copy_from_slice(&(id as u16).to_be_bytes());
                    smoltcp::wire::Ipv4Packet::new_unchecked(&mut p).fill_checksum();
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
            for frame in &frames {
                assert!(port.receive_packet(set_id(frame.clone(), 5000)));
            }
            let mut expected = original;
            if !v6 {
                expected[4..6].copy_from_slice(&5000u16.to_be_bytes());
                smoltcp::wire::Ipv4Packet::new_unchecked(&mut expected).fill_checksum();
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
            smoltcp::wire::Ipv4Packet::new_unchecked(&mut small).fill_checksum();
            for _ in 0..QUEUE {
                assert!(port.receive_packet(small.clone()));
            }
            assert!(!port.receive_packet(small));
        }
    }
}
