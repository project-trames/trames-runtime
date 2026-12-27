// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux IP ancillary records shared by both 64-bit guest ABIs.
use crate::{address_bytes, socket_timestamp};
use alloc::{borrow::Cow, boxed::Box, vec::Vec};
use core::net::{IpAddr, SocketAddr};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PacketInfo {
    pub address: core::net::IpAddr,
    pub interface: u32,
}
/// Optional fields of one IP header.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IpFields {
    pub hop_limit: Option<u8>,
    pub traffic_class: Option<u8>,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DatagramControl {
    /// UDP_SEGMENT. A zero override disables the socket default for this write.
    pub udp_segment: Option<u16>,
    pub packet_info: Option<PacketInfo>,
    /// IPv4 and IPv6 overrides, selected after resolving the wire destination.
    pub fields: [IpFields; 2],
}
#[derive(Clone, Debug)]
pub struct ExtendedError {
    pub errno: u32,
    pub origin: u8,
    pub kind: u8,
    pub code: u8,
    pub info: u32,
    pub reporter: Option<core::net::IpAddr>,
}
#[derive(Clone, Debug, Default)]
pub struct ReceivedIp {
    pub error: Option<Box<ExtendedError>>,
    pub tcp_inq: Option<i32>,
    /// Original datagram payload size for a UDP_GRO aggregate.
    pub udp_gro: Option<u16>,
    /// Linux SCM type and wall-clock packet arrival time in nanoseconds.
    pub timestamp: Option<(u32, u64)>,
    pub fields: IpFields,
    pub ipv6: bool,
    /// Also deliver IPv6 packet info for an IPv4 datagram on a dual-stack socket.
    pub mapped_info: bool,
    pub original_destination: Option<SocketAddr>,
    pub spec_destination: Option<core::net::Ipv4Addr>,
}

/// Maximum padded size of the records below. A dual-stack IPv4 packet
/// can supply both packet-info records. The maximum is tested as a group.
pub const MAX_IP_CONTROL: usize = 32 + 24 + 64 + 32 + 24 + 24 + 24 + 32 + 40 + 48 + 24;

/// Project credentials in the receiving namespace before encoding.
/// The caller owns the scratch space and performs one guest-memory write.
pub struct ReceiveControl<'a> {
    pub ip: &'a ReceivedIp,
    pub credentials: Option<[u32; 3]>,
    pub hop: Option<(u32, u32, u8)>,
    pub packet_info: Option<PacketInfo>,
}
impl ReceiveControl<'_> {
    /// Return msg_controllen (including available padding) and MSG_CTRUNC.
    pub fn encode(&self, output: &mut [u8]) -> (usize, bool) {
        let mut out = ControlOutput {
            output,
            used: 0,
            truncated: false,
        };
        if let Some(credentials) = self.credentials {
            out.credentials(credentials);
        }
        if let Some((level, kind, hop)) = self.hop {
            out.push(level, kind, &u32::from(hop).to_le_bytes());
        }
        let ip = self.ip;
        if let Some(error) = &ip.error {
            let mut payload = [0; 44];
            payload[..4].copy_from_slice(&error.errno.to_le_bytes());
            payload[4..7].copy_from_slice(&[error.origin, error.kind, error.code]);
            payload[8..12].copy_from_slice(&error.info.to_le_bytes());
            let len = if let Some(reporter) = error.reporter {
                let mut addr = [0; 28];
                let bytes = address_bytes(SocketAddr::new(reporter, 0), &mut addr);
                payload[16..16 + bytes.len()].copy_from_slice(bytes);
                16 + bytes.len()
            } else if ip.ipv6 {
                44
            } else {
                32
            };
            let (level, kind) = if ip.ipv6 { (41, 25) } else { (0, 11) };
            out.push(level, kind, &payload[..len]);
        }
        if let Some((kind, ns)) = ip.timestamp {
            out.push(1, kind, &socket_timestamp(ns, matches!(kind, 35 | 64)));
        }
        if let Some(remaining) = ip.tcp_inq {
            out.push(6, 36, &remaining.to_le_bytes());
        }
        if let Some(hops) = ip.fields.hop_limit {
            let (level, kind) = if ip.ipv6 { (41, 52) } else { (0, 2) };
            out.push(level, kind, &i32::from(hops).to_le_bytes());
        }
        if let Some(class) = ip.fields.traffic_class {
            if ip.ipv6 {
                out.push(41, 67, &i32::from(class).to_le_bytes());
            } else {
                out.push(0, 1, &[class]);
            }
        }
        if let Some(info) = self.packet_info {
            let interface = info.interface.to_le_bytes();
            let v6 = match info.address {
                IpAddr::V4(v4) => {
                    let mut payload = [0; 12];
                    payload[..4].copy_from_slice(&interface);
                    payload[4..8].copy_from_slice(&ip.spec_destination.unwrap_or(v4).octets());
                    payload[8..].copy_from_slice(&v4.octets());
                    out.push(0, 8, &payload);
                    ip.mapped_info.then(|| v4.to_ipv6_mapped())
                }
                IpAddr::V6(v6) => Some(v6),
            };
            if let Some(v6) = v6 {
                let mut payload = [0; 20];
                payload[..16].copy_from_slice(&v6.octets());
                payload[16..].copy_from_slice(&interface);
                out.push(41, 50, &payload);
            }
        }
        if let Some(dst) = ip.original_destination {
            let (level, kind) = if dst.is_ipv4() { (0, 20) } else { (41, 74) };
            out.push(level, kind, address_bytes(dst, &mut [0; 28]));
        }
        if let Some(size) = ip.udp_gro {
            out.push(17, 104, &i32::from(size).to_le_bytes());
        }
        (out.used, out.truncated)
    }
}

