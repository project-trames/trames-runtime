//! IGMPv1/v2/v3 and MLDv1/v2 membership messages (RFC 1112, 2236,
//! 2710, 9776, 9777). Parsing includes the IP envelope, Router Alert,
//! message checksum and all declared records. Views borrow the wire data.
use crate::{
    Error, Result, array, checksum,
    ip::{self, IpHeader, IpPacket},
    put, split, word,
};
use alloc::{vec, vec::Vec};
use core::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    time::Duration,
};

pub const IGMP: u8 = 2;
pub const ALL_HOSTS: IpAddr = IpAddr::V4(Ipv4Addr::new(224, 0, 0, 1));
pub const ALL_NODES: IpAddr = IpAddr::V6(Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1));

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Version {
    IgmpV1,
    IgmpV2,
    IgmpV3,
    MldV1,
    MldV2,
}
impl Version {
    pub fn modern(self) -> bool {
        matches!(self, Self::IgmpV3 | Self::MldV2)
    }
    pub fn ipv6(self) -> bool {
        matches!(self, Self::MldV1 | Self::MldV2)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    IsInclude = 1,
    IsExclude,
    ToInclude,
    ToExclude,
    Allow,
    Block,
}

#[derive(Clone, Copy, Debug)]
pub struct Sources<'a> {
    bytes: &'a [u8],
    width: usize,
}
impl Iterator for Sources<'_> {
    type Item = IpAddr;
    fn next(&mut self) -> Option<Self::Item> {
        let (item, tail) = self.bytes.split_at_checked(self.width)?;
        self.bytes = tail;
        Some(address(item))
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = self.bytes.len() / self.width;
        (n, Some(n))
    }
}
impl ExactSizeIterator for Sources<'_> {}

#[derive(Clone, Copy, Debug)]
pub struct Query<'a> {
    pub version: Version,
    /// An unspecified address denotes a general query.
    pub group: IpAddr,
    pub max_response: Duration,
    /// Zero indicates the protocol default.
    pub robustness: u8,
    pub interval: Duration,
    pub suppress: bool,
    pub sources: Sources<'a>,
}

#[derive(Clone, Copy, Debug)]
pub struct Record<'a> {
    /// Kept numeric so a reader can skip an unknown record type.
    pub kind: u8,
    pub group: IpAddr,
    pub sources: Sources<'a>,
    pub auxiliary: &'a [u8],
}

#[derive(Clone, Copy, Debug)]
pub struct Records<'a> {
    bytes: &'a [u8],
    width: usize,
    remaining: u16,
}
impl<'a> Records<'a> {
    fn read(&mut self) -> Result<Record<'a>> {
        let width = self.width;
        let (head, tail) = split(self.bytes, 4 + width)?;
        let group = address(&head[4..]);
        if !group.is_multicast() {
            return Err(Error::Invalid);
        }
        let (bytes, tail) = split(tail, usize::from(word(head, 2)) * width)?;
        let (auxiliary, rest) = split(tail, usize::from(head[1]) * 4)?;
        self.bytes = rest;
        self.remaining -= 1;
        Ok(Record {
            kind: head[0],
            group,
            sources: Sources { bytes, width },
            auxiliary,
        })
    }
}
impl<'a> Iterator for Records<'a> {
    type Item = Record<'a>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            None
        } else {
            self.read().ok()
        }
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = usize::from(self.remaining);
        (n, Some(n))
    }
}
impl ExactSizeIterator for Records<'_> {}

#[derive(Clone, Copy, Debug)]
pub enum Message<'a> {
    Query(Query<'a>),
    Report(Records<'a>),
    Legacy {
        version: Version,
        group: IpAddr,
        leave: bool,
    },
}

fn address(bytes: &[u8]) -> IpAddr {
    if bytes.len() == 4 {
        Ipv4Addr::from(array::<4>(bytes, 0)).into()
    } else {
        Ipv6Addr::from(array::<16>(bytes, 0)).into()
    }
}

fn write(out: &mut [u8], addr: IpAddr) {
    match addr {
        IpAddr::V4(a) => out.copy_from_slice(&a.octets()),
        IpAddr::V6(a) => out.copy_from_slice(&a.octets()),
    }
}

fn decode(code: u16, mantissa: u32) -> u64 {
    let code = u64::from(code);
    let top = 1 << mantissa;
    if code < top * 8 {
        code
    } else {
        (top | (code & (top - 1))) << (((code >> mantissa) & 7) + 3)
    }
}

fn router_alert(p: &IpPacket<'_>) -> Result<bool> {
    let v6 = p.header.source.is_ipv6();
    let mut rest = if v6 {
        if p.prefix[6] != 0 {
            return Ok(false);
        }
        let n = 8 * (usize::from(p.prefix[41]) + 1);
        &p.prefix[42..40 + n]
    } else {
        &p.prefix[20..]
    };
    let mut seen = false;
    while let Some(&kind) = rest.first() {
        if !v6 && kind == 0 {
            break;
        }
        if kind == u8::from(!v6) {
            rest = &rest[1..];
            continue;
        }
        let n = usize::from(*rest.get(1).ok_or(Error::Short)?) + if v6 { 2 } else { 0 };
        if n < 2 {
            return Err(Error::Invalid);
        }
        let (option, tail) = split(rest, n)?;
        if kind == if v6 { 5 } else { 148 } {
            if seen || option[2..] != [0, 0] {
                return Err(Error::Invalid);
            }
            seen = true;
        }
        rest = tail;
    }
    Ok(seen)
}

fn routers(v6: bool, modern: bool) -> IpAddr {
    if v6 {
        Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, if modern { 0x16 } else { 2 }).into()
    } else {
        Ipv4Addr::new(224, 0, 0, if modern { 22 } else { 2 }).into()
    }
}

