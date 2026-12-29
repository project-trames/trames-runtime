//! Borrowed TCP segments and UDP datagrams. The caller chooses whether to
//! validate checksums, for example after a receive offload.
use crate::{
    Error, Result, checksum,
    ip::{TCP, UDP},
    long, put, put32, split, word,
};
use core::net::IpAddr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Udp<'a> {
    pub src_port: u16,
    pub dst_port: u16,
    pub payload: &'a [u8],
}
impl<'a> Udp<'a> {
    pub fn parse(buf: &'a [u8]) -> Result<Self> {
        split(buf, 8)?;
        let n = usize::from(word(buf, 4));
        if n < 8 {
            return Err(Error::Invalid);
        }
        let (packet, _) = split(buf, n)?;
        Ok(Self {
            src_port: word(buf, 0),
            dst_port: word(buf, 2),
            payload: &packet[8..],
        })
    }
    pub fn emit(&self, src: IpAddr, dst: IpAddr, buf: &mut [u8]) -> Result<usize> {
        let n = 8 + self.payload.len();
        u16::try_from(n).map_err(|_| Error::TooLarge)?;
        let data = buf.get_mut(..n).ok_or(Error::Short)?;
        data[8..].copy_from_slice(self.payload);
        Self::emit_header(self.src_port, self.dst_port, data)?;
        fill_checksum(src, dst, UDP, data)?;
        Ok(n)
    }
    /// Fill a header in front of an in-place payload. The caller supplies
    /// the checksum after source selection, unless IPv4 omission is requested.
    pub fn emit_header(src_port: u16, dst_port: u16, data: &mut [u8]) -> Result<()> {
        let len = u16::try_from(data.len()).map_err(|_| Error::TooLarge)?;
        if data.len() < 8 {
            return Err(Error::Short);
        }
        put(data, 0, src_port);
        put(data, 2, dst_port);
        put(data, 4, len);
        put(data, 6, 0);
        Ok(())
    }
}

/// Checksum of an all-zero UDP field is optional only for IPv4.
pub fn valid_checksum(src: IpAddr, dst: IpAddr, proto: u8, bytes: &[u8]) -> bool {
    let data = match proto {
        UDP => {
            let Ok(udp) = Udp::parse(bytes) else {
                return false;
            };
            if word(bytes, 6) == 0 {
                return src.is_ipv4() && dst.is_ipv4();
            }
            &bytes[..8 + udp.payload.len()]
        }
        TCP if Tcp::parse(bytes).is_ok() => bytes,
        _ => return false,
    };
    checksum::transport(src, dst, proto, data) == Ok(0)
}
pub fn fill_checksum(src: IpAddr, dst: IpAddr, proto: u8, bytes: &mut [u8]) -> Result<()> {
    let (index, n) = match proto {
        TCP if bytes.len() >= 20 => (16, bytes.len()),
        TCP => return Err(Error::Short),
        UDP => (6, Udp::parse(bytes)?.payload.len() + 8),
        _ => return Err(Error::Unsupported),
    };
    put(bytes, index, 0);
    let c = checksum::transport(src, dst, proto, &bytes[..n])?;
    put(
        bytes,
        index,
        if proto == UDP && c == 0 { 0xffff } else { c },
    );
    Ok(())
}

pub const FIN: u8 = 1;
pub const SYN: u8 = 2;
pub const RST: u8 = 4;
pub const PSH: u8 = 8;
pub const ACK: u8 = 16;
pub const URG: u8 = 32;
pub const ECE: u8 = 64;
pub const CWR: u8 = 128;

