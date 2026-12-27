// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux sendmsg ancillary input. The adapter checks the original range and
//! supplies a fault-aware reader. Never retain a guest pointer across a wait.
use crate::{DatagramControl, NetError, PacketInfo, Result};
use core::net::{Ipv4Addr, Ipv6Addr};

struct Reader<F>(F);
impl<F: FnMut(u64, &mut [u8]) -> Result<()>> Reader<F> {
    fn at<const N: usize>(&mut self, offset: u64) -> Result<[u8; N]> {
        let mut bytes = [0; N];
        (self.0)(offset, &mut bytes)?;
        Ok(bytes)
    }
    fn int(&mut self, offset: u64) -> Result<u32> {
        self.at(offset).map(u32::from_le_bytes)
    }
}

/// Read only the fields used by each option, in syscall fault order.
/// The last record need not include trailing alignment padding.
pub fn packet_control(
    size: u64,
    read: impl FnMut(u64, &mut [u8]) -> Result<()>,
) -> Result<Option<DatagramControl>> {
    if size == 0 {
        return Ok(None);
    }
    if size < 16 {
        return Err(NetError(22));
    }
    let mut reader = Reader(read);
    let mut offset = 0;
    let mut control = DatagramControl::default();
    while size - offset >= 16 {
        let length = u64::from_le_bytes(reader.at(offset)?);
        if length < 16 || length > size - offset {
            return Err(NetError(22));
        }
        let level = reader.int(offset + 8)?;
        let kind = reader.int(offset + 12)?;
        let data = offset + 16;
        match (level, kind, length) {
            (17, 103, 18) => control.udp_segment = Some(u16::from_le_bytes(reader.at(data)?)),
            (17, _, _) => return Err(NetError(22)),
            (0, 8, 28) | (41, 50, 36) => {
                if control.packet_info.is_some() {
                    return Err(NetError(22));
                }
                control.packet_info = Some(if level == 0 {
                    PacketInfo {
                        address: Ipv4Addr::from(reader.at::<4>(data + 4)?).into(),
                        interface: reader.int(data)?,
                    }
                } else {
                    PacketInfo {
                        address: Ipv6Addr::from(reader.at::<16>(data)?).into(),
                        interface: reader.int(data + 16)?,
                    }
                });
            }
            (0, 1, 20) => {
                control.fields[0].traffic_class =
                    Some(u8::try_from(reader.int(data)?).map_err(|_| NetError(22))?);
            }
            (0, 1, 17) => control.fields[0].traffic_class = Some(reader.at::<1>(data)?[0]),
            (0, 2, 20) => {
                let value = reader.int(data)?;
                if !(1..=255).contains(&value) {
                    return Err(NetError(22));
                }
                control.fields[0].hop_limit = Some(value as u8);
            }
            (41, 52 | 67, 20) => {
                let value = reader.int(data)? as i32;
                if !(-1..=255).contains(&value) {
                    return Err(NetError(22));
                }
                let value = u8::try_from(value).ok();
                if kind == 52 {
                    control.fields[1].hop_limit = value;
                } else {
                    control.fields[1].traffic_class = value;
                }
            }
            (0, 1 | 2 | 8, _) | (41, 50 | 52 | 67, _) => return Err(NetError(22)),
            _ => return Err(NetError(95)),
        }
        // Only the small, exact record lengths above reach this step.
        offset += ((length + 7) & !7).min(size - offset);
    }
    Ok(Some(control))
}

/// The rights limit applies to the whole message, including separate headers.
pub const MAX_RIGHTS: usize = 253;

