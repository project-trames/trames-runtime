// SPDX-License-Identifier: GPL-3.0-or-later
//! One IGMP/MLD host per guest Ethernet or TUN link, driven by the existing fabric.
use super::*;
use trames_tcpip_core::{
    multicast::{permanent, Dispatch, Host},
    time::Instant as Time,
    wire::ip::IpPacket,
};

struct Link {
    host: Host,
    mtu: usize,
    mac: [u8; 6],
    master: Option<u32>,
    tun: bool,
    mld: bool,
    stalled: bool,
}
#[derive(Default)]
pub(in crate::virtualnet) struct Links {
    pub(in crate::virtualnet) dirty: bool,
    wire: BTreeMap<u32, Link>,
    local: BTreeMap<IpAddr, Filter>,
    next: Option<Time>,
}
impl Links {
    pub(in crate::virtualnet) fn deadline(&self) -> Option<Time> {
        self.next
    }
    fn rearm(&mut self) {
        self.next = self
            .wire
            .values()
            .filter(|l| !l.stalled)
            .filter_map(|l| l.host.deadline())
            .min();
    }
    pub(super) fn accepts(&self, index: u32, group: IpAddr, source: IpAddr) -> bool {
        if index == 1 {
            permanent(group) || self.local.get(&group).is_some_and(|f| f.accepts(source))
        } else {
            self.wire
                .get(&index)
                .is_some_and(|l| l.host.accepts(group, source))
        }
    }
}

pub(in crate::virtualnet) fn control_packet(h: &packet::Header, p: &[u8]) -> bool {
    (h.protocol == 2 && h.tuple.source.is_ipv4())
        || (h.protocol == 58
            && h.tuple.source.is_ipv6()
            && matches!(p.get(h.offset), Some(130..=132 | 143)))
}

impl Node {
    /// Rebuild aggregate filters only when listeners or graph configuration
    /// change. The packet path takes a link and group lookup.
    pub(in crate::virtualnet) fn sync_groups(&mut self, now: Time) {
        if !core::mem::take(&mut self.multicast.dirty) || self.packet_endpoint() {
            return;
        }
        let Some(owner) = self.owner.upgrade() else {
            return;
        };
        let Some(view) = owner.routing.get() else {
            return;
        };
        let mut interests = BTreeMap::<u32, BTreeMap<IpAddr, Filter>>::new();
        for socket in self.registry.iter().filter_map(Weak::upgrade) {
            let state = socket.state.borrow();
            if let Some(o) = &state.multicast {
                for (&(group, index), m) in &o.groups {
                    interests
                        .entry(index)
                        .or_default()
                        .entry(group)
                        .or_default()
                        .merge(&m.filter);
                }
            }
        }
        let links = &mut self.multicast;
        links.local = interests.remove(&1).unwrap_or_default();
        let mut prior = core::mem::take(&mut links.wire);
        if matches!(owner.mode, NetworkMode::Off | NetworkMode::Loopback) {
            links.next = None;
            return;
        }
        for dev in view.graph.read().unwrap().devices(view.namespace) {
            if !dev.up || !multicast_link(dev.kind) {
                continue;
            }
            let index = dev.index;
            let tun = dev.kind == DeviceKind::Tun;
            let mut link = prior
                .remove(&index)
                .filter(|l| l.mac == dev.mac && l.master == dev.master && l.tun == tun)
                .unwrap_or_else(|| Link {
                    host: Host::with_ssm_policy(
                        view.namespace.rotate_left(17) ^ u64::from(index) ^ now.total_micros(),
                        SsmPolicy::AllowAnySource,
                    ),
                    mtu: dev.mtu as usize,
                    mac: dev.mac,
                    master: dev.master,
                    tun,
                    mld: false,
                    stalled: false,
                });
            link.mtu = dev.mtu as usize;
            link.stalled = false;
            // Static virtual links already handle solicited nodes directly
            // in ethernet_endpoint. Start advertising them on the first
            // IPv6 subscription or MLD query, preserving idle unicast links.
            let filters = interests.remove(&index).unwrap_or_default();
            link.mld |= filters.keys().any(IpAddr::is_ipv6);
            link.host.configure(
                now,
                dev.addresses
                    .iter()
                    .map(|a| a.ip)
                    .filter(|ip| ip.is_ipv4() || link.mld),
            );
            link.host
                .replace_filters(now, filters)
                .expect("aggregated validated listener filters");
            links.wire.insert(index, link);
        }
        links.rearm();
    }
}

