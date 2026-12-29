//! Bind socket filters to a single link without work on idle socket tables.
use super::{table::Key, *};
use crate::{
    multicast::{Dispatch, Filter, Host},
    socket::{Shared, udp},
    wire::{Error, Result, transport::Udp},
};
use alloc::{boxed::Box, collections::BTreeMap};

pub(super) struct Link {
    host: Host,
    index: u32,
    stamp: Option<Shared<()>>,
    manual: BTreeMap<IpAddr, Filter>,
    dirty: bool,
    pub(super) addresses_dirty: bool,
    defer: bool,
}

impl Interface {
    #[cfg(feature = "routing")]
    pub(crate) fn set_route_index(&mut self, index: Option<u32>) {
        self.route_index = index;
        if self.multicast.is_some() {
            self.enable_multicast(index.unwrap_or(0));
        }
    }
    /// Enable IGMP and MLD, including implicit all-hosts and solicited-node
    /// listeners. A socket subscription also enables the default link
    /// (index zero). A nonzero index supplies missing receive metadata and
    /// rejects multicast received on other links.
    pub fn enable_multicast(&mut self, index: u32) {
        #[cfg(feature = "routing")]
        let index = self.route_index.unwrap_or(index);
        let seed = self.cx.config.random_seed;
        let link = self.multicast.get_or_insert_with(|| {
            Box::new(Link {
                host: Host::new(seed),
                index,
                stamp: None,
                manual: BTreeMap::new(),
                dirty: true,
                addresses_dirty: true,
                defer: false,
            })
        });
        if link.index != index {
            link.index = index;
            self.restart_multicast(seed);
        }
    }
    fn link(&mut self) -> &mut Link {
        if self.multicast.is_none() {
            self.enable_multicast(0);
        }
        self.multicast.as_deref_mut().unwrap()
    }
    /// Inspect the state as of the last poll or `poll_at`.
    pub fn multicast_host(&self) -> Option<&Host> {
        self.multicast.as_ref().map(|l| &l.host)
    }
    /// Discard the previous link's learned queriers and timers. The next
    /// poll applies current addresses and re-advertises subscriptions.
    pub fn restart_multicast(&mut self, seed: u64) {
        if let Some(l) = &mut self.multicast {
            // Rebuild from the current sockets. An address scoped to the
            // previous link must not trigger a leave on the new one.
            l.host.reset(seed);
            l.dirty = true;
            l.addresses_dirty = true;
            l.defer = false;
        }
    }
    pub fn set_multicast_compatibility(&mut self, enabled: bool, now: Instant) {
        self.link().host.set_compatibility(enabled, now);
    }
    /// Add a link-level subscription, e.g. for a raw socket. The link
    /// aggregates it with independent UDP subscriptions at the next poll.
    pub fn join_multicast(&mut self, group: IpAddr) -> Result<()> {
        if self
            .multicast
            .as_ref()
            .is_some_and(|l| l.manual.contains_key(&group))
        {
            return Err(Error::Invalid);
        }
        self.set_multicast_filter(group, Filter::any())
    }
    pub fn leave_multicast(&mut self, group: IpAddr) -> Result<()> {
        if self
            .multicast
            .as_mut()
            .and_then(|l| l.manual.remove(&group))
            .is_none()
        {
            return Err(Error::Invalid);
        }
        self.link().dirty = true;
        Ok(())
    }
    /// Set or replace this interface's own filter. Empty INCLUDE leaves.
    pub fn set_multicast_filter(&mut self, group: IpAddr, filter: Filter) -> Result<()> {
        filter.validate(group)?;
        let link = self.link();
        if filter.inactive() {
            link.manual.remove(&group);
        } else {
            link.manual.insert(group, filter);
        }
        link.dirty = true;
        Ok(())
    }
    #[cfg(feature = "autoconf")]
    pub(crate) fn tentative_addresses(
        &mut self,
        addresses: impl Iterator<Item = core::net::Ipv6Addr>,
    ) {
        self.tentative.clear();
        self.tentative.extend(addresses);
        if let Some(l) = &mut self.multicast {
            l.addresses_dirty = true;
        }
    }
    pub(super) fn sync_multicast(&mut self, now: Instant, sockets: &SocketSet<'_>) {
        if self.multicast.is_none() && sockets.subscriptions.is_some() {
            self.enable_multicast(0)
        }
        let Some(l) = &mut self.multicast else { return };
        l.host.advance(now);
        if core::mem::take(&mut l.addresses_dirty) {
            let addresses = self.cx.addresses.iter().map(IpCidr::address);
            #[cfg(feature = "autoconf")]
            l.host
                .configure_with_tentative(now, addresses, self.tentative.iter().copied());
            #[cfg(not(feature = "autoconf"))]
            l.host.configure(now, addresses);
        }
        // A token also distinguishes socket tables with identical generations.
        if !l.dirty && table::same_token(l.stamp.as_ref(), sockets.subscriptions.as_ref()) {
            return;
        }
        let mut filters = l.manual.clone();
        for (_, s) in sockets.iter() {
            if let Socket::Udp(socket) = s
                && let Some(groups) = socket.multicast_groups(l.index)
            {
                for (&ip, f) in groups {
                    filters.entry(ip).or_default().merge(f);
                }
            }
        }
        l.host
            .replace_filters(now, filters)
            .expect("validated local subscriptions");
        l.stamp = sockets.subscriptions.clone();
        l.dirty = false;
    }
    pub(super) fn multicast_deadline(&self) -> Option<Instant> {
        self.multicast_host().and_then(Host::deadline)
    }
    pub(super) fn control_turn(&mut self, other_output: bool) -> bool {
        let l = self.multicast.as_mut().unwrap();
        l.defer = !(other_output && l.defer);
        l.defer
    }
    pub(super) fn dispatch_multicast(
        &mut self,
        now: Instant,
        device: &mut impl Device,
    ) -> Dispatch {
        self.multicast
            .as_mut()
            .unwrap()
            .host
            .dispatch(now, self.cx.mtu, self.cx.ipv6_mtu, |p| {
                device.transmit(p, PacketMeta::default()).is_ok()
            })
    }
    pub(super) fn multicast_admit(
        &mut self,
        sockets: &mut SocketSet<'_>,
        bytes: &[u8],
        p: IpPacket<'_>,
        meta: &mut PacketMeta,
    ) -> bool {
        let h = p.header;
        let control = h.source.is_ipv4() && h.protocol == 2
            || h.source.is_ipv6()
                && h.protocol == ip::ICMPV6
                && matches!(p.payload.first(), Some(130..=132 | 143));
        if !control && !h.destination.is_multicast() {
            return true;
        }
        let link = self.multicast.as_mut().unwrap();
        if meta.ingress_index == 0 {
            meta.ingress_index = link.index;
        }
        if link.index != 0 && meta.ingress_index != link.index {
            return false;
        }
        if control {
            if p.fragment.is_none()
                && meta.udp_segment_size == 0
                && meta.tcp_segment_size == 0
                && (link.host.listening(h.destination) || self.cx.local(h.destination))
            {
                let _ = link.host.ingest(self.cx.now, bytes);
                meta.traffic_class = h.traffic_class;
                meta.hop_limit = Some(h.hop_limit);
                self.raw_input(sockets, bytes, h, *meta);
            }
            return false;
        }
        link.host.accepts(h.destination, h.source)
    }
    pub(super) fn receive_multicast(
        &mut self,
        sockets: &mut SocketSet<'_>,
        peer: SocketAddr,
        local: SocketAddr,
        meta: PacketMeta,
        payload: &[u8],
    ) {
        let Ok(mut delivery) =
            udp::Fanout::new(peer, local, meta, payload, (self.cx.config.receive_clock)())
        else {
            return;
        };
        sockets.deliver(Key::Datagram(local.port()), |s| {
            let Socket::Udp(u) = s else { return };
            if u.rank(local, peer, meta.ingress_index).is_none()
                || !u.accepts_group(local.ip(), peer.ip())
            {
                return;
            }
            let empty = !u.can_recv();
            match delivery.deliver(u) {
                Ok(true) => {
                    if empty && let Some(token) = u.reader {
                        self.cx.udp_ready.push(token);
                    }
                    self.cx.udp_pressure |= u.receive_pressure(payload.len() - 8);
                }
                Err(_) if peer.is_ipv4() => self.cx.counters.udp_rcvbuf_errors += 1,
                _ => {}
            }
        });
    }
    /// Called once per newly dequeued send, before splitting or retaining
    /// a device retry. Returns true when no copy may leave the host.
    pub(super) fn loop_multicast(
        &mut self,
        sockets: &mut SocketSet<'_>,
        packet: &[u8],
        mut meta: PacketMeta,
        enabled: bool,
    ) -> bool {
        // UDP output always has a plain IPv4 or IPv6 header.
        if !(if packet[0] >> 4 == 4 {
            packet[16] >> 4 == 14
        } else {
            packet[24] == 0xff
        }) {
            return false;
        }
        let Ok(p) = IpPacket::parse(packet) else {
            return true;
        };
        let h = p.header;
        let local_only =
            h.hop_limit == 0 || matches!(h.destination,IpAddr::V6(a) if a.octets()[1]&15==1);
        if enabled
            && let Some(link) = &self.multicast
            && link.host.accepts(h.destination, h.source)
        {
            meta.ingress_index = link.index;
            meta.hop_limit = Some(h.hop_limit);
            if meta.udp_segment_size == 0 {
                self.loop_datagram(sockets, packet, p, meta);
            } else if let Ok(parts) =
                crate::device::segment_udp(packet, core::mem::take(&mut meta.udp_segment_size))
            {
                for part in parts {
                    if let Ok(p) = IpPacket::parse(&part) {
                        self.loop_datagram(sockets, &part, p, meta);
                    }
                }
            }
        }
        local_only
    }
    fn loop_datagram(
        &mut self,
        sockets: &mut SocketSet<'_>,
        bytes: &[u8],
        p: IpPacket<'_>,
        meta: PacketMeta,
    ) {
        self.raw_input(sockets, bytes, p.header, meta);
        if let Ok(udp) = Udp::parse(p.payload) {
            self.receive_multicast(
                sockets,
                SocketAddr::new(p.header.source, udp.src_port),
                SocketAddr::new(p.header.destination, udp.dst_port),
                meta,
                p.payload,
            );
        }
    }
}
