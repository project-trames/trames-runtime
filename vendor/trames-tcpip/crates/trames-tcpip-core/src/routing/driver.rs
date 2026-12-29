//! The ordinary IP device needs only an empty `impl Driver`. A neighbor-aware
//! device also accepts a resolved next-hop IP and supplies link deadlines.
use super::Forwarding;
use crate::{
    device::{Batch, Device, Loopback, Packet, PacketMeta},
    iface::{Interface, IpCidr},
    time::Instant,
};
use alloc::{boxed::Box, vec::Vec};
use core::net::IpAddr;

pub trait Driver: Device {
    /// An additional route learned on this link, with its next hop.
    /// Directly connected addresses are already considered by the router.
    fn route_hint(
        &self,
        _source: Option<IpAddr>,
        _destination: IpAddr,
    ) -> Option<(IpCidr, IpAddr)> {
        None
    }
    /// The boolean identifies a link-layer group delivery. Such packets
    /// can reach local sockets but must never be forwarded as unicast.
    fn receive_ip(&mut self) -> Option<(Packet, bool)> {
        self.receive().map(|p| (p, false))
    }
    /// Preserve the IP destination. An Ethernet driver resolves `next_hop`
    /// on this link. A point-to-point driver can ignore it.
    fn transmit_via(
        &mut self,
        bytes: Vec<u8>,
        meta: PacketMeta,
        _next_hop: IpAddr,
    ) -> Result<(), Vec<u8>> {
        self.transmit(bytes, meta)
    }
    /// Publish any changes before the router makes its first decision.
    fn prepare(&mut self, _now: Instant, _iface: &mut Interface, _forwarding: Forwarding) {}
    fn deadline(&self) -> Option<Instant> {
        None
    }
    /// Drop queued frames and neighbor state when detaching a network.
    fn flush_link(&mut self) {}
    /// Reinitialize dynamic configuration with a new acquisition seed.
    fn restart_link(&mut self, _now: Instant, _iface: &mut Interface, _seed: u64) {}
}

impl Driver for Loopback {
    fn flush_link(&mut self) {
        self.clear_link();
    }
}
impl Driver for Batch {
    fn flush_link(&mut self) {
        self.clear_link();
    }
}

// One router can also own heterogeneous drivers.
impl Device for Box<dyn Driver + '_> {
    fn mtu(&self) -> usize {
        (**self).mtu()
    }
    fn ipv6_mtu(&self) -> usize {
        (**self).ipv6_mtu()
    }
    fn receive(&mut self) -> Option<Packet> {
        (**self).receive()
    }
    fn transmit(&mut self, bytes: Vec<u8>, meta: PacketMeta) -> Result<(), Vec<u8>> {
        (**self).transmit(bytes, meta)
    }
}
impl Driver for Box<dyn Driver + '_> {
    fn route_hint(&self, src: Option<IpAddr>, dst: IpAddr) -> Option<(IpCidr, IpAddr)> {
        (**self).route_hint(src, dst)
    }
    fn receive_ip(&mut self) -> Option<(Packet, bool)> {
        (**self).receive_ip()
    }
    fn transmit_via(
        &mut self,
        bytes: Vec<u8>,
        meta: PacketMeta,
        next: IpAddr,
    ) -> Result<(), Vec<u8>> {
        (**self).transmit_via(bytes, meta, next)
    }
    fn prepare(&mut self, now: Instant, iface: &mut Interface, forwarding: Forwarding) {
        (**self).prepare(now, iface, forwarding)
    }
    fn deadline(&self) -> Option<Instant> {
        (**self).deadline()
    }
    fn flush_link(&mut self) {
        (**self).flush_link()
    }
    fn restart_link(&mut self, now: Instant, iface: &mut Interface, seed: u64) {
        (**self).restart_link(now, iface, seed)
    }
}
