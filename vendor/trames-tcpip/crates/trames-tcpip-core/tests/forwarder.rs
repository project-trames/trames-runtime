// Flow admission on a memory-backed IP link. No platform TUN setup needed.
use std::{collections::VecDeque, net::SocketAddr, time::Duration};
use trames_tcpip_core::{
    device::{Device, PacketMeta},
    iface::{
        Config, Decision, Flow, Forwarder, Interface, IpCidr, SocketHandle, SocketSet,
        SocketStorage,
    },
    socket::{tcp, udp},
    storage::PacketQueue,
    time::Instant,
    wire::{
        ip::{self, IpPacket},
        transport::{RST, Tcp, Udp},
    },
};
const NOW: Instant = Instant::ZERO;
#[derive(Default)]
struct Link {
    rx: VecDeque<Vec<u8>>,
    tx: VecDeque<Vec<u8>>,
}
impl Device for Link {
    fn mtu(&self) -> usize {
        1500
    }
    fn receive(&mut self) -> Option<(Vec<u8>, PacketMeta)> {
        Some((
            self.rx.pop_front()?,
            PacketMeta {
                ingress_index: 12,
                mark: 35,
                ..Default::default()
            },
        ))
    }
    fn transmit(&mut self, bytes: Vec<u8>, _: PacketMeta) -> Result<(), Vec<u8>> {
        self.tx.push_back(bytes);
        Ok(())
    }
}
#[derive(Default)]
struct App {
    flows: Vec<(Flow, u8, SocketHandle)>,
    requests: usize,
}
fn datagram() -> udp::Socket {
    udp::Socket::new(PacketQueue::new(2, 128), PacketQueue::new(2, 128))
}
impl Forwarder for App {
    fn tcp(&mut self, flow: Flow, _: Tcp<'_>) -> Decision<tcp::Socket> {
        self.requests += 1;
        match flow.destination.port() {
            80 => {
                let mut s = tcp::Socket::new(8192, 8192);
                s.set_handshake_timeout(Duration::from_millis(100));
                Decision::accept(s)
            }
            81 => Decision::Reject,
            _ => Decision::Drop,
        }
    }
    fn udp(&mut self, _: Flow, packet: Udp<'_>) -> Decision<udp::Socket> {
        self.requests += 1;
        assert_eq!(packet.payload, b"query");
        Decision::accept(datagram())
    }
    fn opened(&mut self, flow: Flow, protocol: u8, h: SocketHandle) {
        assert_eq!(flow.meta.ingress_index, 12);
        assert_eq!(flow.meta.mark, 35);
        self.flows.push((flow, protocol, h));
    }
}
fn iface() -> Interface {
    Interface::new(Config::default(), NOW)
}
fn syn(port: u16) -> (Interface, SocketSet<'static>, SocketHandle, Link) {
    let mut client = iface();
    let src: SocketAddr = "10.1.0.1:55555".parse().unwrap();
    let remote = SocketAddr::new("192.0.2.1".parse().unwrap(), port);
    client.update_ip_addrs(|ips| ips.push(IpCidr::new(src.ip(), 24)));
    let mut sockets = SocketSet::new(vec![]);
    let mut t = tcp::Socket::new(8192, 8192);
    t.connect(client.context(), remote, src).unwrap();
    let h = sockets.add(t);
    let mut link = Link::default();
    client.poll(NOW, &mut link, &mut sockets);
    link.rx.append(&mut link.tx);
    (client, sockets, h, link)
}
#[test]
fn opt_in_tcp_once_per_tuple_with_handshake_and_data() {
    let (mut client, mut c, key, mut link) = syn(80);
    let mut server = iface();
    let mut sockets = SocketSet::new(vec![]);
    let mut app = App::default();
    let first = link.rx[0].clone();
    server.poll_with_forwarder(NOW, &mut link, &mut sockets, &mut app);
    assert_eq!(app.requests, 0);
    server.set_any_ip(true);
    link.rx.push_back(first.clone());
    server.poll_with_forwarder(NOW, &mut link, &mut sockets, &mut app);
    let (flow, proto, h) = app.flows[0];
    assert_eq!(proto, ip::TCP);
    assert_eq!(flow.source, "10.1.0.1:55555".parse().unwrap());
    assert_eq!(flow.destination, "192.0.2.1:80".parse().unwrap());
    assert_eq!(
        sockets.get::<tcp::Socket>(h).state(),
        tcp::State::SynReceived
    );
    // Lose SYN-ACK, then receive a retransmission of the original SYN.
    link.tx.clear();
    link.rx.push_back(first);
    server.poll_with_forwarder(NOW, &mut link, &mut sockets, &mut app);
    assert_eq!(app.requests, 1);
    assert_eq!(sockets.len(), 1);
    link.rx.append(&mut link.tx);
    client.poll(NOW, &mut link, &mut c);
    c.get_mut::<tcp::Socket>(key).send_slice(b"hi").unwrap();
    client.poll(NOW, &mut link, &mut c);
    link.rx.append(&mut link.tx);
    server.poll_with_forwarder(NOW, &mut link, &mut sockets, &mut app);
    assert_eq!(
        sockets.get::<tcp::Socket>(h).state(),
        tcp::State::Established
    );
    assert!(server.drain_tcp_ready().any(|ready| ready == h));
    assert_eq!(sockets.get_mut::<tcp::Socket>(h).peek(2).unwrap(), b"hi");
    assert_eq!(app.flows.len(), 1);
}
#[test]
fn port_zero_refuses_an_active_open_without_admission() {
    let (mut client, mut c, key, mut link) = syn(0);
    let mut server = iface();
    server.set_any_ip(true);
    let mut app = App::default();
    let mut sockets = SocketSet::new(vec![]);
    server.poll_with_forwarder(NOW, &mut link, &mut sockets, &mut app);
    assert_eq!(app.requests, 0);
    assert!(sockets.is_empty());
    assert_eq!(link.tx.len(), 1);
    link.rx.append(&mut link.tx);
    client.poll(NOW, &mut link, &mut c);
    assert_eq!(
        c.get::<tcp::Socket>(key).failure(),
        Some(tcp::Failure::Refused)
    );
    assert!(link.tx.is_empty());
    assert_eq!(client.poll_at(NOW, &mut c), None);
}

