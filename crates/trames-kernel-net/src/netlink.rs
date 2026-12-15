// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux netlink wire format shared by Hosted and freestanding kernels.
use crate::{NetError, Result};
use alloc::{vec, vec::Vec};
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr};
pub mod route;
pub mod uevent;
pub fn capped_ack(mut reply: Vec<u8>, cap: bool) -> Vec<u8> {
    // A single datagram may pack several aligned nlmsghdr records. Compact
    // each ACK in place; never drop later batch ACKs or dump records.
    let (mut read, mut write) = (0, 0);
    while read + 16 <= reply.len() {
        let length = u32::from_le_bytes(reply[read..read + 4].try_into().unwrap()) as usize;
        if length < 16 || length > reply.len() - read {
            return reply;
        }
        let capped = length >= 36
            && u16::from_le_bytes(reply[read + 4..read + 6].try_into().unwrap()) == 2
            && (cap || reply[read + 16..read + 20] == [0; 4]);
        let kept = if capped { 36 } else { length };
        let stored = ((length + 3) & !3).min(reply.len() - read);
        let kept_stored = if capped { 36 } else { stored };
        reply.copy_within(read..read + kept_stored, write);
        if capped {
            reply[write..write + 4].copy_from_slice(&(kept as u32).to_le_bytes());
            let flags = u16::from_le_bytes(reply[write + 6..write + 8].try_into().unwrap()) | 0x100;
            reply[write + 6..write + 8].copy_from_slice(&flags.to_le_bytes());
        }
        read += stored;
        write += kept_stored;
    }
    reply.truncate(write);
    reply
}

pub fn source(port: u32, groups: u32) -> [u8; 12] {
    let mut bytes = [0; 12];
    bytes[..2].copy_from_slice(&16u16.to_le_bytes());
    bytes[4..8].copy_from_slice(&port.to_le_bytes());
    bytes[8..12].copy_from_slice(&groups.to_le_bytes());
    bytes
}
pub const KERNEL_ADDRESS: [u8; 12] = [16, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
pub fn address(port: u32) -> Vec<u8> {
    let mut bytes = KERNEL_ADDRESS.to_vec();
    bytes[4..8].copy_from_slice(&port.to_le_bytes());
    bytes
}
pub fn decode(bytes: &[u8]) -> Result<(u32, u32)> {
    if bytes.len() < 12 {
        return Err(NetError(22));
    }
    if bytes[..2] != 16u16.to_le_bytes() {
        return Err(NetError(97));
    }
    Ok((
        u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
        u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
    ))
}
pub fn attr(out: &mut Vec<u8>, kind: u16, data: &[u8]) {
    out.extend_from_slice(&((data.len() + 4) as u16).to_le_bytes());
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(data);
    out.resize((out.len() + 3) & !3, 0);
}
pub fn message(kind: u16, flags: u16, sequence: u32, port: u32, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + data.len());
    out.extend_from_slice(&((16 + data.len()) as u32).to_le_bytes());
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&sequence.to_le_bytes());
    out.extend_from_slice(&port.to_le_bytes());
    out.extend_from_slice(data);
    out.resize((out.len() + 3) & !3, 0);
    out
}
pub fn u32v(v: &[u8]) -> Result<u32> {
    Ok(u32::from_le_bytes(v.try_into().map_err(|_| NetError(22))?))
}
pub fn repeated_attrs(mut bytes: &[u8]) -> Result<Vec<(u16, &[u8])>> {
    let mut out = vec![];
    while !bytes.is_empty() {
        if bytes.len() < 4 {
            return Err(NetError(22));
        }
        let n = u16::from_le_bytes(bytes[..2].try_into().unwrap()) as usize;
        let kind = u16::from_le_bytes(bytes[2..4].try_into().unwrap()) & 0x3fff;
        if n < 4 || n > bytes.len() {
            return Err(NetError(22));
        }
        out.push((kind, &bytes[4..n]));
        if n == bytes.len() {
            break;
        }
        bytes = bytes.get((n + 3) & !3..).ok_or(NetError(22))?;
    }
    Ok(out)
}
pub fn attrs(bytes: &[u8]) -> Result<Vec<(u16, &[u8])>> {
    let a = repeated_attrs(bytes)?;
    let mut seen = alloc::collections::BTreeSet::new();
    if a.iter().any(|(k, _)| !seen.insert(*k)) {
        return Err(NetError(22));
    }
    Ok(a)
}
pub fn get<'a>(attrs: &[(u16, &'a [u8])], kind: u16) -> Option<&'a [u8]> {
    attrs.iter().find_map(|(k, v)| (*k == kind).then_some(*v))
}
pub fn text(bytes: &[u8]) -> Result<&[u8]> {
    // Linux NLA_STRING accepts either representation. Go netlink sends kind
    // and rename attributes without a NUL, but creation names include one.
    let bytes = bytes.strip_suffix(&[0]).unwrap_or(bytes);
    if bytes.is_empty() || bytes.contains(&0) {
        return Err(NetError(22));
    }
    Ok(bytes)
}
pub fn ip(family: u8, bytes: &[u8]) -> Result<IpAddr> {
    match family {
        2 => Ok(Ipv4Addr::from(<[u8; 4]>::try_from(bytes).map_err(|_| NetError(22))?).into()),
        10 => Ok(Ipv6Addr::from(<[u8; 16]>::try_from(bytes).map_err(|_| NetError(22))?).into()),
        _ => Err(NetError(97)),
    }
}
pub fn octets(ip: IpAddr) -> Vec<u8> {
    match ip {
        IpAddr::V4(a) => a.octets().to_vec(),
        IpAddr::V6(a) => a.octets().to_vec(),
    }
}

