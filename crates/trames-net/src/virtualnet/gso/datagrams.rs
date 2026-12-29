// SPDX-License-Identifier: GPL-3.0-or-later
//! The first exchange always takes the ordinary packet path. A route edit
//! or a newly attached observer can withdraw the grant at any turn.
use super::*;
use trames_tcpip_core::device::UdpSegments;

struct Datagrams {
    tuple: Tuple,
    bytes: u64,
    count: u64,
}

impl Datagrams {
    fn single(ip: &[u8], h: &packet::Header) -> Option<Self> {
        let offset = if h.tuple.source.is_ipv4() { 20 } else { 40 };
        if h.protocol != 17
            || h.fragmented
            || h.offset != offset
            || ip.len() > packet::MTU
            || ip.len() < offset + 8
            || ip[offset + 6..offset + 8] == [0, 0]
            || usize::from(u16::from_be_bytes([ip[offset + 4], ip[offset + 5]]))
                != ip.len() - offset
            || !packet::valid_transport_after_header(ip, h)
        {
            return None;
        }
        Some(Self {
            tuple: h.tuple,
            bytes: ip.len() as u64,
            count: 1,
        })
    }
    fn group(group: &UdpSegments<'_>) -> Self {
        Self {
            tuple: Tuple {
                source: group.source(),
                destination: group.destination(),
            },
            bytes: group.ip_bytes() as u64,
            count: group.payloads().len() as u64,
        }
    }
    fn flow(&self, tx: bool) -> crate::conntrack::Key {
        crate::conntrack::Key {
            protocol: 17,
            tuple: if tx {
                self.tuple
            } else {
                Tuple {
                    source: self.tuple.destination,
                    destination: self.tuple.source,
                }
            },
        }
    }
}

impl Inner {
    pub(in crate::virtualnet) fn send_udp_single(
        &mut self,
        source: u64,
        ip: &[u8],
        header: &packet::Header,
        time: Instant,
    ) -> bool {
        Datagrams::single(ip, header)
            .is_some_and(|d| self.try_send_udp(source, ip, 0, d, time).is_some())
    }

    fn try_send_udp(
        &mut self,
        source: u64,
        ip: &[u8],
        size: u16,
        d: Datagrams,
        time: Instant,
    ) -> Option<()> {
        if !self.ethernet.is_empty() || ip.len() > crate::virtio::GSO_IP {
            return None;
        }
        let id = self.private_gateway()?;
        let now = self.now();
        let link::Uplink::Nic(nic) = &mut self.external.as_mut()?.link else {
            return None;
        };
        if !nic.udp_enabled() {
            return None;
        }
        let node = self.nodes.get_mut(&source).filter(|n| n.id == id)?;
        let path = node.gateway_path(d.flow(true), now)?;
        path.record_traffic(time);
        path.account(d.bytes, d.count, true);
        node.links[1].tx_packets += d.count;
        node.links[1].tx_bytes += d.bytes;
        self.stats.packets += d.count;
        self.stats.dropped += nic.send_private_udp(ip, size, d.tuple, d.count as usize) as u64;
        if size != 0 {
            self.offload_stats.udp_tx_aggregates += 1;
            self.offload_stats.udp_tx_datagrams += d.count;
        } else {
            self.offload_stats.udp_tx_single += 1;
        }
        Some(())
    }

    pub(in crate::virtualnet) fn send_udp_batch(
        &mut self,
        source: u64,
        size: u16,
        ip: Vec<u8>,
        mark: u32,
        time: Instant,
    ) {
        let Ok(group) = UdpSegments::parse(&ip, size) else {
            self.stats.dropped += 1;
            return;
        };
        if mark == 0
            && group.packet_size() <= packet::MTU
            && self
                .try_send_udp(source, &ip, size, Datagrams::group(&group), time)
                .is_some()
        {
            return;
        }
        // Reinsert before the following datagram. This also preserves
        // marks and per-packet observer semantics on a queued retry.
        for bytes in group.packets().rev() {
            self.transit.push_front(TransitPacket::outgoing(
                source,
                packet::Outgoing {
                    bytes,
                    route: None,
                    mark,
                    segmentation: None,
                },
            ));
        }
    }

    pub(in crate::virtualnet) fn receive_private_udp(
        &mut self,
        view: &crate::netdev::View,
        id: u8,
        frame: Frame,
        size: u16,
        now: Tick,
    ) {
        let ip = frame.payload();
        let group = if size == 0 {
            None
        } else if let Ok(g) = UdpSegments::parse(ip, size) {
            Some(g)
        } else {
            self.stats.dropped += 1;
            return;
        };
        if self.transit.is_empty()
            && self.ethernet.is_empty()
            && frame.1 == 0
            && frame.source() == ROUTER
            && frame.destination() == mac(id)
            && self.private_gateway() == Some(id)
        {
            let d = match &group {
                Some(g) => Some(Datagrams::group(g)),
                None => packet::header(ip).and_then(|h| Datagrams::single(ip, &h)),
            };
            if let Some(d) = d {
                if frame.outer_protocol()
                    == if d.tuple.source.is_ipv4() {
                        0x0800
                    } else {
                        0x86dd
                    }
                    && self.try_receive_udp(id, ip, size, d, now).is_some()
                {
                    return;
                }
            }
        }
        let Some(group) = group else {
            self.queue_frames(view, [Action::Receive(view.namespace, 2, frame)]);
            return;
        };
        self.queue_frames(
            view,
            group.packets().map(|p| {
                Action::Receive(
                    view.namespace,
                    2,
                    Frame::build(
                        frame.source(),
                        frame.destination(),
                        frame.outer_protocol(),
                        &p,
                    )
                    .with_mark(frame.1),
                )
            }),
        );
    }

    fn try_receive_udp(
        &mut self,
        id: u8,
        ip: &[u8],
        size: u16,
        d: Datagrams,
        now: Tick,
    ) -> Option<()> {
        let node = self.nodes.values_mut().find(|n| n.id == id)?;
        let path = node.gateway_path(d.flow(false), now)?;
        path.record_traffic(Instant::now());
        path.account(d.bytes, d.count, false);
        node.links[1].tx_bytes += d.bytes;
        node.links[1].tx_packets += d.count;
        node.links[1].rx_bytes += d.bytes;
        node.links[1].rx_packets += d.count;
        self.stats.packets += d.count;
        // The interface rechecks GRO opt-in, filters and raw sockets at
        // delivery. A plain UDP socket sees individual datagrams.
        if node.port.rx.len() < packet::QUEUE {
            if size != 0 {
                self.offload_stats.udp_rx_aggregates += 1;
                self.offload_stats.udp_rx_datagrams += d.count;
            } else {
                self.offload_stats.udp_rx_single += 1;
            }
            node.port.rx.push_back((
                ip.to_vec(),
                PacketMeta {
                    ingress_index: 2,
                    udp_segment_size: size,
                    ..Default::default()
                },
            ));
        } else {
            self.stats.dropped += d.count;
        }
        Some(())
    }
}
