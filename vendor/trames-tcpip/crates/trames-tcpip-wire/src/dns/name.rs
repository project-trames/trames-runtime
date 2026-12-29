//! Counted labels preserve case, non-ASCII bytes and literal dots in service instances.
use crate::{Error, Result};
use alloc::{vec, vec::Vec};
use core::{
    cmp::Ordering,
    fmt::{self, Write},
    net::IpAddr,
    str::FromStr,
};

/// An absolute DNS name. Equality and ordering fold ASCII case only.
/// The stored bytes always end with a root label and have no compression pointers.
#[derive(Clone)]
pub struct Name(pub(super) Vec<u8>);

impl Name {
    pub fn root() -> Self {
        Self(vec![0])
    }
    pub fn is_root(&self) -> bool {
        self.0.len() == 1
    }
    pub fn encoded(&self) -> &[u8] {
        &self.0
    }
    pub fn labels(&self) -> impl Iterator<Item = &[u8]> {
        let mut input = self.encoded();
        core::iter::from_fn(move || {
            let n = usize::from(input[0]);
            if n == 0 {
                return None;
            }
            let label = &input[1..1 + n];
            input = &input[1 + n..];
            Some(label)
        })
    }
    /// Prefix one literal label, for example a UTF-8 service instance.
    pub fn prepend(&self, label: &[u8]) -> Result<Self> {
        if label.is_empty() || label.len() > 63 || 1 + label.len() + self.0.len() > 255 {
            return Err(Error::Invalid);
        }
        let mut out = Vec::with_capacity(self.0.len() + label.len() + 1);
        out.push(label.len() as u8);
        out.extend_from_slice(label);
        out.extend_from_slice(&self.0);
        Ok(Self(out))
    }
    /// Replace the root label with a search suffix.
    pub fn with_suffix(&self, suffix: &Name) -> Result<Self> {
        if self.0.len() + suffix.0.len() > 256 {
            return Err(Error::TooLarge);
        }
        let mut bytes = self.0[..self.0.len() - 1].to_vec();
        bytes.extend_from_slice(&suffix.0);
        Ok(Self(bytes))
    }
    pub fn is_within(&self, zone: &Name) -> bool {
        let mut cursor = 0;
        while self.0.len() - cursor > zone.0.len() {
            cursor += usize::from(self.0[cursor]) + 1;
        }
        self.0[cursor..].eq_ignore_ascii_case(&zone.0)
    }
    pub fn parent(&self) -> Option<Self> {
        (!self.is_root()).then(|| Self(self.0[usize::from(self.0[0]) + 1..].to_vec()))
    }
    pub fn reverse(ip: IpAddr) -> Self {
        use alloc::string::String;
        let mut name = String::new();
        match ip {
            IpAddr::V4(ip) => {
                for b in ip.octets().iter().rev() {
                    write!(name, "{b}.").unwrap()
                }
                name.push_str("in-addr.arpa");
            }
            IpAddr::V6(ip) => {
                for b in ip.octets().iter().rev() {
                    write!(name, "{:x}.{:x}.", b & 15, b >> 4).unwrap()
                }
                name.push_str("ip6.arpa");
            }
        }
        name.parse().expect("fixed-size reverse name")
    }

    /// Read a name without letting pointers consume another field's bytes.
    /// Each jump reduces the upper bound for the rest of the suffix.
    pub(super) fn read(packet: &[u8], cursor: &mut usize) -> Result<Self> {
        let mut pos = *cursor;
        let mut end = packet.len();
        let mut bytes = Vec::new();
        let mut jumps = 0;
        loop {
            let input = &packet[..end];
            let len = *input.get(pos).ok_or(Error::Short)?;
            if len & 0xc0 == 0xc0 {
                let lo = *input.get(pos + 1).ok_or(Error::Short)?;
                let next = usize::from(u16::from_be_bytes([len & 63, lo]));
                if next < 12 || next >= pos || jumps >= 128 {
                    return Err(Error::Invalid);
                }
                if jumps == 0 {
                    *cursor = pos + 2
                }
                jumps += 1;
                end = pos;
                pos = next;
                continue;
            }
            if len > 63 || bytes.len() + 1 + usize::from(len) > 255 {
                return Err(Error::Invalid);
            }
            let next = pos + 1 + usize::from(len);
            bytes.extend_from_slice(input.get(pos..next).ok_or(Error::Short)?);
            pos = next;
            if len == 0 {
                if jumps == 0 {
                    *cursor = pos
                }
                return Ok(Self(bytes));
            }
        }
    }
}
impl FromStr for Name {
    type Err = Error;
    /// Accept an optional final dot, quoted characters and decimal `\DDD` octets.
    fn from_str(s: &str) -> Result<Self> {
        if s == "." {
            return Ok(Self::root());
        }
        if s.is_empty() {
            return Err(Error::Invalid);
        }
        let mut bytes = vec![0];
        let mut mark = 0;
        let mut input = s.bytes().peekable();
        while let Some(mut b) = input.next() {
            if b == b'.' {
                if bytes[mark] == 0 {
                    return Err(Error::Invalid);
                }
                mark = bytes.len();
                bytes.push(0);
                continue;
            }
            if b == b'\\' {
                b = input.next().ok_or(Error::Invalid)?;
                if b.is_ascii_digit() {
                    let mut val = u16::from(b - b'0');
                    for _ in 0..2 {
                        let digit = input
                            .next()
                            .filter(u8::is_ascii_digit)
                            .ok_or(Error::Invalid)?;
                        val = val * 10 + u16::from(digit - b'0');
                    }
                    b = u8::try_from(val).map_err(|_| Error::Invalid)?;
                }
            }
            if bytes[mark] == 63 || bytes.len() >= 254 {
                return Err(Error::Invalid);
            }
            bytes[mark] += 1;
            bytes.push(b);
        }
        if bytes[mark] != 0 {
            bytes.push(0)
        }
        Ok(Self(bytes))
    }
}
impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_root() {
            return f.write_char('.');
        }
        for (i, label) in self.labels().enumerate() {
            if i != 0 {
                f.write_char('.')?
            }
            for &b in label {
                match b {
                    b'\\' | b'.' => {
                        f.write_char('\\')?;
                        f.write_char(b.into())?
                    }
                    33..=126 => f.write_char(b.into())?,
                    _ => write!(f, "\\{b:03}")?,
                }
            }
        }
        Ok(())
    }
}
impl fmt::Debug for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}
impl PartialEq for Name {
    fn eq(&self, rhs: &Self) -> bool {
        self.0.eq_ignore_ascii_case(&rhs.0)
    }
}
impl Eq for Name {}
impl PartialOrd for Name {
    fn partial_cmp(&self, rhs: &Self) -> Option<Ordering> {
        Some(self.cmp(rhs))
    }
}
impl Ord for Name {
    fn cmp(&self, rhs: &Self) -> Ordering {
        self.0
            .iter()
            .map(u8::to_ascii_lowercase)
            .cmp(rhs.0.iter().map(u8::to_ascii_lowercase))
    }
}
