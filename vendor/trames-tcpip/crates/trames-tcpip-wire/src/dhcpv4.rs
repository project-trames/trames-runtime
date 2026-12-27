//! Ethernet DHCPv4 payloads (RFC 2131 and 2132). The normal options field
//! is supported. Option overload in file/sname is explicitly unsupported.
use crate::{Error, Result, array, long, put, put32, word};
use core::net::Ipv4Addr;

pub const DISCOVER: u8 = 1;
pub const OFFER: u8 = 2;
pub const REQUEST: u8 = 3;
pub const DECLINE: u8 = 4;
pub const ACK: u8 = 5;
pub const NAK: u8 = 6;
pub const RELEASE: u8 = 7;
const COOKIE: [u8; 4] = [99, 130, 83, 99];

/// A validated BOOTP/DHCP reply or request with a single message type.
#[derive(Debug, Clone, Copy)]
pub struct Message<'a> {
    pub reply: bool,
    pub kind: u8,
    pub xid: u32,
    pub seconds: u16,
    pub broadcast: bool,
    pub client: Ipv4Addr,
    pub offered: Ipv4Addr,
    pub mac: [u8; 6],
    options: Options<'a>,
}
#[derive(Debug, Clone, Copy)]
pub struct Options<'a>(&'a [u8]);
impl<'a> Options<'a> {
    fn parse_next(&mut self) -> Result<Option<(u8, &'a [u8])>> {
        loop {
            let (&code, tail) = self.0.split_first().ok_or(Error::Short)?;
            self.0 = tail;
            match code {
                0 => continue,
                255 => {
                    self.0 = &[];
                    return Ok(None);
                }
                _ => {
                    let (&n, tail) = tail.split_first().ok_or(Error::Short)?;
                    let (value, rest) = crate::split(tail, usize::from(n))?;
                    self.0 = rest;
                    return Ok(Some((code, value)));
                }
            }
        }
    }
}
impl<'a> Iterator for Options<'a> {
    type Item = (u8, &'a [u8]);
    fn next(&mut self) -> Option<Self::Item> {
        self.parse_next().ok().flatten()
    }
}

impl<'a> Message<'a> {
    pub fn parse(data: &'a [u8]) -> Result<Self> {
        let (header, tail) = crate::split(data, 240)?;
        if header[236..] != COOKIE || header[1..3] != [1, 6] || !matches!(header[0], 1 | 2) {
            return Err(Error::Invalid);
        }
        let options = Options(tail);
        let mut probe = options;
        let mut kind = None;
        while let Some((code, value)) = probe.parse_next()? {
            match code {
                52 => return Err(Error::Unsupported),
                53 if value.len() == 1 && kind.is_none() => kind = Some(value[0]),
                53 => return Err(Error::Invalid),
                1 | 50 | 51 | 54 | 58 | 59 if value.len() != 4 => return Err(Error::Invalid),
                3 | 6 if value.is_empty() || !value.len().is_multiple_of(4) => {
                    return Err(Error::Invalid);
                }
                _ => {}
            }
        }
        Ok(Self {
            reply: header[0] == 2,
            kind: kind.ok_or(Error::Invalid)?,
            xid: long(header, 4),
            seconds: word(header, 8),
            broadcast: word(header, 10) & 0x8000 != 0,
            client: array::<4>(header, 12).into(),
            offered: array::<4>(header, 16).into(),
            mac: array(header, 28),
            options,
        })
    }
    pub fn options(&self) -> Options<'a> {
        self.options
    }
    pub fn value(&self, code: u8) -> Option<&'a [u8]> {
        self.options().find(|(c, _)| *c == code).map(|(_, v)| v)
    }
    pub fn number(&self, code: u8) -> Option<u32> {
        let value = self.value(code)?;
        Some(u32::from_be_bytes(value.try_into().ok()?))
    }
    pub fn addresses(&self, code: u8) -> impl Iterator<Item = Ipv4Addr> + 'a {
        self.options()
            .filter(move |(k, _)| *k == code)
            .flat_map(|(_, b)| b.as_chunks::<4>().0.iter().copied().map(Ipv4Addr::from))
    }
}

/// Client fields. The server identifier is only present on selecting
/// REQUEST, DECLINE and RELEASE messages.
#[derive(Debug, Clone, Copy)]
pub struct Request {
    pub kind: u8,
    pub xid: u32,
    pub seconds: u16,
    pub mac: [u8; 6],
    pub client: Ipv4Addr,
    pub requested: Option<Ipv4Addr>,
    pub server: Option<Ipv4Addr>,
}
impl Request {
    pub const LEN: usize = 300;
    pub fn emit(&self, out: &mut [u8]) -> Result<usize> {
        if !matches!(self.kind, DISCOVER | REQUEST | DECLINE | RELEASE) {
            return Err(Error::Invalid);
        }
        let b = out.get_mut(..Self::LEN).ok_or(Error::Short)?;
        b.fill(0);
        b[..3].copy_from_slice(&[1, 1, 6]);
        put32(b, 4, self.xid);
        put(b, 8, self.seconds);
        if self.client.is_unspecified() && matches!(self.kind, DISCOVER | REQUEST) {
            put(b, 10, 0x8000);
        }
        b[12..16].copy_from_slice(&self.client.octets());
        b[28..34].copy_from_slice(&self.mac);
        b[236..240].copy_from_slice(&COOKIE);
        let mut pos = 240;
        let mut option = |code, value: &[u8]| {
            b[pos] = code;
            b[pos + 1] = value.len() as u8;
            b[pos + 2..pos + 2 + value.len()].copy_from_slice(value);
            pos += 2 + value.len();
        };
        option(53, &[self.kind]);
        let mut id = [1u8; 7];
        id[1..].copy_from_slice(&self.mac);
        option(61, &id);
        if let Some(requested) = self.requested {
            option(50, &requested.octets());
        }
        if let Some(server) = self.server {
            option(54, &server.octets());
        }
        if matches!(self.kind, DISCOVER | REQUEST) {
            option(55, &[1, 3, 6, 51, 58, 59]);
        }
        b[pos] = 255;
        Ok(Self::LEN)
    }
}
