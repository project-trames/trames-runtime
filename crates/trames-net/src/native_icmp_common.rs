// SPDX-License-Identifier: GPL-3.0-or-later
//! Existing guest Echo validation and checksum rules, independent of host ABI.
use super::*;
#[derive(Default)]
pub(super) struct Echo {
    pub identifier: Option<[u8; 2]>,
    pub filter: [u32; 8],
    pub hop: Option<u8>,
    pub receive_hop: bool,
}
pub(super) fn checksum(bytes: &[u8]) -> u16 {
    let mut sum = 0u32;
    for pair in bytes.chunks(2) {
        sum += u16::from_be_bytes([pair[0], *pair.get(1).unwrap_or(&0)]) as u32;
    }
    while sum >> 16 != 0 {
        sum = (sum & 65535) + (sum >> 16);
    }
    !(sum as u16)
}
impl Socket {
    pub(super) fn check_echo(&self, data: &[u8]) -> Result<[u8; 2]> {
        if !(8..=1400).contains(&data.len()) {
            return Err(NetError(90));
        }
        if data[0] != if self.family == 2 { 8 } else { 128 } || data[1] != 0 {
            return Err(NetError(95));
        }
        let id = [data[4], data[5]];
        if self
            .echo
            .borrow()
            .identifier
            .is_some_and(|previous| previous != id)
        {
            return Err(NetError(95));
        }
        Ok(id)
    }
}

impl Socket {
    pub(super) fn recv_echo(&self, count: usize, flags: u32) -> Result<Received> {
        let egress::EchoFrame {
            mut data,
            address,
            mut hop,
            destination,
        } = self
            .native
            .receive_echo(self.family, flags & MSG_PEEK != 0)?;
        let header = if self.family == 2 && data.first().is_some_and(|v| v >> 4 == 4) {
            let offset = (data[0] & 15) as usize * 4;
            if offset < 20 || data.len() < offset + 8 {
                return Err(NetError(5));
            }
            hop = Some(data[8]);
            offset
        } else {
            0
        };
        if data.len() < header + 8 || data[header] != if self.family == 2 { 0 } else { 129 } {
            self.discard_peeked_echo(flags);
            return Err(NetError(11));
        }
        let mut echo = self.echo.borrow_mut();
        if self.kind == 4
            && (echo.identifier.is_none()
                || (self.family == 10 && echo.filter[129 / 32] & (1 << (129 % 32)) != 0))
        {
            self.discard_peeked_echo(flags);
            return Err(NetError(11));
        }
        if self.kind == 4 {
            let id = echo.identifier.expect("checked echo identifier");
            let old_id = u16::from_be_bytes(data[header + 4..header + 6].try_into().unwrap());
            let old_checksum = u16::from_be_bytes(data[header + 2..header + 4].try_into().unwrap());
            data[header + 4..header + 6].copy_from_slice(&id);
            if self.family == 2 {
                data[header + 2..header + 4].fill(0);
                let check = checksum(&data[header..]);
                data[header + 2..header + 4].copy_from_slice(&check.to_be_bytes());
                if header == 0 {
                    // Linux ping sockets omit the IPv4 header. Restore the guest raw
                    // ABI using received TTL, destination pktinfo and source sockaddr.
                    let ttl = hop.ok_or(NetError(5))?;
                    let mut ip = vec![0u8; 20];
                    ip[0] = 0x45;
                    ip[8] = ttl;
                    ip[9] = 1;
                    ip[2..4].copy_from_slice(&((20 + data.len()) as u16).to_be_bytes());
                    if let IpAddr::V4(source) = address.ip() {
                        ip[12..16].copy_from_slice(&source.octets());
                    }
                    ip[16..20].copy_from_slice(&destination.octets());
                    let check = checksum(&ip);
                    ip[10..12].copy_from_slice(&check.to_be_bytes());
                    ip.extend(data);
                    data = ip;
                }
            } else {
                // Preserve the host-validated IPv6 checksum after restoring the ID
                // with RFC 1624 one's-complement incremental adjustment.
                // The full IPv6 pseudo-header never crosses into the guest ABI.
                let mut sum =
                    (!old_checksum as u32) + (!old_id as u32) + u16::from_be_bytes(id) as u32;
                while sum >> 16 != 0 {
                    sum = (sum & 65535) + (sum >> 16);
                }
                data[2..4].copy_from_slice(&(!(sum as u16)).to_be_bytes());
            }
        }
        echo.hop = hop;
        let length = data.len();
        data.truncate(count);
        Ok(Received {
            stream_minimum: 0,
            packet_address: None,
            netlink_address: None,
            credentials: None,
            ip: Default::default(),
            packet_info: None,
            data,
            address: Some(address),
            length,
            truncated: length > count,
        })
    }

    fn discard_peeked_echo(&self, flags: u32) {
        if flags & MSG_PEEK != 0 {
            self.native.discard_echo();
        }
    }
}
