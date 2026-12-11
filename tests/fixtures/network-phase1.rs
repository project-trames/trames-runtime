// SPDX-License-Identifier: GPL-3.0-or-later
//! Real Linux ABI acceptance, run inside the existing product environments.
use std::{
    io::{Read, Write},
    net::{IpAddr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket},
    sync::{Arc, Barrier},
    time::{Duration, Instant},
};
const PORT: u16 = 34800;
const SIZE: usize = 8 * 1024 * 1024;
fn payload(size: usize, seed: usize) -> Vec<u8> {
    (0..size).map(|i| ((i + seed) % 251) as u8).collect()
}
fn checked_read(stream: &mut TcpStream, size: usize) -> Vec<u8> {
    let mut data = vec![0; size];
    stream.read_exact(&mut data).unwrap();
    data
}
fn server() {
    let tcp = TcpListener::bind(("0.0.0.0", PORT)).unwrap();
    let udp = UdpSocket::bind(("0.0.0.0", PORT + 1)).unwrap();
    udp.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    println!("READY");
    std::io::stdout().flush().unwrap();
    let (mut stream, _) = tcp.accept().unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let expected = payload(SIZE, 0);
    assert_eq!(checked_read(&mut stream, SIZE), expected);
    stream.write_all(&expected).unwrap();
    println!("TCP_8MIB_BYTES_OK");
    let mut data = vec![0; 65536];
    for i in 0..64 {
        let (n, peer) = udp.recv_from(&mut data).unwrap();
        assert_eq!(n, 60000);
        assert_eq!(&data[..n], payload(60000, i));
        assert_eq!(udp.send_to(&data[..n], peer).unwrap(), n);
    }
    println!("UDP_60000_OK records=64");
}
fn client(host: &str) {
    let address = (host, PORT)
        .to_socket_addrs()
        .unwrap()
        .find(SocketAddr::is_ipv4)
        .unwrap();
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(15)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let data = payload(SIZE, 0);
    let start = Instant::now();
    stream.write_all(&data).unwrap();
    assert_eq!(checked_read(&mut stream, SIZE), data);
    println!(
        "TCP_8MIB_BYTES_OK seconds={:.6}",
        start.elapsed().as_secs_f64()
    );
    let udp = UdpSocket::bind("0.0.0.0:0").unwrap();
    udp.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    udp.connect(SocketAddr::new(address.ip(), PORT + 1))
        .unwrap();
    let mut received = vec![0; 65536];
    for i in 0..64 {
        let data = payload(60000, i);
        assert_eq!(udp.send(&data).unwrap(), 60000);
        let n = udp.recv(&mut received).unwrap();
        assert_eq!(n, 60000);
        assert_eq!(&received[..n], data);
    }
    println!("UDP_60000_OK records=64");
}
fn concurrent(host: &str, port: u16, flows: usize, bytes: usize) {
    let address = SocketAddr::new(host.parse::<IpAddr>().unwrap(), port);
    let start = Instant::now();
    let streams: Vec<_> = (0..flows)
        .map(|_| {
            let s = TcpStream::connect_timeout(&address, Duration::from_secs(20)).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
            s.set_write_timeout(Some(Duration::from_secs(30))).unwrap();
            s
        })
        .collect();
    println!("CONNECTED flows={flows}");
    std::io::stdout().flush().unwrap();
    let barrier = Arc::new(Barrier::new(flows));
    std::thread::scope(|scope| {
        let joins: Vec<_> = streams
            .into_iter()
            .enumerate()
            .map(|(i, mut stream)| {
                let barrier = barrier.clone();
                scope.spawn(move || {
                    barrier.wait();
                    stream.write_all(&(i as u32).to_le_bytes()).unwrap();
                    stream.write_all(&(bytes as u32).to_le_bytes()).unwrap();
                    let data = payload(bytes, i);
                    stream.write_all(&data).unwrap();
                    assert_eq!(checked_read(&mut stream, bytes), data);
                })
            })
            .collect();
        for join in joins {
            join.join().unwrap();
        }
    });
    println!(
        "CONCURRENT_OK flows={flows} bytes_per_flow={bytes} seconds={:.6}",
        start.elapsed().as_secs_f64()
    );
}
fn services() {
    let tcp = TcpListener::bind(("0.0.0.0", PORT)).unwrap();
    let udp = UdpSocket::bind(("0.0.0.0", PORT + 1)).unwrap();
    std::thread::spawn(move || {
        let mut data = [0; 65536];
        loop {
            let (n, peer) = udp.recv_from(&mut data).unwrap();
            udp.send_to(&data[..n], peer).unwrap();
        }
    });
    println!("READY");
    std::io::stdout().flush().unwrap();
    for mut stream in tcp.incoming().map(Result::unwrap) {
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut headers = Vec::new();
        while !headers.ends_with(b"\r\n\r\n") {
            assert!(headers.len() < 8192);
            let mut byte = [0];
            stream.read_exact(&mut byte).unwrap();
            headers.push(byte[0]);
        }
        let body = payload(65536, 0);
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .unwrap();
        stream.write_all(&body).unwrap();
    }
}
fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    match args[0].as_str() {
        "server" => server(),
        "client" => client(&args[1]),
        "services" => services(),
        "concurrent" => concurrent(
            &args[1],
            args[2].parse().unwrap(),
            args[3].parse().unwrap(),
            args[4].parse().unwrap(),
        ),
        "resolve" => {
            let ips: std::collections::BTreeSet<_> = (args[1].as_str(), 80)
                .to_socket_addrs()
                .unwrap()
                .map(|a| a.ip())
                .collect();
            for ip in ips {
                println!("{ip}");
            }
        }
        "connect" => {
            let address: SocketAddr = args[1].parse().unwrap();
            match TcpStream::connect_timeout(&address, Duration::from_secs(2)) {
                Ok(_) => println!("CONNECTED"),
                Err(e) => {
                    eprintln!("REJECTED {e}");
                    std::process::exit(77);
                }
            }
        }
        "udp-probe" => {
            let address: SocketAddr = args[1].parse().unwrap();
            let socket = UdpSocket::bind("0.0.0.0:0").unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            socket.connect(address).unwrap();
            socket.send(b"phase1-isolation").unwrap();
            let mut data = [0; 64];
            match socket.recv(&mut data) {
                Ok(n) => assert_eq!(&data[..n], b"phase1-isolation"),
                Err(e) => {
                    eprintln!("REJECTED {e}");
                    std::process::exit(77);
                }
            }
        }
        _ => panic!("unknown fixture mode"),
    }
}
