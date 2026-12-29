//! Two Ethernet links, dual-stack forwarding and a UDP endpoint on each.
//! On Unix, tests/linux-routing.py supplies complete Ethernet frames over a
//! datagram socket on stdin. The first octet identifies the link. Zero ends
//! the example. Driver I/O and the monotonic clock stay with this caller.
#[cfg(not(all(unix, feature = "ethernet", feature = "routing")))]
fn main() {
    eprintln!("enable ethernet,routing on Unix")
}

#[cfg(all(unix, feature = "ethernet", feature = "routing"))]
fn main() -> std::io::Result<()> {
    use std::{
        io::{self, ErrorKind},
        net::IpAddr,
        os::{fd::AsFd, unix::net::UnixDatagram},
        time::Instant as Clock,
    };
    use trames_tcpip_core::{
        ethernet::{Config, Port},
        iface::{Config as IpConfig, Interface, IpCidr, SocketSet},
        routing::{Forwarding, Link, Route, Router},
        socket::udp,
        storage::PacketQueue,
        time::Instant,
    };
    let pipe = UnixDatagram::from(io::stdin().as_fd().try_clone_to_owned()?);
    let start = Clock::now();
    let mut router = Router::new();
    let mut handles = Vec::new();
    for (id, mtu) in [(1u8, 1500), (2, 1280)] {
        // Fixed seeds make the lab reproducible. Supply independent random
        // seeds in a deployment.
        let mut iface = Interface::new(
            IpConfig {
                random_seed: id.into(),
                ..Default::default()
            },
            Instant::ZERO,
        );
        let mut port = Port::new([2, 0, 0, 0, id, 1], mtu, 64).unwrap();
        port.configure(
            &mut iface,
            Config {
                addresses: vec![
                    IpCidr::new(format!("10.{id}.0.1").parse().unwrap(), 24),
                    IpCidr::new(format!("fd00:{id}::1").parse().unwrap(), 64),
                    IpCidr::new("fe80::1".parse().unwrap(), 64),
                ],
                ..Default::default()
            },
        )
        .unwrap();
        let mut sockets = SocketSet::new(vec![]);
        let mut udp = udp::Socket::new(PacketQueue::new(32, 65536), PacketQueue::new(32, 65536));
        udp.bind(7000).unwrap();
        handles.push((u32::from(id), sockets.add(udp)));
        let mut link = Link::new(port, iface, sockets);
        link.forwarding = Forwarding::BOTH;
        router.attach(id.into(), link).unwrap();
    }
    // The second Linux peer also owns two addresses outside its link prefix.
    for (network, len, next) in [
        ("192.0.2.0", 24, "10.2.0.2"),
        ("2001:db8:55::", 64, "fe80::2"),
    ] {
        router
            .add_route(Route::via(
                IpCidr::new(network.parse::<IpAddr>().unwrap(), len),
                2,
                next.parse().unwrap(),
            ))
            .unwrap();
    }
    let mut buf = [0u8; 2048];
    let mut received = 0;
    loop {
        let now = Instant::from_duration(start.elapsed());
        if received != 0 {
            if buf[0] == 0 {
                break;
            }
            router.advance(now);
            if let Some(l) = router.link_mut(buf[0].into()) {
                let _ = l.device.ingest(&buf[1..received], Default::default());
            }
        }
        router.poll(now);
        for &(id, h) in &handles {
            let l = router.link_mut(id).unwrap();
            let socket = l.sockets.get_mut::<udp::Socket>(h);
            while let Ok((mut data, mut meta)) = socket.recv() {
                data.insert(0, meta.meta.ingress_index as u8);
                meta.meta.hop_limit = Some(64);
                socket.send_slice(&data, meta).unwrap();
            }
            while let Some(frame) = l.device.front() {
                buf[0] = id as u8;
                let n = 1 + frame.len();
                buf[1..n].copy_from_slice(frame);
                if pipe.send(&buf[..n])? != n {
                    return Err(ErrorKind::WriteZero.into());
                }
                l.device.complete();
            }
        }
        let now = Instant::from_duration(start.elapsed());
        let deadline = router.poll_at(now);
        received = 0;
        if deadline.is_some_and(|t| t <= now) {
            continue;
        }
        pipe.set_read_timeout(deadline.map(|t| t - now))?;
        match pipe.recv(&mut buf) {
            Ok(n) => received = n,
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) => {}
            Err(e) => return Err(e),
        }
    }
    for &id in router.indices() {
        let l = router.link(id).unwrap();
        println!("link {id} {:?} {:?}", l.stats(), l.device.stats());
    }
    Ok(())
}
