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
