//! Ethernet II frames, with optional 802.1Q / provider VLAN tags.
use crate::{Error, Result, array, split, word};
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Ethernet<'a> {
    pub destination: [u8; 6],
    pub source: [u8; 6],
    pub ether_type: u16,
    /// Four bytes per tag (TPID and TCI), outermost first.
    pub tags: &'a [u8],
    pub payload: &'a [u8],
}
impl<'a> Ethernet<'a> {
    pub fn parse(data: &'a [u8]) -> Result<Self> {
        let (mac, mut rest) = split(data, 12)?;
        let kind = loop {
            let (t, next) = split(rest, 2)?;
            let kind = word(t, 0);
            if !matches!(kind, 0x8100 | 0x88a8) {
                break kind;
            }
            rest = split(next, 2)?.1;
        };
        let tag_bytes = data.len() - 12 - rest.len();
        Ok(Self {
            destination: array(mac, 0),
            source: array(mac, 6),
            ether_type: kind,
            tags: &data[12..12 + tag_bytes],
            payload: &rest[2..],
        })
    }
    pub fn emit(&self, out: &mut [u8]) -> Result<usize> {
        if !self.tags.len().is_multiple_of(4)
            || self
                .tags
                .as_chunks::<4>()
                .0
                .iter()
                .any(|t| !matches!(word(t, 0), 0x8100 | 0x88a8))
        {
            return Err(Error::Invalid);
        }
        let end = 14 + self.tags.len();
        let n = end + self.payload.len();
        let frame = out.get_mut(..n).ok_or(Error::Short)?;
        frame[..6].copy_from_slice(&self.destination);
        frame[6..12].copy_from_slice(&self.source);
        frame[12..end - 2].copy_from_slice(self.tags);
        crate::put(frame, end - 2, self.ether_type);
        frame[end..].copy_from_slice(self.payload);
        Ok(n)
    }
}

/// ARP over Ethernet for IPv4 (RFC 826). The envelope may have link padding.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Arp {
    pub reply: bool,
    pub sender_mac: [u8; 6],
    pub sender_ip: core::net::Ipv4Addr,
    pub target_mac: [u8; 6],
    pub target_ip: core::net::Ipv4Addr,
}

impl Arp {
    pub const LEN: usize = 28;
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let (p, _) = split(bytes, Self::LEN)?;
        if p[..6] != [0, 1, 8, 0, 6, 4] {
            return Err(Error::Unsupported);
        }
        let reply = match word(p, 6) {
            1 => false,
            2 => true,
            _ => return Err(Error::Unsupported),
        };
        Ok(Self {
            reply,
            sender_mac: array(p, 8),
            sender_ip: array::<4>(p, 14).into(),
            target_mac: array(p, 18),
            target_ip: array::<4>(p, 24).into(),
        })
    }
    pub fn emit(&self, out: &mut [u8]) -> Result<usize> {
        let p = out.get_mut(..Self::LEN).ok_or(Error::Short)?;
        p[..8].copy_from_slice(&[0, 1, 8, 0, 6, 4, 0, 1 + u8::from(self.reply)]);
        p[8..14].copy_from_slice(&self.sender_mac);
        p[14..18].copy_from_slice(&self.sender_ip.octets());
        p[18..24].copy_from_slice(&self.target_mac);
        p[24..].copy_from_slice(&self.target_ip.octets());
        Ok(Self::LEN)
    }
}
