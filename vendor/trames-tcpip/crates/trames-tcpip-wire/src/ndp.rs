//! IPv6 Neighbor Discovery for Ethernet (RFC 4861, RFC 6980).
//! These views require a complete IPv6 packet and check the ICMPv6 checksum.
use crate::{
    Error, Result, array, icmp,
    ip::{ICMPV6, IpPacket},
    long, word,
};
use core::net::{IpAddr, Ipv6Addr};

/// Multicast group to join for a unicast or anycast address.
pub fn solicited_node(target: Ipv6Addr) -> Ipv6Addr {
    Ipv6Addr::from_bits(0xff02_0000_0000_0000_0000_0001_ff00_0000 | (target.to_bits() & 0xffffff))
}

#[derive(Clone, Copy, Debug)]
pub struct Options<'a>(&'a [u8]);
impl<'a> Options<'a> {
    /// Verify the entire option chain, including unknown options, before use.
    pub fn parse(mut p: &'a [u8]) -> Result<Self> {
        let options = Self(p);
        while !p.is_empty() {
            let n = usize::from(*p.get(1).ok_or(Error::Short)?) * 8;
            if n == 0 || matches!(p[0], 1 | 2) && n != 8 {
                return Err(Error::Invalid);
            }
            p = p.get(n..).ok_or(Error::Short)?;
        }
        Ok(options)
    }
    pub fn source_mac(self) -> Option<[u8; 6]> {
        self.find_mac(1)
    }
    fn find_mac(mut self, kind: u8) -> Option<[u8; 6]> {
        self.find(|o| o[0] == kind).map(|o| array(o, 2))
    }
}
impl<'a> Iterator for Options<'a> {
    /// A full option, including the type and length.
    type Item = &'a [u8];
    fn next(&mut self) -> Option<Self::Item> {
        let n = usize::from(*self.0.get(1)?) * 8;
        let (head, tail) = self.0.split_at(n);
        self.0 = tail;
        Some(head)
    }
}

fn envelope<'a>(ip: &IpPacket<'a>) -> Result<(Ipv6Addr, Ipv6Addr, icmp::Message<'a>)> {
    let h = ip.header;
    let (IpAddr::V6(src), IpAddr::V6(dst)) = (h.source, h.destination) else {
        return Err(Error::Invalid);
    };
    if h.hop_limit != 255
        || h.protocol != ICMPV6
        || ip.fragment.is_some()
        || src.is_multicast()
        || ip.payload_len != ip.payload.len()
        || !icmp::valid_checksum(h.source, h.destination, ip.payload)
    {
        return Err(Error::Invalid);
    }
    let message = icmp::Message::parse(ip.payload)?;
    if message.code != 0 {
        return Err(Error::Invalid);
    }
    Ok((src, dst, message))
}

