//! DNS messages and TCP framing for unicast and multicast DNS.
//!
//! Keep the full question and record class values. Only mDNS interprets
//! their high bit as a unicast request or cache-flush flag. Parsed names
//! own their expanded labels, so they survive reuse of a receive buffer.
//!
//! ```
//! use trames_tcpip_wire::dns::{Message, Question, Record, Data, QR, rr};
//!
//! let question = Question::new("host.example.".parse().unwrap(), rr::A);
//! let mut reply = Message::query(17, question.clone());
//! reply.flags |= QR;
//! reply.answers.push(Record::new(question.name.clone(), 60, Data::A([192, 0, 2, 1].into())));
//! let bytes = reply.encode_response(512).unwrap();
//! assert!(question.matches_reply(17, &bytes));
//! assert_eq!(Message::parse(&bytes).unwrap(), reply);
//! ```
mod emit;
mod name;
mod nsec;
use crate::{Error, Result, long, word};
use alloc::{vec, vec::Vec};
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr};
pub use name::Name;
pub use nsec::Nsec;

pub const IN: u16 = 1;
pub const ANY_CLASS: u16 = 255;
pub const HIGH_BIT: u16 = 0x8000;
pub const QR: u16 = 0x8000;
pub const AA: u16 = 0x0400;
pub const TC: u16 = 0x0200;
pub const RD: u16 = 0x0100;
pub const RA: u16 = 0x0080;
pub const OPCODE: u16 = 0x7800;
pub const MAX_MESSAGE: usize = u16::MAX as usize;

/// Numeric type codes also permit questions about types unknown to this codec.
pub mod rr {
    pub const A: u16 = 1;
    pub const NS: u16 = 2;
    pub const CNAME: u16 = 5;
    pub const SOA: u16 = 6;
    pub const PTR: u16 = 12;
    pub const MX: u16 = 15;
    pub const TXT: u16 = 16;
    pub const AAAA: u16 = 28;
    pub const SRV: u16 = 33;
    pub const OPT: u16 = 41;
    pub const NSEC: u16 = 47;
    pub const ANY: u16 = 255;
}

