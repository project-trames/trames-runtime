// SPDX-License-Identifier: GPL-3.0-or-later
//! Explicit release-only baseline; no guest CPU or physical NIC involved.
use super::*;
use trames_shared::io::{Read, Write};

#[test]
#[ignore = "golden baseline; two real 25 ms IP propagation legs"]
fn phase1_gateway_wan_benchmark() {
    const WARM: usize = 512 * 1024;
    const BYTES: usize = 4 * 1024 * 1024;
    std::println!("wan,buffer_bytes,sample,handshake_ms,bytes,seconds,mbps,status");
    for sample in 0..3 {
        for window in [65536, 262144] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let (release, released) = std::sync::mpsc::channel();
            let host = std::thread::spawn(move || {
                let mut peer = listener.accept().unwrap().0;
                peer.set_read_timeout(Some(Duration::from_secs(60)))
                    .unwrap();
                let mut buf = [0u8; 65536];
                for count in [WARM, BYTES] {
                    let mut left = count;
                    while left != 0 {
                        let capacity = left.min(buf.len());
                        let n = peer.read(&mut buf[..capacity]).unwrap();
                        assert!(n != 0);
                        assert!(buf[..n].iter().all(|b| *b == 0x5a));
                        left -= n;
                    }
                    peer.write_all(&(count as u64).to_le_bytes()).unwrap();
                }
                released.recv_timeout(Duration::from_secs(60)).unwrap();
            });
            let fabric = Fabric::new().unwrap();
            fabric
                .map_host_ip("198.18.0.1".parse().unwrap(), "127.0.0.1".parse().unwrap())
                .unwrap();
            let network =
                crate::Network::virtual_network(&fabric, 2, NetworkMode::Outbound).unwrap();
            {
                let mut inner = fabric.0.borrow_mut();
                inner.gateway.benchmark_tcp_buffer = window;
                inner.gateway.node.port.propagation = Duration::from_millis(25);
                for node in inner.nodes.values_mut() {
                    node.port.propagation = Duration::from_millis(25);
                }
            }
            let socket = network.socket(2, 1, 0).unwrap();
            socket.set_option(1, 7, 262144).unwrap();
            socket.set_option(1, 8, 262144).unwrap();
            socket.set_option(6, 1, 1).unwrap();
            let deadline = Instant::now() + Duration::from_secs(60);
            let progress = || {
                assert!(Instant::now() < deadline, "WAN baseline stalled");
                fabric.tick();
                std::thread::sleep(Duration::from_millis(1));
            };
            let handshake = Instant::now();
            assert_eq!(
                socket.connect(format!("198.18.0.1:{port}").parse().unwrap()),
                Err(NetError(115))
            );
            while !socket.connect_complete().unwrap() {
                progress();
            }
            let handshake_ms = handshake.elapsed().as_secs_f64() * 1000.;
            assert!(handshake_ms >= 45., "the IP propagation delay was bypassed");
            let transfer = |count: usize| {
                let data = [0x5a; 65536];
                let mut sent = 0;
                while sent < count {
                    match socket.send(&data[..data.len().min(count - sent)], 0, None) {
                        Ok(n) => {
                            assert!(n != 0);
                            sent += n;
                        }
                        Err(NetError(11)) => progress(),
                        Err(e) => panic!("WAN send: {e}"),
                    }
                }
                let mut reply = Vec::new();
                while reply.len() != 8 {
                    match socket.recv(8 - reply.len(), 0) {
                        Ok(r) => {
                            assert!(!r.data.is_empty());
                            reply.extend(r.data);
                        }
                        Err(NetError(11)) => progress(),
                        Err(e) => panic!("WAN ack: {e}"),
                    }
                }
                assert_eq!(reply, (count as u64).to_le_bytes());
            };
            transfer(WARM);
            let start = Instant::now();
            transfer(BYTES);
            let seconds = start.elapsed().as_secs_f64();
            std::println!(
                "wan,{window},{sample},{handshake_ms:.3},{BYTES},{seconds:.6},{:.6},ok",
                BYTES as f64 * 8. / seconds / 1e6
            );
            release.send(()).unwrap();
            host.join().unwrap();
        }
    }
}
