// SPDX-License-Identifier: GPL-3.0-or-later
//! Translation ports belong to the gateway. TCP can share a port across
//! distinct tuples. UDP needs a distinct local endpoint for reply demux.
use super::*;

#[derive(Default)]
pub(super) struct GatewayPorts {
    pub(super) settings: trames_kernel_net::IpSettings,
    cursor: Cell<u16>,
    datagrams: HashSet<SocketAddr>,
}

pub(super) struct Peer {
    node: u64,
    local: SocketAddr,
    pub(super) handle: SocketHandle,
    pub(super) last: Instant,
}

impl GatewayPorts {
    pub(super) fn select(
        &self,
        guest: SocketAddr,
        mut free: impl FnMut(SocketAddr) -> bool,
    ) -> Result<SocketAddr> {
        let ip = if guest.is_ipv4() {
            IpAddr::V4(v4(1))
        } else {
            IpAddr::V6(v6(1))
        };
        choose_ephemeral(&self.cursor, self.settings.ports.range(), |port| {
            let local = SocketAddr::new(ip, port);
            (port != 53 && free(local)).then_some(local)
        })?
        .map(|(_, address)| address)
        .ok_or(NetError(99))
    }
    pub(super) fn bound(&self, address: SocketAddr) -> bool {
        self.datagrams.contains(&address)
    }
    pub(super) fn release(&mut self, sockets: &mut SocketSet<'static>, peer: &Peer) {
        sockets.remove(peer.handle);
        self.datagrams.remove(&peer.local);
    }
}
impl Published {
    pub(super) fn peer(
        &mut self,
        node: u64,
        remote: SocketAddr,
        ports: &mut GatewayPorts,
        sockets: &mut SocketSet<'static>,
        outbound: &HashMap<SocketAddr, SocketHandle>,
    ) -> Result<SocketHandle> {
        if let Some(peer) = self.peers.get_mut(&remote) {
            peer.last = Instant::now();
            return Ok(peer.handle);
        }
        self.peers.try_reserve(1).map_err(|_| NetError(105))?;
        ports.datagrams.try_reserve(1).map_err(|_| NetError(105))?;
        let local = ports.select(self.guest, |local| {
            !ports.bound(local) && !outbound.contains_key(&local)
        })?;
        let mut socket = udp_socket();
        socket.bind(endpoint(local)).map_err(|_| NetError(99))?;
        let handle = sockets.add(socket);
        ports.datagrams.insert(local);
        self.peers.insert(
            remote,
            Peer {
                node,
                local,
                handle,
                last: Instant::now(),
            },
        );
        Ok(handle)
    }
}
impl Gateway {
    pub(super) fn reap_peers(&mut self, closed: Option<u64>) {
        let now = Instant::now();
        for port in &mut self.published {
            port.peers.retain(|_, peer| {
                if let Some(node) = closed {
                    if peer.node != node {
                        return true;
                    }
                } else {
                    if now.saturating_duration_since(peer.last) < UDP_IDLE {
                        return true;
                    }
                    let socket = self.node.sockets.get::<udp::Socket>(peer.handle);
                    if socket.can_recv() || socket.send_queue() > 0 {
                        peer.last = now;
                        return true;
                    }
                }
                self.ports.release(&mut self.node.sockets, peer);
                false
            });
        }
    }

