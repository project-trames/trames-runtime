// SPDX-License-Identifier: GPL-3.0-or-later
//! Native loopback on both families, with a single long-lived gateway.
use super::{tests::until, *};
use std::net::TcpListener;
use trames_shared::io::{ErrorKind, Read, Write};

// Cross two gateway buffers, an odd final packet and a short final read.
const BYTES: usize = 2 * GATEWAY_BUFFER + 25;

fn exchange(
    network: &crate::Network,
    family: u32,
    peer: SocketAddr,
    listener: &TcpListener,
    round: u64,
) {
    let client = network.socket(family, 1, 0).unwrap();
    assert_eq!(client.connect(peer), Err(NetError(115)));
    until(&client, || {
        client.connect_complete()?.then_some(()).ok_or(NetError(11))
    });
    let (mut host, _) = until(&client, || match listener.accept() {
        Ok(host) => Ok(host),
        Err(e) if e.kind() == ErrorKind::WouldBlock => Err(NetError(11)),
        Err(e) => panic!("loopback accept: {e}"),
    });
    host.set_nonblocking(false).unwrap();
    host.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    host.set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut request: Vec<_> = (0..BYTES).map(|i| (i % 251) as u8).collect();
    request[..8].copy_from_slice(&round.to_be_bytes());
    request[8..12].copy_from_slice(&family.to_be_bytes());
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut bytes = vec![0; BYTES];
            host.read_exact(&mut bytes).unwrap();
            assert_eq!(bytes, request);
            assert_eq!(host.read(&mut [0]).unwrap(), 0);
            for b in &mut bytes {
                *b ^= 0x5a;
            }
            host.write_all(&bytes).unwrap();
            host.shutdown(std::net::Shutdown::Write).unwrap();
        });
        let mut written = 0;
        while written < BYTES {
            let end = (written + 65539).min(BYTES);
            let n = until(&client, || client.send(&request[written..end], 0, None));
            assert!(n > 0 && n <= end - written);
            written += n;
        }
        client.shutdown(1).unwrap();
        let mut read = 0;
        while read < BYTES {
            let chunk = until(&client, || client.recv(16381, 0)).data;
            assert!(!chunk.is_empty() && read + chunk.len() <= BYTES);
            assert!(chunk
                .iter()
                .enumerate()
                .all(|(i, b)| *b == request[read + i] ^ 0x5a));
            read += chunk.len();
        }
        assert!(until(&client, || client.recv(1, 0)).data.is_empty());
    });
}

#[test]
fn native_dual_stack_gateway_preserves_data_and_half_closes() {
    // The ordinary regression is one round. Extended runs keep both native
    // listeners and the original network namespace through TIME_WAIT expiry.
    let seconds = std::env::var("TRAMES_GATEWAY_SOAK_SECONDS")
        .map(|n| n.parse::<u64>().expect("wall seconds"))
        .unwrap_or(0);
    assert!(seconds <= 86_400);
    let fabric = Fabric::new().unwrap();
    let pairs = [(2, "198.18.0.1", "127.0.0.1"), (10, "2001:db8::1", "::1")].map(
        |(family, gateway, local)| {
            let ip = local.parse().unwrap();
            let gateway = gateway.parse().unwrap();
            let listener = TcpListener::bind(SocketAddr::new(ip, 0)).unwrap();
            listener.set_nonblocking(true).unwrap();
            fabric.map_host_ip(gateway, ip).unwrap();
            let peer = SocketAddr::new(gateway, listener.local_addr().unwrap().port());
            (family, peer, listener)
        },
    );
    let network = crate::Network::virtual_network(&fabric, 2, NetworkMode::Outbound).unwrap();
    let initial = fabric.stats();
    let start = Instant::now();
    let duration = Duration::from_secs(seconds);
    let mut report = Duration::ZERO;
    let mut rounds = 0u64;
    loop {
        rounds += 1;
        for (family, peer, listener) in &pairs {
            exchange(&network, *family, *peer, listener, rounds);
        }
        fabric.tick();
        let s = fabric.stats();
        assert_eq!((s.dropped, s.corrupted, s.gateway_rejected), (0, 0, 0));
        if seconds == 0 {
            return;
        }
        let elapsed = start.elapsed();
        if elapsed >= report {
            std::println!(
                "elapsed_s={} rounds={rounds} packets={} native={} sockets={}",
                elapsed.as_secs(),
                s.packets,
                s.native_flows,
                s.stack_sockets,
            );
            report = elapsed + Duration::from_secs(60);
        }
        std::thread::sleep(Duration::from_secs(1).min(duration.saturating_sub(elapsed)));
        if start.elapsed() >= duration {
            break;
        }
    }

    let drain = Instant::now();
    loop {
        fabric.tick();
        let s = fabric.stats();
        assert_eq!((s.dropped, s.corrupted, s.gateway_rejected), (0, 0, 0));
        if (s.native_flows, s.stack_sockets) == (initial.native_flows, initial.stack_sockets) {
            std::println!(
                "done elapsed_s={} rounds={rounds} bytes_each_way_per_family={} drain_ms={} native={} sockets={}",
                start.elapsed().as_secs(), rounds * BYTES as u64, drain.elapsed().as_millis(),
                s.native_flows, s.stack_sockets,
            );
            return;
        }
        assert!(
            drain.elapsed() < Duration::from_secs(90),
            "gateway drain {s:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}
