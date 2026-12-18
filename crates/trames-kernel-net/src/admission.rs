// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux socket creation rules shared by descriptor creation, socketpair,
//! network namespaces and the two deployments. No provider or FD allocation.
use crate::{NetError, Result};

const TYPE_MASK: u32 = 15;
const FLAGS: u32 = 0x800 | 0x80000;

pub fn validate_flags(raw: u32) -> Result<()> {
    if raw & !(TYPE_MASK | FLAGS) != 0 {
        return Err(NetError(22));
    }
    Ok(())
}

pub fn kind(family: u32, raw: u32) -> Result<u32> {
    validate_flags(raw)?;
    if !matches!(family, 1 | 2 | 10 | 16 | 17) {
        return Err(NetError(97));
    }
    let ty = raw & TYPE_MASK;
    if ty > 10 {
        return Err(NetError(22));
    }
    Ok(ty)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Authority {
    None,
    Ping,
    Raw,
}

/// Linux redirects legacy AF_INET/SOCK_PACKET to AF_PACKET before
/// interpreting the IP protocol number. Packet sockets check CAP_NET_RAW
/// before looking up the transport. Internet raw sockets do so after lookup.
pub fn authority(family: u32, raw: u32, protocol: u32) -> Result<Authority> {
    let kind = kind(family, raw)?;
    if family == 17 || (family == 2 && kind == 10) {
        return Ok(Authority::Raw);
    }
    if matches!(family, 2 | 10) {
        Internet::validate(family, kind, protocol)?;
        if kind == 3 {
            return Ok(Authority::Raw);
        }
        if Internet::ping(family, kind, protocol) {
            return Ok(Authority::Ping);
        }
    }
    Ok(Authority::None)
}

/// Normalize SOCK_RAW before creating either endpoint, including on
/// socketpair. SO_TYPE and message truncation then see a datagram socket.
pub fn unix(raw: u32, protocol: u32) -> Result<u32> {
    let kind = kind(1, raw)?;
    if protocol > 1 {
        return Err(NetError(93));
    }
    match kind {
        1 | 2 | 5 => Ok(kind),
        3 => Ok(2),
        _ => Err(NetError(94)),
    }
}

pub fn netlink(kind: u32, protocol: u32) -> Result<()> {
    if !matches!(kind, 2 | 3) {
        return Err(NetError(94));
    }
    if !matches!(protocol, 0 | 12 | 15) {
        return Err(NetError(93));
    }
    Ok(())
}

pub fn packet(kind: u32, protocol: u32) -> Result<u16> {
    if !matches!(kind, 2 | 3) {
        return Err(NetError(94));
    }
    // packet_create takes the network-order low half of the protocol argument.
    Ok(u16::from_be(protocol as u16))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    Tcp,
    Udp,
    Ping,
    Raw,
}
impl Transport {
    // Internal tags carried by the original socket backends.
    pub fn tag(self) -> u32 {
        match self {
            Self::Tcp => 1,
            Self::Udp => 2,
            Self::Ping => 3,
            Self::Raw => 4,
        }
    }
    pub fn packet_stack(self) -> bool {
        matches!(self, Self::Ping | Self::Raw)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Internet {
    pub transport: Transport,
    pub protocol: u8,
}
impl Internet {
    /// Check the protocol number and lookup failure before testing raw
    /// privileges. The provider's actual transport support is checked later.
    pub fn validate(family: u32, kind: u32, protocol: u32) -> Result<()> {
        if !matches!(family, 2 | 10) {
            return Err(NetError(97));
        }
        if kind > 10 || protocol > 262 {
            return Err(NetError(22));
        }
        if kind == 3 && protocol == 0 {
            return Err(NetError(93));
        }
        Ok(())
    }
    pub fn ping(family: u32, kind: u32, protocol: u32) -> bool {
        matches!((family, kind, protocol), (2, 2, 1) | (10, 2, 58))
    }
    pub fn new(family: u32, kind: u32, protocol: u32) -> Result<Self> {
        use Transport::*;
        Self::validate(family, kind, protocol)?;
        let (transport, protocol) = match (kind, protocol) {
            (1, 0 | 6) => (Tcp, 6),
            (2, 0 | 17) => (Udp, 17),
            _ if Self::ping(family, kind, protocol) => (Ping, protocol as u8),
            (3, 6 | 17 | 255) => (Raw, protocol as u8),
            (3, 1) if family == 2 => (Raw, 1),
            (3, 58) if family == 10 => (Raw, 58),
            (1..=3, _) => return Err(NetError(93)),
            _ => return Err(NetError(94)),
        };
        Ok(Self {
            transport,
            protocol,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn flags_then_family_then_type_and_protocol() {
        for flags in [0, 0x800, 0x80000, FLAGS] {
            assert_eq!(unix(flags | 3, 0), Ok(2));
            assert_eq!(unix(flags | 3, 1), Ok(2));
            assert_eq!(unix(flags | 4, 1), Err(NetError(94)));
            assert_eq!(unix(flags | 4, 2), Err(NetError(93)));
            assert_eq!(unix(flags | 11, 2), Err(NetError(22)));
            assert_eq!(kind(999, flags | 11), Err(NetError(97)));
            assert_eq!(kind(999, flags | 16), Err(NetError(22)));
        }
        assert_eq!(netlink(1, 1), Err(NetError(94)));
        assert_eq!(packet(2, 0x12340008), Ok(u16::from_be(8)));
    }
    #[test]
    fn authority_order_and_legacy_packet_redirect() {
        assert_eq!(authority(2, FLAGS | 10, u32::MAX), Ok(Authority::Raw));
        assert_eq!(authority(10, 10, u32::MAX), Err(NetError(22)));
        assert_eq!(authority(17, 1, 0), Ok(Authority::Raw));
        assert_eq!(authority(17, 11, 0), Err(NetError(22)));
        assert_eq!(authority(2, 3, 0), Err(NetError(93)));
        assert_eq!(authority(2, 3, 1), Ok(Authority::Raw));
        assert_eq!(authority(10, 2, 58), Ok(Authority::Ping));
        assert_eq!(authority(2, 2, 0), Ok(Authority::None));
    }
    #[test]
    fn default_protocol_and_packet_stack_selection() {
        for (family, echo, other) in [(2, 1, 58), (10, 58, 1)] {
            let new = |kind, protocol| Internet::new(family, kind, protocol);
            assert_eq!(new(1, 0), new(1, 6));
            assert_eq!(new(2, 0), new(2, 17));
            assert_eq!(new(1, 0).unwrap().transport, Transport::Tcp);
            assert_eq!(new(2, 0).unwrap().transport, Transport::Udp);
            assert_eq!(new(2, echo).unwrap().transport, Transport::Ping);
            assert_eq!(new(2, other), Err(NetError(93)));
            assert_eq!(new(3, 0), Err(NetError(93)));
            for protocol in [echo, 6, 17, 255] {
                assert!(new(3, protocol).unwrap().transport.packet_stack());
            }
            assert_eq!(new(1, u32::MAX), Err(NetError(22)));
            assert_eq!(new(5, 263), Err(NetError(22)));
            assert_eq!(new(5, 262), Err(NetError(94)));
        }
    }
}