struct ControlOutput<'a> {
    output: &'a mut [u8],
    used: usize,
    truncated: bool,
}

impl ControlOutput<'_> {
    fn credentials(&mut self, credentials: [u32; 3]) {
        let mut payload = [0; 12];
        for (field, value) in payload.chunks_exact_mut(4).zip(credentials) {
            field.copy_from_slice(&value.to_le_bytes());
        }
        self.push(1, 2, &payload);
    }
    // Short padding alone never sets MSG_CTRUNC. A partial payload
    // reports its available length, and a partial header is never written.
    fn push(&mut self, level: u32, kind: u32, payload: &[u8]) {
        let dst = &mut self.output[self.used..];
        if dst.len() < 16 {
            self.truncated = true;
            return;
        }
        let n = payload.len().min(dst.len() - 16);
        self.truncated |= n != payload.len();
        let size = 16 + n;
        let padded = ((size + 7) & !7).min(dst.len());
        dst[..8].copy_from_slice(&(size as u64).to_le_bytes());
        dst[8..12].copy_from_slice(&level.to_le_bytes());
        dst[12..16].copy_from_slice(&kind.to_le_bytes());
        dst[16..size].copy_from_slice(&payload[..n]);
        dst[size..padded].fill(0);
        self.used += padded;
    }
}

/// Linux emits packet information before the optional sender credentials.
pub fn netlink_control(
    output: &mut [u8],
    group: Option<u32>,
    credentials: Option<[u32; 3]>,
) -> (usize, bool) {
    let mut out = ControlOutput {
        output,
        used: 0,
        truncated: false,
    };
    if let Some(g) = group {
        out.push(270, 3, &g.to_le_bytes());
    }
    if let Some(ids) = credentials {
        out.credentials(ids);
    }
    (out.used, out.truncated)
}

/// Credential and timestamp records plus up to eight descriptors fit in
/// caller storage. Larger sets use exactly the bytes to be copied.
pub const LOCAL_CONTROL_INLINE: usize = 32 + 32 + 16 + 8 * 4;

