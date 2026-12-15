// SPDX-License-Identifier: GPL-3.0-or-later
//! DNS wire policy shared by the native proxy and the virtual gateway.
//! All input is borrowed until the caller commits a complete request.
use alloc::{string::String, vec, vec::Vec};
use core::net::IpAddr;

pub const MAX_MESSAGE: usize = u16::MAX as usize;
pub const MAX_FRAME: usize = MAX_MESSAGE + 2;

pub fn reply_limit(stream: bool) -> usize {
    if stream {
        MAX_MESSAGE
    } else {
        512
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct InvalidFrame;

/// A partial prefix or body is normal. Leave the bytes in place until
/// submission succeeds, including when the resolver signals backpressure.
pub fn stream_message(input: &[u8]) -> Result<Option<&[u8]>, InvalidFrame> {
    let Some(prefix) = input.first_chunk::<2>() else {
        return Ok(None);
    };
    let len = usize::from(u16::from_be_bytes(*prefix));
    if len < 12 {
        return Err(InvalidFrame);
    }
    Ok(input.get(2..2 + len))
}

pub fn frame(message: &[u8]) -> Result<Vec<u8>, InvalidFrame> {
    let size = u16::try_from(message.len()).map_err(|_| InvalidFrame)?;
    if size < 12 {
        return Err(InvalidFrame);
    }
    let mut result = Vec::with_capacity(2 + message.len());
    result.extend_from_slice(&size.to_be_bytes());
    result.extend_from_slice(message);
    Ok(result)
}

#[derive(Clone)]
pub struct Question {
    pub packet: Vec<u8>,
    pub name: String,
    pub kind: u16,
    pub tcp: bool,
}
pub enum Response {
    Addresses(Vec<IpAddr>, u8),
    Wire(Vec<u8>),
}
impl Response {
    pub fn answer(self, question: &[u8], limit: usize) -> Vec<u8> {
        match self {
            Self::Addresses(addresses, code) => answer(question, &addresses, code, limit),
            Self::Wire(packet) if packet.len() <= limit => packet,
            Self::Wire(_) => {
                // Keep compression pointers valid: never slice an RR mid-record.
                // TCP clients can retry a truncated UDP answer in the usual way.
                let mut packet = answer(question, &[], 0, limit);
                packet[2] |= 2;
                packet
            }
        }
    }
}
pub fn parse(packet: &[u8], tcp: bool) -> core::result::Result<Question, u8> {
    let (mut question, class) = parse_question(packet)?;
    question.tcp = tcp;
    if class != 1 || question.kind == 0 {
        return Err(4);
    }
    Ok(question)
}
// Wire validity is independent of the record types our host resolver supports.
// Even NOTIMP replies must echo a valid question so resolvers can match them.
fn parse_question(packet: &[u8]) -> core::result::Result<(Question, u16), u8> {
    if packet.len() < 12 || packet.len() > MAX_MESSAGE {
        return Err(1);
    }
    if packet[2] & 0xf8 != 0 || u16::from_be_bytes([packet[4], packet[5]]) != 1 {
        return Err(4);
    }
    let mut cursor = 12;
    let mut name = String::new();
    loop {
        let n = *packet.get(cursor).ok_or(1)? as usize;
        cursor += 1;
        if n == 0 {
            break;
        }
        if n > 63 || cursor + n > packet.len() || cursor + n - 12 >= 255 {
            return Err(1);
        }
        let label = &packet[cursor..cursor + n];
        if !label
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(1);
        }
        if !name.is_empty() {
            name.push('.');
        }
        name.extend(label.iter().map(|b| char::from(b.to_ascii_lowercase())));
        cursor += n;
    }
    if cursor + 4 > packet.len() {
        return Err(1);
    }
    let kind = u16::from_be_bytes([packet[cursor], packet[cursor + 1]]);
    let class = u16::from_be_bytes([packet[cursor + 2], packet[cursor + 3]]);
    cursor += 4;
    if name.is_empty() || name.len() > 253 {
        return Err(1);
    }
    // Only the validated question is forwarded. Counts must describe those
    // actual bytes; an EDNS OPT trailer must not leave ARCOUNT=1 without data.
    let mut packet = packet[..cursor].to_vec();
    packet[6..12].fill(0);
    Ok((
        Question {
            packet,
            name,
            kind,
            tcp: false,
        },
        class,
    ))
}
pub fn answer(q: &[u8], addresses: &[IpAddr], code: u8, limit: usize) -> Vec<u8> {
    let limit = limit.min(MAX_MESSAGE);
    let mut question = parse_question(q).ok().map(|(question, _)| question);
    let mut out = if let Some(q) = &mut question {
        core::mem::take(&mut q.packet)
    } else {
        let mut h = vec![0; 12];
        if q.len() >= 2 {
            h[..2].copy_from_slice(&q[..2]);
        }
        h
    };
    out[2] = 0x80 | (q.get(2).copied().unwrap_or(0) & 1);
    out[3] = 0x80 | code;
    out[4..6].copy_from_slice(&u16::from(question.is_some()).to_be_bytes());
    out[6..12].fill(0);
    let mut count = 0u16;
    if code == 0 {
        if let Some(q) = question.filter(|q| matches!(q.kind, 1 | 28)) {
            for &a in addresses {
                if a.is_ipv4() != (q.kind == 1) {
                    continue;
                }
                let size = if a.is_ipv4() { 4u16 } else { 16 };
                if out.len() + 12 + usize::from(size) > limit {
                    out[2] |= 2;
                    break;
                }
                out.extend_from_slice(&[0xc0, 0x0c]);
                out.extend_from_slice(&q.kind.to_be_bytes());
                out.extend_from_slice(&1u16.to_be_bytes());
                // Local names follow live endpoint leases, including immediate name reuse.
                let ttl = if q.name.ends_with(".trames") {
                    0u32
                } else {
                    30
                };
                out.extend_from_slice(&ttl.to_be_bytes());
                out.extend_from_slice(&size.to_be_bytes());
                match a {
                    IpAddr::V4(a) => out.extend_from_slice(&a.octets()),
                    IpAddr::V6(a) => out.extend_from_slice(&a.octets()),
                }
                count += 1;
            }
        }
    }
    out[6..8].copy_from_slice(&count.to_be_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    fn query(kind: u16, class: u16) -> Vec<u8> {
        let mut q = vec![
            0x12, 0x34, 1, 0x20, 0, 1, 0, 0, 0, 0, 0, 0, 9, b'l', b'o', b'c', b'a', b'l', b'h',
            b'o', b's', b't', 0,
        ];
        q.extend_from_slice(&kind.to_be_bytes());
        q.extend_from_slice(&class.to_be_bytes());
        q
    }
    #[test]
    fn stream_prefix_covers_the_full_wire_range_and_only_one_message() {
        assert_eq!(stream_message(&[0xff]), Ok(None));
        assert_eq!(stream_message(&[0, 11]), Err(InvalidFrame));
        assert_eq!(frame(&[0; 11]), Err(InvalidFrame));
        let mut payload = query(1, 1);
        payload.resize(MAX_MESSAGE, 0);
        let mut bytes = frame(&payload).unwrap();
        assert_eq!(&bytes[..2], &[255, 255]);
        assert_eq!(stream_message(&bytes[..MAX_FRAME - 1]), Ok(None));
        bytes.extend_from_slice(&frame(&query(28, 1)).unwrap());
        let first = stream_message(&bytes).unwrap().unwrap();
        assert_eq!(first, payload);
        assert!(parse(first, true).unwrap().tcp);
        let second = stream_message(&bytes[MAX_FRAME..]).unwrap().unwrap();
        assert_eq!(parse(second, true).unwrap().kind, 28);
        payload.push(0);
        assert_eq!(frame(&payload), Err(InvalidFrame));
        assert!(matches!(parse(&payload, true), Err(1)));
    }
    #[test]
    fn address_records_fit_the_transport_and_truncate_only_at_record_boundaries() {
        let addresses: Vec<_> = (0..300)
            .map(|n| IpAddr::V4(core::net::Ipv4Addr::from(n as u32)))
            .collect();
        let q = query(1, 1);
        let tcp = answer(&q, &addresses, 0, reply_limit(true));
        assert_eq!(&tcp[6..8], &300u16.to_be_bytes());
        assert_eq!(tcp.len(), q.len() + 16 * 300);
        assert_eq!(tcp[2] & 2, 0);
        let udp = answer(&q, &addresses, 0, reply_limit(false));
        assert_eq!(udp.len(), q.len() + 16 * ((512 - q.len()) / 16));
        assert_eq!(&udp[12..], &tcp[12..udp.len()]);
        assert_eq!(udp[2] & 2, 2);
    }
    #[test]
    fn unsupported_records_echo_the_question_without_claiming_an_answer() {
        for (kind, class) in [(65, 3), (16, 3), (255, 3), (0, 1)] {
            let q = query(kind, class);
            assert!(matches!(parse(&q, false), Err(4)));
            let r = answer(&q, &[], 4, 512);
            assert_eq!(&r[..2], &q[..2]);
            assert_eq!(&r[2..12], &[0x81, 0x84, 0, 1, 0, 0, 0, 0, 0, 0]);
            assert_eq!(&r[12..], &q[12..]);
        }
    }
    #[test]
    fn record_queries_reach_the_host_and_large_wire_replies_require_tcp() {
        for kind in [16, 33, 64, 65, 255] {
            assert_eq!(parse(&query(kind, 1), false).unwrap().kind, kind);
        }
        let q = query(65, 1);
        let mut packet = answer(&q, &[], 0, 512);
        packet[7] = 1;
        packet.resize(600, 0);
        assert_eq!(Response::Wire(packet.clone()).answer(&q, 4096), packet);
        let truncated = Response::Wire(packet).answer(&q, 512);
        assert_eq!(truncated.len(), q.len());
        assert_ne!(truncated[2] & 2, 0);
        assert_eq!(&truncated[12..], &q[12..]);
        assert_eq!(&truncated[6..12], &[0; 6]);
    }
    #[test]
    fn error_echo_strips_additional_records_and_rejects_truncated_questions() {
        let mut q = query(65, 1);
        let question_end = q.len();
        q[11] = 1;
        q.extend_from_slice(&[0, 0, 41, 4, 208, 0, 0, 0x80, 0, 0, 0]);
        let forwarded = parse(&q, false).unwrap().packet;
        assert_eq!(forwarded.len(), question_end);
        assert_eq!(&forwarded[6..12], &[0; 6]);
        let r = answer(&q, &[], 4, 512);
        assert_eq!(r.len(), question_end);
        assert_eq!(&r[12..], &q[12..question_end]);
        assert_eq!(&r[6..12], &[0; 6]);
        let malformed = &q[..question_end - 1];
        let r = answer(malformed, &[], 1, 512);
        assert_eq!(r.len(), 12);
        assert_eq!(&r[4..6], &[0, 0]);
        assert_eq!(r[3] & 15, 1);
    }
}
