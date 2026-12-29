// SPDX-License-Identifier: GPL-3.0-or-later
//! Drives internal Ethernet on the original fabric transaction, never a broker.
use super::*;
use crate::ethernet::{Action, Frame};
impl Inner {
    pub(super) fn queue_frames(
        &mut self,
        view: &crate::netdev::View,
        actions: impl IntoIterator<Item = Action>,
    ) {
        Self::extend_frames(&mut self.ethernet, view, actions);
    }
    fn extend_frames(
        queue: &mut VecDeque<(crate::netdev::View, Action)>,
        view: &crate::netdev::View,
        actions: impl IntoIterator<Item = Action>,
    ) {
        queue.extend(
            actions
                .into_iter()
                .take(1024usize.saturating_sub(queue.len()))
                .map(|a| (view.clone(), a)),
        );
    }
    fn node_key(&self, view: &crate::netdev::View, ns: u64) -> Option<u64> {
        self.nodes.iter().find_map(|(&key, n)| {
            n.owner.upgrade().and_then(|o| {
                o.routing.get().and_then(|r| {
                    (r.namespace == ns && Arc::ptr_eq(&r.graph, &view.graph)).then_some(key)
                })
            })
        })
    }
    pub(super) fn ethernet_timers(&mut self, now: Instant) {
        for owner in self.nodes.values().filter_map(|node| node.owner.upgrade()) {
            let Some(view) = owner.routing.get() else {
                continue;
            };
            let graph = view.graph.read().unwrap();
            graph.retire_packet_blocks(view.namespace, &mut self.notifications);
            let actions = graph.ethernet_timers(view.namespace, now);
            drop(graph);
            Self::extend_frames(&mut self.ethernet, view, actions);
        }
    }
    pub(super) fn pump_ethernet(&mut self) {
        for _ in 0..4096 {
            let Some((view, action)) = self.ethernet.pop_front() else {
                break;
            };
            let outgoing = matches!(&action, Action::Send(..));
            match action {
                Action::Send(ns, index, frame) | Action::Receive(ns, index, frame) => {
                    let actions = view.graph.read().unwrap().ethernet_step(
                        ns,
                        index,
                        frame,
                        outgoing,
                        &mut self.notifications,
                    );
                    self.queue_frames(&view, actions);
                }
                Action::Local(ns, index, frame) => {
                    let (consumed, actions) = view
                        .graph
                        .read()
                        .unwrap()
                        .ethernet_endpoint(ns, index, &frame);
                    self.queue_frames(&view, actions);
                    if !consumed && self.transit.len() < 96 {
                        if let Some(key) = self.node_key(&view, ns) {
                            self.transit.push_back(TransitPacket {
                                segmentation: None,
                                node: key,
                                ingress: Some((index, frame.ingress_type(true))),
                                route: None,
                                source: frame.source(),
                                mark: frame.1,
                                bytes: frame.payload().to_vec(),
                            });
                        }
                    }
                }
                Action::NeighborFailed(ns, packet) => {
                    let Some(header) = packet::header(&packet) else {
                        continue;
                    };
                    if !header.first || header.protocol != 6 {
                        continue;
                    }
                    let Ok(syn) =
                        trames_tcpip_core::wire::transport::Tcp::parse(&packet[header.offset..])
                    else {
                        continue;
                    };
                    if !syn.has(trames_tcpip_core::wire::transport::SYN)
                        || syn.has(trames_tcpip_core::wire::transport::ACK)
                    {
                        continue;
                    }
                    let Some(key) = self.node_key(&view, ns) else {
                        continue;
                    };
                    let node = self.nodes.get_mut(&key).unwrap();
                    if node.iface.fail_unresolved_syn(
                        &mut node.sockets,
                        header.tuple.source,
                        header.tuple.destination,
                        syn.seq,
                    ) {
                        node.dirty = true;
                    }
                }
                Action::External(ns, index, frame) => self.external_frame(view, ns, index, frame),
            }
        }
        if let Some(link) = &mut self.external {
            self.stats.dropped += link.flush() as u64;
        }
    }
    fn external_frame(&mut self, view: crate::netdev::View, ns: u64, index: u32, frame: Frame) {
        let Some(source) = self.node_key(&view, ns) else {
            return;
        };
        if let Some(link) = self.external.as_mut().filter(|link| link.owns_gateway()) {
            if self.nodes[&source]
                .owner
                .upgrade()
                .is_some_and(|o| matches!(o.mode, NetworkMode::Full | NetworkMode::Outbound))
            {
                self.stats.dropped += link.send(None, frame) as u64;
            } else {
                self.stats.dropped += 1;
            }
            return;
        }
        let gateway_mac = [2, 0x54, 0x72, 0x61, 0, 1];
        if let Some(reply) = crate::netdev::ethernet_gateway(&frame, gateway_mac, v4(1), v6(1)) {
            self.queue_frames(&view, [Action::Receive(ns, index, reply)]);
        }
        if frame.destination() == gateway_mac && matches!(frame.protocol(), 0x0800 | 0x86dd) {
            // The virtual router is an IP endpoint: reassemble real wire fragments
            // before flow lookup. Bridge ports themselves never reassemble frames.
            let rx = &mut self.nodes.get_mut(&source).unwrap().gateway_rx;
            if !rx.receive_packet(frame.payload().to_vec()) {
                return;
            }
            let Some((packet, _)) = rx.rx.pop_front() else {
                return;
            };
            let Some(h) = packet::header(&packet) else {
                return;
            };
            let dst = h.tuple.destination.ip();
            let allowed = self
                .nodes
                .get(&source)
                .and_then(|n| n.owner.upgrade())
                .is_some_and(|o| matches!(o.mode, NetworkMode::Full | NetworkMode::Outbound));
            if !allowed || self.external.as_ref().is_some_and(|e| !e.nat) && !gateway_ip(dst) {
                return;
            }
            let Some(tuple) = crate::conntrack::key(&packet) else {
                return;
            };
            if self.gateway.route_flow(tuple, tuple, source, view, index) {
                self.gateway
                    .ingress(source, packet, &h, &self.nodes, self.now());
            }
            return;
        }
        if let Some(link) = &mut self.external {
            let known = self.ethernet_switch.lookup(0, frame.destination(), 30000);
            self.stats.dropped += link.send(
                (!frame.multicast())
                    .then_some(known)
                    .flatten()
                    .map(|peer| peer as u8),
                frame,
            ) as u64;
            return;
        }
        self.ethernet_switch
            .learn(0, frame.source(), source as u32, 30000);
        let known = if frame.multicast() {
            None
        } else {
            self.ethernet_switch.lookup(0, frame.destination(), 30000)
        };
        for (&key, n) in &self.nodes {
            if key == source || known.is_some_and(|k| u64::from(k) != key) {
                continue;
            }
            if let Some(target) = n.owner.upgrade().and_then(|o| o.routing.get().cloned()) {
                if self.ethernet.len() >= 1024 {
                    break;
                }
                self.ethernet.push_back((
                    target.clone(),
                    Action::Receive(target.namespace, 2, frame.clone().with_mark(0)),
                ));
            }
        }
    }
    pub(super) fn receive_external(&mut self, now: trames_tcpip_core::time::Instant) {
        let Some(link) = &mut self.external else {
            return;
        };
        let mut packets = core::mem::take(&mut link.deferred);
        if packets.is_empty() {
            if let super::link::Uplink::Nic(nic) = &mut link.link {
                nic.receive_private(64, &mut packets);
            } else {
                let mut fresh = Vec::new();
                link.receive(64, &mut fresh);
                packets.extend(fresh.into_iter().map(|(peer, frame)| (peer, frame, 0)));
            }
        }
        let id = link.local_id();
        let private = link.private_tcp_gso();
        let private_udp = matches!(&link.link, link::Uplink::Nic(nic) if nic.udp_enabled());
        for (peer, frame, _) in &packets {
            self.ethernet_switch
                .learn(0, frame.source(), u32::from(*peer), 30000);
        }
        let view = self
            .nodes
            .values()
            .find(|n| n.id == id)
            .and_then(|n| n.owner.upgrade())
            .and_then(|o| o.routing.get().cloned());
        if let Some(view) = view {
            let mut count = 0;
            while let Some((peer, frame, udp_size)) = packets.pop_front() {
                // A control record in front forces the following GSO
                // record through software segmentation. Expanding an
                // entire descriptor batch can overflow the transit port
                // before TCP sees a single packet. Finish the prefix
                // first. Always allow the first record to make progress.
                if private
                    && count != 0
                    && (!self.ethernet.is_empty() || !self.transit.is_empty())
                    && (udp_size != 0
                        || frame.0.len() > packet::MTU + 14
                        || count >= packet::QUEUE / 2)
                {
                    packets.push_front((peer, frame, udp_size));
                    self.external.as_mut().unwrap().deferred = packets;
                    break;
                }
                if udp_size != 0
                    || (private_udp
                        && frame.0.len() <= 14 + packet::MTU
                        && match frame.outer_protocol() {
                            0x0800 => frame.payload().get(9) == Some(&17),
                            0x86dd => frame.payload().get(6) == Some(&17),
                            _ => false,
                        })
                {
                    self.receive_private_udp(&view, id, frame, udp_size, now);
                } else if private {
                    self.receive_private_tcp(&view, id, frame, now);
                } else {
                    self.queue_frames(&view, [Action::Receive(view.namespace, 2, frame)]);
                }
                count += 1;
            }
        }
    }
}