#[test]
fn tcp_timeout_drop_reject_and_listener_priority() {
    let mut server = iface();
    server.set_any_ip(true);
    let mut app = App::default();
    let mut slots = [SocketStorage::EMPTY];
    let mut sockets = SocketSet::new(&mut slots[..]);
    let (_, _, _, mut link) = syn(81);
    server.poll_with_forwarder(NOW, &mut link, &mut sockets, &mut app);
    let packet = IpPacket::parse(&link.tx[0]).unwrap();
    assert!(Tcp::parse(packet.payload).unwrap().has(RST));
    let (_, _, _, mut link) = syn(82);
    server.poll_with_forwarder(NOW, &mut link, &mut sockets, &mut app);
    assert!(link.tx.is_empty());
    assert!(sockets.is_empty());
    let (_, _, _, mut link) = syn(80);
    server.poll_with_forwarder(NOW, &mut link, &mut sockets, &mut app);
    let h = app.flows[0].2;
    let (_, _, _, mut link) = syn(81);
    server.poll_with_forwarder(NOW, &mut link, &mut sockets, &mut app);
    assert_eq!(app.requests, 3);
    assert!(link.tx.is_empty());
    let later = Instant::from_millis(100);
    server.poll_with_forwarder(later, &mut link, &mut sockets, &mut app);
    assert_eq!(
        sockets.get::<tcp::Socket>(h).failure(),
        Some(tcp::Failure::TimedOut)
    );
    assert_eq!(sockets.get::<tcp::Socket>(h).state(), tcp::State::Closed);
    sockets.remove(h);
    let mut listener = tcp::Socket::new(1024, 1024);
    listener.listen(80).unwrap();
    let bound = sockets.add(listener);
    let (_, _, _, mut link) = syn(80);
    server.poll_with_forwarder(later, &mut link, &mut sockets, &mut app);
    assert_eq!(
        sockets.get::<tcp::Socket>(bound).state(),
        tcp::State::SynReceived
    );
    assert_eq!(app.requests, 3);
}
#[test]
fn udp_preserves_original_destination_and_replies_to_each_peer() {
    let mut client = iface();
    let mut server = iface();
    server.set_any_ip(true);
    let mut c = SocketSet::new(vec![]);
    let mut s = SocketSet::new(vec![]);
    let mut app = App::default();
    let mut link = Link::default();
    let local: SocketAddr = "[fd00::1]:5000".parse().unwrap();
    let dest: SocketAddr = "[2001:db8::1]:53".parse().unwrap();
    client.update_ip_addrs(|ips| ips.push(IpCidr::new(local.ip(), 64)));
    let mut senders = Vec::new();
    for port in [5000, 5001] {
        let mut d = datagram();
        d.bind(SocketAddr::new(local.ip(), port)).unwrap();
        d.send_slice(b"query", dest).unwrap();
        d.send_slice(b"second", dest).unwrap();
        senders.push(c.add(d));
    }
    client.poll(NOW, &mut link, &mut c);
    link.rx.append(&mut link.tx);
    server.poll_with_forwarder(NOW, &mut link, &mut s, &mut app);
    assert_eq!(app.requests, 2);
    for (flow, protocol, h) in app.flows {
        assert_eq!(protocol, ip::UDP);
        assert_eq!(flow.destination, dest);
        let d = s.get_mut::<udp::Socket>(h);
        assert_eq!(d.recv().unwrap().0, b"query");
        assert_eq!(d.recv().unwrap().0, b"second");
        d.send_slice(&flow.source.port().to_be_bytes(), flow.source)
            .unwrap();
    }
    server.poll(NOW, &mut link, &mut s);
    link.rx.append(&mut link.tx);
    client.poll(NOW, &mut link, &mut c);
    for h in senders {
        let d = c.get_mut::<udp::Socket>(h);
        let (bytes, m) = d.recv().unwrap();
        assert_eq!(bytes, d.endpoint().port.to_be_bytes());
        assert_eq!(m.endpoint, dest);
    }
    assert_eq!(server.transport_counters().udp_no_ports, 0);
}

