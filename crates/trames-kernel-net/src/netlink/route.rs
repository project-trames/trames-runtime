// SPDX-License-Identifier: GPL-3.0-or-later
//! Read-only RTNETLINK requests against a namespace snapshot. The caller
//! supplies topology and a bounded reply budget. No host network discovery.
use super::*;

pub struct Interface<'a> {
    pub link: Link<'a>,
    pub addresses: &'a [Prefix],
}
pub struct View<'a> {
    pub interfaces: &'a [Interface<'a>],
    pub routes: &'a [RouteInfo],
}

const REQUEST: u16 = 1;
const MULTI: u16 = 2;
const ACK: u16 = 4;
const DUMP: u16 = 0x300;
const GETLINK: u16 = 18;
const GETADDR: u16 = 22;
const GETROUTE: u16 = 26;

fn family(ip: IpAddr) -> u8 {
    if ip.is_ipv4() {
        2
    } else {
        10
    }
}
fn contains(prefix: Prefix, dst: IpAddr) -> bool {
    match (prefix.ip, dst) {
        (IpAddr::V4(a), IpAddr::V4(b)) => {
            (u32::from(a) ^ u32::from(b)).leading_zeros() >= u32::from(prefix.prefix)
        }
        (IpAddr::V6(a), IpAddr::V6(b)) => {
            (u128::from(a) ^ u128::from(b)).leading_zeros() >= u32::from(prefix.prefix)
        }
        _ => false,
    }
}

impl View<'_> {
    fn query(
        &self,
        kind: u16,
        dump: bool,
        data: &[u8],
        emit: &mut impl FnMut(Vec<u8>) -> Result<()>,
    ) -> Result<()> {
        let af = *data.first().ok_or(NetError(22))?;
        let matches = |ip| af == 0 || af == family(ip);
        match kind {
            GETLINK => {
                let (idx, name) = if dump {
                    (0, None)
                } else {
                    if data.len() < 16 {
                        return Err(NetError(22));
                    }
                    let index = u32v(&data[4..8])?;
                    let attrs = attrs(&data[16..])?;
                    let name = get(&attrs, 3).map(text).transpose()?;
                    if index == 0 && name.is_none() {
                        return Err(NetError(22));
                    }
                    (index, name)
                };
                for dev in self.interfaces {
                    if (idx == 0 || idx == dev.link.index)
                        && name.is_none_or(|n| n == dev.link.name)
                    {
                        emit(dev.link.encode())?;
                        if !dump {
                            return Ok(());
                        }
                    }
                }
                if !dump {
                    return Err(NetError(19));
                }
            }
            GETADDR if dump => {
                for dev in self.interfaces {
                    for a in dev.addresses {
                        if matches(a.ip) {
                            emit(a.encode(dev.link.index, dev.link.name))?
                        }
                    }
                }
            }
            GETROUTE if dump => {
                for r in self.routes {
                    if matches(r.destination.ip) {
                        emit(r.encode())?
                    }
                }
            }
            GETROUTE => {
                if data.len() < 12 {
                    return Err(NetError(22));
                }
                let attrs = attrs(&data[12..])?;
                let dst = ip(af, get(&attrs, 1).ok_or(NetError(22))?)?;
                let output = get(&attrs, 4).map(u32v).transpose()?;
                let r = self
                    .routes
                    .iter()
                    .filter(|r| {
                        contains(r.destination, dst) && output.is_none_or(|o| o == r.device)
                    })
                    .min_by_key(|r| (core::cmp::Reverse(r.destination.prefix), r.metric))
                    .ok_or(NetError(101))?;
                let mut payload = RouteInfo {
                    destination: Prefix {
                        ip: dst,
                        prefix: if af == 2 { 32 } else { 128 },
                    },
                    ..*r
                }
                .encode();
                if let Some(src) = self
                    .interfaces
                    .iter()
                    .find(|d| d.link.index == r.device)
                    .and_then(|d| d.addresses.iter().find(|a| matches(a.ip)))
                {
                    attr(&mut payload, 7, &octets(src.ip));
                }
                emit(payload)?;
            }
            16 | 17 | 19 | 20 | 21 | 24 | 25 => return Err(NetError(1)),
            _ => return Err(NetError(95)),
        }
        Ok(())
    }

    /// Stage a whole send before committing anything to the receive queue.
    /// A dump's records share a datagram, with NLMSG_DONE in the next one.
    pub fn replies(&self, mut requests: &[u8], port: u32, mut room: usize) -> Result<Vec<Vec<u8>>> {
        let mut replies = Vec::new();
        while requests.len() >= 16 {
            let size = u32v(&requests[..4])? as usize;
            if !(16..=requests.len()).contains(&size) {
                break;
            }
            let request = &requests[..size];
            requests = requests.get(size.next_multiple_of(4)..).unwrap_or_default();
            let kind = u16::from_le_bytes(request[4..6].try_into().unwrap());
            let flags = u16::from_le_bytes(request[6..8].try_into().unwrap());
            let seq = u32v(&request[8..12])?;
            if flags & REQUEST == 0 {
                continue;
            }
            let dump = flags & DUMP == DUMP && kind & 3 == 2;
            let mut packet = vec![];
            let result = if kind < 16 {
                Ok(())
            } else {
                self.query(kind, dump, &request[16..], &mut |body| {
                    let reply = message(kind - 2, if dump { MULTI } else { 0 }, seq, port, &body);
                    if reply.len() > room - packet.len() {
                        return Err(NetError(105));
                    }
                    packet.extend_from_slice(&reply);
                    Ok(())
                })
            };
            if result == Err(NetError(105)) {
                return Err(NetError(105));
            }
            let mut push = |v: Vec<u8>| {
                room = room.checked_sub(v.len()).ok_or(NetError(105))?;
                if replies.len() >= 128 {
                    return Err(NetError(105));
                }
                replies.push(v);
                Ok(())
            };
            if !packet.is_empty() {
                push(packet)?
            }
            if dump && result.is_ok() {
                push(message(3, MULTI, seq, port, &0i32.to_le_bytes()))?;
            } else if result.is_err() || flags & ACK != 0 {
                let errno = result.err().map_or(0, |e| -(e.0 as i32));
                let mut data = errno.to_le_bytes().to_vec();
                data.extend_from_slice(if errno == 0 { &request[..16] } else { request });
                push(message(
                    2,
                    if errno == 0 { 0x100 } else { 0 },
                    seq,
                    port,
                    &data,
                ))?;
            }
        }
        Ok(replies)
    }
}
