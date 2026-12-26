//! Optional flow admission for layer-three devices such as TUN.
//!
//! All decisions run on the caller's stack. Queue work in the application
//! and return promptly. Only previously unmatched unicast traffic reaches
//! the forwarder. Bound sockets and saturated listen groups keep precedence.
use super::SocketHandle;
use crate::{
    device::PacketMeta,
    socket::{tcp, udp},
    wire::transport::{Tcp, Udp},
};
use alloc::boxed::Box;
use core::net::SocketAddr;

/// Addresses in the original packet, before any host-side translation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Flow {
    pub source: SocketAddr,
    pub destination: SocketAddr,
    pub meta: PacketMeta,
}

pub enum Decision<S> {
    /// Supply a fresh, unbound socket with the application's buffer budgets.
    Accept(Box<S>),
    /// RST for a SYN or ICMP port unreachable for a unicast datagram.
    Reject,
    /// No response or allocation. For TCP the next retry can be reconsidered.
    Drop,
}
impl<S> Decision<S> {
    pub fn accept(socket: S) -> Self {
        Self::Accept(Box::new(socket))
    }
}

/// The application owns capacity and lifetime policy. It can cap the number
/// of pending connections, map a handle to host IO and remove closed sockets.
/// A full borrowed socket table drops new flows without invoking the hooks.
/// The default decision matches normal closed-port behavior.
pub trait Forwarder {
    fn tcp(&mut self, _flow: Flow, _syn: Tcp<'_>) -> Decision<tcp::Socket> {
        Decision::Reject
    }
    fn udp(&mut self, _flow: Flow, _datagram: Udp<'_>) -> Decision<udp::Socket> {
        Decision::Reject
    }
    /// Called once after the first packet is admitted. A TCP handle enters
    /// SYN-RECEIVED, then reports state through Interface::drain_tcp_ready.
    /// A UDP handle already contains its first datagram.
    fn opened(&mut self, flow: Flow, protocol: u8, handle: SocketHandle);
}
