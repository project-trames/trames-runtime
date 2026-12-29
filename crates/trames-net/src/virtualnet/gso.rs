// SPDX-License-Identifier: GPL-3.0-or-later
//! TCP and UDP segmentation for the private, terminating virtio gateway only.
//! GSO is never inferred from a large raw IP datagram. Only the protocol
//! engine can tag a transmission, and only the negotiated NIC can return one.
//! Unlike the in-fabric typed link, a VM crossing always verifies checksums.
mod datagrams;
use super::*;
use crate::ethernet::{Action, Frame, Mac};
use trames_tcpip_core::{
    device::{segment_tcp, PacketMeta},
    iface::TcpIngress,
};

pub(super) const ROUTER: Mac = [2, 0x54, 0x72, 0x61, 0, 1];
const fn mac(id: u8) -> Mac {
    [2, 0x54, 0x72, 0x61, 0, id]
}

#[derive(Clone, Copy)]
pub(super) enum Device {
    Guest(u8),
    #[cfg(not(target_os = "none"))]
    Gateway(u8),
}
impl Device {
    pub(super) fn limit(self, local: SocketAddr, peer: SocketAddr) -> usize {
        let (id, guest, remote) = match self {
            Self::Guest(id) => (id, local.ip(), peer.ip()),
            #[cfg(not(target_os = "none"))]
            Self::Gateway(id) => (id, peer.ip(), local.ip()),
        };
        if (guest == IpAddr::V4(v4(id)) || guest == IpAddr::V6(v6(id)))
            && (!private_ip(remote) || router_ip(remote))
            && !remote.is_loopback()
            && !remote.is_multicast()
        {
            crate::virtio::GSO_IP
        } else {
            0
        }
    }
}

impl Node {
    // Revalidate immediately before delivery. An observer can be installed
    // while the packet is in flight, after it left the opposite transport engine.
    fn gateway_path(
        &mut self,
        flow: crate::conntrack::Key,
        now: Tick,
    ) -> Option<crate::netdev::TransportPath> {
        if !self.raw.is_empty() || self.packet_endpoint() {
            return None;
        }
        let owner = self.owner.upgrade()?;
        if !matches!(owner.mode, NetworkMode::Outbound | NetworkMode::Full) || owner.finished.get()
        {
            return None;
        }
        let t = flow.tuple;
        if Device::Guest(self.id).limit(t.source, t.destination) == 0 {
            return None;
        }
        if flow.protocol == 6 {
            let h = self.sockets.tcp_flow(now, t.source, t.destination, 2)?;
            if !self.sockets.get::<tcp::Socket>(h).can_aggregate() {
                return None;
            }
        } else if flow.protocol != 17 || !crate::virtio::udp::external(t) {
            return None;
        }
        owner
            .routing
            .get()?
            .transport_path(flow, Some((self.id, 1)), Instant::now())
    }
}

use trames_tcpip_core::time::Instant as Tick;
impl Inner {
    pub(super) fn private_gateway(&self) -> Option<u8> {
        let link = self.external.as_ref()?;
        (link.private_tcp_gso()
            && link.owns_gateway()
            && !link.nat
            && self.drop_every == 0
            && self.corrupt_every == 0)
            .then(|| link.local_id())
    }