/// RFC 7413 option 34. The empty request and a server cookie are distinct
/// from the absence of an option. Debug output omits the cookie bytes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct FastOpen {
    data: [u8; 16],
    len: u8,
}
impl core::fmt::Debug for FastOpen {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("FastOpen").field("len", &self.len).finish()
    }
}
impl FastOpen {
    pub const REQUEST: Self = Self {
        data: [0; 16],
        len: 0,
    };
    /// A server cookie contains an even number of bytes from four to sixteen.
    pub fn cookie(bytes: &[u8]) -> Result<Self> {
        if !(4..=16).contains(&bytes.len()) || bytes.len() % 2 != 0 {
            return Err(Error::Invalid);
        }
        let mut value = Self::REQUEST;
        value.data[..bytes.len()].copy_from_slice(bytes);
        value.len = bytes.len() as u8;
        Ok(value)
    }
    pub fn bytes(&self) -> &[u8] {
        &self.data[..usize::from(self.len)]
    }
    pub fn is_request(self) -> bool {
        self.len == 0
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub mss: Option<u16>,
    pub scale: Option<u8>,
    pub sack_permitted: bool,
    pub timestamp: Option<(u32, u32)>,
    pub fast_open: Option<FastOpen>,
    /// Wire order. Zero-width blocks are unused.
    pub sack: [(u32, u32); 4],
}
impl Options {
    pub fn parse(mut bytes: &[u8]) -> Result<Self> {
        let mut opt = Self::default();
        let mut saw_fast_open = false;
        while let Some(&kind) = bytes.first() {
            match kind {
                0 => break,
                1 => {
                    bytes = &bytes[1..];
                    continue;
                }
                _ => {}
            }
            let len = usize::from(*bytes.get(1).ok_or(Error::Short)?);
            if len < 2 {
                return Err(Error::Invalid);
            }
            let (chunk, rest) = split(bytes, len)?;
            bytes = rest;
            match (kind, len) {
                (2, 4) => opt.mss = Some(word(chunk, 2)),
                (3, 3) => opt.scale = Some(chunk[2].min(14)),
                (4, 2) => opt.sack_permitted = true,
                (5, 10 | 18 | 26 | 34) => {
                    for (target, block) in opt
                        .sack
                        .iter_mut()
                        .zip(chunk[2..].as_chunks::<8>().0.iter())
                    {
                        *target = (long(block, 0), long(block, 4));
                    }
                }
                (8, 10) => opt.timestamp = Some((long(chunk, 2), long(chunk, 6))),
                (34, _) => {
                    opt.fast_open = match (saw_fast_open, len) {
                        (true, _) => None,
                        (_, 2) => Some(FastOpen::REQUEST),
                        _ => FastOpen::cookie(&chunk[2..]).ok(),
                    };
                    saw_fast_open = true;
                }
                (2 | 3 | 4 | 5 | 8, _) => return Err(Error::Invalid),
                _ => {}
            }
        }
        Ok(opt)
    }
    fn sack_count(self) -> usize {
        self.sack.iter().take_while(|(a, b)| a != b).count()
    }
    pub fn size(self) -> usize {
        let sacks = self.sack_count();
        let n = 4 * usize::from(self.mss.is_some())
            + 3 * usize::from(self.scale.is_some())
            + 2 * usize::from(self.sack_permitted)
            + 10 * usize::from(self.timestamp.is_some())
            + self.fast_open.map_or(0, |v| v.bytes().len() + 2)
            + if sacks != 0 { 2 + sacks * 8 } else { 0 };
        n.next_multiple_of(4)
    }
    fn emit(self, out: &mut [u8]) {
        let mut i = 0;
        if let Some(mss) = self.mss {
            out[..2].copy_from_slice(&[2, 4]);
            put(out, 2, mss);
            i += 4;
        }
        if self.sack_permitted {
            out[i..i + 2].copy_from_slice(&[4, 2]);
            i += 2;
        }
        if let Some((sent, echo)) = self.timestamp {
            out[i..i + 2].copy_from_slice(&[8, 10]);
            put32(out, i + 2, sent);
            put32(out, i + 6, echo);
            i += 10;
        }
        if let Some(scale) = self.scale {
            out[i..i + 3].copy_from_slice(&[3, 3, scale.min(14)]);
            i += 3;
        }
        if let Some(value) = self.fast_open {
            let n = value.bytes().len() + 2;
            out[i..i + 2].copy_from_slice(&[34, n as u8]);
            out[i + 2..i + n].copy_from_slice(value.bytes());
            i += n;
        }
        let n = self.sack_count();
        if n != 0 {
            // Move the necessary padding in front of the option. SACK block
            // edges are then aligned without increasing the header length.
            let padding = out.len() - i - (2 + 8 * n);
            out[i..i + padding].fill(1);
            i += padding;
            out[i..i + 2].copy_from_slice(&[5, (n * 8 + 2) as u8]);
            i += 2;
            for (a, b) in &self.sack[..n] {
                put32(out, i, *a);
                put32(out, i + 4, *b);
                i += 8;
            }
        }
        out[i..].fill(0);
    }
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tcp<'a> {
    pub src_port: u16,
    pub dst_port: u16,
    pub seq: u32,
    pub ack: u32,
    pub flags: u8,
    pub window: u16,
    pub urgent: u16,
    pub options: Options,
    pub payload: &'a [u8],
}
impl<'a> Tcp<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self> {
        split(bytes, 20)?;
        let n = usize::from(bytes[12] >> 4) * 4;
        if n < 20 {
            return Err(Error::Invalid);
        }
        let (header, payload) = split(bytes, n)?;
        let mut options = Options::parse(&header[20..])?;
        if bytes[13] & SYN == 0 {
            options.fast_open = None;
        }
        Ok(Self {
            src_port: word(bytes, 0),
            dst_port: word(bytes, 2),
            seq: long(bytes, 4),
            ack: long(bytes, 8),
            flags: bytes[13],
            window: word(bytes, 14),
            urgent: word(bytes, 18),
            options,
            payload,
        })
    }
    pub fn has(self, flag: u8) -> bool {
        self.flags & flag != 0
    }
    pub fn sequence_len(self) -> u32 {
        self.payload.len() as u32 + u32::from(self.has(SYN)) + u32::from(self.has(FIN))
    }
    pub fn header_len(&self) -> usize {
        20 + self.options.size()
    }
    /// Form the reset appropriate for a segment without a matching connection.
    pub fn reset(self) -> Option<Tcp<'static>> {
        if self.has(RST) {
            return None;
        }
        let mut response = Tcp {
            src_port: self.dst_port,
            dst_port: self.src_port,
            flags: RST,
            ..Default::default()
        };
        if self.has(ACK) {
            response.seq = self.ack;
        } else {
            response.flags |= ACK;
            response.ack = self.seq.wrapping_add(self.sequence_len());
        }
        Some(response)
    }
    pub fn emit(&self, src: IpAddr, dst: IpAddr, out: &mut [u8]) -> Result<usize> {
        self.emit_with_tail(src, dst, out, &[])
    }
    /// Emit the two consecutive parts of a wrapped stream queue in place.
    /// The checksum covers both parts, even at an odd split point.
    pub fn emit_with_tail(
        &self,
        src: IpAddr,
        dst: IpAddr,
        out: &mut [u8],
        tail: &[u8],
    ) -> Result<usize> {
        let head = self.header_len();
        if head > 60 {
            return Err(Error::TooLarge);
        }
        let n = head + self.payload.len() + tail.len();
        let bytes = out.get_mut(..n).ok_or(Error::Short)?;
        let (first, second) = bytes[head..].split_at_mut(self.payload.len());
        first.copy_from_slice(self.payload);
        second.copy_from_slice(tail);
        self.write_header(src, dst, bytes, head)?;
        Ok(n)
    }

    /// Write the header and checksum over a complete, preassembled TCP
    /// segment. Reserve [`Self::header_len`] bytes before the payload.
    /// The remainder of `bytes` supplies the payload, ignoring `self.payload`.
    pub fn emit_in_place(&self, src: IpAddr, dst: IpAddr, bytes: &mut [u8]) -> Result<()> {
        let head = self.header_len();
        if head > 60 {
            return Err(Error::TooLarge);
        }
        if bytes.len() < head {
            return Err(Error::Short);
        }
        self.write_header(src, dst, bytes, head)
    }

    fn write_header(&self, src: IpAddr, dst: IpAddr, bytes: &mut [u8], head: usize) -> Result<()> {
        if self.options.fast_open.is_some() && !self.has(SYN) {
            return Err(Error::Invalid);
        }
        put(bytes, 0, self.src_port);
        put(bytes, 2, self.dst_port);
        put32(bytes, 4, self.seq);
        put32(bytes, 8, self.ack);
        bytes[12] = (head as u8 / 4) << 4;
        bytes[13] = self.flags;
        put(bytes, 14, self.window);
        put(bytes, 18, self.urgent);
        self.options.emit(&mut bytes[20..head]);
        fill_checksum(src, dst, TCP, bytes)
    }
}