fn sum(src: IpAddr, dst: IpAddr, body: &[u8]) -> Result<u16> {
    if src.is_ipv6() {
        checksum::transport(src, dst, ip::ICMPV6, body)
    } else {
        Ok(checksum::internet(body))
    }
}

/// Validate a complete, unfragmented membership message. The caller decides
/// which local or subscribed destinations are accepted on the receiving link.
pub fn parse(packet: &[u8]) -> Result<Message<'_>> {
    let p = IpPacket::parse(packet)?;
    let h = p.header;
    let v6 = h.source.is_ipv6();
    let b = p.payload;
    let width = if v6 { 16 } else { 4 };
    let old = if v6 { 24 } else { 8 };
    if h.hop_limit != 1
        || p.fragment.is_some()
        || !p.valid_checksum()
        || h.source.is_multicast()
        || matches!(h.source,IpAddr::V4(a) if a.is_broadcast())
        || matches!(h.source,IpAddr::V6(a) if !a.is_unicast_link_local() && !a.is_unspecified())
        || h.protocol != if v6 { ip::ICMPV6 } else { IGMP }
        || b.len() < 8
        || sum(h.source, h.destination, b)? != 0
    {
        return Err(Error::Invalid);
    }
    let alert = router_alert(&p)?;
    if v6 && !alert {
        return Err(Error::Invalid);
    }
    if matches!((v6, b[0]), (false, 0x22) | (true, 143)) {
        if !alert || h.destination != routers(v6, true) {
            return Err(Error::Invalid);
        }
        let records = Records {
            bytes: &b[8..],
            width,
            remaining: word(b, 6),
        };
        let mut check = records;
        while check.remaining != 0 {
            check.read()?;
        }
        return Ok(Message::Report(records));
    }
    if b.len() < old {
        return Err(Error::Short);
    }
    let group = address(&b[old - width..old]);
    if (v6, b[0]) == (true, 130) || (v6, b[0]) == (false, 0x11) {
        if matches!(h.source,IpAddr::V6(a) if !a.is_unicast_link_local()) {
            return Err(Error::Invalid);
        }
        let modern = b.len() != old;
        let version = match (v6, modern) {
            (false, false) if b[1] == 0 => Version::IgmpV1,
            (false, false) => Version::IgmpV2,
            (false, true) => Version::IgmpV3,
            (true, false) => Version::MldV1,
            (true, true) => Version::MldV2,
        };
        if !alert && version != Version::IgmpV1 {
            return Err(Error::Invalid);
        }
        let general = group.is_unspecified();
        // A querier may also address a local unicast or subscribed
        // multicast address. The receiving link checks assignment.
        if !general && (!group.is_multicast() || version == Version::IgmpV1) {
            return Err(Error::Invalid);
        }
        let (flags, interval, bytes) = if modern {
            let (ext, tail) = split(&b[old..], 4)?;
            let (bytes, _) = split(tail, usize::from(word(ext, 2)) * width)?;
            (ext[0], decode(ext[1].into(), 4), bytes)
        } else {
            (0, 0, &b[..0])
        };
        let sources = Sources { bytes, width };
        if general && !bytes.is_empty() || sources.into_iter().any(|a| !valid_source(a)) {
            return Err(Error::Invalid);
        }
        let ms = match version {
            Version::IgmpV1 => 10000,
            Version::IgmpV2 => 100 * u64::from(b[1]),
            Version::IgmpV3 => 100 * decode(b[1].into(), 4),
            Version::MldV1 => u64::from(word(b, 4)),
            Version::MldV2 => decode(word(b, 4), 12),
        };
        return Ok(Message::Query(Query {
            version,
            group,
            sources,
            max_response: Duration::from_millis(ms),
            suppress: flags & 8 != 0,
            robustness: flags & 7,
            interval: Duration::from_secs(interval),
        }));
    }
    let (version, leave) = match (v6, b[0]) {
        (false, 0x12) => (Version::IgmpV1, false),
        (false, 0x16) => (Version::IgmpV2, false),
        (false, 0x17) => (Version::IgmpV2, true),
        (true, 131) => (Version::MldV1, false),
        (true, 132) => (Version::MldV1, true),
        _ => return Err(Error::Unsupported),
    };
    if !group.is_multicast()
        || leave && h.destination != routers(v6, false)
        || version != Version::IgmpV1 && !alert
    {
        return Err(Error::Invalid);
    }
    Ok(Message::Legacy {
        version,
        group,
        leave,
    })
}