pub struct Link<'a> {
    pub hardware: u16,
    pub index: u32,
    pub flags: u32,
    pub name: &'a [u8],
    pub mtu: u32,
    pub mac: [u8; 6],
    pub broadcast: [u8; 6],
    pub state: u8,
    pub carrier: bool,
    pub tx_queue_len: u32,
}
impl Link<'_> {
    pub fn encode(&self) -> Vec<u8> {
        let mut data = vec![0; 16];
        data[2..4].copy_from_slice(&self.hardware.to_le_bytes());
        data[4..8].copy_from_slice(&self.index.to_le_bytes());
        data[8..12].copy_from_slice(&self.flags.to_le_bytes());
        data[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
        let mut name = self.name.to_vec();
        name.push(0);
        attr(&mut data, 3, &name);
        attr(&mut data, 4, &self.mtu.to_le_bytes());
        attr(&mut data, 1, &self.mac);
        attr(&mut data, 2, &self.broadcast);
        attr(&mut data, 16, &[self.state]);
        attr(&mut data, 33, &[u8::from(self.carrier)]);
        attr(&mut data, 13, &self.tx_queue_len.to_le_bytes());
        data
    }
}

#[derive(Clone, Copy)]
pub struct Prefix {
    pub ip: IpAddr,
    pub prefix: u8,
}
impl Prefix {
    pub fn encode(self, index: u32, name: &[u8]) -> Vec<u8> {
        let a = self;
        let mut data = vec![
            if a.ip.is_ipv4() { 2 } else { 10 },
            a.prefix,
            0x80,
            if a.ip.is_loopback() {
                254
            } else if matches!(a.ip, IpAddr::V6(ip) if ip.is_unicast_link_local()) {
                253
            } else {
                0
            },
        ];
        data.extend_from_slice(&index.to_le_bytes());
        attr(&mut data, 1, &octets(a.ip));
        attr(&mut data, 2, &octets(a.ip));
        let mut name = name.to_vec();
        name.push(0);
        attr(&mut data, 3, &name);
        attr(&mut data, 8, &0x80u32.to_le_bytes());
        data
    }
}
pub struct RouteInfo {
    pub destination: Prefix,
    pub device: u32,
    pub gateway: Option<IpAddr>,
    pub metric: u32,
    pub protocol: u8,
    pub onlink: bool,
    pub table: u8,
    pub scope: u8,
    pub kind: u8,
}
impl RouteInfo {
    pub fn encode(&self) -> Vec<u8> {
        let r = self;
        let mut data = vec![
            if r.destination.ip.is_ipv4() { 2 } else { 10 },
            r.destination.prefix,
            0,
            0,
            r.table,
            r.protocol,
            r.scope,
            r.kind,
            0,
            0,
            0,
            0,
        ];
        if r.onlink {
            data[8] |= 4;
        }
        if r.destination.prefix != 0 {
            attr(&mut data, 1, &octets(r.destination.ip));
        }
        if r.device != 0 {
            attr(&mut data, 4, &r.device.to_le_bytes());
        }
        if let Some(g) = r.gateway {
            attr(&mut data, 5, &octets(g));
        }
        if r.metric != 0 {
            attr(&mut data, 6, &r.metric.to_le_bytes());
        }
        data
    }
}

#[cfg(test)]
mod tests;
