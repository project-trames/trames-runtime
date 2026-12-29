// SPDX-License-Identifier: GPL-3.0-or-later
//! Private UDP segmentation. Each record represents complete datagrams,
//! with an explicit segment size even when the whole run fits the MTU.
use super::*;
use trames_tcpip_core::device::{UdpBurst, UdpSegments};

pub(crate) const USO: u8 = 5;

pub(crate) fn external(tuple: Tuple) -> bool {
    [tuple.source, tuple.destination].iter().all(|addr| {
        let ip = addr.ip();
        !matches!(addr.port(), 0 | 53)
            && !crate::virtualnet::gateway_ip(ip)
            && !ip.is_unspecified()
            && !ip.is_multicast()
            && !matches!(ip, core::net::IpAddr::V4(a) if a.is_broadcast())
    })
}

pub(crate) fn header(protocol: u16, size: u16) -> [u8; HEADER] {
    let mut tag = [0; HEADER];
    tag[1] = USO;
    let start: u16 = if protocol == 0x0800 { 42 } else { 62 };
    tag[2..4].copy_from_slice(&start.to_le_bytes());
    tag[4..6].copy_from_slice(&size.to_le_bytes());
    tag
}

/// Validate against immutable bytes, never a descriptor length alone.
pub(crate) fn parse<'a>(
    eth: &[u8; 14],
    ip: &'a [u8],
    tag: &[u8],
) -> Option<(UdpSegments<'a>, u16)> {
    if ip.len() > GSO_IP || tag.len() != HEADER {
        return None;
    }
    let size = u16::from_le_bytes([tag[4], tag[5]]);
    let group = UdpSegments::parse(ip, size).ok()?;
    let protocol: u16 = if group.source().is_ipv4() {
        0x0800
    } else {
        0x86dd
    };
    if group.packet_size() > 1500
        || eth[12..] != protocol.to_be_bytes()
        || header(protocol, size) != tag
        || !external(Tuple {
            source: group.source(),
            destination: group.destination(),
        })
    {
        return None;
    }
    Some((group, size))
}

pub(super) struct Pending {
    first: EthernetFrame,
    burst: Option<UdpBurst>,
}

impl Pending {
    fn push(&mut self, next: &EthernetFrame) -> bool {
        if self.first.1 != next.1 || self.first.0[..14] != next.0[..14] {
            return false;
        }
        if let Some(run) = &mut self.burst {
            return run.try_push(next.payload());
        }
        self.burst = UdpBurst::from_pair(self.first.payload(), next.payload(), GSO_IP);
        self.burst.is_some()
    }
}

impl Pair {
    // Reuse the first frame for a singleton. A flush, control frame or
    // incompatible packet ends the run without waiting for more work.
    pub(super) fn send_udp(&mut self, frame: EthernetFrame) -> usize {
        if self.udp_tx.as_mut().is_some_and(|run| run.push(&frame)) {
            return 0;
        }
        let dropped = self.flush_udp();
        self.udp_tx = Some(Pending {
            first: frame,
            burst: None,
        });
        dropped
    }
    pub(super) fn flush_udp(&mut self) -> usize {
        let Some(Pending { first, burst }) = self.udp_tx.take() else {
            return 0;
        };
        let Some(run) = burst else {
            return self.submit(first, [0; HEADER]);
        };
        let packets = run.segments();
        let (ip, size) = run.finish();
        let protocol = first.outer_protocol();
        self.send_parts(
            first.source(),
            first.destination(),
            protocol,
            &ip,
            header(protocol, size),
        ) * packets
    }
}
impl Nic {
    pub(crate) fn udp_enabled(&self) -> bool {
        self.private_udp && self.events.is_some()
    }
    /// Only used after revalidating the route of a stack-generated record.
    pub(crate) fn send_private_udp(
        &mut self,
        ip: &[u8],
        size: u16,
        flow: Tuple,
        segments: usize,
    ) -> usize {
        let source = [2, 0x54, 0x72, 0x61, 0, self.id];
        let destination = [2, 0x54, 0x72, 0x61, 0, 1];
        let protocol = if flow.source.is_ipv4() {
            0x0800
        } else {
            0x86dd
        };
        let index = flow_owner(self.queue_pairs(), 17, flow);
        self.send_on(index, segments, |pair| {
            if size == 0 {
                pair.send_udp(EthernetFrame::build(source, destination, protocol, ip))
            } else {
                pair.flush_udp()
                    + segments
                        * pair.send_parts(source, destination, protocol, ip, header(protocol, size))
            }
        })
    }
}
