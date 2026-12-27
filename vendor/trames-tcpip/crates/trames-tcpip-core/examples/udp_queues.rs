//! Independent owners on a private in-memory IP link.
//! Run with cargo run --release --example udp_queues -- 4 2048
//! Arguments select the number of caller threads and groups per thread.
//! Each mode verifies identical payloads. This is a library throughput
//! fixture, with no VM, kernel, syscall emulation or physical NIC.
use std::{collections::VecDeque, net::SocketAddr, num::NonZeroUsize, time::Instant as Clock};
use trames_tcpip_core::{
    device::Batch,
    iface::{Config, Interface, IpCidr, QueueMap, SocketSet},
    socket::udp::Socket,
    storage::PacketQueue,
    time::Instant,
    wire::ip::UDP,
};

const SEGMENT: usize = 1200;
const SIZE: usize = 32 * SEGMENT + 17;
const NOW: Instant = Instant::ZERO;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Wire,
    Software,
    Private,
}

fn side(address: SocketAddr) -> (Interface, Socket) {
    let mut iface = Interface::new(Config::default(), NOW);
    iface.update_ip_addrs(|addresses| addresses.push(IpCidr::new(address.ip(), 24)));
    let queue = || PacketQueue::new(64, 2 * SIZE);
    let mut socket = Socket::new(queue(), queue());
    socket.bind(address).unwrap();
    (iface, socket)
}

fn owner(map: QueueMap, id: usize, mode: Mode, groups: usize) -> usize {
    let server = SocketAddr::from(([192, 0, 2, 2], 4200));
    let client = (1024..=u16::MAX)
        .map(|port| SocketAddr::from(([192, 0, 2, 1], port)))
        .find(|&a| map.flow(UDP, a, server) == id)
        .expect("no source port for owner");
    let (mut a, tx) = side(client);
    let (mut b, mut rx) = side(server);
    rx.set_gro(mode != Mode::Wire);
    let mut sender = SocketSet::new(vec![]);
    let mut receiver = SocketSet::new(vec![]);
    let send = sender.add(tx);
    let recv = receiver.add(rx);
    let mut output = Batch::new(1500, 64);
    let mut input = Batch::new(1500, 64);
    let mut packets = VecDeque::new();
    if mode == Mode::Private {
        output.set_offload(65535);
    }
    let mut payload = (0..SIZE).map(|i| (i % 251) as u8).collect::<Vec<_>>();
    let mut n = 0;
    for seq in 0..groups {
        payload[..8].copy_from_slice(&(seq as u64).to_be_bytes());
        let s = sender.get_mut::<Socket>(send);
        if mode == Mode::Wire {
            for data in payload.chunks(SEGMENT) {
                s.send_slice(data, server).unwrap();
            }
        } else {
            s.send_segmented_at(&payload, server, SEGMENT as u16, NOW, 1500)
                .unwrap();
        }
        let sent = a.poll(NOW, &mut output, &mut sender);
        assert!(!sent.blocked && !sent.budget_exhausted);
        n += output.transmit_batch(&mut packets);
        assert_eq!(map.packet(&packets[0].0), Ok(id));
        if mode == Mode::Software {
            assert_eq!(b.coalesce(NOW, &mut receiver, &mut packets), 32);
        }
        let records = if mode == Mode::Wire { 33 } else { 1 };
        assert_eq!(input.receive_batch(&mut packets), records);
        assert_eq!(b.poll(NOW, &mut input, &mut receiver).received, records);
        for part in payload.chunks(if mode == Mode::Wire { SEGMENT } else { SIZE }) {
            let (d, m) = receiver.recv_udp(recv).unwrap();
            assert_eq!(d, part);
            assert_eq!(m.endpoint, client);
            assert_eq!(
                usize::from(m.meta.udp_segment_size),
                if records == 1 { SEGMENT } else { 0 }
            );
        }
    }
    assert_eq!(a.poll_at(NOW, &mut sender), None);
    assert_eq!(b.poll_at(NOW, &mut receiver), None);
    n
}

fn main() {
    let mut args = std::env::args().skip(1);
    let owners: NonZeroUsize = args.next().unwrap_or_else(|| "1".into()).parse().unwrap();
    let groups: usize = args
        .next()
        .unwrap_or_else(|| "1024".into())
        .parse()
        .unwrap();
    let map = QueueMap::new(owners, 35563);
    let count = owners.get();
    assert!(groups > 0);
    for mode in [Mode::Wire, Mode::Software, Mode::Private] {
        let now = Clock::now();
        let (packets, seconds) = std::thread::scope(|scope| {
            let tasks = (0..count)
                .map(|i| scope.spawn(move || owner(map, i, mode, groups)))
                .collect::<Vec<_>>();
            let packets = tasks.into_iter().map(|t| t.join().unwrap()).sum::<usize>();
            (packets, now.elapsed().as_secs_f64())
        });
        let bytes = groups * SIZE * count;
        println!(
            "{mode:?} owners={count} bytes={bytes} packets={packets} MB/s={:.1}",
            bytes as f64 / seconds / 1e6
        );
    }
}