impl Inner {
    pub(in crate::virtualnet) fn multicast_reports(&mut self, now: Time) {
        let mut credit = 64;
        for node in self.nodes.values_mut() {
            if !node.multicast.next.is_some_and(|at| at <= now) {
                continue;
            }
            let Some(owner) = node.owner.upgrade() else {
                continue;
            };
            let Some(view) = owner.routing.get() else {
                continue;
            };
            for (&index, link) in &mut node.multicast.wire {
                if link.stalled {
                    continue;
                }
                while credit != 0 && self.ethernet.len() < 1024 {
                    let result = link.host.dispatch(now, link.mtu, link.mtu, |mut p| {
                        let mut mark = 0;
                        let graph = view.graph.read().unwrap();
                        if graph.group_hooks(view.namespace, index, None, &mut p, &mut mark) {
                            if link.tun {
                                if !tun_output(
                                    &graph,
                                    view.namespace,
                                    index,
                                    p,
                                    &mut self.notifications,
                                ) {
                                    self.stats.dropped += 1;
                                }
                                return true;
                            }
                            let Ok(ip) = IpPacket::parse(&p) else {
                                return true;
                            };
                            let mac = destination_mac(ip.header.destination);
                            let actions =
                                graph.ethernet_datagrams(view.namespace, index, mac, p, mark);
                            self.ethernet
                                .extend(actions.into_iter().map(|a| (view.clone(), a)));
                        }
                        // A filtered frame is a link loss, not backpressure.
                        true
                    });
                    match result {
                        Dispatch::Sent | Dispatch::Skipped => credit -= 1,
                        Dispatch::SmallMtu => {
                            link.stalled = true;
                            break;
                        }
                        Dispatch::Idle | Dispatch::Blocked => break,
                    }
                }
            }
            node.multicast.rearm();
        }
    }

    pub(in crate::virtualnet) fn multicast_control(
        &mut self,
        key: u64,
        view: &crate::netdev::View,
        index: u32,
        kind: PacketType,
        p: &mut [u8],
        mut mark: u32,
    ) {
        let now = self.now();
        let Some(node) = self.nodes.get_mut(&key) else {
            return;
        };
        let Some(link) = node.multicast.wire.get_mut(&index) else {
            return;
        };
        let Ok(ip) = IpPacket::parse(p) else { return };
        let h = ip.header;
        let graph = view.graph.read().unwrap();
        if h.source.is_ipv4()
            && !graph.accepts_ipv4_ingress(view.namespace, index, h.source, h.destination)
        {
            return;
        }
        let start_mld = !link.mld && h.source.is_ipv6() && ip.payload.first() == Some(&130);
        let dev = if !link.host.listening(h.destination) || start_mld {
            let Ok(dev) = graph.device(view.namespace, index) else {
                return;
            };
            if !link.host.listening(h.destination)
                && !dev.addresses.iter().any(|a| {
                    a.ip == h.destination
                        || start_mld
                            && matches!(a.ip,IpAddr::V6(v)
                    if h.destination==trames_tcpip_core::wire::ndp::solicited_node(v))
                })
            {
                return;
            }
            Some(dev)
        } else {
            None
        };
        if !graph.group_hooks(view.namespace, index, Some(kind), p, &mut mark) {
            return;
        }
        if let Some(dev) = dev.filter(|_| start_mld) {
            if !matches!(
                trames_tcpip_core::wire::multicast::parse(p),
                Ok(trames_tcpip_core::wire::multicast::Message::Query(_))
            ) {
                return;
            }
            link.mld = true;
            link.host.configure(now, dev.addresses.iter().map(|a| a.ip));
        }
        if link.host.ingest(now, p).is_ok() {
            node.multicast.rearm();
        }
    }
}
