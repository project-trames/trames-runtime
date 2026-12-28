//! Echo fixture for tests/linux-interop.py. The parent forwards complete
//! TUN packets or TAP frames on an inherited Unix datagram socket and controls packet loss.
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
        #[cfg(feature = "ethernet")]
        port: Option<trames_tcpip_core::ethernet::Port>,
        #[cfg(feature = "autoconf")]
        client: Option<trames_tcpip_core::ethernet::autoconf::Client>,
    }
    impl Device for Link {
        fn mtu(&self) -> usize {
            1500
        }
        #[cfg(feature = "autoconf")]
        fn ipv6_mtu(&self) -> usize {
            self.client.as_ref().map_or(self.mtu(), Device::ipv6_mtu)
        }
        fn receive(&mut self) -> Option<(Vec<u8>, PacketMeta)> {
            #[cfg(feature = "ethernet")]
            if let Some(port) = &mut self.port {
                return port.receive();
            }
            #[cfg(feature = "autoconf")]
            if let Some(client) = &mut self.client {
                return client.receive();
            }
            Some((self.pending.take()?, PacketMeta::default()))
        }
        fn transmit(&mut self, p: Vec<u8>, _meta: PacketMeta) -> Result<(), Vec<u8>> {
            #[cfg(feature = "ethernet")]
            if let Some(port) = &mut self.port {
                return port.transmit(p, _meta);
            }
            #[cfg(feature = "autoconf")]
            if let Some(client) = &mut self.client {
                return client.transmit(p, _meta);
            }
            // The parent continuously drains the link throughout the test.
            assert_eq!(self.pipe.send(&p).unwrap(), p.len());
            Ok(())
        }
    }
    fn tcp_socket() -> tcp::Socket {
        let mut s = tcp::Socket::new(256 * 1024, 256 * 1024);
        if std::env::var_os("TRAMES_TCP_BBR").is_some() {
            s.set_congestion_control(tcp::CongestionControl::Bbr);
        }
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
        #[cfg(feature = "ethernet")]
        port: None,
        #[cfg(feature = "autoconf")]
        client: None,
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
    let v6_only = std::env::var_os("TRAMES_IPV6_ONLY").is_some();
    let dhcpv6 = std::env::var("TRAMES_DHCPV6").unwrap_or_default();
    let managed = dhcpv6 == "stateful";
    let local_v6 = if managed {
        "2001:db8:1::a"
    } else {
        "2001:db8:1::2"
    };
    let pairs = [
        ("192.0.2.2", "192.0.2.1", 24),
        (local_v6, "2001:db8:1::1", 64),
    ];
    let peers = &pairs[usize::from(v6_only)..];
    let automatic = std::env::var_os("TRAMES_AUTOCONF").is_some();
    assert!(!automatic || cfg!(feature = "autoconf"));
    if !automatic {
        for &(local, _, prefix) in peers {
            iface.update_ip_addrs(|ips| ips.push(IpCidr::new(local.parse().unwrap(), prefix)));
        }
    }
    #[cfg(feature = "ethernet")]
    if std::env::var_os("TRAMES_TAP").is_some() {
        use trames_tcpip_core::ethernet::{Config as LinkConfig, Port};
        let mut port = Port::new([2, 0, 0, 0, 0, 2], 1500, 256).unwrap();
        let config = LinkConfig {
            addresses: iface.ip_addrs().to_vec(),
            ..LinkConfig::default()
        };
        port.configure(&mut iface, config).unwrap();
        link.port = Some(port);
    }
    #[cfg(feature = "autoconf")]
    if automatic {
        use trames_tcpip_core::ethernet::autoconf::{
            Client, Dhcpv6Config, Dhcpv6Mode, Ipv6Options, Settings,
        };
        let port = link.port.take().expect("autoconf requires TAP");
        assert!(iface.ip_addrs().is_empty());
        link.client = Some(
            Client::with_ipv6(
                port,
                Settings {
                    dhcp_v4: !v6_only,
                    interface_id: Some(2u64.to_be_bytes()),
                    seed: 731,
                },
                Ipv6Options {
                    dhcp: (!dhcpv6.is_empty()).then(|| Dhcpv6Config {
                        mode: Dhcpv6Mode::Auto,
                        // Test DUID-LL for this isolated TAP only.
                        duid: vec![0, 3, 0, 1, 2, 0, 0, 0, 0, 2],
                        iaid: 1,
                        transaction_id: || {
                            use std::io::Read;
                            let mut bytes = [0; 3];
                            std::fs::File::open("/dev/urandom")
                                .unwrap()
                                .read_exact(&mut bytes)
                                .unwrap();
                            bytes
                        },
                    }),
                    temporary: None,
                },
            )
            .unwrap(),
        );
    }
    let mut opened = false;
    let mut scratch = vec![0; 65536];
    let start = Clock::now();
    let clock = || Instant::from_duration(start.elapsed());
    loop {
        #[cfg(feature = "ethernet")]
        if let Some(port) = &mut link.port {
            port.advance(clock());
            if let Some(frame) = link.pending.take() {
                port.ingest(&frame, PacketMeta::default()).unwrap();
            }
        }
        #[cfg(feature = "autoconf")]
        if let Some(client) = &mut link.client {
            client.advance(clock(), &mut iface);
            if let Some(frame) = link.pending.take() {
                client.ingest(&frame, PacketMeta::default()).unwrap();
                client.advance(clock(), &mut iface);
            }
        }
        #[cfg(feature = "autoconf")]
        let ready = link.client.as_ref().is_none_or(|client| {
            use trames_tcpip_core::ethernet::autoconf::Dhcpv6State;
            match dhcpv6.as_str() {
                "stateless" => client.dhcpv6_state() == Some(Dhcpv6State::Configured),
                "stateful" => {
                    client
                        .dhcpv6_leases()
                        .any(|l| l.address == local_v6.parse::<std::net::Ipv6Addr>().unwrap())
                        && iface
                            .ip_addrs()
                            .iter()
                            .any(|c| c.address() == "2001:db8:1::2".parse::<IpAddr>().unwrap())
                }
                _ => true,
            }
        });
        #[cfg(not(feature = "autoconf"))]
        let ready = true;
        if !opened
            && ready
            && peers.iter().all(|(local, _, _)| {
                iface
                    .ip_addrs()
                    .iter()
                    .any(|ip| ip.address() == local.parse::<IpAddr>().unwrap())
            })
        {
            #[cfg(feature = "autoconf")]
            if let Some(client) = &link.client {
                assert_eq!(client.conflicts(), 0);
                assert!(client.port().config().gateway_v6.is_some());
                if v6_only {
                    assert!(
                        client.lease().is_none()
                            && iface.ip_addrs().iter().all(|a| a.address().is_ipv6())
                    );
                } else {
                    assert_eq!(client.lease().unwrap().prefix, 24);
                    assert!(client.port().config().gateway_v4.is_some());
                    assert!(client.dns_servers().contains(&"192.0.2.1".parse().unwrap()));
                }
                if !dhcpv6.is_empty() {
                    assert!(
                        client
                            .dns_servers()
                            .contains(&"2001:db8:1::53".parse().unwrap())
                    );
                    assert!(client.search_domains().iter().any(|d| d == "dev.example"));
                    assert_eq!(client.dhcpv6_leases().count(), usize::from(managed));
                }
                eprintln!(
                    "SLAAC, routes and DNS ready, DHCPv6 {:?}, IPv6-only {v6_only} at {:?}: {:?}",
                    client.dhcpv6_state(),
                    clock(),
                    iface.ip_addrs()
                );
            }
            for &(local, peer, _) in peers {
                let mut active = tcp_socket();
                let dest = SocketAddr::new(peer.parse().unwrap(), 4100);
                active
                    .connect(
                        iface.context(),
                        dest,
                        (local.parse::<IpAddr>().unwrap(), 4000),
                    )
                    .unwrap();
                sockets.add(active);
            }
            opened = true;
        }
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
        #[cfg(feature = "ethernet")]
        let wait = if let Some(port) = &mut link.port {
            while let Some(frame) = port.front() {
                assert_eq!(link.pipe.send(frame).unwrap(), frame.len());
                port.complete();
            }
            wait.into_iter()
                .chain(port.poll_at().map(|t| t - now))
                .min()
        } else {
            wait
        };
        #[cfg(feature = "autoconf")]
        let wait = if let Some(client) = &mut link.client {
            while let Some(frame) = client.front() {
                assert_eq!(link.pipe.send(frame).unwrap(), frame.len());
                client.complete();
            }
            wait.into_iter()
                .chain(client.poll_at().map(|t| t - now))
                .min()
        } else {
            wait
        };
        if wait == Some(Duration::ZERO) {
            continue;
        }
        link.pipe.set_read_timeout(wait).unwrap();
        let mut p = vec![0; 1514];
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
