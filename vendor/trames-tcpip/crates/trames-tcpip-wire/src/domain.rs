//! Uncompressed DNS search lists in IPv6 Router Advertisements and DHCPv6.
use crate::{Error, Result};
use core::fmt::{self, Write};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Name<'a>(&'a [u8]);

impl<'a> Name<'a> {
    /// Length-prefixed labels including the final root label.
    pub fn encoded(self) -> &'a [u8] {
        self.0
    }
}
impl fmt::Display for Name<'_> {
    /// Canonical lower-case presentation, without a trailing dot. Escape
    /// special octets so data within a label cannot create a new label.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut p = self.0;
        while p[0] != 0 {
            if p.len() != self.0.len() {
                f.write_char('.')?;
            }
            for &b in &p[1..=usize::from(p[0])] {
                match b {
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' => {
                        f.write_char(char::from(b.to_ascii_lowercase()))?
                    }
                    _ => write!(f, "\\{b:03}")?,
                }
            }
            p = &p[1 + usize::from(p[0])..];
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SearchList<'a>(&'a [u8]);
fn name_len(mut p: &[u8]) -> Result<usize> {
    let start = p.len();
    loop {
        let n = *p.first().ok_or(Error::Short)?;
        if n > 63 || start - p.len() + usize::from(n) + 1 > 255 {
            return Err(Error::Invalid);
        }
        p = p.get(1 + usize::from(n)..).ok_or(Error::Short)?;
        if n == 0 {
            return Ok(start - p.len());
        }
    }
}
impl<'a> SearchList<'a> {
    /// Validate the whole list before returning any names. Only DNSSL
    /// (RFC 8106) permits zero padding up to an eight-octet boundary.
    pub fn parse(data: &'a [u8], padded: bool) -> Result<Self> {
        let mut p = data;
        while !p.is_empty() && p[0] != 0 {
            p = &p[name_len(p)?..];
        }
        if p.len() == data.len()
            || !p.is_empty() && (!padded || p.len() > 7 || p.iter().any(|b| *b != 0))
            || padded && !data.len().is_multiple_of(8)
        {
            return Err(Error::Invalid);
        }
        Ok(Self(&data[..data.len() - p.len()]))
    }
}
impl<'a> Iterator for SearchList<'a> {
    type Item = Name<'a>;
    fn next(&mut self) -> Option<Self::Item> {
        let (first, rest) = self.0.split_at(name_len(self.0).ok()?);
        self.0 = rest;
        Some(Name(first))
    }
}
