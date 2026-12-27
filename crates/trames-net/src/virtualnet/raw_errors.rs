// SPDX-License-Identifier: GPL-3.0-or-later
//! Raw descriptors share the existing bounded Linux error queue. Wire errors
//! are matched to the original endpoint before applying any raw data filter.
use super::*;
use trames_tcpip_core::wire::{icmp::Report, ip::IpHeader};
pub(super) struct Receiver(pub Weak<SocketMeta>);
impl core::fmt::Debug for Receiver {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("RawErrorReceiver")
    }
}
impl raw::ErrorReceiver for Receiver {
    fn unreachable(
        &self,
        outer: &IpHeader,
        quoted: &IpHeader,
        code: u8,
        data: &[u8],
        interface: u32,
    ) -> bool {
        let kind = if quoted.source.is_ipv6() { 1 } else { 3 };
        self.report(
            outer,
            quoted,
            Report {
                kind,
                code,
                info: 0,
            },
            data,
            interface,
        )
    }
    fn report(
        &self,
        outer: &IpHeader,
        quoted: &IpHeader,
        error: Report,
        data: &[u8],
        interface: u32,
    ) -> bool {
        let Some(owner) = self.0.upgrade() else {
            return false;
        };
        let state = owner.state.borrow();
        let source = quoted.source;
        let peer = quoted.destination;
        if state
            .bound
            .is_some_and(|a| !a.ip().is_unspecified() && a.ip() != source)
            || state.peer.is_some_and(|a| a.ip() != peer)
            || (owner.family == 2) != source.is_ipv4()
            || state.device.is_some_and(|device| device != interface)
            || matches!(owner.protocol, 1 | 58)
                && (data.len() < 8
                    || !{
                        let id = u16::from_be_bytes([data[4], data[5]]);
                        if owner.kind == 3 {
                            state.bound.is_some_and(|a| a.port() == id)
                        } else {
                            state.raw_identifiers.contains(&id)
                        }
                    })
        {
            return false;
        }
        udp::ErrorReceiver::report(
            state.udp_errors.as_ref().unwrap().as_ref(),
            state.peer.is_some(),
            outer.source,
            SocketAddr::new(quoted.destination, 0),
            error,
            data,
        )
    }
}