#[test]
fn dynamic_limit_stops_admission_before_the_forwarder_and_reopens_after_removal() {
    let (_, _, _, mut link) = syn(80);
    let first = link.rx[0].clone();
    let mut server = iface();
    server.set_any_ip(true);
    let mut sockets = SocketSet::new(Vec::with_capacity(16));
    let mut app = App::default();
    assert_eq!(sockets.socket_limit(), None);
    sockets.set_socket_limit(Some(1));
    let h = sockets.try_add(datagram()).unwrap();
    let usage = sockets.resources();
    assert_eq!((usage.resident, usage.tcp_sockets), (1, 0));
    assert!(!sockets.has_room());
    assert!(sockets.capacity() >= 16);
    server.poll_with_forwarder(NOW, &mut link, &mut sockets, &mut app);
    assert_eq!(app.requests, 0);
    sockets.remove(h);
    assert!(sockets.has_room());
    link.rx.push_back(first);
    server.poll_with_forwarder(NOW, &mut link, &mut sockets, &mut app);
    assert_eq!(app.requests, 1);
    assert_eq!(sockets.resources().tcp_sockets, 1);
    sockets.set_socket_limit(None);
    assert!(sockets.has_room());
}

#[test]
fn borrowed_table_enforces_both_limits_and_keeps_the_rejected_socket() {
    let mut slots = [SocketStorage::EMPTY];
    let mut sockets = SocketSet::new(&mut slots[..]);
    sockets.set_socket_limit(Some(0));
    let mut udp = datagram();
    udp.bind(1000).unwrap();
    let udp = sockets.try_add(udp).unwrap_err();
    assert_eq!(udp.endpoint().port, 1000);
    sockets.set_socket_limit(Some(100));
    sockets.add(udp);
    assert!(!sockets.has_room());
    sockets.set_socket_limit(None);
    assert!(!sockets.has_room());
}
