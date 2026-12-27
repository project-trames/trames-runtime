//! ICMPv4 and ICMPv6. Error messages can carry a truncated quoted datagram.
use crate::{
    Error, Result, checksum,
    ip::{ICMPV6, IpPacket},
    put, split, word,
};
use core::net::IpAddr;

#[derive(Debug, Clone, Copy)]
pub struct Message<'a> {
    pub kind: u8,
    pub code: u8,
    pub parameter: [u8; 4],
    pub data: &'a [u8],
}
impl<'a> Message<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self> {
        let (prefix, data) = split(bytes, 8)?;
        Ok(Self {
            kind: prefix[0],
            code: prefix[1],
            parameter: crate::array(prefix, 4),
            data,
        })
    }
    pub fn identifier(&self) -> u16 {
        word(&self.parameter, 0)
    }
    pub fn sequence(&self) -> u16 {
        word(&self.parameter, 2)
    }
    pub fn quote(&self) -> Result<IpPacket<'a>> {
        IpPacket::quoted(self.data)
    }
    pub fn emit(&self, src: IpAddr, dst: IpAddr, buf: &mut [u8]) -> Result<usize> {
        let n = self.data.len() + 8;
        let bytes = buf.get_mut(..n).ok_or(Error::Short)?;
        bytes[0] = self.kind;
        bytes[1] = self.code;
        bytes[4..8].copy_from_slice(&self.parameter);
        bytes[8..].copy_from_slice(self.data);
        fill_checksum(src, dst, bytes)?;
        Ok(n)
    }
}
fn sum(src: IpAddr, dst: IpAddr, buf: &[u8]) -> Result<u16> {
    match (src, dst) {
        (IpAddr::V4(_), IpAddr::V4(_)) => Ok(checksum::internet(buf)),
        (IpAddr::V6(_), IpAddr::V6(_)) => checksum::transport(src, dst, ICMPV6, buf),
        _ => Err(Error::Invalid),
    }
}
pub fn valid_checksum(src: IpAddr, dst: IpAddr, buf: &[u8]) -> bool {
    buf.len() >= 4 && sum(src, dst, buf) == Ok(0)
}
pub fn fill_checksum(src: IpAddr, dst: IpAddr, buf: &mut [u8]) -> Result<()> {
    if buf.len() < 4 {
        return Err(Error::Short);
    }
    put(buf, 2, 0);
    let c = sum(src, dst, buf)?;
    put(buf, 2, c);
    Ok(())
}

/// An ICMP error identified by the family of its quoted datagram. `info`
/// contains the next-hop MTU for size errors or the parameter pointer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Report {
    pub kind: u8,
    pub code: u8,
    pub info: u32,
}
impl Report {
    pub fn mtu(self, v6: bool) -> Option<usize> {
        matches!((v6, self.kind, self.code), (false, 3, 4) | (true, 2, 0))
            .then_some(self.info as usize)
    }
    pub fn unreachable(self, v6: bool) -> bool {
        matches!((v6, self.kind), (false, 3) | (true, 1)) && self.mtu(v6).is_none()
    }
}
impl<'a> Message<'a> {
    /// Decode a quoted error. The caller verifies the outer checksum,
    /// destination, interface, transport tuple and outstanding sequence.
    pub fn report(&self, v6: bool) -> Result<(Report, IpPacket<'a>)> {
        let packet = self.quote()?;
        if packet.header.source.is_ipv6() != v6
            || !packet.valid_checksum()
            || packet.fragment.is_some_and(|f| f.offset != 0)
        {
            return Err(Error::Invalid);
        }
        let len = packet.prefix.len() + packet.payload_len;
        let info = match (v6, self.kind, self.code) {
            (false, 3, 4) => {
                let mtu = usize::from(word(&self.parameter, 2));
                // RFC 1191 section 7.1, for routers without a next-hop MTU.
                let mtu = if mtu == 0 {
                    [
                        65535, 32000, 17914, 8166, 4352, 2002, 1492, 1006, 508, 296, 68,
                    ]
                    .into_iter()
                    .find(|&n| n < len)
                    .ok_or(Error::Invalid)?
                } else {
                    mtu
                };
                if mtu < 68 || mtu >= len || !packet.header.dont_fragment {
                    return Err(Error::Invalid);
                }
                mtu as u32
            }
            (true, 2, 0) => {
                let mtu = u32::from_be_bytes(self.parameter);
                if mtu < 1280 || mtu as usize >= len {
                    return Err(Error::Invalid);
                }
                mtu
            }
            (false, 12, 0..=2) => u32::from(self.parameter[0]),
            (true, 4, 0..=2) => u32::from_be_bytes(self.parameter),
            (false, 3, 0..=15) | (true, 1, 0..=7) | (false, 11, 0..=1) | (true, 3, 0..=1) => 0,
            _ => return Err(Error::Unsupported),
        };
        Ok((
            Report {
                kind: self.kind,
                code: self.code,
                info,
            },
            packet,
        ))
    }
}
