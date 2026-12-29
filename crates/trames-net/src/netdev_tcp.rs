// SPDX-License-Identifier: GPL-3.0-or-later
//! Eligibility for a private, bidirectional transport path. Keep route
//! selection, link metadata and the Linux device counters in the topology.
use super::*;
use crate::conntrack::Key;
use trames_shared::time::Instant;

pub(crate) struct TransportPath {
    view: View,
    revision: u64,
    remote: Option<(IpAddr, [u8; 6])>,
    stats: Arc<Counters>,
    activity: alloc::sync::Weak<crate::conntrack::TransportActivity>,
}

impl View {
    /// A local address or an already resolved, unicast Ethernet peer. No
    /// arbitrary gateways, policy routing, bridges, static neighbor overrides
    /// or translated connections are admitted.
    pub(crate) fn transport_path(
        &self,
        tuple: Key,
        ethernet: Option<(u8, u8)>,
        now: Instant,
    ) -> Option<TransportPath> {
        let id = self.namespace;
        let graph = self.graph.try_read().ok()?;
        let space = graph.spaces.get(&id)?;
        let local = tuple.tuple.source.ip();
        let peer = tuple.tuple.destination.ip();
        if space.policy.active
            || !graph.own(id, local)
            || space.firewall.has_rules()
            || space.packets.active()
        {
            return None;
        }
        let (_, index, gateway) = graph.source(id, peer).ok()?;
        let link = graph.devices.get(&(id, index))?;
        if !graph.device_up(link) || link.master.is_some() {
            return None;
        }
        let remote = match ethernet {
            None => {
                if gateway.is_some()
                    || index != 1
                    || link.kind != DeviceKind::Loopback
                    || !graph.own(id, peer)
                {
                    return None;
                }
                None
            }
            Some((src, dst)) => {
                let mac = |id| [2, 0x54, 0x72, 0x61, 0, id];
                let next = if dst == 1 {
                    // Outbound peers go through the router. The opposite
                    // end of a published flow is the router itself.
                    let ip = gateway.unwrap_or(peer);
                    if !crate::virtualnet::router_ip(ip) {
                        return None;
                    }
                    ip
                } else {
                    if gateway.is_some() {
                        return None;
                    }
                    peer
                };
                if index != 2
                    || link.kind != DeviceKind::Ethernet
                    || link.mtu != 1500
                    || link.mac != mac(src)
                    || space.neighbors.contains_key(&(index, next))
                    || space.neighbor_cache.reachable((index, next), now) != Some(mac(dst))
                    || (peer.is_ipv4() && !graph.accepts_ipv4_ingress(id, index, peer, local))
                {
                    return None;
                }
                Some((next, mac(dst)))
            }
        };
        let activity = space
            .connections
            .try_lock()
            .ok()?
            .local_transport(tuple, now)?;
        Some(TransportPath {
            view: self.clone(),
            revision: graph.revision(),
            remote,
            stats: link.stats.clone(),
            activity,
        })
    }
}

impl TransportPath {
    /// Never wait for a topology or conntrack writer while holding a stream.
    /// Return the stream to ordinary routing on the first conflicting edit.
    pub(crate) fn valid(&self, now: Instant) -> bool {
        let Ok(graph) = self.view.graph.try_read() else {
            return false;
        };
        let Some(space) = graph.spaces.get(&self.view.namespace) else {
            return false;
        };
        if graph.revision() != self.revision || space.packets.active() || space.firewall.has_rules()
        {
            return false;
        }
        if let Some((next, mac)) = self.remote {
            if space.neighbor_cache.reachable((2, next), now) != Some(mac) {
                return false;
            }
        } else if space.lo.as_ref().is_some_and(|lo| !lo.get()) {
            return false;
        }
        self.activity
            .upgrade()
            .is_some_and(|entry| entry.expires() > now)
    }
    pub(crate) fn record_traffic(&self, now: Instant) {
        if let Some(entry) = self.activity.upgrade() {
            entry.record(now);
        }
    }
    pub(crate) fn account(&self, bytes: u64, segments: u64, tx: bool) {
        if self.remote.is_some() {
            self.stats
                .account_batch(bytes + 14 * segments, segments, tx);
            // Ingress is also accounted at the IP input hook.
            if !tx {
                self.stats.account_batch(bytes, segments, false);
            }
        } else {
            self.stats.account_batch(bytes, segments, tx);
        }
    }
}
