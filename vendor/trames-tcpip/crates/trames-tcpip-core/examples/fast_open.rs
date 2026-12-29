//! TCP Fast Open interoperability fixture for tests/linux-fast-open.py.
//! The parent attaches the inherited datagram socket to a private TUN.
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
        iface::{Config, Interface, IpCidr, SocketSet},
        socket::tcp::{FastOpenListener, Socket, State},
        time::Instant,
    };
    const REQUEST: &[u8] = b"read-only echo";
    struct Link {
        pipe: UnixDatagram,
        packet: Option<Vec<u8>>,
    }
    impl Device for Link {
        fn mtu(&self) -> usize {
            1500
        }
        fn receive(&mut self) -> Option<(Vec<u8>, PacketMeta)> {
            Some((self.packet.take()?, PacketMeta::default()))
        }
        fn transmit(&mut self, p: Vec<u8>, _: PacketMeta) -> Result<(), Vec<u8>> {
            assert_eq!(self.pipe.send(&p).unwrap(), p.len());
            Ok(())
        }
    }
    let mut link = Link {
        pipe: UnixDatagram::from(io::stdin().as_fd().try_clone_to_owned().unwrap()),
        packet: None,
    };
    let mut args = std::env::args().skip(1);
    let client = args.next().unwrap() == "client";
    let local: IpAddr = args.next().unwrap().parse().unwrap();
    let peer: IpAddr = args.next().unwrap().parse().unwrap();
    let target = SocketAddr::new(peer, 4100);
    let mut iface = Interface::new(Config::default(), Instant::ZERO);
    iface
        .update_ip_addrs(|ips| ips.push(IpCidr::new(local, if local.is_ipv4() { 24 } else { 64 })));
    // A fixed test key is only suitable for this isolated fixture.
    let listener = FastOpenListener::new([42; 16], 2).with_responder(|_, _, input, output| {
        if input != REQUEST {
            return None;
        }
        output.get_mut(..input.len())?.copy_from_slice(input);
        Some(input.len())
    });
    let origin = Clock::now();
    let clock = || Instant::from_duration(origin.elapsed());
    let mut sockets = SocketSet::new(Vec::new());
    for i in 0..2 {
        let mut s = Socket::new(65536, 65536);
        s.set_timestamps(true);
        if client {
            assert_eq!(
                s.connect_fast_open(iface.context(), target, (local, 4300 + i), REQUEST)
                    .unwrap(),
                REQUEST.len()
            );
        } else {
            s.set_fast_open_listener(Some(listener.clone())).unwrap();
            s.listen(SocketAddr::new(local, 4200)).unwrap();
        }
        let handle = sockets.add(s);
        let mut echoed = false;
        loop {
            iface.poll(clock(), &mut link, &mut sockets);
            let s = sockets.get_mut::<Socket>(handle);
            assert_ne!(s.state(), State::Closed);
            if matches!(s.state(), State::Established | State::CloseWait) {
                let info = s.fast_open_info();
                let early = if client {
                    info.acknowledged
                } else {
                    info.received
                };
                assert_eq!(early, if i == 1 { REQUEST.len() } else { 0 });
                if s.recv_queue() >= REQUEST.len() {
                    assert_eq!(s.peek(65536).unwrap(), REQUEST);
                    s.discard_received(REQUEST.len()).unwrap();
                    assert!(!echoed);
                    if !client {
                        assert_eq!(early, 0);
                        assert_eq!(s.send_slice(REQUEST).unwrap(), REQUEST.len());
                    }
                    echoed = true;
                }
                if (echoed || (!client && early > 0)) && s.send_queue() == 0 {
                    s.close();
                    iface.poll(clock(), &mut link, &mut sockets);
                    break;
                }
            }
            let now = clock();
            let wait = iface.poll_at(now, &mut sockets).map(|at| at - now);
            if wait == Some(Duration::ZERO) {
                continue;
            }
            link.pipe.set_read_timeout(wait).unwrap();
            let mut buf = vec![0; 1500];
            match link.pipe.recv(&mut buf) {
                Ok(0) => panic!("unexpected end of input"),
                Ok(n) => {
                    buf.truncate(n);
                    link.packet = Some(buf);
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::TimedOut | ErrorKind::WouldBlock | ErrorKind::Interrupted
                    ) => {}
                Err(e) => panic!("{e}"),
            }
        }
        sockets.remove(handle);
        assert_eq!(listener.pending(), 0);
    }
}
