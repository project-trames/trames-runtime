// SPDX-License-Identifier: GPL-3.0-or-later
//! Run the product IP stack with a memory-only link and the kernel clock.
use alloc::{sync::Arc, vec, vec::Vec};
use smoltcp::{
    iface::{Config, Interface, SocketSet},
    phy::{Loopback, Medium},
    socket::{tcp, udp, ReceiveFilter},
    time::Instant,
    wire::{HardwareAddress, IpAddress, IpCidr},
};

fn network(address: IpAddress, prefix: u8) -> (Loopback, Interface, SocketSet<'static>) {
    let mut port = Loopback::new(Medium::Ip);
    let mut config = Config::new(HardwareAddress::Ip);
    config.receive_clock = trames_kernel::time::unix_nanos;
    config.random_seed = core::hint::black_box(731);
    let mut interface = Interface::new(config, &mut port, Instant::from_millis(0));
    interface.update_ip_addrs(|ips| ips.push(IpCidr::new(address, prefix)).unwrap());
    (port, interface, SocketSet::new(Vec::new()))
}

#[derive(Debug)]
struct Filter;
impl ReceiveFilter for Filter {
    fn keep(&self, packet: &[u8]) -> usize {
        // Include the UDP header and the first three payload bytes.
        if packet.get(8) == Some(&b'a') {
            11
        } else {
            0
        }
    }
}
pub fn udp() {
    let address = IpAddress::v4(127, 0, 0, 1);
    let (mut port, mut iface, mut sockets) = network(address, 8);
    let buffer = || udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 2], vec![0; 64]);
    let mut socket = udp::Socket::new(buffer(), buffer());
    socket.enable_linux_receive();
    socket.set_receive_filter(Some(Arc::new(Filter)));
    socket.bind((address, 4000)).unwrap();
    socket.send_slice(b"drop", (address, 4000)).unwrap();
    socket.send_slice(b"abcdef", (address, 4000)).unwrap();
    let handle = sockets.add(socket);
    for i in 0..4 {
        iface.poll(Instant::from_millis(i), &mut port, &mut sockets);
    }
    let rx = sockets.get_mut::<udp::Socket>(handle);
    let (data, meta) = rx.peek().unwrap();
    assert_eq!(data, b"abc");
    assert_eq!(meta.received_ns, 137);
    let (data, meta) = rx.recv().unwrap();
    assert_eq!(data, b"abc");
    assert_eq!(meta.received_ns, 137);
    assert!(!rx.can_recv());
}

pub fn tcp() {
    let address = IpAddress::v6(0, 0, 0, 0, 0, 0, 0, 1);
    let (mut port, mut iface, mut sockets) = network(address, 128);
    let buffer = || tcp::SocketBuffer::new(vec![0; 1024]);
    let mut listener = tcp::Socket::new(buffer(), buffer());
    listener.listen((address, 4100)).unwrap();
    listener.enable_receive_timestamps(true);
    let server = sockets.add(listener);
    let mut client = tcp::Socket::new(buffer(), buffer());
    client
        .connect(iface.context(), (address, 4100), (address, 4101))
        .unwrap();
    let sender = sockets.add(client);
    for i in 0..8 {
        iface.poll(Instant::from_millis(i), &mut port, &mut sockets);
    }
    assert_eq!(
        sockets.get_mut::<tcp::Socket>(sender).send_slice(b"abc"),
        Ok(3)
    );
    for i in 8..16 {
        iface.poll(Instant::from_millis(i), &mut port, &mut sockets);
    }
    let rx = sockets.get_mut::<tcp::Socket>(server);
    assert_eq!(rx.receive_timestamp(3), Some(137));
    let mut data = [0; 3];
    assert_eq!(rx.recv_slice(&mut data), Ok(3));
    assert_eq!(&data, b"abc");
    assert_eq!(rx.receive_timestamp(1), None);
}
