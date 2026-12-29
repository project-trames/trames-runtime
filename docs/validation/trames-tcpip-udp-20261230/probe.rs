// SPDX-License-Identifier: GPL-3.0-or-later
//! Standalone loopback echo fixtures and a Linux UDP client. No crates required.
use std::net::{IpAddr, UdpSocket};
use std::thread;
use std::time::Duration;

#[cfg(target_os = "linux")]
mod client;

fn serve(family: &str, flows: usize) {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    let host: IpAddr = if family == "6" { "::1" } else { "127.0.0.1" }
        .parse()
        .unwrap();
    let tcp = TcpListener::bind((host, 0)).unwrap();
    let port = tcp.local_addr().unwrap().port();
    thread::spawn(move || {
        for incoming in tcp.incoming() {
            let mut conn = incoming.unwrap();
            thread::spawn(move || {
                conn.set_nodelay(true).unwrap();
                let mut buffer = [0; 4096];
                while let Ok(n) = conn.read(&mut buffer) {
                    if n == 0 || conn.write_all(&buffer[..n]).is_err() {
                        break;
                    }
                }
            });
        }
    });
    // Keep all high bytes constant. Consecutive client ports advance
    // the steering map by one, with independent host echo sockets.
    let (base, sockets) = (192..=248u16)
        .find_map(|block| {
            let base = block * 256 + 64;
            let sockets = (0..=flows)
                .map(|i| UdpSocket::bind((host, base + 8 * i as u16)))
                .collect::<std::io::Result<Vec<_>>>()
                .ok()?;
            Some((base, sockets))
        })
        .unwrap();
    for sock in sockets {
        thread::spawn(move || {
            let mut bytes = vec![0; 65536];
            while let Ok((n, peer)) = sock.recv_from(&mut bytes) {
                sock.send_to(&bytes[..n], peer).unwrap();
            }
        });
    }
    println!("{base} {port}");
    thread::sleep(Duration::from_secs(300));
}

fn main() {
    let args: Vec<_> = std::env::args().collect();
    if args[1] == "serve" {
        let flows: usize = args[3].parse().unwrap();
        assert!((1..=8).contains(&flows));
        serve(&args[2], flows);
        return;
    }
    #[cfg(target_os = "linux")]
    client::run(&args);
}
