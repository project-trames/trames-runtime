//! IPv6 source selection on one egress interface. Route and device binding
//! are resolved before comparing candidates. There is no Mobile IPv6 state.
use core::net::Ipv6Addr;

/// A usable unicast address on the selected interface. Exclude tentative
/// and duplicate addresses before selection. Set `prefix_len` to the
/// address prefix, which can differ from the connected route length.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Ipv6Source {
    pub address: Ipv6Addr,
    pub prefix_len: u8,
    pub deprecated: bool,
    pub advertised_by_next_hop: bool,
    pub temporary: bool,
}
impl Ipv6Source {
    pub const fn new(address: Ipv6Addr, prefix_len: u8) -> Self {
        Self {
            address,
            prefix_len,
            deprecated: false,
            advertised_by_next_hop: false,
            temporary: false,
        }
    }
}

fn scope(ip: Ipv6Addr) -> u8 {
    if ip.is_multicast() {
        ip.octets()[1] & 15
    } else if ip.is_loopback() || ip.is_unicast_link_local() {
        2
    } else if ip.segments()[0] & 0xffc0 == 0xfec0 {
        5
    } else {
        14
    }
}

// Default RFC 6724 labels. No precedence sort: the caller already chose
// a single destination. Compare labels only for sources of equal scope.
fn label(ip: Ipv6Addr) -> u8 {
    let n = ip.to_bits();
    match n >> 32 {
        0 if ip.is_loopback() => 0,
        0 => 3,
        0xffff => 4,
        _ if n >> 96 == 0x2001_0000 => 5,
        _ if n >> 112 == 0x2002 => 2,
        _ if n >> 112 == 0x3ffe => 12,
        _ if n >> 121 == 0x7e => 13,
        _ if n >> 118 == 0x3fb => 11,
        _ => 1,
    }
}

/// Apply the single-link RFC 6724 source rules in order. Preserve caller
/// order on a tie. Explicit socket binds take precedence over this policy.
pub fn select_ipv6_source(
    destination: Ipv6Addr,
    sources: impl IntoIterator<Item = Ipv6Source>,
    prefer_temporary: bool,
) -> Option<Ipv6Addr> {
    let dst_scope = scope(destination);
    let dst_label = label(destination);
    let mut best = None;
    for source in sources {
        let ip = source.address;
        if ip.is_unspecified()
            || ip.is_multicast()
            || ip.is_loopback() != destination.is_loopback()
            || source.prefix_len > 128
        {
            continue;
        }
        let s = scope(ip);
        // Smallest sufficient scope, else the largest insufficient one.
        let appropriate = if s >= dst_scope { 32 - s } else { s };
        let same = (ip.to_bits() ^ destination.to_bits()).leading_zeros();
        let score = (
            ip == destination,
            appropriate,
            !source.deprecated,
            source.advertised_by_next_hop,
            label(ip) == dst_label,
            source.temporary == prefer_temporary,
            same.min(u32::from(source.prefix_len)),
        );
        if best.is_none_or(|(rank, _)| score > rank) {
            best = Some((score, ip));
        }
    }
    best.map(|(_, ip)| ip)
}