/// An individual source in a membership filter.
pub fn valid_source(a: IpAddr) -> bool {
    !a.is_multicast() && !a.is_unspecified() && !matches!(a,IpAddr::V4(v) if v.is_broadcast())
}

fn envelope(src: IpAddr, dst: IpAddr, size: usize) -> Result<Vec<u8>> {
    let v6 = src.is_ipv6();
    if src.is_multicast()
        || matches!(src,IpAddr::V6(a) if !a.is_unicast_link_local() && !a.is_unspecified())
        || matches!(src,IpAddr::V4(a) if a.is_broadcast())
    {
        return Err(Error::Invalid);
    }
    if size > 65535 {
        return Err(Error::TooLarge);
    }
    let mut h = IpHeader::new(src, dst, if v6 { 0 } else { IGMP });
    h.hop_limit = 1;
    h.traffic_class = 0xc0;
    let n = if v6 { 48 } else { 24 };
    let mut out = vec![0; n + size];
    h.emit(&mut out, n + size - h.size())?;
    if v6 {
        out[40..48].copy_from_slice(&[ip::ICMPV6, 0, 5, 2, 0, 0, 1, 0]);
    } else {
        out[0] = 0x46;
        out[20..24].copy_from_slice(&[148, 4, 0, 0]);
        ip::fill_v4_checksum(&mut out)?;
    }
    Ok(out)
}

/// Emit a full IGMPv1/v2 membership report, IGMPv2 Leave, or MLDv1 Report/Done.
pub fn legacy(src: IpAddr, group: IpAddr, version: Version, leave: bool) -> Result<Vec<u8>> {
    let v6 = src.is_ipv6();
    if version.ipv6() != v6 || !group.is_multicast() || group.is_ipv6() != v6 {
        return Err(Error::Invalid);
    }
    let kind = match (version, leave) {
        (Version::IgmpV1, false) => 0x12,
        (Version::IgmpV2, false) => 0x16,
        (Version::IgmpV2, true) => 0x17,
        (Version::MldV1, false) => 131,
        (Version::MldV1, true) => 132,
        _ => return Err(Error::Invalid),
    };
    let dst = if leave { routers(v6, false) } else { group };
    let mut out = envelope(src, dst, if v6 { 24 } else { 8 })?;
    let b = &mut out[if v6 { 48 } else { 24 }..];
    b[0] = kind;
    write(&mut b[if v6 { 8 } else { 4 }..], group);
    put(b, 2, sum(src, dst, b)?);
    Ok(out)
}

/// Emit a complete, single-record IGMPv3 or MLDv2 report. The caller
/// splits source lists to fit the egress MTU before calling this function.
pub fn report(src: IpAddr, group: IpAddr, kind: Kind, sources: &[IpAddr]) -> Result<Vec<u8>> {
    let v6 = src.is_ipv6();
    let width = if v6 { 16 } else { 4 };
    if !group.is_multicast()
        || group.is_ipv6() != v6
        || sources
            .iter()
            .any(|&a| a.is_ipv6() != v6 || !valid_source(a))
    {
        return Err(Error::Invalid);
    }
    let count = u16::try_from(sources.len()).map_err(|_| Error::TooLarge)?;
    let dst = routers(v6, true);
    let mut out = envelope(src, dst, 12 + width * (1 + usize::from(count)))?;
    let b = &mut out[if v6 { 48 } else { 24 }..];
    b[0] = if v6 { 143 } else { 0x22 };
    put(b, 6, 1);
    b[8] = kind as u8;
    put(b, 10, count);
    write(&mut b[12..12 + width], group);
    for (slot, &a) in b[12 + width..].chunks_exact_mut(width).zip(sources) {
        write(slot, a)
    }
    put(b, 2, sum(src, dst, b)?);
    Ok(out)
}