/// Resolve credentials in record order. An over-limit rights record still
/// reads the same words before EINVAL so a guest fault keeps precedence.
/// Only the admissible descriptor prefix needs storage.
pub fn local_input(
    size: u64,
    read: impl FnMut(u64, &mut [u8]) -> Result<()>,
    mut credentials: impl FnMut([u32; 3]) -> Result<()>,
) -> Result<alloc::vec::Vec<u32>> {
    let mut reader = Reader(read);
    let mut fds = alloc::vec::Vec::new();
    if size != 0 && size < 16 {
        return Err(NetError(22));
    }
    let mut offset = 0;
    while size - offset >= 16 {
        let length = u64::from_le_bytes(reader.at(offset)?);
        if length < 16 || length > size - offset {
            return Err(NetError(22));
        }
        let level = reader.int(offset + 8)?;
        let kind = reader.int(offset + 12)?;
        match (level, kind) {
            (1, 2) => {
                if length != 28 {
                    return Err(NetError(22));
                }
                credentials([
                    reader.int(offset + 16)?,
                    reader.int(offset + 20)?,
                    reader.int(offset + 24)?,
                ])?;
            }
            (1, 1) => {
                let count = (length - 16) / 4;
                let available = (MAX_RIGHTS - fds.len()) as u64;
                if count <= available {
                    fds.reserve(count as usize);
                    for i in 0..count {
                        fds.push(reader.int(offset + 16 + i * 4)?);
                    }
                } else {
                    for i in 0..count {
                        reader.int(offset + 16 + i * 4)?;
                    }
                    return Err(NetError(22));
                }
            }
            _ => return Err(NetError(95)),
        }
        let next = length.saturating_add(7) & !7;
        if next < length || next > size - offset {
            break;
        }
        offset += next;
    }
    Ok(fds)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{vec, vec::Vec};

    fn record(level: u32, kind: u32, payload: &[u8]) -> Vec<u8> {
        let mut bytes = ((16 + payload.len()) as u64).to_le_bytes().to_vec();
        bytes.extend(level.to_le_bytes());
        bytes.extend(kind.to_le_bytes());
        bytes.extend(payload);
        bytes
    }
    fn parse(bytes: &[u8]) -> Result<Option<DatagramControl>> {
        packet_control(bytes.len() as u64, |offset, out| {
            let start = offset as usize;
            out.copy_from_slice(&bytes[start..start + out.len()]);
            Ok(())
        })
    }
    #[test]
    fn udp_segment_requires_u16_and_last_override_wins() {
        let mut input = record(17, 103, &1200u16.to_le_bytes());
        assert_eq!(parse(&input).unwrap().unwrap().udp_segment, Some(1200));
        input.resize(24, 0);
        input.extend(record(17, 103, &0u16.to_le_bytes()));
        assert_eq!(parse(&input).unwrap().unwrap().udp_segment, Some(0));
        assert_eq!(parse(&record(17, 103, &[0; 4])), Err(NetError(22)));
        assert_eq!(parse(&record(17, 104, &[0; 2])), Err(NetError(22)));
    }
    #[test]
    fn packet_info_order_and_duplicate_stop_before_the_second_payload() {
        let mut bytes = record(0, 8, &[11, 0, 0, 0, 192, 0, 2, 1, 0, 0, 0, 0]);
        let info = parse(&bytes).unwrap().unwrap().packet_info.unwrap();
        assert_eq!(info.interface, 11);
        assert_eq!(info.address, Ipv4Addr::new(192, 0, 2, 1));
        bytes.resize(32, 0xab);
        bytes.extend(record(41, 50, &[0; 20]));
        let mut reads = Vec::new();
        let result = packet_control(bytes.len() as u64, |off, out| {
            reads.push((off, out.len()));
            let pos = off as usize;
            out.copy_from_slice(&bytes[pos..pos + out.len()]);
            Ok(())
        });
        assert_eq!(result, Err(NetError(22)));
        assert_eq!(
            reads,
            vec![
                (0, 8),
                (8, 4),
                (12, 4),
                (20, 4),
                (16, 4),
                (32, 8),
                (40, 4),
                (44, 4)
            ]
        );
    }

    #[test]
    fn malformed_and_faulting_inputs_preserve_first_error() {
        assert_eq!(packet_control(0, |_, _| panic!()), Ok(None));
        for n in 1..16 {
            assert_eq!(packet_control(n, |_, _| panic!()), Err(NetError(22)));
        }
        assert_eq!(
            packet_control(16, |off, b| {
                assert_eq!(off, 0);
                b.copy_from_slice(&17_u64.to_le_bytes());
                Ok(())
            }),
            Err(NetError(22))
        );
        let bytes = record(41, 50, &[0; 20]);
        for fail in [0, 8, 12, 16, 32] {
            let mut last = 0;
            let result = packet_control(bytes.len() as u64, |off, b| {
                last = off;
                if off == fail {
                    return Err(NetError(14));
                }
                b.copy_from_slice(&bytes[off as usize..off as usize + b.len()]);
                Ok(())
            });
            assert_eq!((result, last), (Err(NetError(14)), fail));
        }
        assert_eq!(parse(&record(41, 50, &[0; 19])), Err(NetError(22)));
        assert_eq!(parse(&record(123, 50, &[])), Err(NetError(95)));
    }

    #[test]
    fn fields_use_last_value_and_ignore_missing_final_padding() {
        let scalar = |level, kind, v: i32| record(level, kind, &v.to_le_bytes());
        let mut bytes = scalar(41, 52, 255);
        bytes.resize(24, 0xfe);
        bytes.extend(scalar(41, 52, -1));
        bytes.resize(48, 0xff);
        bytes.extend(record(0, 1, &[128]));
        let control = parse(&bytes).unwrap().unwrap();
        assert_eq!(control.fields[1].hop_limit, None);
        assert_eq!(control.fields[0].traffic_class, Some(128));
        for (level, kind, lo) in [(0, 1, 0), (0, 2, 1), (41, 52, -1), (41, 67, -1)] {
            for value in [lo - 1, 256] {
                assert_eq!(parse(&scalar(level, kind, value)), Err(NetError(22)));
            }
            for value in [lo, 255] {
                assert!(parse(&scalar(level, kind, value)).is_ok());
            }
        }
    }
}