/// Flags carried in a Neighbor Advertisement.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Flags {
    pub router: bool,
    pub solicited: bool,
    pub override_mac: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Neighbor {
    pub target: Ipv6Addr,
    /// None for a solicitation, Some for an advertisement.
    pub advertisement: Option<Flags>,
    /// Source link address for NS or target link address for NA.
    pub mac: Option<[u8; 6]>,
}
impl Neighbor {
    pub fn parse(ip: &IpPacket<'_>) -> Result<Self> {
        let (src, dst, p) = envelope(ip)?;
        let (addr, options) = crate::split(p.data, 16)?;
        let target = Ipv6Addr::from(array::<16>(addr, 0));
        if target.is_multicast() || target.is_unspecified() {
            return Err(Error::Invalid);
        }
        let options = Options::parse(options)?;
        match p.kind {
            135 => {
                let mac = options.source_mac();
                if src.is_unspecified() && mac.is_some()
                    || (src.is_unspecified() || dst.is_multicast()) && dst != solicited_node(target)
                {
                    return Err(Error::Invalid);
                }
                Ok(Self {
                    target,
                    advertisement: None,
                    mac,
                })
            }
            136 => {
                let flags = p.parameter[0];
                let solicited = flags & 0x40 != 0;
                if src.is_unspecified() || solicited && dst.is_multicast() {
                    return Err(Error::Invalid);
                }
                Ok(Self {
                    target,
                    advertisement: Some(Flags {
                        router: flags & 0x80 != 0,
                        solicited,
                        override_mac: flags & 0x20 != 0,
                    }),
                    mac: options.find_mac(2),
                })
            }
            _ => Err(Error::Unsupported),
        }
    }
    /// Write the ICMPv6 body. Set the IPv6 hop limit to 255.
    pub fn emit(&self, src: Ipv6Addr, dst: Ipv6Addr, out: &mut [u8]) -> Result<usize> {
        let mut body = [0u8; 24];
        body[..16].copy_from_slice(&self.target.octets());
        let (kind, flags) = if let Some(f) = self.advertisement {
            (
                136,
                (u8::from(f.router) << 7)
                    | (u8::from(f.solicited) << 6)
                    | (u8::from(f.override_mac) << 5),
            )
        } else {
            (135, 0)
        };
        let n = if let Some(mac) = self.mac {
            body[16] = 1 + u8::from(self.advertisement.is_some());
            body[17] = 1;
            body[18..].copy_from_slice(&mac);
            24
        } else {
            16
        };
        icmp::Message {
            kind,
            code: 0,
            parameter: [flags, 0, 0, 0],
            data: &body[..n],
        }
        .emit(src.into(), dst.into(), out)
    }
}

/// RFC 4191 route preference. Reserved values have different meanings in
/// the RA header and Route Information options.
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub enum Preference {
    Low,
    #[default]
    Medium,
    High,
}
impl Preference {
    fn decode(flags: u8) -> Option<Self> {
        match (flags >> 3) & 3 {
            0 => Some(Self::Medium),
            1 => Some(Self::High),
            3 => Some(Self::Low),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RouteInformation {
    pub prefix: Ipv6Addr,
    pub prefix_len: u8,
    pub preference: Preference,
    pub lifetime_secs: u32,
}
impl RouteInformation {
    /// Pass the complete option from [`Options`], including type and length.
    pub fn parse(option: &[u8]) -> Result<Self> {
        let (h, p) = crate::split(option, 8)?;
        if h[0] != 24
            || !(1..=3).contains(&h[1])
            || usize::from(h[1]) * 8 != option.len()
            || usize::from(h[2]) > p.len() * 8
        {
            return Err(Error::Invalid);
        }
        let mut bytes = [0; 16];
        bytes[..p.len()].copy_from_slice(p);
        let mask = u128::MAX.checked_shl(128 - u32::from(h[2])).unwrap_or(0);
        Ok(Self {
            prefix: Ipv6Addr::from_bits(u128::from_be_bytes(bytes) & mask),
            prefix_len: h[2],
            preference: Preference::decode(h[3]).ok_or(Error::Invalid)?,
            lifetime_secs: long(h, 4),
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct RouterAdvertisement<'a> {
    pub router: Ipv6Addr,
    pub hop_limit: u8,
    pub flags: u8,
    pub lifetime_secs: u16,
    pub reachable_ms: u32,
    pub retransmit_ms: u32,
    pub options: Options<'a>,
}
impl<'a> RouterAdvertisement<'a> {
    pub fn preference(&self) -> Preference {
        Preference::decode(self.flags).unwrap_or_default()
    }
    pub fn managed(&self) -> bool {
        self.flags & 0x80 != 0
    }
    pub fn other_config(&self) -> bool {
        self.flags & 0x40 != 0
    }
    pub fn parse(ip: &IpPacket<'a>) -> Result<Self> {
        let (router, _, p) = envelope(ip)?;
        if !router.is_unicast_link_local() || p.kind != 134 {
            return Err(Error::Invalid);
        }
        let (header, tail) = crate::split(p.data, 8)?;
        Ok(Self {
            router,
            hop_limit: p.parameter[0],
            flags: p.parameter[1],
            lifetime_secs: word(&p.parameter, 2),
            reachable_ms: long(header, 0),
            retransmit_ms: long(header, 4),
            options: Options::parse(tail)?,
        })
    }
}
