// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::ethernet::Frame;

#[test]
fn tcp_qos_sets_syn_data_and_immediate_ack_headers_for_both_ip_families() {
    for (family, destination, level, name) in
        [(2, "10.0.0.3:9821", 0, 1), (10, "[fd00::3]:9821", 41, 67)]
    {
        let fabric = Fabric::new().unwrap();
        let a = Network::virtual_network(&fabric, 2, NetworkMode::Outbound).unwrap();
        let b = Network::virtual_network(&fabric, 3, NetworkMode::Outbound).unwrap();
        let trace = a.socket(17, 3, 3u16.to_be().into()).unwrap();
        trace
            .bind_bytes(&crate::packet_socket::address(2, 3, 0, [0; 6]))
            .unwrap();
        let listener = b.socket(family, 1, 0).unwrap();
        listener.set_option(level, name, 0x2b).unwrap();
        listener.bind(destination.parse().unwrap()).unwrap();
        listener.listen(2).unwrap();
        let client = a.socket(family, 1, 0).unwrap();
        assert_eq!(client.get_option(level, name), Ok(0));
        client.set_option(level, name, 187).unwrap();
        assert_eq!(client.get_option(level, name), Ok(184));
        assert_eq!(
            client.connect(destination.parse().unwrap()),
            Err(NetError(115))
        );
        let (peer, _) = listener.accept().unwrap();
        assert_eq!(peer.get_option(level, name), Ok(0x28));
        client.set_option(level, name, 0x4b).unwrap();
        client.set_option(6, 1, 1).unwrap();
        peer.set_option(6, 1, 1).unwrap();
        client.send(b"request", 0, None).unwrap();
        assert_eq!(peer.recv(64, 0).unwrap().data, b"request");
        peer.send(b"response", 0, None).unwrap();
        assert_eq!(client.recv(64, 0).unwrap().data, b"response");
        // Ordinary data and immediate ACKs must carry the sender's class too.
        let client_port = client.local_addr().unwrap().port();
        let mut packets = Vec::new();
        while let Ok(received) = trace.recv(2048, 0) {
            let frame = Frame::new(&received.data).unwrap();
            let ip = frame.payload();
            let (offset, class) = match frame.protocol() {
                0x0800 if ip[9] == 6 => ((ip[0] as usize & 15) * 4, ip[1]),
                0x86dd if ip[6] == 6 => (40, ip[0] << 4 | ip[1] >> 4),
                _ => continue,
            };
            let tcp = &ip[offset..];
            let port = u16::from_be_bytes(tcp[..2].try_into().unwrap());
            let data = tcp.len() - (tcp[12] as usize >> 4) * 4;
            packets.push((port, class, tcp[13], data));
        }
        assert!(
            packets
                .iter()
                .any(|&(p, c, f, _)| p == client_port && c == 184 && f & 2 != 0),
            "{packets:?}"
        );
        assert!(
            packets
                .iter()
                .any(|&(p, c, f, _)| p == 9821 && c == 0x28 && f & 0x12 == 0x12),
            "{packets:?}"
        );
        assert!(
            packets
                .iter()
                .any(|&(p, c, _, d)| p == client_port && c == 0x48 && d > 0),
            "{packets:?}"
        );
        assert!(
            packets
                .iter()
                .any(|&(p, c, _, d)| p == 9821 && c == 0x28 && d > 0),
            "{packets:?}"
        );
        assert!(
            packets
                .iter()
                .any(|&(p, c, f, d)| p == client_port && c == 0x48 && f == 16 && d == 0),
            "{packets:?}"
        );
        assert!(
            packets
                .iter()
                .all(|&(p, c, _, _)| p != client_port || matches!(c, 184 | 0x48)),
            "{packets:?}"
        );
        if family == 10 {
            assert_eq!(client.set_option(level, name, 256), Err(NetError(22)));
            assert_eq!(client.get_option(level, name), Ok(0x48));
            client.set_option(level, name, -1).unwrap();
            assert_eq!(client.get_option(level, name), Ok(0));
            // Linux keeps the IPv4 and IPv6 QoS settings independent.
            client.set_option(0, 1, 0x100 | 187).unwrap();
            assert_eq!(client.get_option(0, 1), Ok(184));
            assert_eq!(client.get_option(41, 67), Ok(0));
        } else {
            client.set_option(0, 1, -1).unwrap();
            assert_eq!(client.get_option(0, 1), Ok(252));
        }
    }
}
