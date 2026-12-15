// SPDX-License-Identifier: GPL-3.0-or-later
//! Native Winsock ancillary I/O retains the original endpoint and its provider.
use super::*;
pub(super) fn enable(endpoint: &Endpoint, v6: bool, enabled: bool) -> Result<()> {
    endpoint
        .packet_io()?
        .enable_packet_info(v6, enabled)
        .map_err(from_io)
}
pub(super) fn receive(
    endpoint: &Endpoint,
    data: &mut [u8],
    peek: bool,
) -> Result<(usize, SocketAddr, Option<IpAddr>)> {
    let (length, peer, destination) = endpoint.packet_io()?.receive(data, peek).map_err(from_io)?;
    // Linux IPV6_PKTINFO uses IPv4-mapped addresses on a dual-stack endpoint;
    // Windows delivers the corresponding metadata at IPPROTO_IP instead.
    let destination = destination.map(|ip| match ip {
        IpAddr::V4(ip) if peer.is_ipv6() => IpAddr::V6(ip.to_ipv6_mapped()),
        ip => ip,
    });
    Ok((length, peer, destination))
}
pub(super) fn send(
    endpoint: &Endpoint,
    data: &[u8],
    peer: SocketAddr,
    source: IpAddr,
) -> Result<usize> {
    let ecn = endpoint.udp_ecn[usize::from(unmapped(peer).is_ipv6())]
        .load(core::sync::atomic::Ordering::Relaxed);
    endpoint
        .packet_io()?
        .send_with_options(data, peer, Some(source), Some(ecn))
        .map_err(from_io)
}
