//! A complete caller-driven resolver, TCP race and DNS-SD endpoint.
//! tests/linux-dns.py connects the Ethernet port to an isolated Linux TAP.
#[cfg(not(all(unix, feature = "mdns", feature = "ethernet")))]
fn main() {
    eprintln!("enable ethernet,mdns on Unix")
}

#[cfg(all(unix, feature = "mdns", feature = "ethernet"))]
fn main() {
    use std::{
        io::{self, ErrorKind},
        net::IpAddr,
        os::{fd::AsFd, unix::net::UnixDatagram},
        time::{Duration, Instant as Clock},
    };
    use trames_tcpip_core::{
        dns::{self, Connect, Data, Name, Resolver, Sockets, rr},
        ethernet::{Config, Port},
        iface::{Interface, IpCidr, SocketSet},
        mdns::{Endpoint, Publication, Service, Status},
        socket::{tcp, udp},
        time::Instant,
    };
    fn name(v: &str) -> Name {
        v.parse().unwrap()
    }
    fn ip(v: &str) -> IpAddr {
        v.parse().unwrap()
    }
    let pipe = UnixDatagram::from(io::stdin().as_fd().try_clone_to_owned().unwrap());
    let start = Instant::ZERO;
    let mut iface = Interface::new(Default::default(), start);
    let mut port = Port::new([2, 0, 0, 0, 0, 2], 1500, 64).unwrap();
    port.configure(
        &mut iface,
        Config {
            addresses: vec![
                IpCidr::new(ip("192.0.2.2"), 24),
                IpCidr::new(ip("fe80::2"), 64),
                IpCidr::new(ip("fd00::2"), 64),
            ],
            ..Default::default()
        },
    )
    .unwrap();
    let mut set = SocketSet::new(vec![]);
    // This fixture has a deterministic transaction sequence. Real callers
    // should supply fresh randomness for IDs and port selection.
    let mut seq = 7u16;
    let mut random = || {
        seq = seq.wrapping_add(1);
        seq
    };
    let mut resolver = Resolver::new(dns::Config {
        servers: vec![
            "[fd00::1]:1053".parse().unwrap(),
            "192.0.2.1:1053".parse().unwrap(),
        ],
        timeout: Duration::from_secs(1),
        ..Default::default()
    })
    .unwrap();
    let mut client = Sockets::open(&mut set, random()).unwrap();
    let mut keys = vec![];
    for (n, k) in [
        ("alias.example", rr::A),
        ("failover.example", rr::AAAA),
        ("large.example", rr::TXT),
        ("absent.example", rr::A),
        ("2.2.0.192.in-addr.arpa", rr::PTR),
    ] {
        keys.push((n, resolver.lookup(start, name(n), k).unwrap()));
    }
    let mut races = Vec::new();
    for (n, family) in [("v6.example", 6u8), ("v4.example", 4)] {
        let race =
            Connect::start(&mut resolver, start, name(n), 18080, Default::default()).unwrap();
        races.push((race, family, None, false));
    }
    let mut mdns = Endpoint::new(Default::default(), 0x4dd5).unwrap();
    let md = set.add(mdns.socket());
    let mut http = Service::new("Rust.Dev", name("_http._tcp.local"), 8080).unwrap();
    http.txt.push(b"path=/hello".to_vec());
    mdns.publish(
        start,
        Publication {
            host: name("rust.local"),
            addresses: vec![ip("192.0.2.2"), ip("fd00::2")],
            services: vec![http],
        },
    )
    .unwrap();
    let browse = mdns.browse(start, name("_demo._udp.local")).unwrap();
    let clock = Clock::now();
    let mut frame = [0; 2048];
    let mut ready = false;
    let mut withdrawing = false;
    loop {
        let now = Instant::from_duration(clock.elapsed());
        assert!(now < Instant::from_millis(15000), "fixture timeout");
        port.advance(now);
        iface.poll(now, &mut port, &mut set);
        client
            .drive(now, &mut resolver, &mut iface, &mut set, &mut random)
            .unwrap();
        keys.retain(|&(n, key)| {
            let Some(answer) = resolver.take(key) else {
                return true;
            };
            match n {
                "alias.example" => {
                    let a = answer.unwrap();
                    assert_eq!(a.canonical, name("edge.example"));
                    assert_eq!(a.addresses().next(), Some(ip("192.0.2.1")));
                    let key = resolver.lookup(now, name(n), rr::A).unwrap();
                    assert!(resolver.take(key).unwrap().is_ok());
                }
                "failover.example" => {
                    assert_eq!(answer.unwrap().addresses().next(), Some(ip("fd00::1")))
                }
                "large.example" => assert_eq!(
                    answer.unwrap().records[0].data,
                    Data::Txt(vec![vec![42; 250]; 80])
                ),
                "absent.example" => {
                    assert_eq!(answer, Err(dns::Error::NameError));
                    let key = resolver.lookup(now, name(n), rr::AAAA).unwrap();
                    assert_eq!(resolver.take(key), Some(Err(dns::Error::NameError)));
                }
                _ => assert_eq!(
                    answer.unwrap().records[0].data,
                    Data::Ptr(name("rust.example"))
                ),
            }
            false
        });
        for (race, family, winner, done) in &mut races {
            if let Some(result) = race.poll(now, &mut resolver, &mut iface, &mut set, random()) {
                let h = result.unwrap();
                let tcp = set.get_mut::<tcp::Socket>(h);
                assert_eq!(tcp.remote_endpoint().unwrap().is_ipv4(), *family == 4);
                assert_eq!(tcp.send_slice(&[*family]).unwrap(), 1);
                *winner = Some(h)
            }
            if let Some(h) = *winner {
                let tcp = set.get_mut::<tcp::Socket>(h);
                if tcp.can_recv() {
                    let mut buf = [0];
                    assert_eq!(tcp.recv_slice(&mut buf).unwrap(), 1);
                    assert_eq!(buf, [*family + 1]);
                    tcp.close_final();
                    *done = true
                }
            }
        }
        mdns.drive(now, set.get_mut::<udp::Socket>(md));
        if !ready
            && keys.is_empty()
            && races.iter().all(|r| r.3)
            && let Some(item) = mdns.services(now, &browse.name).first()
            && item.addresses.len() == 2
            && item.service.attribute("key") == Some(Some(&[0, 255][..]))
        {
            assert_eq!(item.host, name("linux.local"));
            assert_eq!(
                item.service.instance,
                browse.name.prepend(b"Demo.Peer").unwrap()
            );
            assert_eq!(item.service.port, 9050);
            assert!(
                item.addresses.contains(&ip("192.0.2.1"))
                    && item.addresses.contains(&ip("fd00::1"))
            );
            pipe.send(b"Y").unwrap();
            ready = true;
        }
        while let Some(p) = port.complete() {
            assert_eq!(pipe.send(&p).unwrap(), p.len())
        }
        let next = iface
            .poll_at(now, &mut set)
            .into_iter()
            .chain(port.poll_at())
            .chain(client.poll_at(now, &resolver))
            .chain(mdns.poll_at())
            .chain(
                races
                    .iter()
                    .filter_map(|(race, ..)| race.poll_at(now, &resolver)),
            )
            .chain([Instant::from_millis(15000)])
            .min()
            .unwrap();
        if next <= now {
            continue;
        }
        pipe.set_read_timeout(Some((next - now).max(Duration::from_millis(1))))
            .unwrap();
        let n = match pipe.recv(&mut frame) {
            Ok(n) => n,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => continue,
            Err(e) => panic!("{e}"),
        };
        match &frame[..n] {
            b"W" => {
                assert!(ready);
                mdns.withdraw(Instant::from_duration(clock.elapsed()));
                withdrawing = true;
            }
            b"Q" => {
                assert!(withdrawing);
                assert_eq!(mdns.status(), &Status::Idle);
                assert!(
                    mdns.services(Instant::from_duration(clock.elapsed()), &browse.name)
                        .is_empty()
                );
                client.close(&mut set);
                break;
            }
            bytes => {
                let _ = port.ingest(bytes, Default::default());
            }
        }
    }
}