/// Install only complete file descriptors, after accounting for earlier
/// control messages. The adapter retains the installed IDs on copy faults.
pub fn local_control(
    scratch: &mut [u8; LOCAL_CONTROL_INLINE],
    capacity: usize,
    credentials: Option<[u32; 3]>,
    timestamp: Option<(u32, [u64; 2])>,
    install: impl FnOnce(usize) -> (Vec<u32>, bool),
) -> (Cow<'_, [u8]>, bool) {
    let mut out = ControlOutput {
        output: &mut scratch[..capacity.min(LOCAL_CONTROL_INLINE)],
        used: 0,
        truncated: false,
    };
    if let Some(credentials) = credentials {
        out.credentials(credentials);
    }
    if let Some((kind, stamp)) = timestamp {
        let mut value = [0; 16];
        value[..8].copy_from_slice(&stamp[0].to_le_bytes());
        value[8..].copy_from_slice(&stamp[1].to_le_bytes());
        out.push(1, kind, &value);
    }
    let used = out.used;
    let remaining = capacity - used;
    let slots = remaining.saturating_sub(16) / 4;
    let (fds, lost) = install(slots);
    let truncated = out.truncated || lost;
    if fds.is_empty() {
        return (Cow::Borrowed(&scratch[..used]), truncated);
    }
    // An installed descriptor cannot be silently discarded after publication.
    assert!(fds.len() <= slots);
    let size = 16 + fds.len() * 4;
    let len = used + ((size + 7) & !7).min(remaining);
    let encode = |dst: &mut [u8]| {
        dst[..8].copy_from_slice(&(size as u64).to_le_bytes());
        dst[8..12].copy_from_slice(&1u32.to_le_bytes());
        dst[12..16].copy_from_slice(&1u32.to_le_bytes());
        for (field, fd) in dst[16..size].chunks_exact_mut(4).zip(fds) {
            field.copy_from_slice(&fd.to_le_bytes());
        }
        dst[size..].fill(0);
    };
    if len <= LOCAL_CONTROL_INLINE {
        encode(&mut scratch[used..len]);
        (Cow::Borrowed(&scratch[..len]), truncated)
    } else {
        let mut buffer = alloc::vec![0;len];
        buffer[..used].copy_from_slice(&scratch[..used]);
        encode(&mut buffer[used..]);
        (Cow::Owned(buffer), truncated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;
    use core::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn every_capacity_matches_padded_message_stream() {
        let dst = SocketAddr::from((Ipv6Addr::LOCALHOST, 32123));
        let ip = ReceivedIp {
            error: Some(Box::new(ExtendedError {
                errno: 111,
                origin: 2,
                kind: 3,
                code: 4,
                info: 8,
                reporter: Some(Ipv6Addr::LOCALHOST.into()),
            })),
            tcp_inq: Some(257),
            udp_gro: Some(1200),
            timestamp: Some((64, 1_234_567_890)),
            fields: IpFields {
                hop_limit: Some(8),
                traffic_class: Some(4),
            },
            ipv6: true,
            mapped_info: true,
            original_destination: Some(dst),
            spec_destination: Some(Ipv4Addr::LOCALHOST),
        };
        let input = ReceiveControl {
            ip: &ip,
            credentials: Some([11, 22, 33]),
            hop: Some((0, 2, 64)),
            packet_info: Some(PacketInfo {
                address: Ipv4Addr::new(192, 0, 2, 1).into(),
                interface: 12,
            }),
        };
        let records = [
            (1u32, 2u32, 28usize),
            (0, 2, 20),
            (41, 25, 60),
            (1, 64, 32),
            (6, 36, 20),
            (41, 52, 20),
            (41, 67, 20),
            (0, 8, 28),
            (41, 50, 36),
            (41, 74, 44),
            (17, 104, 20),
        ];
        let mut full = [0xff; MAX_IP_CONTROL + 16];
        assert_eq!(input.encode(&mut full), (MAX_IP_CONTROL, false));
        let mut offset = 0;
        for (level, kind, len) in records {
            assert_eq!(&full[offset..offset + 8], &(len as u64).to_le_bytes());
            assert_eq!(&full[offset + 8..offset + 12], &level.to_le_bytes());
            assert_eq!(&full[offset + 12..offset + 16], &kind.to_le_bytes());
            let end = offset + len;
            offset = (end + 7) & !7;
            assert!(full[end..offset].iter().all(|b| *b == 0));
        }
        assert_eq!(offset, MAX_IP_CONTROL);
        assert_eq!(&full[16..28], &[11, 0, 0, 0, 22, 0, 0, 0, 33, 0, 0, 0]);
        assert_eq!(
            &full[72..88],
            &[111, 0, 0, 0, 2, 3, 4, 0, 8, 0, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(&full[136..152], &socket_timestamp(1_234_567_890, true));
        assert_eq!(&full[240..252], &[12, 0, 0, 0, 127, 0, 0, 1, 192, 0, 2, 1]);
        assert_eq!(&full[282..292], &[255, 255, 192, 0, 2, 1, 12, 0, 0, 0]);
        assert_eq!(&full[312..340], &crate::encode_address(dst));
        assert_eq!(
            &full[MAX_IP_CONTROL - 8..MAX_IP_CONTROL - 4],
            &1200u32.to_le_bytes()
        );
        for cap in 0..=full.len() {
            let mut actual = [0xbb; MAX_IP_CONTROL + 16];
            let mut expected = Vec::new();
            let mut lost = false;
            for (_, _, len) in records {
                let pos = expected.len();
                let space = cap - pos;
                if space < 16 {
                    lost = true;
                    break;
                }
                let copied = len.min(space);
                expected.extend_from_slice(&(copied as u64).to_le_bytes());
                expected.extend_from_slice(&full[pos + 8..pos + copied]);
                expected.resize(((pos + copied + 7) & !7).min(cap), 0);
                if copied < len {
                    lost = true;
                    break;
                }
            }
            let (used, truncated) = input.encode(&mut actual[..cap]);
            assert_eq!((used, truncated), (expected.len(), lost), "capacity {cap}");
            assert_eq!(&actual[..used], &expected);
            assert!(actual[used..].iter().all(|b| *b == 0xbb));
        }
    }
    #[test]
    fn control_capacity_distinguishes_short_payload_from_missing_padding() {
        for (capacity, written, truncated) in [
            (0, 0, true),
            (15, 0, true),
            (16, 16, true),
            (17, 17, false),
            (20, 20, false),
            (24, 24, false),
            (25, 24, false),
        ] {
            let mut output = ControlOutput {
                output: &mut [0; 25][..capacity],
                used: 0,
                truncated: false,
            };
            output.push(0, 1, &[0xab]);
            assert_eq!((output.used, output.truncated), (written, truncated));
            if written >= 16 {
                assert_eq!(
                    u64::from_le_bytes(output.output[..8].try_into().unwrap()),
                    written.min(17) as u64
                );
            }
        }
        let mut output = ControlOutput {
            output: &mut [0; 39],
            used: 0,
            truncated: false,
        };
        output.push(0, 1, &[7]);
        output.push(0, 2, &64i32.to_le_bytes());
        assert_eq!((output.used, output.truncated), (24, true));
    }
}
