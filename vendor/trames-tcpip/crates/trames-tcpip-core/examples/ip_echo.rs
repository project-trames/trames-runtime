//! Echo fixture for tests/linux-interop.py. The parent forwards complete
//! TUN packets on an inherited Unix datagram socket and controls packet loss.
#[cfg(not(unix))]
fn main() {}

#[cfg(unix)]
fn main() {
    use std::{
        io::{self, ErrorKind},
        net::{IpAddr, SocketAddr},
        os::{fd::AsFd, unix::net::UnixDatagram},
        time::{Duration, Instant as Clock},
    };
    use trames_tcpip_core::{
        device::{Device, PacketMeta},
        iface::{Config, Decision, Flow, Forwarder, Interface, IpCidr, SocketHandle, SocketSet},
        socket::{Socket, tcp, udp},
        storage::PacketQueue,
        time::Instant,
        wire::transport::{Tcp, Udp},
    };
    struct Link {
        pipe: UnixDatagram,
        pending: Option<Vec<u8>>,
    }
    impl Device for Link {
        fn mtu(&self) -> usize {
            1500
        }
        fn receive(&mut self) -> Option<(Vec<u8>, PacketMeta)> {
            Some((self.pending.take()?, PacketMeta::default()))
        }
        fn transmit(&mut self, p: Vec<u8>, _: PacketMeta) -> Result<(), Vec<u8>> {
            // The parent continuously drains the link throughout the test.
            assert_eq!(self.pipe.send(&p).unwrap(), p.len());
            Ok(())
        }
    }
    fn tcp_socket() -> tcp::Socket {
        let mut s = tcp::Socket::new(256 * 1024, 256 * 1024);
        s.set_nagle_enabled(false);
        s.set_timestamps(true);
        s.set_ecn(tcp::EcnMode::Active);
        s
    }
    struct Echo;
    impl Forwarder for Echo {
        fn tcp(&mut self, flow: Flow, _: Tcp<'_>) -> Decision<tcp::Socket> {
            if flow.destination.port() == 4200 {
                Decision::accept(tcp_socket())
            } else {
                Decision::Reject
            }
        }
        fn udp(&mut self, flow: Flow, _: Udp<'_>) -> Decision<udp::Socket> {
            let buffer = || PacketQueue::new(4, 262144);
            if matches!(flow.destination.port(), 4200 | 4202) {
                Decision::accept(udp::Socket::new(buffer(), buffer()))
            } else {
                Decision::Reject
            }
        }
        fn opened(&mut self, _: Flow, _: u8, _: SocketHandle) {}
    }

    let mut link = Link {
        pipe: UnixDatagram::from(io::stdin().as_fd().try_clone_to_owned().unwrap()),
        pending: None,
    };
    let mut iface = Interface::new(
        Config {
            random_seed: 731,
            ..Config::default()
        },
        Instant::ZERO,
    );
    let mut slots: [_; 32] =
        std::array::from_fn(|_| trames_tcpip_core::iface::SocketStorage::EMPTY);
    let mut sockets = SocketSet::new(&mut slots[..]);
    for (local, peer, prefix) in [
        ("192.0.2.2", "192.0.2.1", 24),
        ("2001:db8:1::2", "2001:db8:1::1", 64),
    ] {
        let addr: IpAddr = local.parse().unwrap();
        iface.update_ip_addrs(|ips| ips.push(IpCidr::new(addr, prefix)));
        let mut active = tcp_socket();
        let dest = SocketAddr::new(peer.parse().unwrap(), 4100);
        active.connect(iface.context(), dest, (addr, 4000)).unwrap();
        sockets.add(active);
    }
    let mut scratch = vec![0; 65536];
    let start = Clock::now();
    let clock = || Instant::from_millis(start.elapsed().as_millis() as u64);
    loop {
        iface.poll_with_forwarder(clock(), &mut link, &mut sockets, &mut Echo);
        iface.drain_tcp_ready().for_each(drop);
        let mut closed = Vec::new();
        for (h, s) in sockets.iter_mut() {
            match s {
                Socket::Tcp(s) => {
                    while s.can_send() && s.can_recv() {
                        let n = s.peek_slice(&mut scratch).unwrap();
                        let sent = s.send_slice(&scratch[..n]).unwrap();
                        s.discard_received(sent).unwrap();
                    }
                    if s.state() == tcp::State::CloseWait && !s.can_recv() {
                        s.close();
                    }
                    if s.state() == tcp::State::Closed {
                        closed.push(h);
                    }
                }
                Socket::Udp(s) => {
                    while let Ok((p, m)) = s.recv() {
                        if m.local_port == 4202 {
                            s.send_segmented_at(&p, m.endpoint, 1200, clock(), link.mtu())
                                .unwrap();
                        } else {
                            s.send_slice(&p, m.endpoint).unwrap();
                        }
                    }
                }
                _ => unreachable!(),
            }
        }
        for h in closed {
            sockets.remove(h);
        }
        let now = clock();
        let wait = iface.poll_at(now, &mut sockets).map(|t| t - now);
        if wait == Some(Duration::ZERO) {
            continue;
        }
        link.pipe.set_read_timeout(wait).unwrap();
        let mut p = vec![0; 1500];
        match link.pipe.recv(&mut p) {
            Ok(0) => return,
            Ok(n) => {
                p.truncate(n);
                link.pending = Some(p);
            }
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) => {}
            Err(e) => panic!("{e}"),
        }
    }
}
