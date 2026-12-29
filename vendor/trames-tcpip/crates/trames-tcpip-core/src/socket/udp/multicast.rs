//! UDP listener options and lazy shared delivery.
use super::*;
use crate::multicast::Filter;
use alloc::collections::BTreeMap;

#[derive(Debug)]
pub(crate) struct Options {
    pub groups: BTreeMap<IpAddr, Filter>,
    pub token: Option<Shared<()>>,
    all: bool,
    hops: u8,
    loopback: bool,
    sources: [Option<IpAddr>; 2],
}

impl Default for Options {
    fn default() -> Self {
        Self {
            groups: BTreeMap::new(),
            token: None,
            all: true,
            hops: 1,
            loopback: true,
            sources: [None; 2],
        }
    }
}

impl Options {
    pub(super) fn changed(&mut self) {
        self.token = (!self.groups.is_empty()).then(|| Shared::new(()));
    }
}

impl Socket {
    /// Join an any-source group on the Interface driving this SocketSet.
    pub fn join_multicast(&mut self, group: IpAddr) -> Result<()> {
        if self.multicast_filter(group).is_some() {
            return Err(Error::Invalid);
        }
        self.set_multicast_filter(group, Filter::any())
    }
    pub fn leave_multicast(&mut self, group: IpAddr) -> Result<()> {
        if self.multicast_filter(group).is_none() {
            return Err(Error::Invalid);
        }
        self.set_multicast_filter(group, Filter::default())
    }
    /// Replace one subscription atomically. INCLUDE with no sources leaves.
    pub fn set_multicast_filter(&mut self, group: IpAddr, filter: Filter) -> Result<()> {
        filter.validate(group)?;
        if self
            .local
            .addr
            .is_some_and(|a| a.is_ipv4() != group.is_ipv4())
        {
            return Err(Error::Invalid);
        }
        let options = self.multicast.get_or_insert_with(Default::default);
        if filter.inactive() {
            if options.groups.remove(&group).is_some() {
                options.changed();
            }
        } else if options.groups.get(&group) != Some(&filter) {
            options.groups.insert(group, filter);
            options.changed();
        }
        Ok(())
    }
    pub fn multicast_filter(&self, group: IpAddr) -> Option<&Filter> {
        self.multicast.as_ref()?.groups.get(&group)
    }
    /// Like IP_MULTICAST_ALL, accept groups subscribed by other local
    /// listeners when this socket has no explicit filter (default true).
    pub fn set_multicast_all(&mut self, all: bool) {
        self.multicast.get_or_insert_with(Default::default).all = all
    }
    /// Multicast TTL / hop limit, default 1. Zero limits delivery to local listeners.
    pub fn set_multicast_hops(&mut self, hops: u8) {
        self.multicast.get_or_insert_with(Default::default).hops = hops
    }
    /// Local delivery is enabled by default. Disable it on devices which
    /// already reflect outgoing multicast frames to their sender.
    pub fn set_multicast_loop(&mut self, enabled: bool) {
        self.multicast.get_or_insert_with(Default::default).loopback = enabled
    }
    /// Select a multicast source on the egress Interface for this address
    /// family. An unspecified address restores route-based selection.
    /// Per-message source metadata takes precedence.
    pub fn set_multicast_source(&mut self, source: IpAddr) -> Result<()> {
        if !source.is_unspecified() && !wire::multicast::valid_source(source) {
            return Err(Error::Invalid);
        }
        let options = self.multicast.get_or_insert_with(Default::default);
        options.sources[usize::from(source.is_ipv6())] =
            (!source.is_unspecified()).then_some(source);
        Ok(())
    }
    pub(super) fn multicast_source(&self, ipv6: bool) -> Option<IpAddr> {
        self.multicast.as_ref()?.sources[usize::from(ipv6)]
    }
    pub(crate) fn multicast_loop(&self) -> bool {
        self.multicast.as_ref().is_none_or(|o| o.loopback)
    }
    pub(super) fn multicast_hops(&self) -> u8 {
        self.multicast.as_ref().map_or(1, |o| o.hops)
    }
    pub(crate) fn multicast_groups(&self, index: u32) -> Option<&BTreeMap<IpAddr, Filter>> {
        if self.device != 0 && self.device != index {
            return None;
        }
        Some(&self.multicast.as_ref()?.groups)
    }
    pub(crate) fn accepts_group(&self, group: IpAddr, src: IpAddr) -> bool {
        self.multicast
            .as_ref()
            .is_none_or(|o| o.groups.get(&group).map_or(o.all, |f| f.accepts(src)))
    }
    /// Receive a datagram without copying a payload shared by listeners.
    pub fn recv_shared(&mut self) -> Result<(Shared<Vec<u8>>, UdpMetadata)> {
        let (meta, bytes) = self.rx.dequeue_shared()?;
        Ok((bytes, meta))
    }
}

/// One checksum-validated UDP message for multiple local receivers. The
/// caller applies address, port, device and membership policy. As with
/// [Socket::deliver], each receiver applies its own filter and capacity.
pub struct Fanout<'a> {
    meta: UdpMetadata,
    udp: &'a [u8],
    shared: Option<Shared<Vec<u8>>>,
}
impl<'a> Fanout<'a> {
    pub fn new(
        src: SocketAddr,
        dst: SocketAddr,
        meta: PacketMeta,
        bytes: &'a [u8],
        stamp: u64,
    ) -> Result<Self> {
        let len = Udp::parse(bytes)?.payload.len();
        Ok(Self {
            meta: UdpMetadata {
                endpoint: src,
                local_address: Some(dst.ip()),
                local_port: dst.port(),
                received_ns: stamp,
                meta,
            },
            udp: &bytes[..len + 8],
            shared: None,
        })
    }
    pub fn deliver(&mut self, socket: &mut Socket) -> Result<bool> {
        if let Some(f) = &socket.filter {
            let n = f.keep(self.udp);
            if n == 0 {
                return Ok(false);
            }
            if n < self.udp.len() {
                // Do not charge a short record while pinning a large payload.
                socket.rx.push_datagram(
                    self.meta,
                    &self.udp[8..n.max(8)],
                    socket.allow_oversized_receive,
                )?;
                return Ok(true);
            }
        }
        socket.rx.push_shared(
            self.meta,
            &self.udp[8..],
            &mut self.shared,
            socket.allow_oversized_receive,
        )?;
        Ok(true)
    }
}
