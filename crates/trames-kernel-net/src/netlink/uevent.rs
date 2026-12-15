// SPDX-License-Identifier: GPL-3.0-or-later
//! Kobject events use a NUL-separated environment, without nlmsghdr on receive.
use super::{attr, message, u32v};
use crate::{NetError, Result};
use alloc::{format, vec::Vec};

const BUFFER: usize = 2048;
fn field(data: &mut Vec<u8>, parts: &[&[u8]]) -> Result<()> {
    for part in parts {
        if part.len() >= BUFFER - data.len() {
            return Err(NetError(12));
        }
        data.extend_from_slice(part);
    }
    data.push(0);
    Ok(())
}

pub fn synthetic(
    path: &[u8],
    subsystem: &[u8],
    input: &[u8],
    sequence: &mut u64,
) -> Result<Vec<u8>> {
    let input = input
        .strip_suffix(b"\n")
        .or_else(|| input.strip_suffix(b"\0"))
        .unwrap_or(input);
    let mut words = input.split(|&b| b == b' ');
    let action = words.next().unwrap();
    if !matches!(
        action,
        b"add" | b"remove" | b"change" | b"move" | b"online" | b"offline" | b"bind" | b"unbind"
    ) {
        return Err(NetError(22));
    }
    let mut data = Vec::new();
    field(&mut data, &[action, b"@", path])?;
    field(&mut data, &[b"ACTION=", action])?;
    field(&mut data, &[b"DEVPATH=", path])?;
    field(&mut data, &[b"SUBSYSTEM=", subsystem])?;
    if let Some(uuid) = words.next() {
        if uuid.len() != 36
            || !uuid.iter().enumerate().all(|(i, b)| {
                if matches!(i, 8 | 13 | 18 | 23) {
                    *b == b'-'
                } else {
                    b.is_ascii_hexdigit()
                }
            })
        {
            return Err(NetError(22));
        }
        field(&mut data, &[b"SYNTH_UUID=", uuid])?;
        for (i, pair) in words.enumerate() {
            let at = pair.iter().position(|&b| b == b'=').ok_or(NetError(22))?;
            if at == 0
                || at + 1 == pair.len()
                || !pair[..at]
                    .iter()
                    .chain(&pair[at + 1..])
                    .all(u8::is_ascii_alphanumeric)
            {
                return Err(NetError(22));
            }
            if i >= 58 {
                return Err(NetError(12));
            }
            field(&mut data, &[b"SYNTH_ARG_", pair])?;
        }
    } else {
        field(&mut data, &[b"SYNTH_UUID=0"])?;
    }
    let next = sequence.wrapping_add(1);
    field(&mut data, &[format!("SEQNUM={next}").as_bytes()])?;
    *sequence = next;
    Ok(data)
}

/// Injection through the kernel port requires SYS_ADMIN both at socket
/// creation and at send time. Never trust the nlmsg_pid supplied by a task.
pub fn requests(
    mut bytes: &[u8],
    port: u32,
    admin: bool,
    cap: bool,
    ext: bool,
    sequence: &mut u64,
    mut emit: impl FnMut(Vec<u8>),
) -> Result<Vec<Vec<u8>>> {
    let mut replies = Vec::new();
    while bytes.len() >= 16 {
        let n = u32v(&bytes[..4])? as usize;
        if !(16..=bytes.len()).contains(&n) {
            break;
        }
        let req = &bytes[..n];
        bytes = bytes.get(n.next_multiple_of(4)..).unwrap_or_default();
        let kind = u16::from_le_bytes(req[4..6].try_into().unwrap());
        let flags = u16::from_le_bytes(req[6..8].try_into().unwrap());
        let mut error = None;
        if flags & 1 != 0 && kind >= 16 {
            if !admin {
                error = Some((-1i32, b"missing CAP_SYS_ADMIN capability\0".as_slice()));
            } else {
                *sequence = sequence.wrapping_add(1);
                let suffix = format!("SEQNUM={sequence}\0");
                if n + suffix.len() > BUFFER {
                    error = Some((-22, b"uevent message too big\0".as_slice()));
                } else {
                    let mut data = req[16..].to_vec();
                    data.extend_from_slice(suffix.as_bytes());
                    emit(data);
                }
            }
        }
        if flags & 4 != 0 || error.is_some() {
            let capped = cap || error.is_none();
            let mut ack = error.map_or(0, |e| e.0).to_le_bytes().to_vec();
            ack.extend_from_slice(if capped { &req[..16] } else { req });
            let mut flags = if capped { 0x100 } else { 0 };
            if let Some((_, explanation)) = error.filter(|_| ext) {
                ack.resize(ack.len().next_multiple_of(4), 0);
                attr(&mut ack, 1, explanation);
                flags |= 0x200;
            }
            replies.try_reserve(1).map_err(|_| NetError(12))?;
            replies.push(message(2, flags, u32v(&req[8..12])?, port, &ack));
        }
    }
    Ok(replies)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn synthetic_fields_and_invalid_arguments() {
        let mut seq = 0;
        for input in [
            b"add invalid".as_slice(),
            b"bad",
            b"change 12345678-1234-1234-1234-123456789abc bad=",
            b"remove\0add",
        ] {
            assert_eq!(synthetic(b"/x", b"s", input, &mut seq), Err(NetError(22)));
        }
        let record = synthetic(
            b"/x",
            b"s",
            b"change 12345678-1234-1234-1234-123456789abc X=2\n",
            &mut seq,
        )
        .unwrap();
        assert_eq!(record,b"change@/x\0ACTION=change\0DEVPATH=/x\0SUBSYSTEM=s\0SYNTH_UUID=12345678-1234-1234-1234-123456789abc\0SYNTH_ARG_X=2\0SEQNUM=1\0");
    }
    #[test]
    fn injection_ack_and_privilege() {
        let mut seq = 0;
        let req = message(16, 5, 127, 5, b"abc\0");
        let denied = requests(&req, 9, false, true, true, &mut seq, |_| panic!()).unwrap();
        assert_eq!(&denied[0][16..20], &(-1i32).to_le_bytes());
        assert_eq!(&denied[0][6..8], &0x300u16.to_le_bytes());
        assert_eq!(seq, 0);
        let ack = requests(&req.repeat(2), 9, true, false, false, &mut seq, |d| {
            assert!(d.starts_with(b"abc\0SEQNUM="))
        })
        .unwrap();
        assert_eq!((seq, ack.len(), ack[0].len()), (2, 2, 36));
    }
}