    // Never let an aggregate fall through to ordinary IP fragmentation.
    // Reinsert the original logical segments in order if the route changed.
    pub(super) fn send_tcp_batch(&mut self, source: u64, mss: u16, p: Vec<u8>, time: Instant) {
        if let Some(batch) = crate::virtio::TcpBatch::parse(&p).filter(|b| b.mss == mss) {
            let segments = batch.segments();
            let bytes = batch.ip_bytes(&p);
            if source == 0 {
                #[cfg(not(target_os = "none"))]
                if let Some(Device::Gateway(id)) = self.gateway.node.port.offload {
                    if let Some(peer) = self
                        .nodes
                        .values_mut()
                        .find(|n| n.id == id && n.packet_endpoint())
                    {
                        if !peer.port.receive_batch(p, 2, mss) {
                            self.stats.dropped += segments
                        }
                        self.stats.packets += segments;
                        return;
                    }
                }
            } else if let Some(id) = self.private_gateway() {
                let now = self.now();
                if let Some(node) = self.nodes.get_mut(&source).filter(|n| n.id == id) {
                    if let Some(path) = node.gateway_path(batch.flow, now) {
                        path.record_traffic(time);
                        path.account(bytes, segments, true);
                        node.links[1].tx_packets += segments;
                        node.links[1].tx_bytes += bytes;
                        self.stats.packets += segments;
                        let drops = self.external.as_mut().unwrap().send_tcp_parts(
                            mac(id),
                            ROUTER,
                            batch.protocol,
                            &p,
                        );
                        self.stats.dropped += drops as u64 * segments;
                        self.offload_stats.tcp_batches += 1;
                        self.offload_stats.tcp_aggregates += 1;
                        self.offload_stats.tcp_segments += segments;
                        self.offload_stats.tcp_payload_bytes += batch.payload as u64;
                        return;
                    }
                }
            }
        }
        match segment_tcp(&p, mss) {
            Ok(parts) => {
                for bytes in parts.into_iter().rev() {
                    self.transit.push_front(TransitPacket::outgoing(
                        source,
                        packet::Outgoing {
                            bytes,
                            route: None,
                            mark: 0,
                            segmentation: None,
                        },
                    ));
                }
            }
            Err(_) => self.stats.dropped += 1,
        }
    }

    pub(super) fn receive_private_tcp(
        &mut self,
        view: &crate::netdev::View,
        id: u8,
        frame: Frame,
        now: Tick,
    ) {
        let ip = frame.payload();
        let mss = if frame.0.len() > packet::MTU + 14 {
            let Some(batch) = crate::virtio::TcpBatch::parse(ip) else {
                self.stats.dropped += 1;
                return;
            };
            batch.mss
        } else {
            0
        };
        // A short final segment or pure ACK can precede a whole run of
        // aggregates. Apply the very same receipt, route and observer
        // checks to all of them. Untagged control stays on the L2 path.
        let meta = PacketMeta {
            ingress_index: 2,
            tcp_segment_size: mss,
            ..Default::default()
        };
        let record = TcpIngress::parse(ip, meta).ok().filter(|record| {
            frame.source() == ROUTER
                && frame.destination() == mac(id)
                && frame.outer_protocol()
                    == if record.source().is_ipv4() {
                        0x0800
                    } else {
                        0x86dd
                    }
        });
        let Some(record) = record else {
            if mss == 0 {
                self.queue_frames(view, [Action::Receive(view.namespace, 2, frame)]);
            } else {
                self.stats.dropped += 1;
            }
            return;
        };
        let flow = crate::conntrack::Key {
            protocol: 6,
            tuple: Tuple {
                source: record.destination(),
                destination: record.source(),
            },
        };
        // Never move data ahead of a control packet waiting for L3 input.
        if self.transit.is_empty() && self.ethernet.is_empty() && self.private_gateway() == Some(id)
        {
            if let Some(node) = self.nodes.values_mut().find(|n| n.id == id) {
                if let Some(path) = node.gateway_path(flow, now) {
                    let bytes = record.ip_bytes() as u64;
                    let segments = record.segments() as u64;
                    path.record_traffic(Instant::now());
                    path.account(bytes, segments, false);
                    node.links[1].tx_bytes += bytes;
                    node.links[1].tx_packets += segments;
                    node.links[1].rx_bytes += bytes;
                    node.links[1].rx_packets += segments;
                    self.stats.packets += segments;
                    // The external turn is bounded to 64 records. Use its
                    // clock for both input and the subsequent output poll.
                    // Preserve FIFO order behind ordinary packets and any
                    // receiver that now needs the per-segment path.
                    if node.port.rx.is_empty()
                        && node.port.tx.len() < packet::QUEUE
                        && node.iface.receive_tcp(now, &mut node.sockets, record)
                    {
                        node.dirty = true;
                    } else if !node.port.receive_batch(ip.to_vec(), 2, mss) {
                        self.stats.dropped += segments
                    }
                    return;
                }
            }
        }
        if mss == 0 {
            self.queue_frames(view, [Action::Receive(view.namespace, 2, frame)]);
            return;
        }
        match segment_tcp(ip, mss) {
            Ok(parts) => self.queue_frames(
                view,
                parts.into_iter().map(|p| {
                    Action::Receive(
                        view.namespace,
                        2,
                        Frame::build(ROUTER, mac(id), frame.outer_protocol(), &p),
                    )
                }),
            ),
            Err(_) => self.stats.dropped += 1,
        }
    }
}
