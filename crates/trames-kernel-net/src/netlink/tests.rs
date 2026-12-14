// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::channel::Channel;
use route::{Interface, View};

const LOCAL: Prefix = Prefix {
    ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
    prefix: 8,
};
const VIEW: View<'_> = View {
    interfaces: &[Interface {
        link: Link {
            name: b"lo",
            hardware: 772,
            index: 1,
            flags: 0x10049,
            mtu: 65536,
            mac: [0; 6],
            broadcast: [0; 6],
            state: 0,
            carrier: true,
            tx_queue_len: 1000,
        },
        addresses: &[
            LOCAL,
            Prefix {
                ip: IpAddr::V6(Ipv6Addr::LOCALHOST),
                prefix: 128,
            },
        ],
    }],
    routes: &[RouteInfo {
        destination: LOCAL,
        device: 1,
        gateway: None,
        metric: 0,
        protocol: 2,
        onlink: false,
        table: 255,
        scope: 254,
        kind: 2,
    }],
};
fn ask(kind: u16, flags: u16, data: &[u8]) -> Vec<Vec<u8>> {
    VIEW.replies(&message(kind, flags, 123, 456, data), 789, 8192)
        .unwrap()
}
fn errno(packet: &[u8]) -> i32 {
    assert_eq!(&packet[4..6], &[2, 0]);
    i32::from_le_bytes(packet[16..20].try_into().unwrap())
}
#[test]
fn dumps_keep_port_sequence_family_and_completion() {
    for (kind, af) in [(18, 0), (22, 2), (22, 10), (26, 2)] {
        let result = ask(kind, 0x301, &[af]);
        assert_eq!(result.len(), 2);
        assert_eq!(&result[0][4..8], &[(kind - 2) as u8, 0, 2, 0]);
        assert_eq!(&result[0][8..16], &[123, 0, 0, 0, 21, 3, 0, 0]);
        assert_eq!(result[0][16], af);
        assert_eq!(result[1], message(3, 2, 123, 789, &[0; 4]));
    }
    assert_eq!(ask(26, 0x301, &[10]), [message(3, 2, 123, 789, &[0; 4])]);
}
#[test]
fn direct_queries_ack_and_echo_the_error_request() {
    let mut link = vec![0; 16];
    attr(&mut link, 3, b"lo");
    let result = ask(18, 5, &link);
    assert_eq!(result.len(), 2);
    assert_eq!(errno(&result[1]), 0);
    assert_eq!(&result[1][20..], &message(18, 5, 123, 456, &link)[..16]);
    link[20] = b'x';
    let denied = ask(18, 1, &link);
    assert_eq!(errno(&denied[0]), -19);
    assert_eq!(
        &denied[0][20..20 + link.len() + 16],
        message(18, 1, 123, 456, &link)
    );
    let mut query = vec![2, 32];
    query.resize(12, 0);
    attr(&mut query, 1, &[127, 1, 2, 3]);
    let route = ask(26, 1, &query);
    assert_eq!(
        get(&attrs(&route[0][28..]).unwrap(), 1),
        Some([127, 1, 2, 3].as_slice())
    );
    query[16] = 10;
    assert_eq!(errno(&ask(26, 1, &query)[0]), -101);
}
#[test]
fn malformed_or_unsupported_requests_do_not_mutate_namespace() {
    for size in 0..16 {
        assert_eq!(errno(&ask(18, 1, &vec![0; size])[0]), -22);
    }
    assert_eq!(errno(&ask(16, 1, &[0; 16])[0]), -1);
    assert_eq!(errno(&ask(500, 1, &[0])[0]), -95);
    assert!(ask(18, 0, &[0]).is_empty());
    assert!(VIEW.replies(&[255; 16], 789, 8192).unwrap().is_empty());
    let dump = message(22, 0x301, 123, 456, &[0]);
    assert_eq!(VIEW.replies(&dump, 789, 16), Err(NetError(105)));
    assert_eq!(VIEW.replies(&dump.repeat(2), 789, 8192).unwrap().len(), 4);
}
#[test]
fn queue_never_publishes_a_partial_dump() {
    let mut channel = Channel::<(), Vec<u8>>::new(2, true, 8192);
    let dump = ask(22, 0x301, &[0]);
    channel.set_buffer(0, true, dump[0].len());
    assert_eq!(channel.kernel_reply(0, dump.clone()), Err(NetError(105)));
    assert_eq!(channel.poll(0, 1, None).0, 0);
    channel.set_buffer(0, true, 8192);
    channel.kernel_reply(0, dump.clone()).unwrap();
    for data in dump {
        assert_eq!(channel.poll(0, 1, None).0, 1);
        let packet = channel
            .receive::<false>(0, 8192, 0, true, true)
            .0
            .unwrap()
            .unwrap();
        assert_eq!(packet.data, data);
    }
    assert_eq!(channel.poll(0, 1, None).0, 0);
}
