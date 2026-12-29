//! Dual-stack UDP listeners for tests/linux-multicast.py. Only TAP frames
//! cross the Unix datagram pair, apart from one-byte fixture commands.
#[cfg(not(all(unix, feature = "multicast", feature = "ethernet")))]
fn main() {
    eprintln!("enable ethernet,multicast on Unix");
}

#[cfg(all(unix, feature = "multicast", feature = "ethernet"))]
fn main() {
    use std::{
        io::{self, ErrorKind},
        net::{IpAddr, SocketAddr},
        os::{fd::AsFd, unix::net::UnixDatagram},
        time::{Duration, Instant as Clock},
    };
    use trames_tcpip_core::{
        ethernet::{Config, Port},
        iface::{Interface, IpCidr, SocketSet},
        multicast::Filter,
        socket::udp,
        storage::PacketQueue,
        time::Instant,
        wire::{
            ip::IpPacket,
            link::Ethernet,
            multicast::{self, Message},
        },
    };

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }
    let pipe = UnixDatagram::from(io::stdin().as_fd().try_clone_to_owned().unwrap());
    let mut iface = Interface::new(Default::default(), Instant::ZERO);
    let mut port = Port::new([2, 0, 0, 0, 0, 2], 1500, 64).unwrap();
    port.configure(
        &mut iface,
        Config {
            addresses: vec![
                IpCidr::new(ip("192.0.2.2"), 24),
                IpCidr::new(ip("fe80::2"), 64),
            ],
            ..Config::default()
        },
    )
    .unwrap();
    iface.enable_multicast(5);
    let mut set = SocketSet::new(vec![]);
    let mut listeners = vec![];
    for (addr, number) in [
        ("224.0.0.251", 5353),
        ("ff02::fb", 5353),
        ("239.255.255.250", 1900),
        ("ff02::c", 1900),
        ("232.1.2.3", 5001),
        ("ff32::123", 5001),
    ] {
        let group = ip(addr);
        let source = ip(if group.is_ipv4() {
            "192.0.2.1"
        } else {
            "fe80::1"
        });
        for (id, f) in [(0, Filter::any()), (1, Filter::include([source]))] {
            if id == 0 && trames_tcpip_core::multicast::source_specific(group) {
                continue;
            }
            let mut s = udp::Socket::new(PacketQueue::new(8, 65536), PacketQueue::new(8, 65536));
            s.bind(SocketAddr::new(group, number)).unwrap();
            s.set_multicast_filter(group, f.clone()).unwrap();
            s.set_multicast_all(false);
            s.set_multicast_hops(9);
            s.set_multicast_loop(false);
            listeners.push((set.add(s), group, number, id, f));
        }
    }
    let clock = Clock::now();
    let mut frame = [0; 2048];
    let mut linux_reports = [false; 2];
    loop {
        let now = Instant::from_duration(clock.elapsed());
        port.advance(now);
        iface.poll(now, &mut port, &mut set);
        for &(key, group, number, id, _) in &listeners {
            let s = set.get_mut::<udp::Socket>(key);
            while let Ok((data, meta)) = s.recv_shared() {
                assert_eq!(meta.local_address, Some(group));
                assert_eq!(meta.meta.ingress_index, 5);
                assert_eq!(meta.meta.hop_limit, Some(7));
                let mut echo = vec![id];
                echo.extend_from_slice(&data);
                s.send_slice(&echo, (group, number)).unwrap();
            }
        }
        while let Some(p) = port.complete() {
            assert_eq!(pipe.send(&p).unwrap(), p.len());
        }
        let next = iface
            .poll_at(now, &mut set)
            .into_iter()
            .chain(port.poll_at())
            .min();
        if next.is_some_and(|t| t <= now) {
            continue;
        }
        pipe.set_read_timeout(next.map(|t| (t - now).max(Duration::from_millis(1))))
            .unwrap();
        let n = match pipe.recv(&mut frame) {
            Ok(n) => n,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => continue,
            Err(e) => panic!("{e}"),
        };
        match &frame[..n] {
            b"Q" => {
                assert_eq!(linux_reports, [true, true]);
                break;
            }
            b"J" | b"L" => {
                for (key, g, _, _, filter) in &listeners {
                    let s = set.get_mut::<udp::Socket>(*key);
                    if frame[0] == b'L' {
                        s.leave_multicast(*g).unwrap();
                    } else {
                        s.set_multicast_filter(*g, filter.clone()).unwrap();
                    }
                }
            }
            bytes => {
                if let Ok(e) = Ethernet::parse(bytes)
                    && let Ok(p) = IpPacket::parse(e.payload)
                    && let Ok(Message::Report(mut r)) = multicast::parse(e.payload)
                    && r.any(|item| listeners.iter().any(|(_, g, _, _, _)| *g == item.group))
                {
                    linux_reports[usize::from(p.header.source.is_ipv6())] = true;
                }
                let _ = port.ingest(bytes, Default::default());
            }
        }
    }
}
