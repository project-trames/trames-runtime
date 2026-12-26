//! Shared IPv4/IPv6 envelope. Lengths are measured in bytes.
use crate::{Error, Result, array, checksum, long, put, put32, split, word};
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr};

pub const ICMP: u8 = 1;
pub const TCP: u8 = 6;
pub const UDP: u8 = 17;
pub const ICMPV6: u8 = 58;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IpHeader {
    pub source: IpAddr,
    pub destination: IpAddr,
    pub protocol: u8,
    pub hop_limit: u8,
    pub traffic_class: u8,
    pub flow_label: u32,
    pub dont_fragment: bool,
    pub id: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Fragment {
    pub id: u32,
    pub offset: u16,
    pub more: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IpPacket<'a> {
    pub header: IpHeader,
    pub prefix: &'a [u8],
    pub payload: &'a [u8],
    pub fragment: Option<Fragment>,
    /// Length in the header, which can exceed the bytes present in ICMP quotes.
    pub payload_len: usize,
}

impl IpHeader {
    pub fn new(source: IpAddr, destination: IpAddr, protocol: u8) -> Self {
        Self {
            source,
            destination,
            protocol,
            hop_limit: 64,
            traffic_class: 0,
            flow_label: 0,
            dont_fragment: false,
            id: 0,
        }
    }
    pub fn size(self) -> usize {
        if self.source.is_ipv4() { 20 } else { 40 }
    }
    pub fn emit(&self, buf: &mut [u8], payload_len: usize) -> Result<()> {
        let prefix = buf.get_mut(..self.size()).ok_or(Error::Short)?;
        let len = u16::try_from(payload_len).map_err(|_| Error::TooLarge)?;
        match (self.source, self.destination) {
            (IpAddr::V4(a), IpAddr::V4(b)) => {
                let total = len.checked_add(20).ok_or(Error::TooLarge)?;
                prefix[0] = 0x45;
                prefix[1] = self.traffic_class;
                put(prefix, 2, total);
                put(prefix, 4, self.id);
                put(prefix, 6, if self.dont_fragment { 0x4000 } else { 0 });
                prefix[8] = self.hop_limit;
                prefix[9] = self.protocol;
                prefix[12..16].copy_from_slice(&a.octets());
                prefix[16..20].copy_from_slice(&b.octets());
                fill_v4_checksum(prefix)?;
            }
            (IpAddr::V6(a), IpAddr::V6(b)) => {
                put32(
                    prefix,
                    0,
                    0x60000000
                        | (u32::from(self.traffic_class) << 20)
                        | (self.flow_label & 0xfffff),
                );
                put(prefix, 4, len);
                prefix[6] = self.protocol;
                prefix[7] = self.hop_limit;
                prefix[8..24].copy_from_slice(&a.octets());
                prefix[24..40].copy_from_slice(&b.octets());
            }
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }
}

fn v4_header_len(bytes: &[u8]) -> Result<usize> {
    let first = *bytes.first().ok_or(Error::Short)?;
    if first >> 4 != 4 || first & 15 < 5 {
        return Err(Error::Invalid);
    }
    let len = ((first & 15) * 4) as usize;
    if len > bytes.len() {
        return Err(Error::Short);
    }
    Ok(len)
}
pub fn fill_v4_checksum(bytes: &mut [u8]) -> Result<()> {
    let n = v4_header_len(bytes)?;
    put(bytes, 10, 0);
    let c = checksum::internet(&bytes[..n]);
    put(bytes, 10, c);
    Ok(())
}
pub fn valid_v4_checksum(bytes: &[u8]) -> bool {
    v4_header_len(bytes).is_ok_and(|n| checksum::internet(&bytes[..n]) == 0)
}
pub fn set_flow_label(bytes: &mut [u8], label: u32) -> Result<()> {
    if bytes.len() < 40 {
        return Err(Error::Short);
    }
    if bytes[0] >> 4 != 6 {
        return Err(Error::Invalid);
    }
    let bits = (long(bytes, 0) & 0xfff00000) | (label & 0xfffff);
    put32(bytes, 0, bits);
    Ok(())
}

impl<'a> IpPacket<'a> {
    /// Parse one datagram, excluding any trailing link padding.
    pub fn parse(data: &'a [u8]) -> Result<Self> {
        Self::decode(data, false)
    }
    /// Parse the available prefix of a datagram quoted in an ICMP message.
    pub fn quoted(data: &'a [u8]) -> Result<Self> {
        Self::decode(data, true)
    }
    pub fn valid_checksum(&self) -> bool {
        self.header.source.is_ipv6() || checksum::internet(self.prefix) == 0
    }
    fn decode(data: &'a [u8], quoted: bool) -> Result<Self> {
        let mut fragment = None;
        let (mut h, mut pos, total) = match data.first().ok_or(Error::Short)? >> 4 {
            4 => {
                let n = v4_header_len(data)?;
                let source = Ipv4Addr::from(array::<4>(data, 12));
                let dest = Ipv4Addr::from(array::<4>(data, 16));
                let mut h = IpHeader::new(source.into(), dest.into(), data[9]);
                h.traffic_class = data[1];
                h.hop_limit = data[8];
                h.id = word(data, 4);
                let flags = word(data, 6);
                h.dont_fragment = flags & 0x4000 != 0;
                if flags & 0x3fff != 0 {
                    if flags & 0xc000 != 0 {
                        return Err(Error::Invalid);
                    }
                    fragment = Some(Fragment {
                        id: h.id.into(),
                        offset: (flags & 0x1fff) * 8,
                        more: flags & 0x2000 != 0,
                    });
                }
                (h, n, usize::from(word(data, 2)))
            }
            6 => {
                split(data, 40)?;
                let source = Ipv6Addr::from(array::<16>(data, 8));
                let dest = Ipv6Addr::from(array::<16>(data, 24));
                let mut h = IpHeader::new(source.into(), dest.into(), data[6]);
                h.hop_limit = data[7];
                h.traffic_class = (long(data, 0) >> 20) as u8;
                h.flow_label = long(data, 0) & 0xfffff;
                (h, 40, 40 + usize::from(word(data, 4)))
            }
            _ => return Err(Error::Invalid),
        };
        if total < pos {
            return Err(Error::Invalid);
        }
        if !quoted && data.len() < total {
            return Err(Error::Short);
        }
        let data = &data[..total.min(data.len())];
        if h.source.is_ipv6() {
            // Stop at Fragment; its payload can start mid-header. Remaining
            // extensions are interpreted only after the packet is reassembled.
            while matches!(h.protocol, 0 | 43 | 44 | 60) {
                let rest = &data[pos..];
                let (start, _) = split(rest, 8)?;
                if h.protocol == 44 {
                    let flags = word(start, 2);
                    if start[1] != 0 || flags & 6 != 0 {
                        return Err(Error::Invalid);
                    }
                    fragment = Some(Fragment {
                        id: long(start, 4),
                        offset: flags & 0xfff8,
                        more: flags & 1 != 0,
                    });
                    h.protocol = start[0];
                    pos += 8;
                    break;
                }
                if h.protocol == 0 && pos != 40 {
                    return Err(Error::Invalid);
                }
                if h.protocol == 43 && start[3] != 0 {
                    return Err(Error::Unsupported);
                }
                let size = (usize::from(start[1]) + 1) * 8;
                let (ext, _) = split(rest, size)?;
                if matches!(h.protocol, 0 | 60) {
                    let mut options = &ext[2..];
                    while let Some(&kind) = options.first() {
                        if kind == 0 {
                            options = &options[1..];
                            continue;
                        }
                        if kind & 0xc0 != 0 {
                            return Err(Error::Unsupported);
                        }
                        let len = usize::from(*options.get(1).ok_or(Error::Short)?);
                        options = split(options, len + 2)?.1;
                    }
                }
                h.protocol = start[0];
                pos += size;
            }
        }
        Ok(Self {
            header: h,
            prefix: &data[..pos],
            payload: &data[pos..],
            payload_len: total - pos,
            fragment,
        })
    }
}