    pub(in crate::virtualnet) fn flow_deadline(&self) -> Option<Instant> {
        // Service budgets yield to the caller. Pending datagrams still
        // need a continuation even when no new native events arrive.
        let queued = |handle| self.node.sockets.get::<udp::Socket>(handle).can_recv();
        if self.udp_handles.values().copied().any(queued) {
            return Some(Instant::now());
        }
        let peers = self
            .published
            .iter()
            .flat_map(|p| p.peers.values())
            .map(|p| {
                if queued(p.handle) {
                    Instant::now()
                } else {
                    p.last + UDP_IDLE
                }
            });
        peers
            .chain(self.udp.iter().map(|f| f.last + UDP_IDLE))
            .chain(self.icmp.iter().map(|f| f.last + UDP_IDLE))
            .chain(
                self.routed
                    .values()
                    .map(|f| f.last + Duration::from_secs(600)),
            )
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn published(g: &mut Gateway) -> SocketAddr {
        g.publish(
            "127.0.0.1:0".parse().unwrap(),
            "10.0.0.2:8000".parse().unwrap(),
            2,
        )
        .unwrap();
        g.published.last().unwrap().native.local_addr().unwrap()
    }
    fn peer(g: &mut Gateway, publication: usize, node: u64, port: u16) -> Result<SocketHandle> {
        g.published[publication].peer(
            node,
            SocketAddr::from(([127, 0, 0, 1], port)),
            &mut g.ports,
            &mut g.node.sockets,
            &g.udp_handles,
        )
    }

    #[test]
    fn gateway_ports_wrap_exhaust_recycle_and_separate_protocols() {
        let mut g = Gateway::new().unwrap();
        let a = published(&mut g);
        let b = published(&mut g);
        g.ports.settings.ports.set_range(65534, 65535).unwrap();
        g.ports.cursor.set(65535);
        let first = peer(&mut g, 0, 7, 1).unwrap();
        let second = peer(&mut g, 1, 7, 1).unwrap();
        assert_ne!(first, second);
        assert_eq!(peer(&mut g, 0, 7, 1), Ok(first));
        assert_eq!(peer(&mut g, 1, 7, 2), Err(NetError(99)));
        assert_eq!(g.ports.datagrams.len(), 2);
        let guest = g.published[0].guest;
        let mut visits = 0;
        assert_eq!(
            g.ports.select(guest, |_| {
                visits += 1;
                false
            }),
            Err(NetError(99))
        );
        assert_eq!(visits, 2);
        assert_eq!(
            g.ports.select(guest, |s| s.port() != 65534).unwrap().port(),
            65535
        );
        assert_eq!(
            g.ports
                .select("[::1]:1".parse().unwrap(), |s| !g.ports.bound(s))
                .unwrap()
                .port(),
            65534
        );
        g.unpublish(a, 2).unwrap();
        assert_eq!(g.ports.datagrams.len(), 1);
        peer(&mut g, 0, 7, 2).unwrap();
        g.unpublish(b, 2).unwrap();
        assert!(g.ports.datagrams.is_empty());
    }

    #[test]
    fn published_datagrams_grow_and_release_on_idle_and_node_exit() {
        let mut g = Gateway::new().unwrap();
        let host = published(&mut g);
        let baseline = g.node.sockets.iter().count();
        for port in 1..=1100 {
            peer(&mut g, 0, 7, port).unwrap();
        }
        assert_eq!(g.ports.datagrams.len(), 1100);
        assert_eq!(g.node.sockets.iter().count(), baseline + 1100);
        assert!(g.flow_deadline().is_some());
        let start = Instant::now()
            .checked_sub(UDP_IDLE + Duration::from_secs(1))
            .unwrap();
        for binding in g.published[0].peers.values_mut() {
            binding.last = start;
        }
        let live = peer(&mut g, 0, 7, 1).unwrap();
        let waiting = g.published[0].peers[&"127.0.0.1:2".parse::<SocketAddr>().unwrap()].handle;
        let socket = g.node.sockets.get_mut::<udp::Socket>(waiting);
        let dst = endpoint(g.published[0].guest);
        socket.send_slice(&[], dst).unwrap();
        socket.send_slice(&vec![1; 65507], dst).unwrap();
        g.reap_peers(None);
        assert_eq!(g.ports.datagrams.len(), 2);
        assert_eq!(peer(&mut g, 0, 7, 1), Ok(live));
        g.close_node(6);
        assert_eq!(g.ports.datagrams.len(), 2);
        g.close_node(7);
        assert_eq!(g.node.sockets.iter().count(), baseline);
        assert!(g.ports.datagrams.is_empty());
        assert!(g.flow_deadline().is_none());
        g.unpublish(host, 2).unwrap();
    }

    #[test]
    fn gateway_routes_and_flow_slots_follow_live_ownership_past_4096() {
        let net = crate::Network::new(NetworkMode::Loopback);
        let view = crate::netdev::View {
            graph: net.1.graph.clone(),
            namespace: net.namespace_id(),
            ip_settings: net.1.ip_settings.clone(),
        };
        let mut g = Gateway::new().unwrap();
        let mut slots = flows::Flows::default();
        let mut leases = Vec::new();
        for port in 1..=8192 {
            let tuple = Tuple {
                source: SocketAddr::from(([10, 0, 0, 2], port)),
                destination: "192.0.2.1:443".parse().unwrap(),
            };
            let key = crate::conntrack::Key { protocol: 6, tuple };
            assert!(g.route_flow(key, key, 7, view.clone(), 1));
            assert!(slots.try_reserve_one());
            slots.insert(7, tuple, port);
            leases.push(g.native.reserve().unwrap());
            leases.push(g.published_native.reserve().unwrap());
        }
        assert_eq!(g.routed.len(), 8192);
        assert_eq!(slots.len(), 8192);
        assert_eq!(g.native.live_sockets(), 8192);
        slots.retain_mut(|_| false);
        drop(leases);
        g.close_node(7);
        assert!(slots.is_empty() && g.routed.is_empty());
        assert_eq!(
            (g.native.live_sockets(), g.published_native.live_sockets()),
            (0, 0)
        );
    }
}