#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd)]
pub struct Question {
    pub name: Name,
    pub kind: u16,
    pub class: u16,
}
impl Question {
    pub fn new(name: Name, kind: u16) -> Self {
        Self {
            name,
            kind,
            class: IN,
        }
    }
    fn read(p: &[u8], i: &mut usize) -> Result<Self> {
        let name = Name::read(p, i)?;
        let fields = take(p, i, 4)?;
        Ok(Self {
            name,
            kind: word(fields, 0),
            class: word(fields, 2),
        })
    }
    /// A truncated UDP reply can end inside a later record. Validate
    /// its single question before choosing whether to retry over TCP.
    pub fn single(p: &[u8]) -> Result<(Self, usize)> {
        if p.len() < 12 {
            return Err(Error::Short);
        }
        if p.len() > MAX_MESSAGE || word(p, 4) != 1 {
            return Err(Error::Invalid);
        }
        let mut i = 12;
        Ok((Self::read(p, &mut i)?, i))
    }
    /// Match one standard reply by ID, name, type and class. This also
    /// works with truncated UDP messages. The transport checks the source.
    pub fn matches_reply(&self, id: u16, p: &[u8]) -> bool {
        p.len() >= 12
            && word(p, 0) == id
            && word(p, 2) & (QR | OPCODE) == QR
            && Self::single(p).is_ok_and(|(q, _)| q == *self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Ord, PartialOrd)]
pub struct Soa {
    pub primary: Name,
    pub mailbox: Name,
    pub serial: u32,
    pub refresh: u32,
    pub retry: u32,
    pub expire: u32,
    pub minimum: u32,
}
#[derive(Debug, Clone, PartialEq, Eq, Ord, PartialOrd)]
pub enum Data {
    A(Ipv4Addr),
    Aaaa(Ipv6Addr),
    Ns(Name),
    Cname(Name),
    Ptr(Name),
    Mx {
        preference: u16,
        exchange: Name,
    },
    Srv {
        priority: u16,
        weight: u16,
        port: u16,
        target: Name,
    },
    Txt(Vec<Vec<u8>>),
    Soa(Soa),
    Nsec(Nsec),
    /// Uninterpreted RDATA including OPT. Only relocate types whose
    /// opaque data does not contain message-relative pointers.
    Other(u16, Vec<u8>),
}
impl Data {
    pub fn kind(&self) -> u16 {
        match self {
            Self::A(_) => rr::A,
            Self::Aaaa(_) => rr::AAAA,
            Self::Ns(_) => rr::NS,
            Self::Cname(_) => rr::CNAME,
            Self::Ptr(_) => rr::PTR,
            Self::Mx { .. } => rr::MX,
            Self::Srv { .. } => rr::SRV,
            Self::Txt(_) => rr::TXT,
            Self::Soa(_) => rr::SOA,
            Self::Nsec(_) => rr::NSEC,
            Self::Other(kind, _) => *kind,
        }
    }
    pub fn address(&self) -> Option<IpAddr> {
        match self {
            Self::A(a) => Some((*a).into()),
            Self::Aaaa(a) => Some((*a).into()),
            _ => None,
        }
    }
}
impl From<IpAddr> for Data {
    fn from(a: IpAddr) -> Self {
        match a {
            IpAddr::V4(a) => Self::A(a),
            IpAddr::V6(a) => Self::Aaaa(a),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub name: Name,
    pub class: u16,
    pub ttl: u32,
    pub data: Data,
}
impl Record {
    pub fn new(name: Name, ttl: u32, data: Data) -> Self {
        Self {
            name,
            class: IN,
            ttl,
            data,
        }
    }
    pub fn kind(&self) -> u16 {
        self.data.kind()
    }
    fn read(p: &[u8], i: &mut usize) -> Result<Self> {
        let name = Name::read(p, i)?;
        let head = take(p, i, 10)?;
        let kind = word(head, 0);
        let class = word(head, 2);
        let ttl = long(head, 4);
        let mut j = *i;
        let body = take(p, i, usize::from(word(head, 8)))?;
        let p = &p[..*i];
        let data = match kind {
            rr::A | rr::AAAA if class & !HIGH_BIT != IN => {
                j = *i;
                Data::Other(kind, body.to_vec())
            }
            rr::A => {
                j = *i;
                Data::A(Ipv4Addr::from(
                    <[u8; 4]>::try_from(body).map_err(|_| Error::Invalid)?,
                ))
            }
            rr::AAAA => {
                j = *i;
                Data::Aaaa(Ipv6Addr::from(
                    <[u8; 16]>::try_from(body).map_err(|_| Error::Invalid)?,
                ))
            }
            rr::NS => Data::Ns(Name::read(p, &mut j)?),
            // RFC 6762 section 6.1 lets other records in the same packet
            // survive an unrecognized NSEC layout.
            rr::NSEC => {
                let decoded = Nsec::read(p, j);
                j = *i;
                match decoded {
                    Ok(nsec) => Data::Nsec(nsec),
                    Err(_) => Data::Other(kind, body.to_vec()),
                }
            }
            rr::CNAME => Data::Cname(Name::read(p, &mut j)?),
            rr::PTR => Data::Ptr(Name::read(p, &mut j)?),
            rr::MX => Data::Mx {
                preference: word(take(p, &mut j, 2)?, 0),
                exchange: Name::read(p, &mut j)?,
            },
            rr::SRV => {
                let b = take(p, &mut j, 6)?;
                Data::Srv {
                    priority: word(b, 0),
                    weight: word(b, 2),
                    port: word(b, 4),
                    target: Name::read(p, &mut j)?,
                }
            }
            rr::TXT => {
                let mut strings = Vec::new();
                while j < p.len() {
                    let n = usize::from(p[j]);
                    j += 1;
                    strings.push(take(p, &mut j, n)?.to_vec())
                }
                Data::Txt(strings)
            }
            rr::SOA => {
                let primary = Name::read(p, &mut j)?;
                let mailbox = Name::read(p, &mut j)?;
                let b = take(p, &mut j, 20)?;
                Data::Soa(Soa {
                    primary,
                    mailbox,
                    serial: long(b, 0),
                    refresh: long(b, 4),
                    retry: long(b, 8),
                    expire: long(b, 12),
                    minimum: long(b, 16),
                })
            }
            _ => {
                j = *i;
                Data::Other(kind, body.to_vec())
            }
        };
        if j != *i {
            return Err(Error::Invalid);
        }
        Ok(Self {
            name,
            class,
            ttl,
            data,
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Message {
    pub id: u16,
    pub flags: u16,
    pub questions: Vec<Question>,
    pub answers: Vec<Record>,
    pub authorities: Vec<Record>,
    pub additionals: Vec<Record>,
}
impl Message {
    pub fn query(id: u16, q: Question) -> Self {
        Self {
            id,
            flags: RD,
            questions: vec![q],
            ..Self::default()
        }
    }
    pub fn parse(p: &[u8]) -> Result<Self> {
        if p.len() < 12 {
            return Err(Error::Short);
        }
        if p.len() > MAX_MESSAGE {
            return Err(Error::TooLarge);
        }
        let mut m = Self {
            id: word(p, 0),
            flags: word(p, 2),
            ..Self::default()
        };
        let mut i = 12;
        for _ in 0..word(p, 4) {
            m.questions.push(Question::read(p, &mut i)?);
        }
        for (offset, section) in [
            (6, &mut m.answers),
            (8, &mut m.authorities),
            (10, &mut m.additionals),
        ] {
            for _ in 0..word(p, offset) {
                section.push(Record::read(p, &mut i)?)
            }
        }
        if i != p.len() {
            return Err(Error::Invalid);
        }
        Ok(m)
    }
}
fn take<'a>(p: &'a [u8], i: &mut usize, n: usize) -> Result<&'a [u8]> {
    let end = i.checked_add(n).ok_or(Error::TooLarge)?;
    let b = p.get(*i..end).ok_or(Error::Short)?;
    *i = end;
    Ok(b)
}

/// Borrow one complete DNS-over-TCP message without consuming following frames.
pub fn stream_message(input: &[u8]) -> Result<Option<&[u8]>> {
    if input.len() < 2 {
        return Ok(None);
    }
    let n = usize::from(word(input, 0));
    if n < 12 {
        return Err(Error::Invalid);
    }
    Ok(input.get(2..2 + n))
}
pub fn frame(message: &[u8]) -> Result<Vec<u8>> {
    if message.len() < 12 {
        return Err(Error::Invalid);
    }
    let n = u16::try_from(message.len()).map_err(|_| Error::TooLarge)?;
    let mut buf = Vec::with_capacity(message.len() + 2);
    buf.extend_from_slice(&n.to_be_bytes());
    buf.extend_from_slice(message);
    Ok(buf)
}
