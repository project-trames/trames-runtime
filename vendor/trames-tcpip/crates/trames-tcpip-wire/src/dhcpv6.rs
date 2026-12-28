//! DHCPv6 client/server messages and nested options (RFC 9915).
//! Relay encapsulation has a different header and is not parsed here.
use crate::{Error, Result, array, long, put, split, word};
use core::net::Ipv6Addr;

pub const CLIENT_PORT: u16 = 546;
pub const SERVER_PORT: u16 = 547;
pub const ALL_SERVERS: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 1, 2);
pub const SOLICIT: u8 = 1;
pub const ADVERTISE: u8 = 2;
pub const REQUEST: u8 = 3;
pub const RENEW: u8 = 5;
pub const REBIND: u8 = 6;
pub const REPLY: u8 = 7;
pub const DECLINE: u8 = 9;
pub const INFORMATION_REQUEST: u8 = 11;
pub const CLIENT_ID: u16 = 1;
pub const SERVER_ID: u16 = 2;
pub const IA_NA: u16 = 3;
pub const IA_ADDR: u16 = 5;
pub const ORO: u16 = 6;
pub const PREFERENCE: u16 = 7;
pub const ELAPSED_TIME: u16 = 8;
pub const STATUS_CODE: u16 = 13;
pub const RAPID_COMMIT: u16 = 14;
pub const DNS_SERVERS: u16 = 23;
pub const DOMAIN_LIST: u16 = 24;
pub const REFRESH_TIME: u16 = 32;
pub const SOL_MAX_RT: u16 = 82;
pub const INF_MAX_RT: u16 = 83;

#[derive(Clone, Copy, Debug)]
pub struct Options<'a>(&'a [u8]);
impl<'a> Options<'a> {
    pub fn parse(mut p: &'a [u8]) -> Result<Self> {
        let view = Self(p);
        while !p.is_empty() {
            let (header, tail) = split(p, 4)?;
            p = split(tail, usize::from(word(header, 2)))?.1;
        }
        Ok(view)
    }
    /// Read a singleton option. Reject ambiguous duplicates.
    pub fn unique(self, code: u16) -> Result<Option<&'a [u8]>> {
        let mut matches = self.filter(|(k, _)| *k == code);
        let first = matches.next().map(|(_, data)| data);
        if matches.next().is_some() {
            return Err(Error::Invalid);
        }
        Ok(first)
    }
    pub fn status(self) -> Result<u16> {
        match self.unique(STATUS_CODE)? {
            None => Ok(0),
            Some(s) if s.len() >= 2 => Ok(word(s, 0)),
            Some(_) => Err(Error::Short),
        }
    }
}
impl<'a> Iterator for Options<'a> {
    type Item = (u16, &'a [u8]);
    fn next(&mut self) -> Option<Self::Item> {
        let (header, rest) = self.0.split_at_checked(4)?;
        let (value, tail) = rest.split_at(usize::from(word(header, 2)));
        self.0 = tail;
        Some((word(header, 0), value))
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Message<'a> {
    pub kind: u8,
    pub transaction: [u8; 3],
    pub options: Options<'a>,
}
impl<'a> Message<'a> {
    pub fn parse(data: &'a [u8]) -> Result<Self> {
        let (h, tail) = split(data, 4)?;
        if !(1..=11).contains(&h[0]) {
            return Err(Error::Unsupported);
        }
        Ok(Self {
            kind: h[0],
            transaction: array(h, 1),
            options: Options::parse(tail)?,
        })
    }
}

/// Non-temporary address association (IA_NA).
#[derive(Clone, Copy, Debug)]
pub struct Association<'a> {
    pub id: u32,
    pub t1: u32,
    pub t2: u32,
    pub options: Options<'a>,
}
impl<'a> Association<'a> {
    pub fn parse(data: &'a [u8]) -> Result<Self> {
        let (h, tail) = split(data, 12)?;
        let (t1, t2) = (long(h, 4), long(h, 8));
        if t2 != 0 && t1 > t2 {
            return Err(Error::Invalid);
        }
        Ok(Self {
            id: long(h, 0),
            t1,
            t2,
            options: Options::parse(tail)?,
        })
    }
}
#[derive(Clone, Copy, Debug)]
pub struct Address<'a> {
    pub address: Ipv6Addr,
    pub preferred: u32,
    pub valid: u32,
    pub options: Options<'a>,
}
impl<'a> Address<'a> {
    pub fn parse(data: &'a [u8]) -> Result<Self> {
        let (h, tail) = split(data, 24)?;
        let (preferred, valid) = (long(h, 16), long(h, 20));
        if preferred > valid {
            return Err(Error::Invalid);
        }
        Ok(Self {
            address: Ipv6Addr::from(array::<16>(h, 0)),
            preferred,
            valid,
            options: Options::parse(tail)?,
        })
    }
}

/// Write a TLV into caller storage. The closure writes the value (including
/// any nested TLVs) and returns its length. Returns the total option size.
pub fn write_option(
    out: &mut [u8],
    code: u16,
    fill: impl FnOnce(&mut [u8]) -> Result<usize>,
) -> Result<usize> {
    let data = out.get_mut(4..).ok_or(Error::Short)?;
    let len = fill(data)?;
    if len > data.len() {
        return Err(Error::Short);
    }
    let n = u16::try_from(len).map_err(|_| Error::TooLarge)?;
    put(out, 0, code);
    put(out, 2, n);
    Ok(4 + len)
}

pub fn emit_option(out: &mut [u8], code: u16, data: &[u8]) -> Result<usize> {
    write_option(out, code, |dst| {
        dst.get_mut(..data.len())
            .ok_or(Error::Short)?
            .copy_from_slice(data);
        Ok(data.len())
    })
}

pub fn emit_header(out: &mut [u8], kind: u8, transaction: [u8; 3]) -> Result<usize> {
    if !(1..=11).contains(&kind) {
        return Err(Error::Unsupported);
    }
    let h = out.get_mut(..4).ok_or(Error::Short)?;
    h[0] = kind;
    h[1..].copy_from_slice(&transaction);
    Ok(4)
}
